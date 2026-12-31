//! Recycled pixel buffers.
//!
//! Decoded tiles are large (192 KiB to 3 MiB). When one is freed (evicted, or the cache cleared),
//! the allocator often gives its pages back to the kernel: glibc unmaps large blocks and trims
//! its heaps. The next decode then takes a page fault on every 4 KiB page it writes, which cost
//! a quarter of the CPU of JPEG scans. Instead, the buffers of dropped chunks wait in their
//! pool, up to a bound, and go to the next decode of the same size: their pages are already
//! mapped.
//!
//! A pool is a value: each core owns one, two cores share nothing. A [`PoolBuf`] goes back to
//! the pool it came from when it is dropped, or is freed when that pool is gone.

use std::{
    collections::{BTreeMap, btree_map::Entry},
    fmt,
    ops::{Deref, DerefMut},
    sync::{Arc, Mutex, Weak},
};

use super::sync::lock;

/// Buffers are kept by capacity, rounded up to whole pages.
const PAGE: usize = 4 << 10;
/// Smaller buffers come from the allocator's own free lists: no faults to save.
const MIN_BYTES: usize = 64 << 10;

/// The free buffers of one sample type, by capacity in bytes. No list is empty, so there are at
/// most as many as buffers held, whatever the tile sizes of the files read.
type Lists<T> = BTreeMap<usize, Vec<Vec<T>>>;

/// A buffer of `size` bytes, if there is one. A list left empty is removed.
fn pop<T>(lists: &mut Lists<T>, size: usize) -> Option<Vec<T>> {
    let Entry::Occupied(mut list) = lists.entry(size) else {
        return None;
    };
    let v = list.get_mut().pop();
    if list.get().is_empty() {
        list.remove();
    }
    v
}

/// The free buffers of a pool, and the bytes they hold.
#[derive(Default)]
pub struct Free {
    u8: Lists<u8>,
    u16: Lists<u16>,
    bytes: usize,
}

/// The sample types a pool recycles.
pub trait Pooled: Copy + Default + Send + Sync + 'static {
    /// The free buffers of this type.
    fn lists(free: &mut Free) -> &mut Lists<Self>;
    /// The value whose bytes are all `byte`.
    #[cfg(test)]
    fn of_bytes(byte: u8) -> Self;
}

impl Pooled for u8 {
    fn lists(free: &mut Free) -> &mut Lists<u8> {
        &mut free.u8
    }
    #[cfg(test)]
    fn of_bytes(byte: u8) -> u8 {
        byte
    }
}

impl Pooled for u16 {
    fn lists(free: &mut Free) -> &mut Lists<u16> {
        &mut free.u16
    }
    #[cfg(test)]
    fn of_bytes(byte: u8) -> u16 {
        u16::from_ne_bytes([byte; 2])
    }
}

struct Inner {
    /// Bytes the pool may keep.
    limit: usize,
    free: Mutex<Free>,
    /// Capacity checked out of this pool now and at its high-water mark.
    live: std::sync::atomic::AtomicUsize,
    peak: std::sync::atomic::AtomicUsize,
    /// The byte the buffers to overwrite hold ([`BufPool::holding`]).
    #[cfg(test)]
    left: Option<u8>,
}

/// Buffers of dropped chunks, kept for the next decode of the same size. Cheap to clone: the
/// clones are the same pool.
#[derive(Clone)]
pub struct BufPool {
    inner: Arc<Inner>,
}

impl fmt::Debug for BufPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BufPool")
            .field("limit", &self.inner.limit)
            .field("held", &self.held())
            .finish()
    }
}

/// The capacity of a new buffer of `n` bytes: whole pages when it will be recycled.
fn capacity(n: usize) -> usize {
    if n < MIN_BYTES {
        n
    } else {
        n.checked_next_multiple_of(PAGE).unwrap_or(n)
    }
}

