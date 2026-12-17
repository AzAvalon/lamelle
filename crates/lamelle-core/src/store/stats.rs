//! Counters of the requests a store sent, their timing and sizes, what its reads asked for, and
//! what its block cache holds.

use std::{
    ops::Range,
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
};

use crate::core::telemetry::{Count, Histogram, LiveHistogram, Sharded, Stamp, merged, total};

/// Requests sent by a store since it was built, all back-ends and objects together: what they
/// asked for, how long they took, and what the reads made of their bytes. Counters and
/// histograms only grow: the requests of a piece of work are the difference of two snapshots
/// ([`Histogram::since`]); the GETs and bytes in the air, their peaks, `waiting` and the cache
/// sizes are levels.
///
/// The bytes, from what reads need to what the store fetched: `bytes_asked` (what the reads
/// asked for) against `bytes_requested` (what GETs asked for: blocks, readahead, merge gaps,
/// hedges, opens) is the read amplification, the block cache's hits making it smaller and the
/// rest larger; `bytes_refetched` is the part of `bytes_requested` an open object had fetched
/// before (`bytes_requested - bytes_refetched`: the distinct bytes, and the hedges' bytes);
/// speculation's blocks are `prefetched_bytes`, of which `prefetch_used_bytes` were read and
/// `prefetch_unused_bytes` left the cache unread.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct StoreStats {
    /// GET requests sent, opens and prefetches included (reads served by a cache send none).
    pub requests: u64,
    /// Bytes those requests asked for.
    pub bytes_requested: u64,
    /// Requests that waited for a request slot and were answered by another request's GET.
    pub merged: u64,
    /// Bytes the block cache holds, its entries included.
    pub block_cache_bytes: u64,
    /// The budget of the block cache.
    pub block_cache_budget: u64,
    /// Blocks the block cache holds.
    pub blocks: u64,
    /// Second requests sent for slow ones (hedges), counted in `requests` too.
    pub hedges: u64,
    /// Fetches started ahead of the reads, which nobody waits for: readahead, the ranges a
    /// reader announced, small objects fetched whole onto the disk cache: one per request
    /// started (a run of blocks, a readahead run of chunks, a chunk of a whole object). Those
    /// requests are counted in `requests` too.
    pub prefetches: u64,
    /// Reads served from the disk cache instead of the store.
    pub disk_hits: u64,
    /// Bytes of those reads.
    pub disk_hit_bytes: u64,
    /// Bytes the disk cache holds now.
    pub disk_bytes: u64,
    /// Bytes fetched but not kept on disk because the disk was behind.
    pub disk_skipped_bytes: u64,
    /// GETs in the air now (a hedged one counts once), and the most at once since the store was
    /// built.
    pub in_flight: u64,
    pub peak_in_flight: u64,
    /// The bytes those GETs asked for, now and at most at once: the replies on their way.
    pub in_flight_bytes: u64,
    pub peak_in_flight_bytes: u64,
    /// Requests waiting for a request slot now.
    pub waiting: u64,
    /// Each GET's service time (nanoseconds): from sending it, its request slot held, to the
    /// last byte of its reply, retries, back-off and a hedge's race included. Its `sum()` over
    /// an interval, divided by the interval, is the mean number of GETs in the air (Little's
    /// law); against `max_requests`, how busy the request slots were.
    pub service: Histogram,
    /// How long requests that found no request slot free waited (nanoseconds): until they had
    /// one, or until another request's GET took them along (`merged`).
    pub slot_wait: Histogram,
    /// The bytes each GET answered (its payload).
    pub sizes: Histogram,
    /// Bytes of the ranges the engine's reads asked the store for (tiles and metadata, as
    /// asked: before blocks, merging and readahead), served from memory, disk or a request:
    /// the useful bytes. Asked twice, counted twice.
    pub bytes_asked: u64,
    /// Bytes GETs fetched that an earlier GET of the same open object had fetched (an evicted
    /// block, an exact range read twice). Tracked by granule (4 KiB, coarser for objects over
    /// 1 GiB: 32 KiB of bits at most per object): a GET counts a granule an earlier one touched
    /// at its ends whole, so it may count up to two granules a GET too many.
    pub bytes_refetched: u64,
    /// Bytes of blocks speculation (readahead, announced ranges, replayed opens) brought into
    /// the block cache, of those a read then took (each block once), and of those that left
    /// the cache unread (evicted, cleared, replaced). The disk cache's whole-object fetches are
    /// not blocks: they are not counted here.
    pub prefetched_bytes: u64,
    pub prefetch_used_bytes: u64,
    pub prefetch_unused_bytes: u64,
    /// Hedges whose reply came before their request's.
    pub hedges_won: u64,
    /// GETs that failed (after their retries).
    pub failed: u64,
    /// GETs given up before their reply: no read waited for them any more.
    pub cancelled: u64,
    /// HTTP attempts of the object-store clients the engine builds from URLs (not a client a
    /// caller hands in, nor a browser's): GETs sent again after a failure (retries), answers
    /// 429 or 503 (throttling), other 5xx answers, and attempts without an answer (timeouts,
    /// connections refused or cut).
    pub retries: u64,
    pub throttled: u64,
    pub server_errors: u64,
    pub transport_errors: u64,
    /// The time the threads of the store's I/O runtime were busy (nanoseconds), running the
    /// requests of the native object-store clients: against `io_threads` times an interval, how
    /// busy the runtime was. Not process CPU time. 0 without that runtime.
    pub io_busy_ns: u64,
}

