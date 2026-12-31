//! The chunk cache: decoded chunks under one byte budget, and the claims that make every chunk
//! be produced once. A read that misses a chunk claims it; the reads that miss it meanwhile get
//! a waiter on that claim instead of producing the chunk again.

use std::{
    collections::{HashMap, VecDeque},
    hash::{BuildHasher, RandomState},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll, Waker},
};

use quick_cache::{OptionsBuilder, Weighter, sync::Cache};

use super::{
    chunk::{Chunk, ChunkKey},
    cursor::{saturating_usize, wide},
    error::{Error, Result},
    log,
    sync::lock,
};

/// An entry's weight: its buffers' bytes and some overhead.
#[derive(Clone)]
struct ByteWeight;

impl Weighter<ChunkKey, Arc<Chunk>> for ByteWeight {
    fn weight(&self, _: &ChunkKey, c: &Arc<Chunk>) -> u64 {
        wide(c.bytes())
    }
}

type Values = Cache<ChunkKey, Arc<Chunk>, ByteWeight>;

/// About one shard per this many bytes.
const SHARD_BYTES: u64 = 128 << 20;
/// A chunk is large when a part of the cache of about this many bytes would not admit it. Less than
/// a shard: a few heavy chunks would crowd the others out of their shard.
const LARGE_PART_BYTES: u64 = 16 << 20;
/// Share of the cache for entries read more than once (quick_cache's default 0.97 let a scan's
/// stale hot chunks evict new large chunks before their second use).
const HOT_ALLOCATION: f64 = 0.5;

/// Parts of about `part` bytes in `capacity`, a power of two.
fn count(capacity: u64, part: u64) -> usize {
    saturating_usize((capacity / part).clamp(1, 64)).next_power_of_two()
}

/// The heaviest chunk that a shard of `shard` bytes admits: its hot part, a little under
/// quick_cache's own limit, which rounds the shard's share.
// the product of a share below 1 and a weight: within u64
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "a share of a byte count"
)]
fn admitted(shard: u64) -> u64 {
    (shard as f64 * HOT_ALLOCATION * 0.98) as u64
}

/// Shards of a cache of `capacity` bytes: one per 128 MiB, because chunks fall on the shards at
/// random and a shard of few chunks drops some while others have room.
fn shards(capacity: u64) -> usize {
    count(capacity, SHARD_BYTES)
}

/// Large chunks kept whatever the shards hold, within a quarter of the budget.
const LARGE_CHUNKS: usize = 4;

/// Shards of the table of claims.
const CLAIM_SHARDS: usize = 64;

/// Large chunks, kept in a segment of their own: a chunk weighing more than the hot part of a
/// shard is never admitted by the cache (a compressed TIFF strip of a few rows of a wide image,
/// an image stored as one strip), and would be decoded again for every region read from it.
/// The segment draws from the cache's budget: what it holds, the shards give up. It keeps
/// [`LARGE_CHUNKS`] chunks, and up to half of the budget (every tile of some slides is large): what
/// the shards do not use, or what the segment has earned, by chunks that were read again after they
/// were dropped. A scan, which reads each large tile once, earns nothing.
///
/// So a slide of large tiles read when others fill the cache has its tiles produced twice before
/// they stay, and once when it is read again later. The slide of small tiles that gave the room has
/// some of its tiles produced again, once; more, when both are read at the same time in a cache too
/// small for both.
#[derive(Default)]
struct Large {
    /// Least recently used first.
    chunks: VecDeque<(ChunkKey, Arc<Chunk>)>,
    bytes: u64,
    /// The last chunks dropped or refused, with their bytes, oldest first: those that half of the
    /// budget would hold with the chunks held. Large chunks weigh some 0.6 % of the budget or more:
    /// these are at most some 90 keys, whatever the files read. Like the chunks held, they outlive
    /// their slide, which may be opened again; no other slide gets their keys.
    dropped: VecDeque<(ChunkKey, u64)>,
    /// Bytes the segment may hold though the shards are full, half of the budget at most. It grows
    /// by a chunk produced again after it was dropped, and shrinks by the chunks produced for the
    /// shards since. 0 when the segment is empty.
    earned: u64,
}

impl Large {
    /// Drops the least recently used chunks until `fits`, told the chunks and bytes left, or none
    /// is left.
    fn drop_until(&mut self, fits: impl Fn(usize, u64) -> bool) {
        while !fits(self.chunks.len(), self.bytes)
            && let Some((key, old)) = self.chunks.pop_front()
        {
            let weight = wide(old.bytes());
            self.bytes -= weight;
            self.dropped.push_back((key, weight));
        }
    }

    /// Earns the `weight` bytes of `key`, just produced, if it is one of the last dropped: a segment
    /// of `most` bytes would still hold it.
    fn earn(&mut self, key: &ChunkKey, weight: u64, most: u64) {
        let mut bytes = self.bytes + self.dropped.iter().map(|(_, w)| w).sum::<u64>();
        while bytes > most
            && let Some((_, w)) = self.dropped.pop_front()
        {
            bytes -= w;
        }
        if let Some(i) = self.dropped.iter().position(|(k, _)| k == key) {
            self.dropped.remove(i);
            self.earned = (self.earned.max(self.bytes) + weight).min(most);
        }
    }
}

/// What a cache counts and holds.
#[non_exhaustive]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Bytes held, entries' overhead included.
    pub bytes: u64,
    /// Most bytes it may hold.
    pub budget: u64,
    /// Entries held.
    pub entries: u64,
    /// Lookups answered from the cache.
    pub hits: u64,
    /// Claims given out: chunks that had to be produced. A read that decodes only the part of
    /// a large chunk it paints takes no claim and caches nothing: that decode is neither a hit
    /// nor a miss.
    pub misses: u64,
    /// Regions produced that could not be cached: their rectangle does not pack into a key.
    pub uncached_regions: u64,
}

/// The decoded chunks of one core.
pub struct ChunkCache {
    inner: Arc<Inner>,
}

struct Inner {
    values: Values,
    budget: AtomicU64,
    large: Mutex<Large>,
    /// Bytes in `large`, written under its lock: a miss takes that lock only when it holds some.
    large_bytes: AtomicU64,
    /// Chunks being produced, by key.
    claims: Box<[ClaimTable]>,
    hasher: RandomState,
    /// Hits the readers added with `count_hits`.
    hits: AtomicU64,
    misses: AtomicU64,
    uncached_regions: AtomicU64,
    /// A test makes `keep` panic, as a weigher or the cache's insert could.
    #[cfg(test)]
    keep_panics: std::sync::atomic::AtomicBool,
}

/// One shard of the chunks being produced.
type ClaimTable = Mutex<HashMap<ChunkKey, Arc<Slot>>>;

/// One chunk being produced: how it ended, and who waits to know.
#[derive(Default)]
struct Slot {
    state: Mutex<SlotState>,
}

#[derive(Default)]
struct SlotState {
    done: Option<Outcome>,
    wakers: Vec<Waker>,
    /// Waiters that exist, polled or not. The producer abandons a claim nobody is waiting on.
    interest: usize,
    /// The producer, when it only goes on for its waiters: woken once the last one is gone.
    producer: Option<Waker>,
}

/// What a look at the cache gives.
pub enum Claimed {
    /// The chunk is cached.
    Hit(Arc<Chunk>),
    /// Nobody produces the chunk: the caller does, and publishes it.
    Mine(Claim),
    /// Another read produces the chunk.
    Theirs(Waiter),
}

/// How a claim ended.
#[derive(Clone)]
pub enum Outcome {
    Ready(Arc<Chunk>),
    Failed(Arc<Error>),
    /// The claim was dropped without a result: its holder gave up.
    Abandoned,
}

/// The right, and the duty, to produce one chunk. It always resolves: published with a chunk
/// or an error, or abandoned when dropped.
pub struct Claim {
    cache: Arc<Inner>,
    key: ChunkKey,
    slot: Arc<Slot>,
    open: bool,
}

/// The wait for a chunk another read produces.
pub struct Waiter {
    slot: Arc<Slot>,
    /// Its waker's place in the slot, once it waited.
    at: Option<usize>,
    /// False once the interest count has been given back.
    live: bool,
}