/// Bytes of `n` values of `T`, saturated: a size past `usize` is never recycled.
fn bytes_of<T>(n: usize) -> usize {
    n.saturating_mul(size_of::<T>())
}

impl BufPool {
    /// A pool keeping at most `limit` bytes of free buffers. A limit of 0 keeps nothing: every
    /// buffer is freed when dropped.
    pub fn new(limit: usize) -> BufPool {
        BufPool {
            inner: Arc::new(Inner {
                limit,
                free: Mutex::new(Free::default()),
                live: std::sync::atomic::AtomicUsize::new(0),
                peak: std::sync::atomic::AtomicUsize::new(0),
                #[cfg(test)]
                left: None,
            }),
        }
    }

    /// A pool that keeps nothing and whose buffers to overwrite hold `byte`, as if a chunk of
    /// it had been there.
    #[cfg(test)]
    pub(crate) fn holding(byte: u8) -> BufPool {
        let mut pool = BufPool::new(0);
        Arc::get_mut(&mut pool.inner).unwrap().left = Some(byte);
        pool
    }

    /// The limit of the pool of a chunk cache of `cache_bytes`: an eighth of it, at most 64 MiB.
    pub fn limit_for(cache_bytes: u64) -> usize {
        usize::try_from((cache_bytes / 8).min(64 << 20)).unwrap_or(usize::MAX)
    }

    pub fn limit(&self) -> usize {
        self.inner.limit
    }

    /// Bytes of the free buffers the pool holds.
    pub fn held(&self) -> usize {
        lock(&self.inner.free).bytes
    }

    /// An empty buffer with room for `n` values, recycled when one of its size is free (its
    /// pages already mapped). Nothing is written to it: Rust producers append their values
    /// (`extend_from_slice`, [`append_with`]); a producer that writes its spare capacity sets
    /// its length once it has written all of it. `n` is bounded by a limit before this call.
    pub fn empty<T: Pooled>(&self, n: usize) -> PoolBuf<T> {
        let mut v = self.take(n).unwrap_or_else(|| {
            let cap = capacity(bytes_of::<T>(n)) / size_of::<T>();
            Vec::with_capacity(cap.max(n))
        });
        // plain values: clearing drops nothing, it only resets the length
        v.clear();
        self.hand_out(v)
    }

    /// A buffer of `n` values for a producer that writes every one of them, or fails. The values
    /// are zeros in a new buffer, and what the last chunk left in a recycled one, which is not
    /// cleared: a producer that keeps values it did not write would show pixels of another chunk,
    /// perhaps of another slide. `n` is bounded by a limit before this call.
    pub fn for_overwrite<T: Pooled>(&self, n: usize) -> PoolBuf<T> {
        let v = match self.take(n) {
            // its values up to its length were set, by the last chunk or when it was made: only
            // those past that are cleared here
            Some(mut v) => {
                v.resize(n, T::default());
                v
            }
            // never recycled: zeroed by the system, page by page as it is written, so that a
            // damaged stream which declares a huge tile does not fill the memory of one
            None if bytes_of::<T>(n) > self.inner.limit => vec![T::default(); n],
            // not `vec![0; n]`: jemalloc clears a large block by giving its pages back to the
            // system, and each one then faults again (twice the time on 15 MB chunks)
            None => {
                let mut v = Vec::with_capacity(capacity(bytes_of::<T>(n)) / size_of::<T>());
                v.resize(n, T::default());
                v
            }
        };
        #[cfg(test)]
        let v = match self.inner.left {
            Some(byte) => vec![T::of_bytes(byte); n],
            None => v,
        };
        self.hand_out(v)
    }

    /// `v` as a buffer of this pool, counted while it lives.
    fn hand_out<T: Pooled>(&self, v: Vec<T>) -> PoolBuf<T> {
        let counted = {
            use std::sync::atomic::Ordering;
            let n = bytes_of::<T>(v.capacity());
            let now = self.inner.live.fetch_add(n, Ordering::Relaxed) + n;
            if now > self.inner.peak.load(Ordering::Relaxed) {
                self.inner.peak.fetch_max(now, Ordering::Relaxed);
            }
            n
        };
        PoolBuf {
            data: v,
            pool: Arc::downgrade(&self.inner),
            counted,
        }
    }