/// What a store measures of its requests: by thread, and the requests in the air.
#[derive(Default)]
pub(super) struct Meter {
    shards: Sharded<Shard>,
    /// GETs in the air now, and the most at once; their bytes.
    in_flight: AtomicU64,
    peak: AtomicU64,
    in_flight_bytes: AtomicU64,
    peak_bytes: AtomicU64,
    /// Requests waiting for a slot now.
    waiting: AtomicU64,
}

/// One thread's share of a store's counters.
#[derive(Default)]
struct Shard {
    service: LiveHistogram,
    slot_wait: LiveHistogram,
    sizes: LiveHistogram,
    asked: Count,
    refetched: Count,
    prefetched: Count,
    used: Count,
    unused: Count,
    hedges_won: Count,
    failed: Count,
    cancelled: Count,
    retries: Count,
    throttled: Count,
    server_errors: Count,
    transport_errors: Count,
}

impl Meter {
    pub(super) fn active(&self) -> u64 {
        self.in_flight.load(Relaxed)
    }

    /// A read asked for `bytes`.
    #[inline]
    pub(super) fn asked(&self, bytes: u64) {
        self.shards.here().asked.add(bytes);
    }

    /// A GET of `bytes` is sent now: in the air until the guard is answered, fails or is
    /// dropped.
    pub(super) fn get(&self, bytes: u64) -> InFlight<'_> {
        let n = self.in_flight.fetch_add(1, Relaxed) + 1;
        if n > self.peak.load(Relaxed) {
            self.peak.fetch_max(n, Relaxed);
        }
        let b = self.in_flight_bytes.fetch_add(bytes, Relaxed) + bytes;
        if b > self.peak_bytes.load(Relaxed) {
            self.peak_bytes.fetch_max(b, Relaxed);
        }
        InFlight {
            meter: self,
            bytes,
            start: Stamp::now(),
            done: false,
        }
    }

    /// A request waits for a slot from now until the guard drops ([`Wait::got`] times it).
    pub(super) fn wait(&self) -> Wait<'_> {
        self.waiting.fetch_add(1, Relaxed);
        Wait {
            meter: self,
            since: Stamp::now(),
        }
    }

    /// A request waited `ns` for a slot, or for another's GET that took it along.
    pub(super) fn waited(&self, ns: u64) {
        self.shards.here().slot_wait.record(ns);
    }

    /// A GET fetched `bytes` an earlier one of the same open object had.
    pub(super) fn refetched(&self, bytes: u64) {
        if bytes > 0 {
            self.shards.here().refetched.add(bytes);
        }
    }

    /// Speculation brought a block of `bytes` into the cache.
    pub(super) fn prefetched(&self, bytes: u64) {
        self.shards.here().prefetched.add(bytes);
    }

    /// A read took a block of `bytes` speculation brought.
    pub(super) fn prefetch_used(&self, bytes: u64) {
        self.shards.here().used.add(bytes);
    }

    /// A block of `bytes` speculation brought left the cache unread.
    pub(super) fn prefetch_unused(&self, bytes: u64) {
        self.shards.here().unused.add(bytes);
    }

    /// A hedge answered before its request.
    pub(super) fn hedge_won(&self) {
        self.shards.here().hedges_won.add(1);
    }

    /// An HTTP attempt sent again after a failure.
    pub(super) fn retried(&self) {
        self.shards.here().retries.add(1);
    }

    /// An HTTP answer of status `status`: throttling (429, 503) and server errors counted.
    pub(super) fn answered(&self, status: u16) {
        match status {
            429 | 503 => self.shards.here().throttled.add(1),
            500..=599 => self.shards.here().server_errors.add(1),
            _ => {}
        }
    }

    /// An HTTP attempt without an answer.
    pub(super) fn transport_error(&self) {
        self.shards.here().transport_errors.add(1);
    }

    /// The meter's figures into `s`.
    pub(super) fn fill(&self, s: &mut StoreStats) {
        let m = &self.shards;
        s.in_flight = self.in_flight.load(Relaxed);
        s.peak_in_flight = self.peak.load(Relaxed);
        s.in_flight_bytes = self.in_flight_bytes.load(Relaxed);
        s.peak_in_flight_bytes = self.peak_bytes.load(Relaxed);
        s.waiting = self.waiting.load(Relaxed);
        s.service = merged(m, |t| &t.service);
        s.slot_wait = merged(m, |t| &t.slot_wait);
        s.sizes = merged(m, |t| &t.sizes);
        s.bytes_asked = total(m, |t| &t.asked);
        s.bytes_refetched = total(m, |t| &t.refetched);
        s.prefetched_bytes = total(m, |t| &t.prefetched);
        s.prefetch_used_bytes = total(m, |t| &t.used);
        s.prefetch_unused_bytes = total(m, |t| &t.unused);
        s.hedges_won = total(m, |t| &t.hedges_won);
        s.failed = total(m, |t| &t.failed);
        s.cancelled = total(m, |t| &t.cancelled);
        s.retries = total(m, |t| &t.retries);
        s.throttled = total(m, |t| &t.throttled);
        s.server_errors = total(m, |t| &t.server_errors);
        s.transport_errors = total(m, |t| &t.transport_errors);
    }
}

