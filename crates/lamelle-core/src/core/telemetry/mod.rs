//! What an engine measures of its own work: counters and histograms that its reads, decode
//! threads and store update as they go, without a lock and without allocating, summed into one
//! snapshot by `Engine::stats`.
//!
//! A thread records into a shard of its own (one of `SHARDS`, picked once per thread, on cache
//! lines of their own). A snapshot sums the shards. A count is one relaxed add; a histogram
//! sample updates its bucket, sum and maximum. Histograms
//! have fixed buckets, four per power of two ([`Histogram`]): a quantile is an estimate within
//! a quarter of a power of two.
//!
//! Durations come from the platform's monotonic clock (`Stamp`). A browser engine has none of
//! its own: its binding installs one ([`set_clock`]); without it every duration is 0.

mod browser;
mod native;

use std::{
    cell::Cell,
    fmt,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
};

#[allow(
    unused_imports,
    reason = "native or browser exports the clock; the other file is empty on this target"
)]
pub use self::{browser::*, native::*};

/// Shards of a set of counters: the threads that record at once, beyond which threads share
/// a shard (still counted exactly, their adds then contend).
pub(crate) const SHARDS: usize = 8;

thread_local! {
    /// This thread's shard, `usize::MAX` until it records first.
    static SHARD: Cell<usize> = const { Cell::new(usize::MAX) };
}

/// The shard the next new thread takes.
static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);

/// This thread's shard: the threads take them in turn, as they first record.
#[inline]
fn shard() -> usize {
    SHARD.with(|s| {
        let k = s.get();
        if k < SHARDS {
            return k;
        }
        let k = NEXT_SHARD.fetch_add(1, Relaxed) % SHARDS;
        s.set(k);
        k
    })
}

/// A value on cache lines of its own (two: the adjacent-line prefetcher pulls lines in pairs).
#[repr(align(128))]
struct Padded<T>(T);

/// A `T` per shard: each thread writes its own, a snapshot reads them all.
pub(crate) struct Sharded<T> {
    shards: Box<[Padded<T>]>,
}

impl<T: Default> Default for Sharded<T> {
    fn default() -> Sharded<T> {
        Sharded {
            shards: (0..SHARDS).map(|_| Padded(T::default())).collect(),
        }
    }
}

impl<T> Sharded<T> {
    /// The calling thread's shard.
    #[inline]
    pub(crate) fn here(&self) -> &T {
        &self.shards[shard()].0
    }

    /// Every shard, to sum them.
    pub(crate) fn each(&self) -> impl Iterator<Item = &T> {
        self.shards.iter().map(|p| &p.0)
    }
}

/// A count of one shard. It only grows (wrapping past `u64::MAX`, which a count of events or
/// bytes does not reach).
#[derive(Default)]
pub(crate) struct Count(AtomicU64);

impl Count {
    #[inline]
    pub(crate) fn add(&self, n: u64) {
        self.0.fetch_add(n, Relaxed);
    }

    pub(crate) fn get(&self) -> u64 {
        self.0.load(Relaxed)
    }
}

/// The sum of the count `f` picks out of every shard of `s`.
pub(crate) fn total<T>(s: &Sharded<T>, f: impl Fn(&T) -> &Count) -> u64 {
    s.each().fold(0, |n, t| n.wrapping_add(f(t).get()))
}

/// Values below this many units share the first bucket: 1,024 ns, or 1 KiB.
const LOW_BITS: u32 = 10;
/// Buckets per power of two: four.
const SUB_BITS: u32 = 2;
/// Powers of two with buckets of their own, from `2^LOW_BITS`: up to 2^40 (1,100 s, or 1 TiB).
const OCTAVES: u32 = 30;
/// Buckets of a histogram: values under 2^10, four per power of two from 2^10 to 2^40, and
/// one for 2^40 and more.
const BUCKETS: usize = 2 + ((OCTAVES as usize) << SUB_BITS);