    /// Bytes of this pool's buffers alive now, and the most alive at once.
    pub(crate) fn live_and_peak(&self) -> (usize, usize) {
        use std::sync::atomic::Ordering;
        (
            self.inner.live.load(Ordering::Relaxed),
            self.inner.peak.load(Ordering::Relaxed),
        )
    }

    /// A copy of `src` in an [`empty`](BufPool::empty) buffer, for chunks stored as raw
    /// pixels.
    pub fn pixels_from<T: Pooled>(&self, src: &[T]) -> PoolBuf<T> {
        let mut v = self.empty(src.len());
        v.extend_from_slice(src);
        v
    }

    /// `n` bytes of the pixel `px` repeated (`n` a multiple of its length), in an
    /// [`empty`](BufPool::empty) buffer: a background, written once.
    pub fn filled(&self, n: usize, px: &[u8]) -> PoolBuf<u8> {
        let mut v = self.empty(n);
        append_filled(&mut v, n, px);
        v
    }

    /// A free buffer of the size class of `n` values, if there is one (and `n` is worth
    /// recycling), with the values of its last use.
    fn take<T: Pooled>(&self, n: usize) -> Option<Vec<T>> {
        let bytes = bytes_of::<T>(n);
        if bytes < MIN_BYTES {
            return None;
        }
        let mut free = lock(&self.inner.free);
        let v = pop(T::lists(&mut free), capacity(bytes))?;
        free.bytes -= bytes_of::<T>(v.capacity());
        debug_assert!(v.capacity() >= n);
        Some(v)
    }

    /// Takes back the buffer of a dropped chunk (or frees it when the pool is full).
    fn give<T: Pooled>(&self, v: Vec<T>) {
        give(&self.inner, v);
    }
}

fn give<T: Pooled>(inner: &Inner, v: Vec<T>) {
    let cap = bytes_of::<T>(v.capacity());
    if cap < MIN_BYTES || !cap.is_multiple_of(PAGE) {
        return;
    }
    // declared before the lock, so freed after it, as `v` is
    let _larger;
    let mut free = lock(&inner.free);
    if free.bytes.saturating_add(cap) > inner.limit {
        // the pool is full: the largest buffer, of either type, which a slide read before may have
        // left, gives its place to a smaller one
        let largest = free.u8.keys().next_back().max(free.u16.keys().next_back());
        let Some(&size) = largest.filter(|size| **size > cap) else {
            return;
        };
        _larger = match pop(&mut free.u8, size) {
            Some(v) => (Some(v), None),
            None => (None, pop(&mut free.u16, size)),
        };
        free.bytes -= size;
    }
    free.bytes += cap;
    T::lists(&mut free).entry(cap).or_default().push(v);
}

/// A buffer of decoded values that goes back to its [`BufPool`] when dropped. Derefs to its
/// `Vec`.
pub struct PoolBuf<T: Pooled> {
    data: Vec<T>,
    pool: Weak<Inner>,
    /// Bytes counted in the pool's `live` when this buffer was handed out.
    counted: usize,
}

impl<T: Pooled> PoolBuf<T> {
    /// A buffer of no pool: freed when dropped.
    pub fn detached(data: Vec<T>) -> PoolBuf<T> {
        PoolBuf {
            data,
            pool: Weak::new(),
            counted: 0,
        }
    }

    /// The values, for an image handed to the caller: the buffer leaves its pool.
    pub fn into_vec(mut self) -> Vec<T> {
        std::mem::take(&mut self.data)
    }
}

impl<T: Pooled> Drop for PoolBuf<T> {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.upgrade() {
            pool.live
                .fetch_sub(self.counted, std::sync::atomic::Ordering::Relaxed);
            give(&pool, std::mem::take(&mut self.data));
        }
    }
}