/// A GET in the air ([`Meter::get`]). Dropped without an end, it was given up.
pub(super) struct InFlight<'a> {
    meter: &'a Meter,
    /// The bytes it asked for.
    bytes: u64,
    start: Stamp,
    done: bool,
}

impl InFlight<'_> {
    /// Its reply came, `bytes` long: its service time and size.
    pub(super) fn answered(self, bytes: u64) {
        self.record_answer(bytes);
    }

    pub(super) fn record_answer(mut self, bytes: u64) -> u64 {
        self.done = true;
        let s = self.meter.shards.here();
        let elapsed = self.start.elapsed_ns();
        s.service.record(elapsed);
        s.sizes.record(bytes);
        elapsed
    }

    /// It failed.
    pub(super) fn failed(mut self) {
        self.done = true;
        self.meter.shards.here().failed.add(1);
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.meter.in_flight.fetch_sub(1, Relaxed);
        self.meter.in_flight_bytes.fetch_sub(self.bytes, Relaxed);
        if !self.done {
            self.meter.shards.here().cancelled.add(1);
        }
    }
}

/// A request waiting for a request slot ([`Meter::wait`]).
pub(super) struct Wait<'a> {
    meter: &'a Meter,
    since: Stamp,
}

impl Wait<'_> {
    /// It has its slot: how long it waited.
    pub(super) fn got(self) {
        self.meter.waited(self.since.elapsed_ns());
    }
}

impl Drop for Wait<'_> {
    fn drop(&mut self) {
        self.meter.waiting.fetch_sub(1, Relaxed);
    }
}

/// Granules of an object [`Seen`] tracks at most: 32 KiB of bits.
const MAX_GRANULES: u64 = 1 << 18;
/// The smallest granule: 4 KiB, a page and the store's smallest block.
const MIN_GRANULE: u64 = 4 << 10;

/// What the GETs of one open object fetched, by granule of 4 KiB at least (a power of two, at
/// most [`MAX_GRANULES`] of them, the bits made on its first GET): what a GET fetches again
/// ([`StoreStats::bytes_refetched`]). A granule a GET touched counts as fetched whole.
pub(super) struct Seen {
    /// log2 of the granule.
    shift: u32,
    granules: u64,
    bits: OnceLock<Box<[AtomicU64]>>,
}

impl Seen {
    /// The granules of an object of `len` bytes.
    pub(super) fn new(len: u64) -> Seen {
        let granule = len
            .div_ceil(MAX_GRANULES)
            .next_power_of_two()
            .max(MIN_GRANULE);
        let shift = granule.trailing_zeros();
        Seen {
            shift,
            granules: len.div_ceil(granule),
            bits: OnceLock::new(),
        }
    }