/// The bucket of `v`.
#[inline]
fn bucket(v: u64) -> usize {
    if v < 1 << LOW_BITS {
        return 0;
    }
    let msb = 63 - v.leading_zeros();
    if msb >= LOW_BITS + OCTAVES {
        return BUCKETS - 1;
    }
    let sub = (v >> (msb - SUB_BITS)) & ((1 << SUB_BITS) - 1);
    // at most 4 * 29 + 3 + 1: the cast is lossless
    1 + (((msb - LOW_BITS) << SUB_BITS) as usize | sub as usize)
}

/// The values of bucket `i`: from the first, to the second excluded (`u64::MAX`, included, for
/// the last one).
fn bounds(i: usize) -> (u64, u64) {
    if i == 0 {
        return (0, 1 << LOW_BITS);
    }
    if i >= BUCKETS - 1 {
        return (1 << (LOW_BITS + OCTAVES), u64::MAX);
    }
    // below BUCKETS: lossless
    let k = (i - 1) as u32;
    let base = 1u64 << (LOW_BITS + (k >> SUB_BITS));
    let step = base >> SUB_BITS;
    let sub = u64::from(k & ((1 << SUB_BITS) - 1));
    (base + sub * step, base + (sub + 1) * step)
}

/// A histogram as its shard records it.
pub(crate) struct LiveHistogram {
    counts: [AtomicU64; BUCKETS],
    sum: AtomicU64,
    max: AtomicU64,
}

impl Default for LiveHistogram {
    fn default() -> LiveHistogram {
        LiveHistogram {
            counts: [const { AtomicU64::new(0) }; BUCKETS],
            sum: AtomicU64::new(0),
            max: AtomicU64::new(0),
        }
    }
}

impl LiveHistogram {
    /// One sample of `v`.
    #[inline]
    pub(crate) fn record(&self, v: u64) {
        self.counts[bucket(v)].fetch_add(1, Relaxed);
        self.sum.fetch_add(v, Relaxed);
        if v > self.max.load(Relaxed) {
            self.max.fetch_max(v, Relaxed);
        }
    }

    /// Adds what this shard recorded to `h`.
    fn add_to(&self, h: &mut Histogram) {
        for (c, a) in h.counts.iter_mut().zip(&self.counts) {
            *c = c.wrapping_add(a.load(Relaxed));
        }
        h.sum = h.sum.wrapping_add(self.sum.load(Relaxed));
        h.max = h.max.max(self.max.load(Relaxed));
    }
}

/// The histogram `f` picks out of every shard of `s`, summed.
pub(crate) fn merged<T>(s: &Sharded<T>, f: impl Fn(&T) -> &LiveHistogram) -> Histogram {
    let mut h = Histogram::default();
    for t in s.each() {
        f(t).add_to(&mut h);
    }
    h
}

/// A distribution of values: durations in nanoseconds or sizes in bytes, as the field that
/// holds it says. Like the counters beside it, it only grows: the samples of a piece of work
/// are [`Histogram::since`] a snapshot taken before it.
///
/// Values fall into fixed buckets: under 1,024; then four per power of two (1,024 to 1,280,
/// 1,280 to 1,536, ...) up to 2^40 (about 18 minutes in nanoseconds, a TiB in bytes); then one
/// for the rest. [`Histogram::quantile`] interpolates within buckets; the interior bucket
/// width is at most 25% of its lower bound. Counts and sums wrap at 2^64.
///
/// ```no_run
/// # use lamelle_core as lamelle;
/// let engine = lamelle::Engine::builder().build().unwrap();
/// let before = engine.stats().reads.latency;
/// // ... reads ...
/// let reads = engine.stats().reads.latency.since(&before);
/// let p99 = std::time::Duration::from_nanos(reads.quantile(0.99));
/// println!("{} reads, p99 {p99:?}, mean {} ns", reads.count(), reads.mean());
/// ```
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Histogram {
    counts: [u64; BUCKETS],
    sum: u64,
    max: u64,
}

impl Default for Histogram {
    fn default() -> Histogram {
        Histogram {
            counts: [0; BUCKETS],
            sum: 0,
            max: 0,
        }
    }
}

impl Histogram {
    /// Buckets of every histogram. A later version may have another number.
    pub const BUCKETS: usize = BUCKETS;