impl<T: Pooled> Deref for PoolBuf<T> {
    type Target = Vec<T>;

    fn deref(&self) -> &Vec<T> {
        &self.data
    }
}

impl<T: Pooled> DerefMut for PoolBuf<T> {
    fn deref_mut(&mut self) -> &mut Vec<T> {
        &mut self.data
    }
}

impl<T: Pooled + fmt::Debug> fmt::Debug for PoolBuf<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PoolBuf")
            .field("len", &self.data.len())
            .field("capacity", &self.data.capacity())
            .finish()
    }
}

/// Appends `n` values that `fill` computes, `fill(at, chunk)` writing all of `chunk`: values
/// `at..at + chunk.len()` of what is appended, a whole number of `unit`s (a pixel, a row; at most
/// 1024 values). The chunks go through a small buffer on the stack: a conversion loop writes it
/// about as fast as it would write the output in place (appending pixel by pixel takes twice as
/// long), and the output is written once, by `extend_from_slice`. Chunks of about 384 bytes
/// measured best (+8 % over writing in place on BGR to RGB, +27 % with 6 KiB chunks).
pub fn append_with<T: Copy + Default>(
    out: &mut Vec<T>,
    n: usize,
    unit: usize,
    mut fill: impl FnMut(usize, &mut [T]),
) {
    const N: usize = 1024;
    assert!(unit > 0 && unit <= N && n.is_multiple_of(unit));
    out.reserve(n);
    let mut buf = [T::default(); N];
    let want = (384 / size_of::<T>().max(1)).max(unit);
    let chunk = want - want % unit;
    let mut at = 0;
    while at < n {
        let b = &mut buf[..chunk.min(n - at)];
        fill(at, b);
        out.extend_from_slice(b);
        at += b.len();
    }
}

/// Appends `n` bytes of the pixel `px` repeated (`n` a multiple of its length).
pub fn append_filled(v: &mut Vec<u8>, n: usize, px: &[u8]) {
    if px.iter().all(|&b| b == px[0]) {
        v.resize(v.len() + n, px[0]);
    } else {
        let at = v.len();
        v.resize(at + n - n % px.len(), 0);
        fill_pattern(&mut v[at..], px);
    }
}