impl ChunkCache {
    /// A cache of `bytes` bytes. With 0 it keeps nothing; chunks are still produced once at a
    /// time.
    pub fn new(bytes: u64) -> ChunkCache {
        let shards = shards(bytes);
        log::debug!("chunk cache created: {bytes} bytes, {shards} shards");
        let opts = OptionsBuilder::new()
            .estimated_items_capacity(saturating_usize((bytes / (192 << 10)).max(16)))
            .weight_capacity(bytes)
            .shards(shards)
            .hot_allocation(HOT_ALLOCATION)
            .build()
            .unwrap_or_else(|_| unreachable!("every option is set"));
        ChunkCache {
            inner: Arc::new(Inner {
                values: Cache::with_options(
                    opts,
                    ByteWeight,
                    Default::default(),
                    Default::default(),
                ),
                budget: AtomicU64::new(bytes),
                large: Mutex::default(),
                large_bytes: AtomicU64::new(0),
                claims: (0..CLAIM_SHARDS).map(|_| Mutex::default()).collect(),
                hasher: RandomState::new(),
                hits: AtomicU64::new(0),
                misses: AtomicU64::new(0),
                uncached_regions: AtomicU64::new(0),
                #[cfg(test)]
                keep_panics: std::sync::atomic::AtomicBool::new(false),
            }),
        }
    }

    /// The cached chunk, if any (no claim, no wait).
    #[inline]
    pub fn get(&self, key: &ChunkKey) -> Option<Arc<Chunk>> {
        self.inner.get(key)
    }

    /// The cached chunk, or the claim on it, or a waiter on the read that holds the claim. A
    /// hit takes no lock shared by the whole cache and allocates nothing.
    #[inline]
    pub fn claim(&self, key: ChunkKey) -> Claimed {
        if let Some(c) = self.inner.get(&key) {
            return Claimed::Hit(c);
        }
        self.claim_missed(key)
    }

    #[cold]
    fn claim_missed(&self, key: ChunkKey) -> Claimed {
        let inner = &self.inner;
        let mut table = lock(inner.table(&key));
        if let Some(slot) = table.get(&key) {
            return Claimed::Theirs(Waiter::listening(slot.clone()));
        }
        // published between the look and the lock: the chunk is kept before its claim leaves
        // the table
        if let Some(c) = inner.get(&key) {
            return Claimed::Hit(c);
        }
        inner.misses.fetch_add(1, Ordering::Relaxed);
        let slot = Arc::new(Slot::default());
        table.insert(key, slot.clone());
        Claimed::Mine(Claim {
            cache: inner.clone(),
            key,
            slot,
            open: true,
        })
    }

    /// True while a read holds the claim on `key`: the chunk is being produced now.
    pub(crate) fn in_flight(&self, key: &ChunkKey) -> bool {
        lock(self.inner.table(key)).contains_key(key)
    }

    /// Most bytes the cache may hold.
    pub(crate) fn budget(&self) -> u64 {
        self.inner.budget.load(Ordering::Relaxed)
    }

    /// Changes the budget; chunks past the new one are dropped.
    pub fn resize(&self, bytes: u64) {
        let inner = &self.inner;
        let mut large = lock(&inner.large);
        inner.budget.store(bytes, Ordering::Relaxed);
        let (_, most) = inner.large_limits();
        large.drop_until(|_, bytes| bytes <= most);
        large.dropped.clear();
        large.earned = large.earned.min(large.bytes);
        inner.share_budget(&large);
    }

    /// Drops every chunk. Claims go on: what they publish is kept.
    pub fn clear(&self) {
        let inner = &self.inner;
        inner.values.clear();
        let mut large = lock(&inner.large);
        *large = Large::default();
        inner.share_budget(&large);
    }

    pub fn stats(&self) -> CacheStats {
        let inner = &self.inner;
        let (large_bytes, large_entries) = {
            let l = lock(&inner.large);
            (l.bytes, l.chunks.len())
        };
        CacheStats {
            bytes: inner.values.weight() + large_bytes,
            budget: inner.budget.load(Ordering::Relaxed),
            entries: wide(inner.values.len() + large_entries),
            hits: inner.hits.load(Ordering::Relaxed),
            misses: inner.misses.load(Ordering::Relaxed),
            uncached_regions: inner.uncached_regions.load(Ordering::Relaxed),
        }
    }

    /// Adds `n` hits to [`CacheStats::hits`]. A hit writes no shared counter: the reader counts
    /// its hits and adds them once, so threads hitting one chunk do not share a cache line.
    pub fn count_hits(&self, n: u64) {
        if n > 0 {
            self.inner.hits.fetch_add(n, Ordering::Relaxed);
        }
    }

    /// Counts a region that was produced and could not be cached.
    pub fn count_uncached_region(&self) {
        self.inner.uncached_regions.fetch_add(1, Ordering::Relaxed);
    }

    /// Chunks being produced now.
    #[cfg(test)]
    pub(crate) fn claimed(&self) -> usize {
        self.inner.claims.iter().map(|t| lock(t).len()).sum()
    }

    /// Waiters of the open claim on `key`; 0 when nobody holds one.
    #[cfg(test)]
    pub(crate) fn listeners(&self, key: &ChunkKey) -> usize {
        lock(self.inner.table(key))
            .get(key)
            .map_or(0, |slot| lock(&slot.state).interest)
    }

    /// Waiters of all the open claims.
    #[cfg(test)]
    pub(crate) fn waiters(&self) -> usize {
        let of = |table: &ClaimTable| -> usize {
            let slots = lock(table);
            slots.values().map(|slot| lock(&slot.state).interest).sum()
        };
        self.inner.claims.iter().map(of).sum()
    }
}

impl Inner {
    #[inline]
    fn get(&self, key: &ChunkKey) -> Option<Arc<Chunk>> {
        match self.values.get(key) {
            Some(c) => Some(c),
            None => self.large_get(key),
        }
    }

    fn table(&self, key: &ChunkKey) -> &ClaimTable {
        let h = self.hasher.hash_one(key) % wide(CLAIM_SHARDS);
        &self.claims[saturating_usize(h)]
    }

    /// The weight past which a chunk goes to the large segment, and the bytes that segment
    /// holds at most: half of the budget (a chunk larger than that is not kept). The first is
    /// at most what the shards admit when they have three quarters of the budget, which they take
    /// back from the segment when they need it ([`Inner::make_room`]).
    fn large_limits(&self) -> (u64, u64) {
        let budget = self.budget.load(Ordering::Relaxed);
        let room = budget - budget / 4;
        let part = room / wide(count(budget, LARGE_PART_BYTES));
        (self.heaviest(room).min(admitted(part)), budget / 2)
    }

    /// The heaviest chunk that shards of `room` bytes together admit.
    fn heaviest(&self, room: u64) -> u64 {
        admitted(room / wide(self.values.num_shards()))
    }

    /// The bytes the large segment may hold past its few chunks: what the shards do not use, half
    /// of the budget at most. The shards keep half as much again as they hold: chunks do not spread
    /// evenly over them, and the fullest would lose some.
    fn large_room(&self) -> u64 {
        let budget = self.budget.load(Ordering::Relaxed);
        let held = self.values.weight();
        budget.saturating_sub(held + held / 2).min(budget / 2)
    }

    /// One budget: the shards hold what the large segment leaves. Rounded down to a whole number
    /// of bytes a shard, so that the shards together never pass it.
    fn share_budget(&self, large: &Large) {
        self.large_bytes.store(large.bytes, Ordering::Relaxed);
        let room = self
            .budget
            .load(Ordering::Relaxed)
            .saturating_sub(large.bytes);
        self.values
            .set_capacity(room - room % wide(self.values.num_shards()));
    }

    /// Takes back from the large segment what the shards need to keep a chunk of `weight` bytes
    /// with those they hold.
    fn make_room(&self, weight: u64) {
        if self.large_bytes.load(Ordering::Relaxed) == 0 {
            return;
        }
        let mut large = lock(&self.large);
        let budget = self.budget.load(Ordering::Relaxed);
        let own = |chunks, bytes| chunks <= LARGE_CHUNKS && bytes <= budget / 4;
        large.earned = large.earned.saturating_sub(weight);
        if own(large.chunks.len(), large.bytes) {
            return;
        }
        let (room, earned) = (self.large_room(), large.earned);
        let held = self.values.weight();
        let before = large.bytes;
        large.drop_until(|chunks, bytes| {
            let left = budget.saturating_sub(bytes).saturating_sub(held);
            own(chunks, bytes)
                || (bytes <= earned && weight <= self.heaviest(budget.saturating_sub(bytes)))
                || (bytes <= room && weight <= self.heaviest(left))
        });
        if large.bytes < before {
            // the next chunks for the shards do not come here while the segment is empty
            if large.chunks.is_empty() {
                large.earned = 0;
            }
            self.share_budget(&large);
        }
    }