    /// Samples recorded.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.counts.iter().fold(0, |n, &c| n.wrapping_add(c))
    }

    /// The sum of the samples: the total time, or bytes, they stand for.
    #[must_use]
    pub fn sum(&self) -> u64 {
        self.sum
    }

    /// Exact lifetime maximum at snapshot time, or zero before the first sample.
    /// A delta from [`Self::since`] retains the later lifetime maximum, not an interval peak.
    #[must_use]
    pub fn max(&self) -> u64 {
        self.max
    }

    /// The mean sample, 0 without samples.
    #[must_use]
    pub fn mean(&self) -> u64 {
        self.sum.checked_div(self.count()).unwrap_or(0)
    }

    /// An estimate of the `q` quantile (0 to 1: 0.5 the median, 0.99 the p99, 1 the largest
    /// sample), 0 without samples: the rank's place in its bucket, between the bucket's bounds.
    /// A sample in the last bucket (2^40 and more) is reported as 2^40.
    #[must_use]
    pub fn quantile(&self, q: f64) -> u64 {
        let n = self.count();
        if n == 0 {
            return 0;
        }
        // the rank of the sample asked: ceil(q n), 1 to n
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "a rank, clamped to the samples"
        )]
        let rank = ((q.clamp(0.0, 1.0) * n as f64).ceil() as u64).clamp(1, n);
        let mut below = 0u64;
        for (i, &c) in self.counts.iter().enumerate() {
            if c == 0 || below + c < rank {
                below += c;
                continue;
            }
            let (lo, hi) = bounds(i);
            if i == BUCKETS - 1 {
                return lo;
            }
            // the middle of the rank's share of the bucket
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss,
                reason = "a place within a bucket's bounds"
            )]
            let within = ((hi - lo) as f64 * ((rank - below) as f64 - 0.5) / c as f64) as u64;
            return lo + within.min(hi - lo - 1);
        }
        0
    }

    /// Samples in each bucket, in order of their values ([`Histogram::bounds`]). A later version
    /// may have another number of buckets, so read the length of the slice.
    #[must_use]
    pub fn counts(&self) -> &[u64] {
        &self.counts
    }

    /// The values of bucket `i`: from the first included to the second excluded (the last
    /// bucket ends at `u64::MAX`). Every histogram has the same buckets.
    #[must_use]
    pub fn bounds(i: usize) -> (u64, u64) {
        bounds(i)
    }

    /// The samples recorded since `earlier`, a snapshot of the same histogram.
    /// Only counters are subtracted; [`Self::max`] remains the lifetime peak.
    #[must_use]
    pub fn since(&self, earlier: &Histogram) -> Histogram {
        let mut out = self.clone();
        for (c, e) in out.counts.iter_mut().zip(&earlier.counts) {
            *c = c.saturating_sub(*e);
        }
        out.sum = out.sum.saturating_sub(earlier.sum);
        out
    }

    /// Adds the samples of `other` (another engine's, another worker's).
    pub fn add(&mut self, other: &Histogram) {
        for (c, o) in self.counts.iter_mut().zip(&other.counts) {
            *c = c.wrapping_add(*o);
        }
        self.sum = self.sum.wrapping_add(other.sum);
        self.max = self.max.max(other.max);
    }
}

impl fmt::Debug for Histogram {
    /// The count, sum, two quantiles, maximum and nonempty buckets (bound, count).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let buckets: Vec<(u64, u64)> = self
            .counts
            .iter()
            .enumerate()
            .filter(|(_, c)| **c > 0)
            .map(|(i, c)| (bounds(i).0, *c))
            .collect();
        f.debug_struct("Histogram")
            .field("count", &self.count())
            .field("sum", &self.sum)
            .field("p50", &self.quantile(0.5))
            .field("p99", &self.quantile(0.99))
            .field("max", &self.max)
            .field("buckets", &buckets)
            .finish()
    }
}

/// The reads of an engine: region reads (`read`, `read_into`, blocking and async) and Deep Zoom
/// tiles, from the call to the result. Counters only grow: the reads of an interval are the
/// difference of two snapshots.
#[non_exhaustive]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadStats {
    /// Reads that returned their pixels, and how long each took (nanoseconds):
    /// `latency.count()` reads, `latency.sum()` their time.
    pub latency: Histogram,
    /// Pixels those reads returned (width × height).
    pub pixels: u64,
    /// Reads that returned an error.
    pub failed: u64,
    /// Async reads whose future was dropped before their result.
    pub cancelled: u64,
}