/// The whole pixels of `dst` set to `px` (not empty): the first one written, then the bytes
/// written so far copied after themselves, doubling each time.
pub fn fill_pattern(dst: &mut [u8], px: &[u8]) {
    let n = dst.len() - dst.len() % px.len();
    let Some(first) = dst.get_mut(..px.len()) else {
        return;
    };
    first.copy_from_slice(px);
    let mut done = px.len();
    while done < n {
        let k = done.min(n - done);
        dst.copy_within(..k, done);
        done += k;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIMIT: usize = 64 << 20;

    #[test]
    fn buffers_of_one_size_are_reused() {
        let pool = BufPool::new(LIMIT);
        let a = pool.pixels_from(&[7u8; 300_000]);
        assert_eq!(a.len(), 300_000);
        let ptr = a.as_ptr();
        drop(a);
        assert_eq!(pool.held(), capacity(300_000));
        let b = pool.empty::<u8>(299_500);
        assert!(b.is_empty() && b.capacity() >= 299_500);
        assert_eq!(b.as_ptr(), ptr, "same page-rounded size: same buffer");
        assert_eq!(pool.held(), 0);
    }

    /// A buffer to overwrite: zeros when new, the last values when recycled, and zeros past
    /// what the last use wrote. One too large to be kept is of its exact size.
    #[test]
    fn buffers_to_overwrite_are_not_cleared() {
        // small: every value is checked, under Miri too
        const LIMIT: usize = 512 << 10;
        let pool = BufPool::new(LIMIT);
        let mut a = pool.for_overwrite::<u8>(300_000);
        assert_eq!(*a, vec![0u8; 300_000]);
        a.fill(7);
        a.truncate(200_000);
        let ptr = a.as_ptr();
        drop(a);
        let b = pool.for_overwrite::<u8>(299_500);
        assert_eq!(b.as_ptr(), ptr, "same page-rounded size: same buffer");
        assert_eq!(b.len(), 299_500);
        assert!(b[..200_000].iter().all(|&v| v == 7));
        assert!(b[200_000..].iter().all(|&v| v == 0));
        drop(b);
        assert!(pool.empty::<u8>(300_000).is_empty());
        let large = pool.for_overwrite::<u16>(LIMIT / 2 + 1);
        assert_eq!(
            (large.len(), large.capacity()),
            (LIMIT / 2 + 1, LIMIT / 2 + 1)
        );
        assert!(large.iter().all(|&v| v == 0));
    }

    #[test]
    fn u16_buffers_are_kept_apart_by_bytes() {
        let pool = BufPool::new(LIMIT);
        let a = pool.empty::<u16>(100_000);
        assert_eq!(bytes_of::<u16>(a.capacity()), capacity(200_000));
        let ptr = a.as_ptr();
        drop(a);
        // the same bytes as u8: another list
        assert!(pool.take::<u8>(200_000).is_none());
        let b = pool.empty::<u16>(100_000);
        assert_eq!(b.as_ptr(), ptr);
    }

    #[test]
    fn small_buffers_are_not_kept() {
        let pool = BufPool::new(LIMIT);
        // a page-aligned size below the threshold
        let small = MIN_BYTES - PAGE;
        pool.give(vec![0u8; small]);
        assert_eq!(pool.held(), 0);
        assert!(!lock(&pool.inner.free).u8.contains_key(&small));
    }

    #[rstest::rstest]
    #[case::zero(0, 0)]
    #[case::one(1, 1)]
    #[case::under_the_threshold(MIN_BYTES - 1, MIN_BYTES - 1)]
    #[case::at_the_threshold(MIN_BYTES, MIN_BYTES)]
    #[case::one_past(MIN_BYTES + 1, MIN_BYTES + PAGE)]
    #[case::a_page_short(MIN_BYTES + PAGE - 1, MIN_BYTES + PAGE)]
    #[case::tile_256_rgb(256 * 256 * 3, 196_608)]
    #[case::odd(300_000, 303_104)]
    #[case::near_usize_max(usize::MAX - 5, usize::MAX - 5)]
    fn capacities_round_to_pages_past_the_threshold(#[case] n: usize, #[case] want: usize) {
        assert_eq!(capacity(n), want);
        assert!(capacity(n) >= n);
    }

    #[rstest::rstest]
    fn small_buffers_never_come_from_the_pool(#[values(0, 1, 4096, MIN_BYTES - 1)] n: usize) {
        let pool = BufPool::new(LIMIT);
        assert!(pool.take::<u8>(n).is_none());
        let v = pool.empty::<u8>(n);
        assert!(v.is_empty());
        assert_eq!(v.capacity(), n);
    }

    /// Buffers of one size class: kept up to the pool's limit, handed back once each, and the
    /// bytes counted equal to the bytes held.
    #[test]
    fn the_pool_keeps_at_most_its_limit_and_counts_what_it_holds() {
        // 1 MiB and 7 pages a buffer, 5 of them fit
        let size = (1 << 20) + 7 * PAGE;
        let pool = BufPool::new(5 * size + PAGE);
        let n = 8;
        let mut ptrs = Vec::new();
        for _ in 0..n {
            let mut v = Vec::with_capacity(size);
            v.push(1u8);
            assert_eq!(v.capacity(), size);
            ptrs.push(v.as_ptr().addr());
            pool.give(v);
        }
        let kept = {
            let free = lock(&pool.inner.free);
            let held: usize = free.u8.values().flatten().map(Vec::capacity).sum();
            assert_eq!(free.bytes, held, "bytes counted = bytes held");
            assert!(free.bytes <= pool.limit());
            free.u8.get(&size).map_or(0, Vec::len)
        };
        assert_eq!(kept, 5);
        // each kept buffer comes back once, empty, its pages those of a recycled one
        let mut back = Vec::new();
        while let Some(v) = pool.take::<u8>(size - 5) {
            assert!(v.is_empty() || v.len() == 1);
            assert_eq!(v.capacity(), size);
            assert!(ptrs.contains(&v.as_ptr().addr()));
            back.push(v.as_ptr().addr());
        }
        back.sort_unstable();
        back.dedup();
        assert_eq!(back.len(), kept);
        let e = pool.empty::<u8>(size);
        assert!(e.is_empty() && e.capacity() == size);
    }

    /// Large buffers left in a full pool give their place to the smaller ones in use, not the
    /// other way round.
    #[test]
    fn smaller_buffers_take_the_place_of_larger_ones() {
        let (large, small) = (8 * MIN_BYTES, MIN_BYTES);
        let pool = BufPool::new(large + small);
        drop(pool.empty::<u8>(large));
        assert_eq!(pool.held(), large);
        let some: Vec<_> = (0..4).map(|_| pool.empty::<u8>(small)).collect();
        drop(some);
        assert_eq!(pool.held(), 4 * small, "the large buffer is freed");
        let more: Vec<_> = (0..9).map(|_| pool.empty::<u8>(small)).collect();
        drop(more);
        assert_eq!(pool.held(), pool.limit());
        drop(pool.empty::<u8>(large));
        assert_eq!(pool.held(), pool.limit());
        assert!(pool.take::<u8>(large).is_none(), "refused");
    }

    /// The same between the two sample types, and between two buffers of one size.
    #[test]
    fn a_smaller_buffer_takes_the_place_of_a_larger_one_of_the_other_type() {
        let (large, small) = (4 * MIN_BYTES, MIN_BYTES);
        let pool = BufPool::new(2 * large);
        let some: Vec<_> = (0..2).map(|_| pool.empty::<u16>(large / 2)).collect();
        drop(some);
        assert_eq!(pool.held(), pool.limit());
        drop(pool.empty::<u8>(large));
        assert!(
            pool.take::<u8>(large).is_none(),
            "of the same size: refused"
        );
        let some: Vec<_> = (0..8).map(|_| pool.empty::<u8>(small)).collect();
        drop(some);
        assert_eq!(pool.held(), pool.limit());
        let free = lock(&pool.inner.free);
        assert_eq!(free.u8.get(&small).map(Vec::len), Some(8));
        assert!(free.u16.is_empty(), "both large ones are freed");
    }

    /// Tiles of ever new sizes, which a file may ask for, leave no trace in a pool: it knows the
    /// sizes of the buffers it holds only.
    #[test]
    fn sizes_no_longer_held_are_forgotten() {
        let pool = BufPool::new(16 * MIN_BYTES);
        let sizes = if cfg!(miri) { 20 } else { 2_000 };
        // smaller and smaller, so that each takes the place of a larger one
        for i in (0..sizes).rev() {
            let size = MIN_BYTES + i % 160 * PAGE;
            drop(pool.empty::<u8>(size));
            drop(pool.empty::<u16>(size / 2));
            if i % 3 == 0 {
                assert!(pool.take::<u8>(size).is_none_or(|v| v.capacity() == size));
            }
            let free = lock(&pool.inner.free);
            let lists = || {
                free.u8
                    .values()
                    .map(Vec::len)
                    .chain(free.u16.values().map(Vec::len))
            };
            assert!(lists().all(|buffers| buffers > 0), "an empty list is kept");
            assert!(lists().count() <= 16);
            let held = |(size, buffers): (&usize, usize)| size * buffers;
            let bytes: usize = free
                .u8
                .iter()
                .map(|(s, l)| held((s, l.len())))
                .sum::<usize>()
                + free
                    .u16
                    .iter()
                    .map(|(s, l)| held((s, l.len())))
                    .sum::<usize>();
            assert_eq!(free.bytes, bytes);
            assert!(bytes <= pool.limit());
        }
    }

    /// A limit of 0 keeps nothing.
    #[test]
    fn a_pool_of_limit_zero_keeps_nothing() {
        let pool = BufPool::new(0);
        drop(pool.empty::<u8>(1 << 20));
        assert_eq!(pool.held(), 0);
    }

    /// Two pools share nothing; a buffer outliving its pool is freed, not kept anywhere.
    #[test]
    fn pools_are_values() {
        let (a, b) = (BufPool::new(LIMIT), BufPool::new(LIMIT));
        drop(a.empty::<u8>(1 << 20));
        assert_eq!((a.held(), b.held()), (1 << 20, 0));
        let a2 = a.clone();
        let buf = a2.empty::<u8>(1 << 20);
        assert_eq!(a.held(), 0, "a clone is the same pool");
        drop((a, a2));
        drop(buf);
        assert_eq!(b.held(), 0);
    }

    /// A buffer handed to the caller, or of no pool, is never recycled.
    #[test]
    fn detached_and_taken_buffers_leave_the_pool() {
        // past the threshold; under Miri, just past it
        let n = if cfg!(miri) {
            MIN_BYTES + PAGE
        } else {
            1 << 18
        };
        let pool = BufPool::new(LIMIT);
        let v = pool.filled(n, &[1, 2, 3, 4]).into_vec();
        assert_eq!(v.len(), n);
        assert_eq!(pool.held(), 0);
        drop(PoolBuf::detached(vec![0u8; n]));
        assert_eq!(pool.held(), 0);
    }

    #[test]
    fn limits_follow_the_cache_size() {
        assert_eq!(BufPool::limit_for(0), 0);
        assert_eq!(BufPool::limit_for(256 << 20), 32 << 20);
        assert_eq!(BufPool::limit_for(1 << 30), 64 << 20);
        assert_eq!(BufPool::limit_for(u64::MAX), 64 << 20);
    }

    #[test]
    #[cfg_attr(miri, ignore = "threads hammering the pool: minutes under Miri")]
    fn concurrent_recycling_keeps_the_count_exact() {
        let pool = BufPool::new(2 << 20);
        let sizes = [MIN_BYTES, MIN_BYTES + PAGE, 3 * MIN_BYTES];
        std::thread::scope(|s| {
            for t in 0..8u8 {
                let pool = pool.clone();
                s.spawn(move || {
                    for i in 0..200 {
                        let n = sizes[(usize::from(t) + i) % 3];
                        let mut v = pool.empty::<u8>(n);
                        v.resize(n, t);
                        if i % 3 == 0 {
                            drop(v.into_vec());
                        } else {
                            drop(v);
                        }
                    }
                });
            }
        });
        let free = lock(&pool.inner.free);
        let held: usize = free.u8.values().flatten().map(Vec::capacity).sum();
        assert_eq!(free.bytes, held);
        assert!(free.bytes <= pool.limit());
        assert!(
            free.u8
                .iter()
                .all(|(&k, v)| v.iter().all(|b| b.capacity() == k))
        );
    }

    /// The chunks `append_with` hands out: `(at, len)`, whole units of at most 1024 values and
    /// about 384 bytes, in order.
    #[rstest::rstest]
    #[case::nothing(0, 3, &[])]
    #[case::one_unit(3, 3, &[(0, 3)])]
    #[case::rgb_tile_row(3000, 3, &[(0, 384), (384, 384), (768, 384), (1152, 384), (1536, 384), (1920, 384), (2304, 384), (2688, 312)])]
    #[case::unit_5(765, 5, &[(0, 380), (380, 380), (760, 5)])]
    #[case::unit_1(385, 1, &[(0, 384), (384, 1)])]
    #[case::unit_1024(2048, 1024, &[(0, 1024), (1024, 1024)])]
    #[case::unit_over_384(1000, 500, &[(0, 500), (500, 500)])]
    fn append_with_hands_out_chunks(
        #[case] n: usize,
        #[case] unit: usize,
        #[case] want: &[(usize, usize)],
    ) {
        let mut out = vec![7u8, 7];
        let mut got = Vec::new();
        append_with(&mut out, n, unit, |at, c| {
            got.push((at, c.len()));
            c.fill((at % 251) as u8);
        });
        assert_eq!(got, want);
        assert_eq!(out.len(), 2 + n);
        assert_eq!(out[..2], [7, 7]);
        // each chunk written where it was handed out
        for &(at, len) in want {
            assert!(
                out[2 + at..2 + at + len]
                    .iter()
                    .all(|&v| v == (at % 251) as u8)
            );
        }
    }

    #[test]
    fn append_with_sizes_chunks_in_bytes_of_its_type() {
        let mut out: Vec<u16> = Vec::new();
        let mut got = Vec::new();
        append_with(&mut out, 200, 4, |at, c| {
            got.push((at, c.len()));
            for (i, v) in c.iter_mut().enumerate() {
                *v = (at + i) as u16 * 300;
            }
        });
        assert_eq!(got, [(0, 192), (192, 8)]);
        assert_eq!(out, (0..200).map(|i| i as u16 * 300).collect::<Vec<_>>());
    }

    #[rstest::rstest]
    #[should_panic]
    fn append_with_refuses_bad_units(
        #[values((3, 0), (2048, 1025), (10, 3))] case: (usize, usize),
    ) {
        append_with(&mut Vec::<u8>::new(), case.0, case.1, |_, _| {});
    }

    #[rstest::rstest]
    #[case::uniform(6, &[4, 4, 4], &[4; 6])]
    #[case::rgba(8, &[1, 2, 3, 4], &[1, 2, 3, 4, 1, 2, 3, 4])]
    #[case::nothing(0, &[1, 2, 3], &[])]
    fn append_filled_keeps_what_was_there(
        #[case] n: usize,
        #[case] px: &[u8],
        #[case] want: &[u8],
    ) {
        let mut v = vec![9u8];
        append_filled(&mut v, n, px);
        assert_eq!(v[0], 9);
        assert_eq!(&v[1..], want);
        assert_eq!(*BufPool::new(LIMIT).filled(n, px), want);
    }

    #[rstest::rstest]
    fn pixels_from_copies_any_size(#[values(0, 1, MIN_BYTES - 1, MIN_BYTES, 200_001)] n: usize) {
        // under Miri, the large size just past the threshold (still not a whole page)
        let n = if cfg!(miri) { n.min(MIN_BYTES + 3) } else { n };
        let src: Vec<u8> = (0..n).map(|i| (i * 7 % 256) as u8).collect();
        let v = BufPool::new(LIMIT).pixels_from(&src);
        assert_eq!(*v, src);
        assert!(v.capacity() >= capacity(n));
    }

    /// Every length up to a few doublings, pixels of 2 to 6 bytes: the pixel in every whole
    /// pixel, the bytes past the last whole one untouched, as the per-pixel copy wrote them.
    #[test]
    fn fill_pattern_matches_the_per_pixel_copy() {
        for k in 2..=6usize {
            let px: Vec<u8> = (1..=k as u8).collect();
            for len in 0..200 {
                let mut want = vec![0xeeu8; len];
                for p in want.chunks_exact_mut(k) {
                    p.copy_from_slice(&px);
                }
                let mut got = vec![0xeeu8; len];
                fill_pattern(&mut got, &px);
                assert_eq!(got, want, "{k} bytes, {len}");
                let mut v = vec![7u8; 3];
                append_filled(&mut v, len - len % k, &px);
                assert_eq!(&v[..3], &[7, 7, 7]);
                assert_eq!(v[3..], want[..len - len % k], "{k} bytes, {len}");
            }
        }
    }
}