    fn large_get(&self, key: &ChunkKey) -> Option<Arc<Chunk>> {
        if self.large_bytes.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let mut l = lock(&self.large);
        let i = l.chunks.iter().position(|(k, _)| k == key)?;
        let e = l.chunks.remove(i)?;
        let c = e.1.clone();
        l.chunks.push_back(e);
        Some(c)
    }

    /// Keeps a chunk: in the shards, or in the large segment when too heavy for them, whose
    /// bytes the shards then give up. A chunk heavier than the segment may be is not kept.
    ///
    /// The segment's cap is read under `large`. [`ChunkCache::resize`] publishes the new budget
    /// under that same lock, so a chunk that passed an older cap is admitted or refused against
    /// the budget that is current once this holds the lock (invariant I10).
    fn keep(&self, key: ChunkKey, c: &Arc<Chunk>) {
        #[cfg(test)]
        assert!(
            !self.keep_panics.load(Ordering::Relaxed),
            "a test's panicking keep"
        );
        let weight = wide(c.bytes());
        let (max, _) = self.large_limits();
        if weight <= max {
            self.make_room(weight);
            self.values.insert(key, c.clone());
            return;
        }
        self.admit_large(key, c, weight);
    }

    /// Admits `c` into the large segment, or drops it, against the cap read under `large`.
    fn admit_large(&self, key: ChunkKey, c: &Arc<Chunk>, weight: u64) {
        let mut l = lock(&self.large);
        let budget = self.budget.load(Ordering::Relaxed);
        let (quarter, most) = (budget / 4, budget / 2);
        if weight > most || l.chunks.iter().any(|(k, _)| *k == key) {
            return;
        }
        l.earn(&key, weight, most);
        let room = self.large_room().max(l.earned);
        if weight > room.max(quarter) {
            l.dropped.push_back((key, weight));
            return;
        }
        l.drop_until(|chunks, bytes| {
            let bytes = bytes + weight;
            bytes <= room || (chunks < LARGE_CHUNKS && bytes <= quarter)
        });
        l.bytes += weight;
        l.chunks.push_back((key, c.clone()));
        self.share_budget(&l);
    }

    /// The large-segment half of [`Inner::keep`], split before the lock.
    ///
    /// `Some` when `c` is too heavy for a shard and within the cap read *now*. The caller can
    /// [`ChunkCache::resize`] before [`Inner::finish_large_keep`]: admission still uses the cap
    /// under the lock, which is the order a concurrent `resize` races with.
    #[cfg(test)]
    fn begin_large_keep(&self, key: ChunkKey, c: &Arc<Chunk>) -> Option<PendingLarge> {
        let weight = wide(c.bytes());
        let (max, most) = self.large_limits();
        (weight > max && weight <= most).then_some(PendingLarge {
            key,
            chunk: Arc::clone(c),
            weight,
        })
    }

    #[cfg(test)]
    fn finish_large_keep(&self, pending: PendingLarge) {
        self.admit_large(pending.key, &pending.chunk, pending.weight);
    }
}

/// A large chunk that passed the cap check and has not taken `large` yet.
#[cfg(test)]
struct PendingLarge {
    key: ChunkKey,
    chunk: Arc<Chunk>,
    weight: u64,
}

impl Claim {
    pub fn key(&self) -> ChunkKey {
        self.key
    }

    /// Waiters that exist for this claim, whether or not they have been polled.
    #[must_use]
    pub fn listeners(&self) -> usize {
        lock(&self.slot.state).interest
    }

    /// Whether somebody waits for this claim. `producer` is then woken once nobody does any more.
    pub(super) fn awaited(&self, producer: &Waker) -> bool {
        let mut state = lock(&self.slot.state);
        let awaited = state.interest > 0;
        state.producer = awaited.then(|| producer.clone());
        awaited
    }

    /// Ends the claim with the chunk produced, or the error. A chunk is checked (its samples
    /// fill its size) and kept; an error is not kept: the next read tries again. Every waiter
    /// learns the outcome.
    ///
    /// The claim stays open until it resolves: a panic before (in the check, or in the cache's
    /// keep) leaves it to `Drop`, which abandons it, so no waiter waits on a slot nobody resolves.
    pub fn publish(mut self, r: Result<Chunk>) -> Result<Arc<Chunk>, Arc<Error>> {
        match r.and_then(Chunk::checked) {
            Ok(c) => {
                let c = Arc::new(c);
                self.cache.keep(self.key, &c);
                self.resolve(Outcome::Ready(c.clone()));
                Ok(c)
            }
            Err(e) => {
                let e = Arc::new(e);
                self.resolve(Outcome::Failed(e.clone()));
                Err(e)
            }
        }
    }

    /// Takes the claim out of the table, then tells its waiters. In that order a read that
    /// looks meanwhile finds the chunk cached, or claims it anew. The claim is closed here, once
    /// it resolves: `Drop` resolves only a claim that never got this far.
    fn resolve(&mut self, outcome: Outcome) {
        {
            let mut table = lock(self.cache.table(&self.key));
            if table
                .get(&self.key)
                .is_some_and(|s| Arc::ptr_eq(s, &self.slot))
            {
                table.remove(&self.key);
            }
        }
        let wakers = {
            let mut s = lock(&self.slot.state);
            s.done = Some(outcome);
            std::mem::take(&mut s.wakers)
        };
        for w in wakers {
            w.wake();
        }
        self.open = false;
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if self.open {
            self.resolve(Outcome::Abandoned);
        }
    }
}

impl Waiter {
    fn listening(slot: Arc<Slot>) -> Waiter {
        lock(&slot.state).interest += 1;
        Waiter {
            slot,
            at: None,
            live: true,
        }
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        if self.live {
            self.live = false;
            let producer = {
                let mut state = lock(&self.slot.state);
                state.interest = state.interest.saturating_sub(1);
                if state.interest == 0 {
                    state.producer.take()
                } else {
                    None
                }
            };
            if let Some(producer) = producer {
                producer.wake();
            }
        }
    }
}

impl Future for Waiter {
    type Output = Outcome;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Outcome> {
        let slot = self.slot.clone();
        let mut s = lock(&slot.state);
        if let Some(done) = &s.done {
            return Poll::Ready(done.clone());
        }
        match self.at {
            Some(i) => {
                if let Some(w) = s.wakers.get_mut(i)
                    && !w.will_wake(cx.waker())
                {
                    *w = cx.waker().clone();
                }
            }
            None => {
                self.at = Some(s.wakers.len());
                s.wakers.push(cx.waker().clone());
            }
        }
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::pin,
        sync::{Barrier, atomic::AtomicUsize},
        task::Wake,
        thread,
        time::Duration,
    };

    use super::*;
    use crate::core::{
        buf::PoolBuf,
        chunk::{ChunkKind, SlideId},
        error::{CorruptKind, corrupt},
        geom::Size,
        pixel::SampleLayout,
        task::block_on,
        test_rng::Rng,
    };

    fn key(slide: u32, index: u64) -> ChunkKey {
        ChunkKey {
            slide: SlideId(slide),
            image: 0,
            level: 0,
            kind: ChunkKind::Pixels { reduce: 0 },
            index,
        }
    }

    /// An RGB chunk of `w` x `h` pixels, every sample `v`.
    fn rgb(w: u32, h: u32, v: u8) -> Chunk {
        Chunk::U8 {
            size: Size { w, h },
            layout: SampleLayout::RGB8,
            data: PoolBuf::detached(vec![v; w as usize * h as usize * 3]),
        }
    }

    fn first(c: &Chunk) -> u8 {
        match c {
            Chunk::U8 { data, .. } => data[0],
            _ => panic!("pixels"),
        }
    }