/// The reads of one slide: [`ReadStats`] without the histogram, for each slide handle's opens.
#[non_exhaustive]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlideStats {
    /// Reads that returned their pixels.
    pub reads: u64,
    /// Their time, from each call to its result (nanoseconds): `read_ns / reads` is their mean.
    pub read_ns: u64,
    /// Pixels they returned.
    pub pixels: u64,
    /// Reads that returned an error.
    pub failed: u64,
    /// Async reads whose future was dropped before their result.
    pub cancelled: u64,
}

/// One shard of an engine's reads.
#[derive(Default)]
pub(crate) struct EngineReads {
    latency: LiveHistogram,
    pixels: Count,
    failed: Count,
    cancelled: Count,
}

/// One shard of a slide's reads.
#[derive(Default)]
pub(crate) struct SlideReads {
    reads: Count,
    ns: Count,
    pixels: Count,
    failed: Count,
    cancelled: Count,
}

/// The snapshot of an engine's reads.
pub(crate) fn engine_reads(s: &Sharded<EngineReads>) -> ReadStats {
    ReadStats {
        latency: merged(s, |r| &r.latency),
        pixels: total(s, |r| &r.pixels),
        failed: total(s, |r| &r.failed),
        cancelled: total(s, |r| &r.cancelled),
    }
}

/// The snapshot of a slide's reads.
pub(crate) fn slide_reads(s: &Sharded<SlideReads>) -> SlideStats {
    SlideStats {
        reads: total(s, |r| &r.reads),
        read_ns: total(s, |r| &r.ns),
        pixels: total(s, |r| &r.pixels),
        failed: total(s, |r| &r.failed),
        cancelled: total(s, |r| &r.cancelled),
    }
}

/// One read, from its call: [`ReadTimer::end`] counts its result; dropped before it (its future
/// dropped), it counts as cancelled.
pub(crate) struct ReadTimer<'a> {
    engine: &'a Sharded<EngineReads>,
    slide: &'a Sharded<SlideReads>,
    start: Stamp,
    done: bool,
}

impl<'a> ReadTimer<'a> {
    /// A read of a slide (`slide`'s counters) of the engine of `engine`, starting now.
    pub(crate) fn start(
        engine: &'a Sharded<EngineReads>,
        slide: &'a Sharded<SlideReads>,
    ) -> ReadTimer<'a> {
        ReadTimer {
            engine,
            slide,
            start: Stamp::now(),
            done: false,
        }
    }

    /// The read ended with `got`; `pixels` of what it returned.
    pub(crate) fn end<T>(mut self, got: &super::error::Result<T>, pixels: impl FnOnce(&T) -> u64) {
        self.done = true;
        let (e, s) = (self.engine.here(), self.slide.here());
        match got {
            Ok(v) => {
                let (ns, px) = (self.start.elapsed_ns(), pixels(v));
                e.latency.record(ns);
                e.pixels.add(px);
                s.reads.add(1);
                s.ns.add(ns);
                s.pixels.add(px);
            }
            Err(_) => {
                e.failed.add(1);
                s.failed.add(1);
            }
        }
    }
}