    /// Marks `r` fetched; how many of its bytes an earlier GET had fetched.
    pub(super) fn fetched(&self, r: &Range<u64>) -> u64 {
        if r.is_empty() || self.granules == 0 {
            return 0;
        }
        let words = self.bits.get_or_init(|| {
            // at most MAX_GRANULES / 64 words
            let n = usize::try_from(self.granules.div_ceil(64)).unwrap_or(0);
            (0..n).map(|_| AtomicU64::new(0)).collect()
        });
        let g = self.shift;
        let (first, last) = (r.start >> g, ((r.end - 1) >> g).min(self.granules - 1));
        if first > last {
            return 0;
        }
        let (mut again, mut first_again, mut last_again) = (0u64, false, false);
        let mut k = first;
        while k <= last {
            let (word, lo) = (k / 64, k % 64);
            let hi = (last - (k - lo)).min(63);
            // granules lo..=hi of this word
            let mask = (u64::MAX >> (63 - hi)) & (u64::MAX << lo);
            let Some(w) = usize::try_from(word).ok().and_then(|i| words.get(i)) else {
                break;
            };
            let hit = w.fetch_or(mask, Relaxed) & mask;
            again += u64::from(hit.count_ones());
            first_again |= k == first && hit & (1 << lo) != 0;
            last_again |= k - lo + hi == last && hit & (1 << hi) != 0;
            k = k - lo + 64;
        }
        // whole granules, but the first and the last hold only the part of `r` in them
        let granule = 1u64 << g;
        // The rounded-up extent of a u64::MAX-byte object can be 2^64.
        let mut bytes = u128::from(again) * u128::from(granule);
        if first_again {
            let end = (first << g).saturating_add(granule).min(r.end);
            bytes -= u128::from(granule - (end - r.start));
        }
        if last_again && last != first {
            bytes -= u128::from(granule - (r.end - (last << g)).min(granule));
        }
        u64::try_from(bytes).unwrap_or(u64::MAX)
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    const KIB: u64 = 1 << 10;

    /// Granules of 4 KiB up to 1 GiB, then as many as 2^18 at most.
    #[rstest]
    #[case::empty(0, 4 * KIB, 0)]
    #[case::small(10_000, 4 * KIB, 3)]
    #[case::a_gib(1 << 30, 4 * KIB, 1 << 18)]
    #[case::three_gb(3_000_000_000, 16 * KIB, 183_106)]
    fn granules_of_an_object(#[case] len: u64, #[case] granule: u64, #[case] granules: u64) {
        let s = Seen::new(len);
        assert_eq!((1u64 << s.shift, s.granules), (granule, granules));
        assert!(s.granules <= MAX_GRANULES);
    }

    /// The bytes of a GET an earlier GET fetched: none the first time, all of them again, the
    /// overlap of a range across the words of the bits, and the part of a partly fetched
    /// granule in the range at each end.
    #[test]
    fn bytes_fetched_again() {
        let huge = Seen::new(u64::MAX);
        let last = u64::MAX - 1..u64::MAX;
        assert_eq!(huge.fetched(&last), 0);
        assert_eq!(huge.fetched(&last), 1);
        let s = Seen::new(10 << 20);
        assert_eq!(s.fetched(&(0..1 << 20)), 0);
        assert_eq!(s.fetched(&(0..1 << 20)), 1 << 20);
        assert_eq!(s.fetched(&(512 * KIB..1536 * KIB)), 512 * KIB);
        // across words: granules 0..=383 (1.5 MiB) fetched, then 1 MiB to 3 MiB
        assert_eq!(s.fetched(&((1 << 20)..3 << 20)), 512 * KIB);
        // a range inside a fetched granule; then one across two granules an earlier range
        // touched: all its 4,096 bytes count, 90 of which (before the earlier range's start)
        // were not fetched (a granule counts whole)
        assert_eq!(s.fetched(&(100..200)), 100);
        assert_eq!(s.fetched(&((5 << 20) + 100..(5 << 20) + 5000)), 0);
        assert_eq!(s.fetched(&((5 << 20) + 10..(5 << 20) + 4096 + 10)), 4096);
        // an empty range, and one past the object
        assert_eq!(s.fetched(&(7..7)), 0);
        assert_eq!(s.fetched(&(20 << 20..21 << 20)), 0);
    }

    /// The meter's guards: a GET answered, failed or given up; a wait for a slot.
    #[test]
    fn requests_in_the_air() {
        let m = Meter::default();
        let (a, b, c) = (m.get(4096), m.get(100), m.get(1));
        let mut s = StoreStats::default();
        m.fill(&mut s);
        assert_eq!((s.in_flight, s.peak_in_flight), (3, 3));
        assert_eq!((s.in_flight_bytes, s.peak_in_flight_bytes), (4197, 4197));
        a.answered(4096);
        b.failed();
        drop(c);
        let w = m.wait();
        m.fill(&mut s);
        assert_eq!((s.in_flight, s.peak_in_flight, s.waiting), (0, 3, 1));
        assert_eq!((s.in_flight_bytes, s.peak_in_flight_bytes), (0, 4197));
        w.got();
        m.fill(&mut s);
        assert_eq!(s.waiting, 0);
        assert_eq!((s.service.count(), s.sizes.sum()), (1, 4096));
        assert_eq!(s.sizes.max(), 4096);
        assert_eq!((s.failed, s.cancelled, s.slot_wait.count()), (1, 1, 1));
        for code in [200, 206, 304, 404, 429, 500, 502, 503] {
            m.answered(code);
        }
        m.fill(&mut s);
        assert_eq!((s.throttled, s.server_errors), (2, 2));
    }
}