    /// The cached chunk, or decodes it once: callers missing on the same key wait for that
    /// decode, and decode themselves when it fails.
    fn get_or_decode(
        cache: &ChunkCache,
        key: ChunkKey,
        decode: impl FnOnce() -> Result<Chunk>,
    ) -> Result<Arc<Chunk>, Arc<Error>> {
        let mut decode = Some(decode);
        loop {
            match cache.claim(key) {
                Claimed::Hit(c) => {
                    cache.count_hits(1);
                    return Ok(c);
                }
                Claimed::Mine(claim) => return claim.publish(decode.take().unwrap()()),
                Claimed::Theirs(w) => {
                    if let Outcome::Ready(c) = block_on(w) {
                        return Ok(c);
                    }
                }
            }
        }
    }

    #[rstest::rstest]
    #[case::zero(0, 1)]
    #[case::one_byte(1, 1)]
    #[case::one_shard(128 << 20, 1)]
    #[case::default_budget(256 << 20, 2)]
    #[case::three_round_up(384 << 20, 4)]
    #[case::one_gib(1 << 30, 8)]
    #[case::two_gib(2 << 30, 16)]
    #[case::at_the_cap(8 << 30, 64)]
    #[case::past_the_cap(1 << 40, 64)]
    #[case::u64_max(u64::MAX, 64)]
    fn shards_are_a_power_of_two_up_to_64(#[case] capacity: u64, #[case] want: usize) {
        assert_eq!(shards(capacity), want);
    }

    /// A chunk weighs what `Chunk::bytes` says.
    #[test]
    fn weights_are_the_bytes_of_the_chunk() {
        let c = Arc::new(rgb(10, 10, 0));
        assert_eq!(ByteWeight.weight(&key(0, 0), &c), 300 + 64);
        assert_eq!(ByteWeight.weight(&key(0, 0), &Arc::new(Chunk::Absent)), 64);
    }

    /// A cache of no bytes keeps nothing, and still hands out one claim at a time.
    #[test]
    fn a_cache_of_zero_bytes_keeps_nothing() {
        let cache = ChunkCache::new(0);
        let k = key(1, 1);
        let Claimed::Mine(claim) = cache.claim(k) else {
            panic!("the first claim");
        };
        assert!(matches!(cache.claim(k), Claimed::Theirs(_)));
        assert_eq!(first(&claim.publish(Ok(rgb(1, 1, 5))).unwrap()), 5);
        assert!(cache.get(&k).is_none());
        assert!(matches!(cache.claim(k), Claimed::Mine(_)));
        assert_eq!(cache.stats().bytes, 0);
        for bytes in [1, u64::MAX] {
            assert_eq!(ChunkCache::new(bytes).stats().bytes, 0);
        }
    }