impl Drop for ReadTimer<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.engine.here().cancelled.add(1);
            self.slide.here().cancelled.add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    /// Buckets: under 1,024 one; four per power of two up to 2^40; the rest one.
    #[rstest]
    #[case::zero(0, 0)]
    #[case::under_the_first(1023, 0)]
    #[case::the_first(1024, 1)]
    #[case::a_quarter_on(1280, 2)]
    #[case::end_of_the_first_octave(2047, 4)]
    #[case::second_octave(2048, 5)]
    #[case::a_millisecond(1_000_000, 1 + 4 * 9 + 3)]
    #[case::last_regular((1 << 40) - 1, BUCKETS - 2)]
    #[case::past_them(1 << 40, BUCKETS - 1)]
    #[case::largest(u64::MAX, BUCKETS - 1)]
    fn values_fall_in_their_bucket(#[case] v: u64, #[case] i: usize) {
        assert_eq!(bucket(v), i);
        let (lo, hi) = bounds(i);
        assert!(lo <= v && (v < hi || hi == u64::MAX), "{v} in {lo}..{hi}");
    }

    /// The buckets tile the values: each starts where the one before ends.
    #[test]
    fn buckets_tile_the_values() {
        assert_eq!(BUCKETS, 122);
        for i in 1..BUCKETS {
            assert_eq!(bounds(i).0, bounds(i - 1).1, "bucket {i}");
            assert_eq!(bucket(bounds(i).0), i);
            assert_eq!(bucket(bounds(i - 1).1 - 1), i - 1);
        }
    }

    /// Quantiles fall in the bucket of the sample of their rank, and within a bucket's width of
    /// the exact value; an empty histogram answers 0.
    #[test]
    fn quantiles_within_their_bucket() {
        let mut h = Histogram::default();
        assert_eq!((h.count(), h.quantile(0.5), h.mean()), (0, 0, 0));
        let live = LiveHistogram::default();
        // 1 to 1000 µs
        for us in 1..=1000u64 {
            live.record(us * 1000);
        }
        live.add_to(&mut h);
        assert_eq!(h.count(), 1000);
        assert_eq!(h.sum(), 500_500_000);
        assert_eq!(h.mean(), 500_500);
        for (q, exact) in [
            (0.5, 500_000u64),
            (0.9, 900_000),
            (0.99, 990_000),
            (1.0, 1_000_000),
        ] {
            let got = h.quantile(q);
            assert_eq!(bucket(got), bucket(exact), "q {q}: {got} for {exact}");
            assert!(got.abs_diff(exact) * 8 <= exact, "q {q}: {got} for {exact}");
        }
        // one sample: its bucket's middle
        let mut one = Histogram::default();
        one.counts[bucket(5_000)] = 1;
        let (lo, hi) = bounds(bucket(5_000));
        assert_eq!(one.quantile(0.5), lo + (hi - lo) / 2);
        // past the buckets: their end
        let mut huge = Histogram::default();
        huge.counts[BUCKETS - 1] = 3;
        assert_eq!(huge.quantile(0.99), 1 << 40);
    }

    /// The samples since a snapshot, and two histograms added.
    #[test]
    fn differences_and_sums() {
        let live = LiveHistogram::default();
        live.record(2000);
        let mut before = Histogram::default();
        live.add_to(&mut before);
        live.record(3000);
        live.record(1 << 20);
        let mut after = Histogram::default();
        live.add_to(&mut after);
        let d = after.since(&before);
        assert_eq!((before.max(), after.max()), (2000, 1 << 20));
        assert_eq!((d.count(), d.sum()), (2, 3000 + (1 << 20)));
        assert_eq!(d.counts()[bucket(2000)], 0);
        let mut both = d;
        both.add(&before);
        assert_eq!(both, after);
    }

    /// Each thread records into its shard; the snapshot sums them all.
    #[test]
    fn shards_sum_every_thread() {
        #[derive(Default)]
        struct T {
            n: Count,
            h: LiveHistogram,
        }
        let s: Sharded<T> = Sharded::default();
        std::thread::scope(|scope| {
            for k in 0..(2 * SHARDS as u64) {
                let s = &s;
                scope.spawn(move || {
                    for _ in 0..1000 {
                        s.here().n.add(1);
                        s.here().h.record(k * 4096);
                    }
                });
            }
        });
        assert_eq!(total(&s, |t| &t.n), 2000 * SHARDS as u64);
        let h = merged(&s, |t| &t.h);
        assert_eq!(h.count(), 2000 * SHARDS as u64);
        assert_eq!(h.counts()[0], 1000, "the thread of k = 0");
    }

    /// Stamps measure time going by.
    #[test]
    fn stamps_measure_time() {
        let t = Stamp::now();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let later = Stamp::now();
        assert!(t.until(later) >= 2_000_000);
        assert!(t.elapsed_ns() >= t.until(later));
    }
}