    #[test]
    #[cfg_attr(
        miri,
        ignore = "parking_lot_core 0.9 (through quick_cache) passes a reference to syscall(SYS_futex): rejected by Miri"
    )]
    fn concurrent_misses_decode_once() {
        let cache = ChunkCache::new(16 << 20);
        let decodes = AtomicUsize::new(0);
        let k = key(1, 7);
        thread::scope(|s| {
            for _ in 0..16 {
                s.spawn(|| {
                    let c = get_or_decode(&cache, k, || {
                        decodes.fetch_add(1, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(50));
                        Ok(rgb(1, 1, 3))
                    })
                    .unwrap();
                    assert_eq!(first(&c), 3);
                });
            }
        });
        assert_eq!(decodes.load(Ordering::SeqCst), 1);
        assert_eq!(cache.claimed(), 0);
        let s = cache.stats();
        assert_eq!((s.misses, s.entries), (1, 1));
    }

    /// A chunk too large for a shard of the cache (a compressed strip of a wide image) is kept
    /// in the large segment: decoded once for every read, concurrent ones included; a chunk
    /// larger than half of the budget is not kept.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "parking_lot_core 0.9 (through quick_cache) passes a reference to syscall(SYS_futex): rejected by Miri"
    )]
    fn large_chunks_decode_once() {
        let cache = ChunkCache::new(256 << 20);
        let (max, most) = cache.inner.large_limits();
        let side = saturating_usize(max / 3).isqrt() as u32 + 64;
        assert!(
            u64::from(side) * u64::from(side) * 3 + 64 <= most,
            "the test chunk fits the segment"
        );
        let decodes = AtomicUsize::new(0);
        let k = key(1, 1);
        let decode = || {
            decodes.fetch_add(1, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(20));
            Ok(rgb(side, side, 7))
        };
        thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..4 {
                        let c = get_or_decode(&cache, k, decode).unwrap();
                        assert_eq!(c.size(), Some(Size { w: side, h: side }));
                    }
                });
            }
        });
        assert_eq!(decodes.load(Ordering::SeqCst), 1);
        // one budget: what the segment holds, the shards gave up
        let s = cache.stats();
        assert_eq!(s.entries, 1);
        let room = (256 << 20) - s.bytes;
        let shards = cache.inner.values.capacity();
        assert!(shards <= room && shards + 16 > room, "{shards} of {room}");
        // past the segment: decoded again, never held
        let big = saturating_usize(most / 3).isqrt() as u32 + 64;
        let k2 = key(1, 2);
        for _ in 0..2 {
            get_or_decode(&cache, k2, || Ok(rgb(big, big, 0))).unwrap();
        }
        assert!(cache.get(&k2).is_none());
        cache.clear();
        assert!(cache.get(&k).is_none());
        assert_eq!(cache.inner.values.capacity(), 256 << 20);
        assert_eq!(cache.stats().bytes, 0);
    }

    #[test]
    fn failed_and_mis_sized_decodes_are_not_cached() {
        let cache = ChunkCache::new(16 << 20);
        let k = key(1, 9);
        let calls = AtomicUsize::new(0);
        for _ in 0..3 {
            let e = get_or_decode(&cache, k, || {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(corrupt(CorruptKind::Other, "bad tile"))
            })
            .err()
            .unwrap();
            assert!(e.to_string().contains("bad tile"), "{e}");
        }
        let short = Chunk::U8 {
            size: Size { w: 2, h: 2 },
            layout: SampleLayout::RGB8,
            data: PoolBuf::detached(vec![0; 11]),
        };
        let e = get_or_decode(&cache, k, || Ok(short)).err().unwrap();
        assert!(
            e.to_string()
                .contains("2x2 chunk has 11 samples of pixels, not 12"),
            "{e}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(cache.get(&k).is_none());
        let c = get_or_decode(&cache, k, || Ok(rgb(1, 1, 4))).unwrap();
        assert_eq!(first(&c), 4);
        let again = get_or_decode(&cache, k, || panic!("decoded again")).unwrap();
        assert!(Arc::ptr_eq(&c, &again));
        assert!(Arc::ptr_eq(&cache.get(&k).unwrap(), &c));
        assert!(matches!(cache.claim(k), Claimed::Hit(_)));
    }

    /// A chunk another read is decoding: a claim does not wait for it (a waiter is handed
    /// out), and finds it once decoded.
    #[rstest::rstest]
    #[timeout(Duration::from_secs(30))]
    fn a_chunk_being_decoded_is_theirs() {
        let cache = ChunkCache::new(16 << 20);
        let k = key(1, 1);
        let (claimed, release) = (Barrier::new(2), Barrier::new(2));
        thread::scope(|s| {
            let h = s.spawn(|| {
                get_or_decode(&cache, k, || {
                    claimed.wait();
                    release.wait();
                    Ok(rgb(1, 1, 9))
                })
                .unwrap()
            });
            claimed.wait();
            let Claimed::Theirs(waiter) = cache.claim(k) else {
                panic!("claimed by the other read");
            };
            release.wait();
            let c = h.join().unwrap();
            let Outcome::Ready(got) = block_on(waiter) else {
                panic!("the other read published");
            };
            assert!(Arc::ptr_eq(&c, &got));
            let Claimed::Hit(hit) = cache.claim(k) else {
                panic!("cached");
            };
            assert!(Arc::ptr_eq(&c, &hit));
        });
    }

    /// Concurrent misses on a chunk whose decode fails: every caller gets the error, the
    /// decodes never overlap (one claim at a time), and none is skipped (no error cached).
    #[rstest::rstest]
    #[timeout(Duration::from_secs(60))]
    #[cfg_attr(
        miri,
        ignore = "parking_lot_core 0.9 (through quick_cache) passes a reference to syscall(SYS_futex): rejected by Miri"
    )]
    fn concurrent_failing_decodes_run_one_at_a_time() {
        let cache = ChunkCache::new(16 << 20);
        let k = key(1, 2);
        let (running, most, calls) = (
            AtomicUsize::new(0),
            AtomicUsize::new(0),
            AtomicUsize::new(0),
        );
        let start = Barrier::new(8);
        thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    start.wait();
                    let e = get_or_decode(&cache, k, || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        let n = running.fetch_add(1, Ordering::SeqCst) + 1;
                        most.fetch_max(n, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(10));
                        running.fetch_sub(1, Ordering::SeqCst);
                        Err(corrupt(CorruptKind::Other, "always bad"))
                    })
                    .err()
                    .unwrap();
                    assert!(e.to_string().contains("always bad"), "{e}");
                });
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 8);
        assert_eq!(most.load(Ordering::SeqCst), 1);
        assert!(cache.get(&k).is_none());
        assert_eq!(cache.claimed(), 0);
    }

    /// A waker counting its wakes.
    #[derive(Default)]
    struct Count(AtomicUsize);

    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Every waiter of a claim learns how it ended: the chunk, the error (the same one for
    /// all, not kept), or that its holder gave up; and each is woken once.
    #[test]
    fn waiters_learn_the_outcome() {
        let cache = ChunkCache::new(16 << 20);
        let wakes = Arc::new(Count::default());
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);
        for (n, how) in ["ready", "failed", "abandoned"].into_iter().enumerate() {
            let k = key(2, n as u64);
            let Claimed::Mine(claim) = cache.claim(k) else {
                panic!("the first claim");
            };
            let waiters: Vec<Waiter> = (0..3)
                .map(|_| match cache.claim(k) {
                    Claimed::Theirs(w) => w,
                    _ => panic!("a waiter"),
                })
                .collect();
            let mut waiters: Vec<_> = waiters.into_iter().map(Box::pin).collect();
            for w in &mut waiters {
                // polled twice: one waker kept
                assert!(w.as_mut().poll(&mut cx).is_pending());
                assert!(w.as_mut().poll(&mut cx).is_pending());
            }
            assert_eq!(lock(&claim.slot.state).wakers.len(), 3);
            let before = wakes.0.load(Ordering::Relaxed);
            match how {
                "ready" => drop(claim.publish(Ok(rgb(1, 1, 8)))),
                "failed" => drop(claim.publish(Err(corrupt(CorruptKind::Other, "bad")))),
                _ => drop(claim),
            }
            assert_eq!(wakes.0.load(Ordering::Relaxed) - before, 3);
            let mut errors = Vec::new();
            for w in &mut waiters {
                match (w.as_mut().poll(&mut cx), how) {
                    (Poll::Ready(Outcome::Ready(c)), "ready") => assert_eq!(first(&c), 8),
                    (Poll::Ready(Outcome::Failed(e)), "failed") => errors.push(e),
                    (Poll::Ready(Outcome::Abandoned), "abandoned") => {}
                    _ => panic!("{how}"),
                }
            }
            assert!(errors.windows(2).all(|e| Arc::ptr_eq(&e[0], &e[1])));
            assert_eq!(cache.claimed(), 0);
            // a failed or abandoned chunk is claimed anew; a published one hits
            match (cache.claim(k), how) {
                (Claimed::Hit(_), "ready") | (Claimed::Mine(_), "failed" | "abandoned") => {}
                _ => panic!("{how}"),
            }
        }
    }

    /// A waiter that arrives after the outcome was set still learns it.
    #[test]
    fn a_late_poll_sees_the_outcome() {
        let cache = ChunkCache::new(0);
        let k = key(3, 1);
        let Claimed::Mine(claim) = cache.claim(k) else {
            panic!("the first claim");
        };
        let Claimed::Theirs(waiter) = cache.claim(k) else {
            panic!("a waiter");
        };
        drop(claim.publish(Ok(rgb(1, 1, 2))));
        let mut waiter = pin!(waiter);
        let mut cx = Context::from_waker(Waker::noop());
        // not kept (no budget), and the waiter has it all the same
        match waiter.as_mut().poll(&mut cx) {
            Poll::Ready(Outcome::Ready(c)) => assert_eq!(first(&c), 2),
            _ => panic!("ready"),
        }
    }

    /// The bytes held stay within the budget, plus one entry at most, under a random workload
    /// of mixed sizes with chunks for the large segment and chunks too large for it.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "parking_lot_core 0.9 (through quick_cache) passes a reference to syscall(SYS_futex): rejected by Miri"
    )]
    fn cache_budget_holds() {
        let budget = 64 << 20;
        let cache = ChunkCache::new(budget);
        let (max, most) = cache.inner.large_limits();
        let mut rng = Rng::new(7);
        let mut largest = 0u64;
        for i in 0..4000u64 {
            let side = match rng.below(100) {
                0 => saturating_usize(most / 3).isqrt() as u32 + 8,
                1..=4 => saturating_usize(max / 3).isqrt() as u32 + 8,
                5..=30 => 1024,
                _ => 1 + rng.below(512) as u32,
            };
            let k = key(9, rng.below(600));
            let c = get_or_decode(&cache, k, || Ok(rgb(side, side, i as u8))).unwrap();
            largest = largest.max(wide(c.bytes()));
            let s = cache.stats();
            assert!(
                s.bytes <= s.budget + largest,
                "{} bytes of {} at step {i}",
                s.bytes,
                s.budget
            );
        }
        let s = cache.stats();
        assert!(s.bytes <= budget, "{} at rest", s.bytes);
        assert!(s.entries > 4 && s.hits > 0 && s.misses > 0, "{s:?}");
        // a smaller budget drops what is past it, at once
        cache.resize(8 << 20);
        let s = cache.stats();
        assert!(s.bytes <= 8 << 20 && s.budget == 8 << 20, "{s:?}");
        cache.resize(0);
        assert_eq!(cache.stats().bytes, 0);
    }

    /// A chunk whose samples are exactly `weight` bytes in the cache, overhead included.
    fn weighing(weight: usize) -> Chunk {
        let samples = weight.saturating_sub(64) / 2;
        Chunk::Coeffs(vec![0i16; samples].into_boxed_slice())
    }

    /// Two publishes that both passed the old large-segment cap, then a `resize`, must not
    /// leave both chunks in the new budget. The check and the lock are split on one thread:
    /// the same order as the race, without needing the two publishes to overlap in time.
    #[test]
    fn resize_between_cap_check_and_lock_is_honoured() {
        let cache = ChunkCache::new(256 << 20);
        let (max, most) = cache.inner.large_limits();
        let weight = 30 << 20;
        assert!(
            wide(weight) > max && wide(weight) <= most,
            "the chunk must take the large path under the old cap: max {max}, cap {most}"
        );
        let chunk = Arc::new(weighing(weight));
        assert_eq!(chunk.bytes(), weight);
        let a = cache
            .inner
            .begin_large_keep(key(1, 1), &chunk)
            .expect("passes the old cap");
        let b = cache
            .inner
            .begin_large_keep(key(1, 2), &chunk)
            .expect("passes the old cap");
        cache.resize(8 << 20);
        cache.inner.finish_large_keep(a);
        cache.inner.finish_large_keep(b);
        let s = cache.stats();
        let one = wide(weight);
        assert!(
            s.bytes <= s.budget + one,
            "{} bytes in a budget of {}, one entry is {one}",
            s.bytes,
            s.budget
        );
        assert_eq!(s.budget, 8 << 20);
    }

    /// Reads chunk `index` of `weight` bytes through the cache: produced when it is not held.
    fn read_weighing(cache: &ChunkCache, index: u64, weight: usize) {
        get_or_decode(cache, key(1, index), || Ok(weighing(weight))).unwrap();
    }

    /// Chunks too heavy for the shards that fit in half of the budget together are each produced
    /// once, read in any order: the 27 tiles of 2056 x 2464 RGB pixels of issue #78, 410 MB of
    /// them, in a cache of 1 GiB.
    #[test]
    #[cfg_attr(miri, ignore = "holds 410 MB")]
    fn large_chunks_that_fit_are_produced_once() {
        let cache = ChunkCache::new(1 << 30);
        let weight = 2056 * 2464 * 3 + 64;
        assert!(wide(weight) > cache.inner.large_limits().0, "a large chunk");
        let mut rng = Rng::new(78);
        for index in 0..27 {
            read_weighing(&cache, index, weight);
        }
        for _ in 0..1000 {
            read_weighing(&cache, rng.below(27), weight);
        }
        let s = cache.stats();
        assert_eq!((s.entries, s.misses), (27, 27), "{s:?}");
    }

    /// The large segment keeps its chunks while the shards have room for a small one. Then it gives
    /// them up, the least recently used first, down to its few chunks.
    #[test]
    #[cfg_attr(miri, ignore = "holds 256 MiB")]
    fn large_chunks_give_room_back_to_the_shards() {
        let budget = 256u64 << 20;
        let cache = ChunkCache::new(budget);
        let (max, most) = cache.inner.large_limits();
        let large = 15 << 20;
        let fill = || {
            for index in 0..100 {
                read_weighing(&cache, index, large);
            }
            let held = lock(&cache.inner.large).bytes;
            assert!(
                held <= most && held + wide(large) > most,
                "{held} of {most}"
            );
        };

        fill();
        // room is left for a small chunk: no large one goes
        let before = cache.stats().entries;
        read_weighing(&cache, 1000, 192 << 10);
        assert_eq!(cache.stats().entries, before + 1);
        // the heaviest chunk of the shards is kept
        read_weighing(&cache, 1001, saturating_usize(max));
        assert!(cache.get(&key(1, 1001)).is_some(), "refused by its shard");
        assert!(cache.get(&key(1, 99)).is_some(), "the last used stays");

        fill();
        for index in 2000..2000 + 2 * (budget / (192 << 10)) {
            read_weighing(&cache, index, 192 << 10);
        }
        let held = lock(&cache.inner.large).bytes;
        assert_eq!(held, 4 * wide(large), "its few chunks");
        let s = cache.stats();
        assert!(s.bytes <= budget && s.bytes > budget / 10 * 9, "{s:?}");
    }

    /// Large chunks take the room the shards do not use: small chunks that fill the cache lose
    /// what a few large ones take, and those that fill half of it are all kept, but for a rare shard
    /// that holds many more than the others.
    #[rstest::rstest]
    #[case::full(4000, 1000)]
    #[case::half(600, 580)]
    #[cfg_attr(miri, ignore = "holds 256 MiB")]
    fn large_chunks_leave_the_shards_what_they_hold(#[case] small: u64, #[case] want: usize) {
        let cache = ChunkCache::new(256 << 20);
        for index in 0..small {
            read_weighing(&cache, index, 192 << 10);
        }
        for index in 10_000..10_100 {
            read_weighing(&cache, index, 15 << 20);
        }
        let kept = cache.inner.values.len();
        assert!(kept >= want, "{kept} of {small} small chunks kept");
        assert!(lock(&cache.inner.large).chunks.len() >= LARGE_CHUNKS);
    }

    /// A slide of small tiles read after one of large tiles, that fits in the cache next to the few
    /// large chunks kept but not next to a quarter of it: its second pass produces none again, but
    /// for the rare shards that hold many more than the others (about half of it otherwise).
    #[test]
    #[cfg_attr(miri, ignore = "holds 256 MiB")]
    fn small_chunks_read_after_large_ones_are_held() {
        let cache = ChunkCache::new(256 << 20);
        for index in 10_000..10_100 {
            read_weighing(&cache, index, 6 << 20);
        }
        let small = 8700;
        let pass = || {
            let before = cache.stats().misses;
            for index in 0..small {
                read_weighing(&cache, index, 24 << 10);
            }
            cache.stats().misses - before
        };
        assert_eq!(pass(), small);
        let again = pass();
        assert!(
            again <= small / 5,
            "{again} of {small} small chunks produced again"
        );
        assert_eq!(lock(&cache.inner.large).chunks.len(), LARGE_CHUNKS);
    }

    /// The budget holds, and the shards have what the large segment leaves of it, after threads
    /// kept small and large chunks, resized the cache and cleared it at once.
    #[test]
    #[cfg_attr(
        miri,
        ignore = "parking_lot_core 0.9 (through quick_cache) passes a reference to syscall(SYS_futex): rejected by Miri"
    )]
    fn the_budget_holds_under_concurrent_inserts_resizes_and_clears() {
        let cache = ChunkCache::new(64 << 20);
        thread::scope(|s| {
            for t in 0..8 {
                let cache = &cache;
                s.spawn(move || {
                    let mut rng = Rng::new(90 + t);
                    for _ in 0..2000 {
                        match rng.below(100) {
                            0 => cache.clear(),
                            1..=2 => cache.resize((16 + rng.below(100)) << 20),
                            3..=30 => read_weighing(cache, rng.below(40), 6 << 20),
                            _ => read_weighing(cache, 100 + rng.below(900), 192 << 10),
                        }
                    }
                });
            }
        });
        let large = lock(&cache.inner.large);
        let held: u64 = large.chunks.iter().map(|(_, c)| wide(c.bytes())).sum();
        assert_eq!(large.bytes, held);
        let (budget, shards) = (cache.budget(), cache.inner.values.capacity());
        assert!(held + shards <= budget && held + shards + 64 > budget);
        assert!(cache.inner.values.weight() <= shards);
    }

    /// Tiles of 3 MiB that fill half of what the shards have, read after a slide of large tiles that
    /// stays, are held. The keys fall on the shards at random, another way in each cache, so the
    /// test bounds the sum over 20 caches: a shard overflows in one cache of some hundreds, and
    /// then up to about 20 tiles are produced again; shards of 32 MiB lose about 10 tiles in every
    /// cache, 200 in all. Every key holds the same chunk: a cache of 2 GiB costs the test 18 MB.
    #[test]
    #[cfg_attr(miri, ignore = "thousands of chunks in 20 caches: slow")]
    fn tiles_read_after_large_ones_are_held() {
        let mut again = 0;
        let (large, tile) = (
            Arc::new(weighing(2056 * 2464 * 3 + 64)),
            Arc::new(weighing((3 << 20) + 64)),
        );
        for _ in 0..20 {
            let cache = ChunkCache::new(2 << 30);
            let read = |slide, index, chunk: &Arc<Chunk>| {
                let missed = cache.get(&key(slide, index)).is_none();
                if missed {
                    cache.inner.keep(key(slide, index), chunk);
                }
                usize::from(missed)
            };
            let pass =
                |slide, chunks, chunk| (0..chunks).map(|i| read(slide, i, chunk)).sum::<usize>();
            assert_eq!(pass(1, 27, &large), 27);
            assert_eq!(pass(2, 289, &tile), 289);
            again += pass(2, 289, &tile);
            assert_eq!(pass(1, 27, &large), 0, "large tiles produced again");
        }
        assert!(again <= 60, "{again} tiles produced again in 20 caches");
    }

    /// The shards are counted once, when the cache is made. Grown or shrunk after, it still keeps
    /// the heaviest chunk it sends to its shards, and stays within its budget.
    #[rstest::rstest]
    #[case::grown(256 << 20, 2 << 30)]
    #[case::shrunk(2 << 30, 256 << 20)]
    #[case::shrunk_to_little(2 << 30, 32 << 20)]
    fn a_resized_cache_keeps_the_heaviest_chunk_of_its_shards(#[case] from: u64, #[case] to: u64) {
        let cache = ChunkCache::new(from);
        cache.resize(to);
        let heaviest = Arc::new(weighing(saturating_usize(cache.inner.large_limits().0)));
        for index in 0..100 {
            cache.inner.keep(key(1, index), &heaviest);
            assert!(cache.get(&key(1, index)).is_some(), "chunk {index} refused");
            let s = cache.stats();
            assert!(s.bytes <= to, "{s:?}");
        }
        assert_eq!(lock(&cache.inner.large).chunks.len(), 0);
    }

    /// In a small cache, a chunk may fit in half of the budget and yet be too heavy for a shard of
    /// what the large segment leaves: the segment gives its chunk up.
    #[test]
    fn a_large_chunk_goes_when_a_small_one_needs_larger_shards() {
        let cache = ChunkCache::new(16 << 20);
        let (large, small) = (13 << 19, 5 << 20);
        read_weighing(&cache, 0, large);
        assert_eq!(lock(&cache.inner.large).bytes, wide(large));
        read_weighing(&cache, 1, small);
        assert!(cache.get(&key(1, 1)).is_some(), "refused by its shard");
        assert!(cache.get(&key(1, 0)).is_none());
    }

    /// Reads the chunks `0..chunks` of `slide` once, all of them the same one: a full cache costs
    /// the test little memory. The chunks produced.
    fn pass(cache: &ChunkCache, slide: u32, chunks: u64, chunk: &Arc<Chunk>) -> usize {
        (0..chunks)
            .filter(|&index| {
                let missed = cache.get(&key(slide, index)).is_none();
                if missed {
                    cache.inner.keep(key(slide, index), chunk);
                }
                let s = cache.stats();
                assert!(s.bytes <= s.budget, "{s:?}");
                missed
            })
            .count()
    }

    /// Small tiles read before fill the cache; the large ones read now get room all the same, and
    /// give it back when the small ones are read again.
    #[test]
    #[cfg_attr(miri, ignore = "thousands of chunks: slow")]
    fn what_is_read_now_takes_the_room_of_what_was_read_before() {
        let cache = ChunkCache::new(1 << 30);
        let small = Arc::new(weighing(192 << 10));
        let large = Arc::new(weighing(2056 * 2464 * 3 + 64));
        assert_eq!(pass(&cache, 1, 4_500, &small), 4_500);
        assert_eq!(pass(&cache, 2, 27, &large), 27);
        // the second pass shows that they are read again
        pass(&cache, 2, 27, &large);
        assert_eq!(pass(&cache, 2, 27, &large), 0, "large tiles produced again");
        pass(&cache, 1, 4_500, &small);
        pass(&cache, 1, 4_500, &small);
        let again = pass(&cache, 1, 4_500, &small);
        assert!(again <= 450, "{again} small tiles produced again");
    }

    /// A scan, which reads each large tile once, takes no room from a small slide in use.
    #[test]
    #[cfg_attr(miri, ignore = "thousands of chunks: slow")]
    fn a_scan_of_large_tiles_leaves_the_small_ones_in_use() {
        let cache = ChunkCache::new(1 << 30);
        let small = Arc::new(weighing(192 << 10));
        let large = Arc::new(weighing(2056 * 2464 * 3 + 64));
        assert_eq!(pass(&cache, 1, 4_000, &small), 4_000);
        for index in 0..300 {
            assert!(cache.get(&key(2, index)).is_none());
            cache.inner.keep(key(2, index), &large);
            if index % 10 == 0 {
                assert_eq!(pass(&cache, 1, 4_000, &small), 0, "after {index}");
            }
        }
        assert_eq!(lock(&cache.inner.large).earned, 0);
    }

    /// Slides read one after the other, three passes each in random order, at 1 GiB. A slide of large
    /// tiles is held after two passes, and after one when it comes back. One of small tiles that
    /// comes back after it has some produced again, once. A slide that fits only without the others
    /// takes the shards a few passes to hold: they let go of what is no longer read little by little.
    ///
    /// The tiles fall on the shards at random, another way in each cache, hence bounds and not counts.
    /// In 5,000 runs, the small slide that comes back had at most 1,117 of its 4,225 tiles produced
    /// again in its first pass. Then it had none, but for the rare run where one shard got too many
    /// tiles: at most 120 in the two passes after. The third pass of the slides of 256 and 1024 pixels
    /// produced at most 855 of 4,096 tiles and 78 of 289.
    #[rstest::rstest]
    #[case::large_second(&[0, 1, 0, 2, 1, 3, 1])]
    #[case::large_first(&[1, 0, 1, 0, 1, 2])]
    #[case::large_last(&[3, 2, 0, 1, 2, 1])]
    #[cfg_attr(miri, ignore = "thousands of chunks: slow")]
    fn slides_read_one_after_the_other_are_held(#[case] order: &[usize]) {
        // tiles of 240 x 240, 2056 x 2464, 256 x 256 and 1024 x 1024 RGB pixels
        let slides = [
            (4_225, 240 * 240 * 3),
            (27, 2056 * 2464 * 3),
            (4_096, 256 * 256 * 3),
            (289, 3 << 20),
        ]
        .map(|(tiles, bytes)| (tiles, Arc::new(weighing(bytes + 64))));
        let cache = ChunkCache::new(1 << 30);
        let mut rng = Rng::new(78);
        let mut seen = [false; 4];
        for (at, &i) in order.iter().enumerate() {
            let (tiles, chunk) = &slides[i];
            let slide = u32::try_from(i).unwrap();
            let misses = [0; 3].map(|_| {
                let mut places: Vec<u64> = (0..*tiles).collect();
                for last in (1..places.len()).rev() {
                    places.swap(last, saturating_usize(rng.below(wide(last) + 1)));
                }
                let missed = |&index: &u64| {
                    let missed = cache.get(&key(slide, index)).is_none();
                    if missed {
                        cache.inner.keep(key(slide, index), chunk);
                    }
                    missed
                };
                wide(places.iter().filter(|index| missed(index)).count())
            });
            let said = format!("slide {i}, number {at} of {order:?}: {misses:?} of {tiles}");
            let back = std::mem::replace(&mut seen[i], true);
            if i == 1 {
                assert!(misses[2] == 0 && (!back || misses[1] == 0), "{said}");
            } else {
                // 1024 x 1024: few tiles a shard, so more chance in what each shard gets
                let most = if i == 3 { tiles / 2 } else { tiles / 3 };
                assert!(misses[2] <= most, "{said}");
            }
            if i == 0 && back {
                assert!(
                    misses[0] <= tiles / 3 && misses[1] + misses[2] <= tiles / 10,
                    "{said}"
                );
            }
            let s = cache.stats();
            assert!(s.bytes <= s.budget, "{s:?}");
        }
    }

    /// A chunk of more than a quarter of the budget is refused when small ones fill the cache, and
    /// held once it is read again.
    #[test]
    #[cfg_attr(miri, ignore = "holds 100 MiB")]
    fn a_refused_chunk_read_again_is_held() {
        let cache = ChunkCache::new(256 << 20);
        let small = Arc::new(weighing(192 << 10));
        let large = Arc::new(weighing(100 << 20));
        pass(&cache, 1, 1_200, &small);
        let misses: Vec<_> = (0..3).map(|_| pass(&cache, 2, 1, &large)).collect();
        assert_eq!(misses, [1, 1, 0]);
    }

    /// The keys remembered and the bytes earned are bounded, whatever a file makes a reader produce.
    /// A resize forgets the keys, an emptied cache both.
    #[rstest::rstest]
    #[cfg_attr(miri, ignore = "thousands of chunks: slow")]
    fn what_large_chunks_leave_is_bounded(#[values(16, 256, 1024, 16 << 10)] mib: u64) {
        let budget = mib << 20;
        let cache = ChunkCache::new(budget);
        let (max, most) = cache.inner.large_limits();
        let lightest = Arc::new(weighing(saturating_usize(max) + 2));
        let left = || {
            let l = lock(&cache.inner.large);
            let bytes: u64 = l.dropped.iter().map(|(_, w)| w).sum();
            assert!(bytes <= budget && l.earned <= most);
            (l.dropped.len(), l.earned)
        };
        for slide in 0..3 {
            pass(&cache, slide, 500, &lightest);
            pass(&cache, slide, 90, &lightest);
            assert!(lock(&cache.inner.large).bytes > 0, "no large chunk");
            assert!((1..=180).contains(&left().0), "{:?}", left());
        }
        for index in 0..4 {
            pass(&cache, 3, 2 + index, &lightest);
        }
        cache.resize(budget / 2);
        let l = left();
        assert_eq!(l.0, 0);
        assert!(l.1 <= budget / 4);
        cache.clear();
        assert_eq!((left(), cache.stats().bytes), ((0, 0), 0));
    }

    /// Room earned stays when a small tile is produced: only its bytes are taken back.
    #[test]
    #[cfg_attr(miri, ignore = "thousands of chunks: slow")]
    fn earned_room_is_taken_back_little_by_little() {
        let cache = ChunkCache::new(1 << 30);
        let small = Arc::new(weighing(192 << 10));
        let large = Arc::new(weighing(2056 * 2464 * 3 + 64));
        pass(&cache, 1, 6_000, &small);
        pass(&cache, 2, 27, &large);
        pass(&cache, 2, 27, &large);
        assert_eq!(pass(&cache, 3, 10, &small), 10);
        let held = lock(&cache.inner.large).chunks.len();
        assert_eq!(held, 26, "one makes room for 2 MB of small tiles");
    }

    /// In a cache of more than 64 shards' worth, the heaviest chunks of the shards fit only when the
    /// large segment has less than its half: it gives that room up, though it has earned it.
    #[rstest::rstest]
    #[case(8 << 30, 39 << 20)]
    #[case(16 << 30, 79 << 20)]
    #[cfg_attr(miri, ignore = "thousands of chunks: slow")]
    fn earned_room_leaves_the_shards_what_a_chunk_needs(
        #[case] budget: u64,
        #[case] weight: usize,
    ) {
        let cache = ChunkCache::new(budget);
        let (max, most) = cache.inner.large_limits();
        assert!(wide(weight) <= max && wide(weight) > cache.inner.heaviest(most));
        let large = Arc::new(weighing(saturating_usize(max) + 2));
        let filler = Arc::new(weighing(4 << 20));
        pass(&cache, 1, budget / (4 << 20), &filler);
        let tiles = most / wide(large.bytes());
        pass(&cache, 2, tiles, &large);
        pass(&cache, 2, tiles, &large);
        assert_eq!(pass(&cache, 2, tiles, &large), 0, "on earned room");
        let chunk = Arc::new(weighing(weight));
        assert_eq!(pass(&cache, 3, 1, &chunk), 1);
        assert_eq!(pass(&cache, 3, 1, &chunk), 0, "refused by its shard");
    }

    /// A segment that gave its last chunk up has no earned room left: a tile read once, later, does
    /// not get it.
    #[test]
    #[cfg_attr(miri, ignore = "holds 100 MiB")]
    fn an_empty_segment_has_earned_nothing() {
        let cache = ChunkCache::new(256 << 20);
        let small = Arc::new(weighing(192 << 10));
        let large = Arc::new(weighing(100 << 20));
        pass(&cache, 1, 1_200, &small);
        pass(&cache, 2, 1, &large);
        pass(&cache, 2, 1, &large);
        assert_eq!(pass(&cache, 2, 1, &large), 0, "on earned room");
        pass(&cache, 3, 1_200, &small);
        let empty = || {
            let l = lock(&cache.inner.large);
            (l.chunks.len(), l.bytes, l.earned)
        };
        assert_eq!(empty(), (0, 0, 0));
        pass(&cache, 4, 1, &large);
        assert_eq!(empty(), (0, 0, 0), "read once");
        // nor after a resize that leaves the segment empty
        pass(&cache, 4, 1, &large);
        assert_eq!(empty().0, 1);
        cache.resize(64 << 20);
        assert_eq!(empty(), (0, 0, 0));
    }

    /// Two caches share nothing.
    #[test]
    fn two_caches_share_nothing() {
        let (a, b) = (ChunkCache::new(1 << 20), ChunkCache::new(1 << 20));
        let k = key(1, 1);
        get_or_decode(&a, k, || Ok(rgb(1, 1, 1))).unwrap();
        assert!(b.get(&k).is_none());
        assert!(matches!(b.claim(k), Claimed::Mine(_)));
        a.count_uncached_region();
        assert_eq!(
            (a.stats().uncached_regions, b.stats().uncached_regions),
            (1, 0)
        );
        assert_eq!((a.stats().entries, b.stats().entries), (1, 0));
    }

    /// A read that missed, then lost the race to a publish before it took the claim table's
    /// lock, finds the chunk under the lock: it gets a hit, not a second claim and a second
    /// decode. The slow path is called directly, in the order of that race.
    #[test]
    fn a_publish_between_the_look_and_the_lock_is_a_hit() {
        for weight in [64, 30 << 20] {
            let cache = ChunkCache::new(256 << 20);
            let k = key(1, 1);
            let Claimed::Mine(claim) = cache.claim(k) else {
                panic!("a cold chunk is the reader's to produce");
            };
            claim.publish(Ok(weighing(weight))).unwrap();
            assert!(
                cache.get(&k).is_some(),
                "the chunk of {weight} bytes is kept"
            );
            let misses = cache.stats().misses;
            assert!(
                matches!(cache.claim_missed(k), Claimed::Hit(_)),
                "a chunk of {weight} bytes published before the lock was claimed again"
            );
            assert_eq!(cache.stats().misses, misses, "no second miss");
            assert_eq!(cache.claimed(), 0, "no claim is left in the table");
        }
    }

    /// A publish that panics while it keeps the chunk (a weigher, the
    /// cache's insert) still resolves the claim: its waiter learns it was abandoned and the next
    /// claim of the key is the caller's, not a wait on a slot nobody resolves.
    #[test]
    fn a_publish_that_panics_in_keep_resolves_its_claim() {
        let cache = ChunkCache::new(16 << 20);
        let k = key(3, 0);
        let Claimed::Mine(claim) = cache.claim(k) else {
            panic!("the first claim");
        };
        let Claimed::Theirs(waiter) = cache.claim(k) else {
            panic!("a waiter");
        };
        let mut waiter = Box::pin(waiter);
        let mut cx = Context::from_waker(Waker::noop());
        assert!(waiter.as_mut().poll(&mut cx).is_pending());
        cache.inner.keep_panics.store(true, Ordering::Relaxed);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            claim.publish(Ok(rgb(1, 1, 8)))
        }));
        cache.inner.keep_panics.store(false, Ordering::Relaxed);
        assert!(caught.is_err(), "keep panicked");
        let Poll::Ready(outcome) = waiter.as_mut().poll(&mut cx) else {
            panic!("the waiter still waits");
        };
        assert!(matches!(outcome, Outcome::Abandoned));
        assert!(matches!(cache.claim(k), Claimed::Mine(_)), "claimed anew");
    }

    /// "Claims resolve", at the claim itself: threads claim a few keys over and over
    /// and end each claim every way there is (published, failed, dropped, dropped by a panic
    /// that unwinds its holder), while others wait, drop their waiter unpolled, or drop it after
    /// one poll. Every wait ends, with no deadline in the wait; the test's own deadline turns a
    /// claim nobody resolves into a failure. Then no claim is left and no waiter is counted.
    #[test]
    fn every_claim_resolves_under_random_endings() {
        let cache = Arc::new(ChunkCache::new(1 << 20));
        let threads = 8;
        let (tx, rx) = std::sync::mpsc::channel();
        for t in 0..threads {
            let (cache, tx) = (Arc::clone(&cache), tx.clone());
            thread::spawn(move || {
                let mut rng = Rng::new(31 + t);
                for _ in 0..1000 {
                    let k = key(1, rng.below(4));
                    match cache.claim(k) {
                        Claimed::Hit(_) => {
                            if rng.below(8) == 0 {
                                cache.clear();
                            }
                        }
                        Claimed::Mine(claim) => {
                            for _ in 0..rng.below(3) {
                                thread::yield_now();
                            }
                            match rng.below(4) {
                                0 => drop(claim.publish(Ok(rgb(1, 1, 1)))),
                                1 => drop(claim.publish(Err(corrupt(CorruptKind::Other, "x")))),
                                2 => drop(claim),
                                _ => {
                                    let caught = std::panic::catch_unwind(
                                        std::panic::AssertUnwindSafe(move || {
                                            let _held = claim;
                                            panic!("a holder panicked");
                                        }),
                                    );
                                    assert!(caught.is_err());
                                }
                            }
                        }
                        Claimed::Theirs(waiter) => match rng.below(3) {
                            0 => drop(waiter),
                            1 => {
                                let mut waiter = pin!(waiter);
                                let mut cx = Context::from_waker(Waker::noop());
                                let _ = waiter.as_mut().poll(&mut cx);
                            }
                            _ => {
                                let _ = block_on(waiter);
                            }
                        },
                    }
                }
                tx.send(()).ok();
            });
        }
        drop(tx);
        for _ in 0..threads {
            rx.recv_timeout(Duration::from_secs(60))
                .expect("a waiter waited on a claim nobody resolved");
        }
        assert_eq!(cache.claimed(), 0, "a claim stayed open");
    }
}
