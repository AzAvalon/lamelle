//! The memory tier of the store: a cache of aligned blocks serving metadata reads (headers,
//! tile tables, codeblock tables), and every read of files that fetch whole blocks
//! (`Policy::block_reads`). The readahead chunks of files that read exact ranges are kept
//! there too, within a budget of their own.

use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

use bytes::Bytes;
use quick_cache::{Weighter, sync::Cache};

use super::{
    blob::RemoteBlob,
    flights::{Flight, FlightKey, InAir, Missed, Part, flight},
    policy::Policy,
    request::{SPREAD_PIECE_BYTES, SPREAD_REQUESTS},
    stats::Meter,
};
use crate::core::{
    cursor::{saturating_usize, wide},
    io::Access,
};

/// The block size of a policy: `Policy::block_bytes`, a power of two from 4 KiB to 64 MiB.
pub(super) fn block_size(p: &Policy) -> u64 {
    p.block_bytes.clamp(4 << 10, 64 << 20).next_power_of_two()
}

/// The key of the blocks of `block` bytes of the object version `id` (`version`) in the block
/// cache.
pub(super) fn block_key(id: u64, block: u64) -> u64 {
    id << 6 | u64::from(block.trailing_zeros())
}

/// In a key, what marks the readahead chunks of a file that reads exact ranges: block sizes
/// take the five bits below it (64 MiB at most: 26).
const CHUNKS: u64 = 1 << 5;

/// The key of the readahead chunks of `chunk` bytes of the object version `id`, for a file
/// that reads exact ranges: apart from its blocks of the same size, and kept within the
/// chunks' budget.
pub(super) fn chunk_key(id: u64, chunk: u64) -> u64 {
    block_key(id, chunk) | CHUNKS
}

/// The most bytes of readahead chunks kept, within the block cache (the readahead
/// budget: 128 MiB, 64 MiB on 32-bit targets), and half the block cache at most.
pub(super) const CHUNK_BYTES: u64 = if usize::BITS < 64 {
    64 << 20
} else {
    128 << 20
};

/// Bytes of block `k` of an object of `len` bytes, in blocks of `block` bytes.
///
/// The end is the object's end when the block runs past it. A length comes from the server,
/// and the last block of an object in the top of the `u64` range has an end that does not fit
/// beside its start in a `u64`, so that end saturates at `len`. A block past the object is
/// empty.
pub(super) fn block_span(k: u64, block: u64, len: u64) -> Range<u64> {
    let start = k.saturating_mul(block).min(len);
    let end = start.saturating_add(block).min(len);
    start..end
}

/// Most bytes in one request of blocks.
pub(super) const MAX_RUN_BYTES: u64 = 8 << 20;

/// The bytes of each request of a run of `bytes` bytes of blocks of `block` bytes that a
/// metadata read misses (a scan of a file's structures: a DICOM walk over its items). Up to
/// [`MAX_RUN_BYTES`], one request, as any run. Past it, the run is spread over parallel
/// requests of [`SPREAD_PIECE_BYTES`] at least, `slots` of them at most (the store's request
/// slots, [`SPREAD_REQUESTS`] at most): a long transfer is bound by the bandwidth of many
/// streams, not by a few long ones (a DICOM walk's 32 windows of 2 MiB). Whole blocks.
pub(super) fn spread_run(bytes: u64, block: u64, slots: usize) -> u64 {
    if bytes <= MAX_RUN_BYTES {
        return MAX_RUN_BYTES;
    }
    let block = block.max(1);
    let most = wide(slots.clamp(1, SPREAD_REQUESTS));
    bytes
        .div_ceil(most)
        .max(SPREAD_PIECE_BYTES)
        .div_ceil(block)
        .saturating_mul(block)
}

/// Most bytes one prefetch fetches: the ranges it is given come from the file (tile tables),
/// and past this the reads fetch on demand.
pub(super) const MAX_PREFETCH_BYTES: u64 = 64 << 20;

/// The cache of blocks of one store: (block key of a version, block) -> its bytes, within one
/// byte budget. Every block owns its bytes: a block cut from a longer reply is copied, so that
/// the budget counts the memory held and a block never keeps a whole reply alive.
///
/// The readahead chunks of files that read exact ranges (keys of [`chunk_key`]) take a part of
/// the budget of their own, [`CHUNK_BYTES`] at most: a scan's chunks, read once, never push
/// out the blocks of the other files (headers, tile tables), and a file read ahead holds no
/// more than 128 MiB. Blocks take the rest.
pub(super) struct BlockCache {
    cache: Option<ByteCache>,
    chunks: Option<ByteCache>,
    bytes: u64,
    meter: Arc<Meter>,
}

type ByteCache = Cache<(u64, u64), Block, BlockWeight>;

#[derive(Clone)]
struct Block {
    bytes: Bytes,
    ahead: Option<Arc<Speculated>>,
}

impl Block {
    fn taken(&self) {
        if let Some(s) = &self.ahead
            && !s.taken.load(Relaxed)
            && !s.taken.swap(true, Relaxed)
        {
            s.meter.prefetch_used(s.bytes);
        }
    }
}

/// Shared by cache lookups so eviction and first use count only one outcome.
struct Speculated {
    bytes: u64,
    taken: AtomicBool,
    meter: Arc<Meter>,
}

impl Drop for Speculated {
    fn drop(&mut self) {
        if !*self.taken.get_mut() {
            self.meter.prefetch_unused(self.bytes);
        }
    }
}

/// A speculative run may include the current read's own blocks (`first..=last`).
#[derive(Clone, Copy, Debug)]
pub(super) enum Spec {
    Read,
    Ahead { first: u64, last: u64 },
}

impl Spec {
    pub(super) const AHEAD: Spec = Spec::Ahead { first: 1, last: 0 };

    fn ahead(self, k: u64) -> bool {
        match self {
            Spec::Read => false,
            Spec::Ahead { first, last } => !(first..=last).contains(&k),
        }
    }
}

/// A cache of `bytes` bytes, or none.
fn byte_cache(bytes: u64) -> Option<ByteCache> {
    // the estimated item count, for blocks of 256 KiB (fewer of larger ones fit)
    let items = saturating_usize((bytes >> 18).max(16));
    (bytes > 0).then(|| Cache::with_weighter(items, bytes, BlockWeight))
}

#[derive(Clone)]
struct BlockWeight;

impl Weighter<(u64, u64), Block> for BlockWeight {
    fn weight(&self, _: &(u64, u64), v: &Block) -> u64 {
        wide(v.bytes.len()) + 32
    }
}

impl BlockCache {
    #[cfg(test)]
    fn new(bytes: u64) -> BlockCache {
        Self::with_meter(bytes, Arc::default())
    }

    /// A cache of `bytes` bytes, readahead chunks of [`CHUNK_BYTES`] at most, half of it at
    /// most, included; 0 disables it.
    pub(super) fn with_meter(bytes: u64, meter: Arc<Meter>) -> BlockCache {
        let chunks = (bytes / 2).min(CHUNK_BYTES);
        BlockCache {
            cache: byte_cache(bytes - chunks),
            chunks: byte_cache(chunks),
            bytes,
            meter,
        }
    }

    pub(super) fn enabled(&self) -> bool {
        self.cache.is_some()
    }

    /// The part of the cache that keeps the blocks `id`: readahead chunks have their own.
    fn part(&self, id: u64) -> Option<&ByteCache> {
        if id & CHUNKS == 0 {
            self.cache.as_ref()
        } else {
            self.chunks.as_ref()
        }
    }

    /// Block `k` of the blocks `id`, counted as used.
    pub(super) fn get(&self, id: u64, k: u64) -> Option<Bytes> {
        Some(self.part(id)?.get(&(id, k))?.bytes)
    }

    /// Block `k` of the blocks `id`, not counted as used.
    pub(super) fn peek(&self, id: u64, k: u64) -> Option<Bytes> {
        Some(self.part(id)?.peek(&(id, k))?.bytes)
    }

    /// Keeps `bytes`, a buffer of its own, as block `k` of the blocks `id`.
    pub(super) fn insert(&self, id: u64, k: u64, bytes: Bytes) {
        self.insert_as(id, k, bytes, false);
    }

    fn insert_as(&self, id: u64, k: u64, bytes: Bytes, ahead: bool) {
        if let Some(c) = self.part(id) {
            let ahead = ahead.then(|| {
                let bytes = wide(bytes.len());
                self.meter.prefetched(bytes);
                Arc::new(Speculated {
                    bytes,
                    taken: AtomicBool::new(false),
                    meter: Arc::clone(&self.meter),
                })
            });
            c.insert((id, k), Block { bytes, ahead });
        }
    }

    /// Mark an assembled read without changing cache recency.
    pub(super) fn taken(&self, id: u64, k: u64) {
        if let Some(b) = self.part(id).and_then(|c| c.peek(&(id, k))) {
            b.taken();
        }
    }

    /// Keeps the bytes `at` of `reply` as block `k` of the blocks `id`: the reply itself when
    /// they are all of it, a copy otherwise.
    pub(super) fn insert_cut(&self, id: u64, k: u64, reply: &Bytes, at: Range<usize>) {
        self.insert_cut_as(id, k, reply, at, false);
    }

    /// [`BlockCache::insert_cut`] of a block speculation brought (`ahead`) or a read's.
    fn insert_cut_as(&self, id: u64, k: u64, reply: &Bytes, at: Range<usize>, ahead: bool) {
        let Some(part) = reply.get(at.clone()) else {
            return;
        };
        let own = if at.start == 0 && at.end == reply.len() {
            reply.clone()
        } else {
            Bytes::copy_from_slice(part)
        };
        self.insert_as(id, k, own, ahead);
    }

    #[cfg(test)]
    pub(super) fn remove(&self, id: u64, k: u64) {
        if let Some(c) = self.part(id) {
            c.remove(&(id, k));
        }
    }

    /// Empties the cache.
    pub(super) fn clear(&self) {
        for c in [&self.cache, &self.chunks].into_iter().flatten() {
            c.clear();
        }
    }

    /// (bytes held, entries and their overhead included; the budget; blocks held), readahead
    /// chunks included.
    pub(super) fn usage(&self) -> (u64, u64, u64) {
        let (mut used, mut held) = (0, 0);
        for c in [&self.cache, &self.chunks].into_iter().flatten() {
            used += c.weight();
            held += wide(c.len());
        }
        (used, if self.enabled() { self.bytes } else { 0 }, held)
    }

    /// (bytes held, the budget) of the readahead chunks' part.
    #[cfg(test)]
    pub(super) fn chunk_usage(&self) -> (u64, u64) {
        self.chunks
            .as_ref()
            .map_or((0, 0), |c| (c.weight(), c.capacity()))
    }

    /// The bytes of `r` of an object of `len` bytes from its blocks `id` of `block` bytes, when
    /// every block holding them is cached with the length that block has in such an object:
    /// a slice of the block when they are in one, a copy otherwise. A read takes them: the
    /// blocks speculation brought are marked used.
    pub(super) fn range(&self, id: u64, block: u64, len: u64, r: &Range<u64>) -> Option<Bytes> {
        let cache = self.part(id)?;
        if r.start > r.end || r.end > len {
            return None;
        }
        if r.is_empty() {
            return Some(Bytes::new());
        }
        let (first, last) = (r.start / block, (r.end - 1) / block);
        // the block `k`, and its bytes inside `r`
        let part = |k: u64| {
            let span = block_span(k, block, len);
            let b = cache.get(&(id, k))?;
            if wide(b.bytes.len()) != span.end.saturating_sub(span.start) {
                return None;
            }
            let a = saturating_usize(r.start.saturating_sub(span.start));
            let z = saturating_usize(r.end.min(span.end).saturating_sub(span.start));
            Some((b, a..z))
        };
        if first == last {
            let (b, at) = part(first)?;
            b.taken();
            return Some(b.bytes.slice(at));
        }
        // every block first: nothing is allocated for a range the cache does not hold, however
        // long the range is (the object's length comes from the server), and the walk stops at
        // the first block that is not there
        let mut parts = Vec::new();
        for k in first..=last {
            parts.push(part(k)?);
        }
        // the bytes are in memory already: the buffer is no larger than what the cache holds
        let mut out = Vec::with_capacity(usize::try_from(r.end - r.start).ok()?);
        for (b, at) in parts {
            b.taken();
            out.extend_from_slice(b.bytes.get(at)?);
        }
        Some(Bytes::from(out))
    }
}

/// The blocks of `block` bytes holding `ranges` of an object of `len` bytes that are not
/// `cached`, in order, within [`MAX_PREFETCH_BYTES`] of blocks looked at (each once, however
/// many ranges share it).
pub(super) fn uncached_blocks(
    ranges: &[Range<u64>],
    len: u64,
    block: u64,
    cached: impl Fn(u64) -> bool,
) -> Vec<u64> {
    let mut spans: Vec<(u64, u64)> = ranges
        .iter()
        .filter(|r| r.start < r.end && r.start < len)
        .map(|r| (r.start / block, (r.end.min(len) - 1) / block + 1))
        .collect();
    spans.sort_unstable();
    let mut left = (MAX_PREFETCH_BYTES / block).max(1);
    let (mut blocks, mut next) = (Vec::new(), 0);
    for (a, b) in spans {
        // blocks from `next` on are not looked at yet
        let a = a.max(next);
        let n = b.saturating_sub(a).min(left);
        blocks.extend((a..a + n).filter(|&k| !cached(k)));
        left -= n;
        next = next.max(a + n);
        if left == 0 {
            break;
        }
    }
    blocks
}

/// Runs of consecutive `blocks` (sorted), at most `max` blocks each: one request each.
pub(super) fn runs_of(blocks: &[u64], max: u64) -> Vec<(u64, u64)> {
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for &b in blocks {
        match runs.last_mut() {
            Some((start, end)) if *end == b && b - *start < max => *end = b + 1,
            _ => runs.push((b, b + 1)),
        }
    }
    runs
}

/// Block `k` of `block` bytes, from the reply `b` of a request that starts at block `first`.
fn cut(b: &Bytes, k: u64, first: u64, block: u64) -> Option<Range<usize>> {
    let off = saturating_usize((k - first) * block);
    let end = off.saturating_add(saturating_usize(block)).min(b.len());
    (off < b.len()).then_some(off..end)
}

/// How a file is cut into blocks: their size, and the id they are cached under (the file's id
/// with the block size, so that the blocks it read before its format was known, of another
/// size, are not taken for its blocks). A read takes it once and uses it throughout: the
/// policy may be set by another thread meanwhile, and a block of one size must never be filed
/// or looked up as a block of another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Blocks {
    pub id: u64,
    pub block: u64,
}

impl Blocks {
    /// The blocks of the object version `id` under `policy`.
    pub(super) fn of(id: u64, policy: &Policy) -> Blocks {
        let block = block_size(policy);
        Blocks {
            id: block_key(id, block),
            block,
        }
    }

    /// The bytes of the blocks holding `r`, of an object of `len` bytes; none for an empty range.
    pub(super) fn whole(&self, r: &Range<u64>, len: u64) -> Range<u64> {
        if r.start >= r.end {
            return 0..0;
        }
        let last = (r.end - 1) / self.block;
        block_span(r.start / self.block, self.block, len).start
            ..block_span(last, self.block, len).end
    }
}

impl RemoteBlob {
    /// How this file is cut into blocks now (as its format says, once known).
    pub(super) fn blocks(&self) -> Blocks {
        Blocks::of(self.id, &self.policy())
    }

    /// The size of this file's blocks now.
    #[cfg(test)]
    pub(super) fn block(&self) -> u64 {
        self.blocks().block
    }

    /// The id of this file's blocks in the block cache now.
    #[cfg(test)]
    pub(super) fn block_id(&self) -> u64 {
        self.blocks().id
    }

    /// Every block of `r` (not empty, within the file), cut as `at`, is cached or on its way:
    /// a read of `r` joins them and asks for nothing more. Stops at the first block that is
    /// neither.
    pub(super) fn held_or_flying(&self, at: Blocks, r: &Range<u64>) -> bool {
        let store = &self.store;
        if !store.blocks.enabled() || r.start >= r.end || r.end > self.len {
            return false;
        }
        let blocks = r.start / at.block..=(r.end - 1) / at.block;
        let air = store.flights.table();
        blocks.into_iter().all(|k| {
            store.blocks.peek(at.id, k).is_some() || air.get(&self.block_flight(at, k)).is_some()
        })
    }

    /// The part of `r` (not empty, within the file) left once the cached blocks at its start
    /// and at its end are taken off, with the bytes of those blocks in `r`: (bytes before,
    /// what is left, bytes after). The blocks are read here, so that an eviction meanwhile
    /// changes nothing.
    pub(super) fn cached_ends(
        &self,
        at: Blocks,
        r: &Range<u64>,
    ) -> (Option<Bytes>, Range<u64>, Option<Bytes>) {
        let (cache, block, len) = (&self.store.blocks, at.block, self.len);
        if !cache.enabled() || r.start >= r.end || r.end > len {
            return (None, r.clone(), None);
        }
        let cached = |k: u64| cache.peek(at.id, k).is_some();
        let mut lo = r.start;
        while lo < r.end && cached(lo / block) {
            lo = block_span(lo / block, block, len).end.min(r.end);
        }
        let mut hi = r.end;
        while hi > lo && cached((hi - 1) / block) {
            hi = block_span((hi - 1) / block, block, len).start.max(lo);
        }
        let head = (lo > r.start)
            .then(|| cache.range(at.id, block, len, &(r.start..lo)))
            .flatten();
        let tail = (hi < r.end && hi > lo)
            .then(|| cache.range(at.id, block, len, &(hi..r.end)))
            .flatten();
        // a block evicted between the look and the read: its bytes are asked for
        let lo = if head.is_some() { lo } else { r.start };
        let hi = if tail.is_some() { hi } else { r.end };
        (head, lo..hi, tail)
    }

    /// What brings block `k` of this file, cut as `at`.
    pub(super) fn block_flight(&self, at: Blocks, k: u64) -> FlightKey {
        let r = block_span(k, at.block, self.len);
        (at.id, r.start, r.end)
    }

    /// Starts a request for each run of consecutive `missing` blocks (sorted, cut as `at`),
    /// each run up to `max_run` bytes (one block at least), and records its flights in `air`;
    /// the new flights go to `started`, which the caller holds until somebody waits for them.
    /// `spec` says which blocks are speculation's. Returns the requests and the bytes asked
    /// for.
    pub(super) fn start_runs(
        &self,
        at: Blocks,
        missing: &[u64],
        max_run: u64,
        air: &mut InAir,
        started: &mut Vec<Flight>,
        spec: Spec,
    ) -> (u64, u64) {
        let store = &self.store;
        let (id, len, block) = (at.id, self.len, at.block);
        let most = saturating_usize((max_run / block).max(1));
        let runs = missing
            .chunk_by(|a, b| *b == a + 1)
            .flat_map(|run| run.chunks(most));
        let (mut requests, mut bytes) = (0, 0);
        for run in runs {
            let (first, last) = (run[0], run[run.len() - 1]);
            let r = block_span(first, block, len).start..block_span(last, block, len).end;
            if r.is_empty() {
                continue;
            }
            requests += 1;
            bytes += r.end - r.start;
            let serial = air.serial();
            let keys: Vec<FlightKey> = (first..=last).map(|k| self.block_flight(at, k)).collect();
            // weak: a flight that waits to be run (a prefetch in its spawner's queue) does not
            // keep the store alive; it holds the store only while its request is in the air
            let (inner, t, landed) = (Arc::downgrade(store), self.target.clone(), keys.clone());
            let whole = flight(async move {
                let inner = inner.upgrade().ok_or(Missed::Absent)?;
                let got = inner.fetch(&t, r).await;
                if let Ok(b) = &got {
                    for k in first..=last {
                        if let Some(at) = cut(b, k, first, block) {
                            inner.blocks.insert_cut_as(id, k, b, at, spec.ahead(k));
                        }
                    }
                }
                inner.flights.landed(serial, landed.into_iter());
                got.map_err(|e| Missed::Failed(Arc::new(e)))
            });
            for (k, key) in (first..=last).zip(keys) {
                let whole = whole.clone();
                let part = flight(async move {
                    let b = whole.await?;
                    cut(&b, k, first, block)
                        .map(|at| b.slice(at))
                        .ok_or(Missed::Absent)
                });
                air.insert(key, serial, &part);
                started.push(part);
            }
        }
        (requests, bytes)
    }

    /// The blocks holding each of `ranges` (each cached, or being fetched), for reads that
    /// fetch whole blocks: blocks neither cached nor on their way get a request, runs of
    /// consecutive ones sharing one. `None` for a range whose blocks left the cache in the
    /// meantime, and for every range without a block cache.
    ///
    /// The requests are sent when their flights are awaited, by whoever awaits them first. A
    /// run of blocks is one request up to [`MAX_RUN_BYTES`]; for a metadata read (`why`), a
    /// longer run is spread over parallel requests ([`spread_run`]), for any other read cut
    /// into requests of `MAX_RUN_BYTES`.
    pub(super) fn blocks_of(
        &self,
        at: Blocks,
        ranges: &[Range<u64>],
        why: Access,
    ) -> Vec<Option<Vec<Part>>> {
        self.blocks_started(at, ranges, why, Spec::Read).0
    }

    /// [`blocks_of`](Self::blocks_of) for a read or for speculation (`spec`), and the
    /// requests it started.
    pub(super) fn blocks_started(
        &self,
        at: Blocks,
        ranges: &[Range<u64>],
        why: Access,
        spec: Spec,
    ) -> (Vec<Option<Vec<Part>>>, u64) {
        let store = &self.store;
        if self.profile.get().is_none() {
            self.note_early(at, ranges);
        }
        if !store.blocks.enabled() {
            return (vec![None; ranges.len()], 0);
        }
        let (id, len, block) = (at.id, self.len, at.block);
        let span = |r: &Range<u64>| r.start / block..=(r.end.min(len) - 1) / block;
        let live = |r: &&Range<u64>| r.start < r.end && r.start < len;
        // every block cached (the hits of headers and tile tables read again): no lock taken,
        // the reads of every other file go on
        let cached: Option<Vec<_>> = ranges
            .iter()
            .map(|r| {
                if !live(&r) {
                    return Some(Some(Vec::new()));
                }
                span(r)
                    .map(|b| store.blocks.get(id, b).map(Ok))
                    .collect::<Option<Vec<_>>>()
                    .map(Some)
            })
            .collect();
        if let Some(all) = cached {
            return (all, 0);
        }
        // the new flights, kept here until the reads below hold them: the table does not
        let mut started: Vec<Flight> = Vec::new();
        let mut air = store.flights.table();
        let mut missing: Vec<u64> = ranges
            .iter()
            .filter(live)
            .flat_map(span)
            .filter(|&b| {
                store.blocks.peek(id, b).is_none() && air.get(&self.block_flight(at, b)).is_none()
            })
            .collect();
        missing.sort_unstable();
        missing.dedup();
        let mut requests = 0;
        if why == Access::Metadata {
            // each run of consecutive blocks spread as its length says
            let slots = store.limiter.slots_of_one();
            for run in missing.chunk_by(|a, b| *b == a + 1) {
                let bytes = wide(run.len()).saturating_mul(block);
                let max_run = spread_run(bytes, block, slots);
                requests += self
                    .start_runs(at, run, max_run, &mut air, &mut started, spec)
                    .0;
            }
        } else {
            // runs of consecutive blocks, each up to MAX_RUN_BYTES (one block at least)
            requests += self
                .start_runs(at, &missing, MAX_RUN_BYTES, &mut air, &mut started, spec)
                .0;
        }
        let out = ranges
            .iter()
            .map(|r| {
                if !live(&r) {
                    return Some(Vec::new());
                }
                span(r)
                    .map(|b| match store.blocks.get(id, b) {
                        Some(v) => Some(Ok(v)),
                        None => air.get(&self.block_flight(at, b)).map(Err),
                    })
                    .collect()
            })
            .collect();
        drop(air);
        drop(started);
        (out, requests)
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    const KIB: u64 = 1 << 10;
    const MIB: u64 = 1 << 20;

    /// Block sizes: a power of two from 4 KiB to 64 MiB, others rounded up.
    #[rstest]
    #[case::zero(0, 4 << 10)]
    #[case::one(1, 4 << 10)]
    #[case::the_least(4 << 10, 4 << 10)]
    #[case::one_past_the_least((4 << 10) + 1, 8 << 10)]
    #[case::not_a_power(3 << 20, 4 << 20)]
    #[case::the_default(1 << 20, 1 << 20)]
    #[case::rounded_up_to_the_most((48 << 20) + 1, 64 << 20)]
    #[case::the_most(64 << 20, 64 << 20)]
    #[case::past_the_most((64 << 20) + 1, 64 << 20)]
    #[case::largest(u64::MAX, 64 << 20)]
    fn block_sizes(#[case] bytes: u64, #[case] block: u64) {
        let p = Policy::default().with_block_bytes(bytes);
        assert_eq!(block_size(&p), block);
    }

    /// The key of a version's blocks holds the block size: blocks of two sizes of one version
    /// never share a key, nor blocks of two versions.
    #[rstest]
    #[case::smallest_blocks(1, 4 << 10, 76)]
    #[case::largest_blocks(0, 64 << 20, 26)]
    #[case::default_blocks(3, 1 << 20, (3 << 6) | 20)]
    fn block_keys(#[case] id: u64, #[case] block: u64, #[case] key: u64) {
        assert_eq!(block_key(id, block), key);
    }

    #[test]
    fn block_keys_are_distinct_per_version_and_size() {
        let sizes: Vec<u64> = (12..=26).map(|s| 1u64 << s).collect();
        let mut keys = std::collections::HashSet::new();
        for id in 0..64u64 {
            for &b in &sizes {
                assert!(keys.insert(block_key(id, b)), "{id} {b}");
            }
        }
    }

    /// A block's weight in the cache: its bytes and 32 for its entry.
    #[rstest]
    #[case::empty(0, 32)]
    #[case::one_byte(1, 33)]
    #[case::a_block(1 << 20, (1 << 20) + 32)]
    fn block_weights(#[case] len: usize, #[case] weight: u64) {
        let block = Block {
            bytes: Bytes::from(vec![0; len]),
            ahead: None,
        };
        assert_eq!(BlockWeight.weight(&(0, 0), &block), weight);
    }

    /// A whole object from its cached blocks: all there with the object's length, or none.
    #[test]
    fn whole_objects_from_their_blocks() {
        let cache = BlockCache::new(1 << 20);
        let id = 7;
        let block = 4096u64;
        let whole = |len: u64| cache.range(id, block, len, &(0..len));
        let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let b = Bytes::from(data.clone());
        assert_eq!(whole(10_000), None, "nothing cached");
        cache.insert(id, 0, b.slice(0..4096));
        cache.insert(id, 2, b.slice(8192..10_000));
        assert_eq!(whole(10_000), None, "the middle block missing");
        cache.insert(id, 1, b.slice(4096..8192));
        assert_eq!(whole(10_000).as_deref(), Some(&data[..]));
        // another length than the blocks hold
        assert_eq!(whole(10_001), None);
        assert_eq!(whole(9_999), None);
        // a single block must hold the whole length
        cache.remove(id, 1);
        cache.remove(id, 2);
        assert_eq!(whole(4096).as_deref(), Some(&data[..4096]));
        assert_eq!(whole(4000), None);
        assert_eq!(whole(0).as_deref(), Some(&[][..]));
    }

    /// Any range of an object from its cached blocks: a slice of one block, a copy across
    /// blocks, nothing when a block is missing or the range is not one of the object.
    #[rstest]
    #[case::inside_one(100..200, true)]
    #[case::a_whole_block(4096..8192, true)]
    #[case::across_two(4000..4200, true)]
    #[case::across_all(1..9_999, true)]
    #[case::the_end(9_990..10_000, true)]
    #[case::empty(500..500, true)]
    #[case::empty_at_the_end(10_000..10_000, true)]
    #[case::past_the_end(9_990..10_001, false)]
    #[case::inverted(Range { start: 20, end: 10 }, false)]
    #[case::far(u64::MAX - 1..u64::MAX, false)]
    fn ranges_from_cached_blocks(#[case] r: Range<u64>, #[case] there: bool) {
        let cache = BlockCache::new(1 << 20);
        let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        for (k, part) in data.chunks(4096).enumerate() {
            cache.insert(7, k as u64, Bytes::copy_from_slice(part));
        }
        let got = cache.range(7, 4096, 10_000, &r);
        assert_eq!(got.is_some(), there);
        if let Some(b) = got {
            assert_eq!(&b[..], &data[r.start as usize..r.end as usize]);
        }
        // another version's blocks, and a block gone
        assert_eq!(cache.range(8, 4096, 10_000, &(0..1)), None);
        cache.remove(7, 1);
        let needs_it = r.start < r.end && r.start < 8192 && r.end > 4096;
        assert_eq!(
            cache.range(7, 4096, 10_000, &r).is_some(),
            there && !needs_it
        );
    }

    /// The last block of an object whose length sits in the top of the `u64` range ends at
    /// that length. `start + block` does not fit in a `u64` there.
    #[test]
    fn the_last_block_of_the_address_space_ends_at_the_object() {
        let block = 4096u64;
        let len = u64::MAX;
        let k = (len - 1) / block;
        let span = block_span(k, block, len);
        assert!(span.start.checked_add(block).is_none());
        assert_eq!(span, k * block..len);
        assert_eq!(span.end - span.start, block - 1);
        assert_eq!(block_span(5, block, 100_000), 5 * block..6 * block);
        assert_eq!(block_span(2, block, 10_000), 8192..10_000);
        assert_eq!(block_span(3, block, 10_000), 10_000..10_000);
    }

    /// A cached read of that last block returns its bytes. The same read used to panic while
    /// adding the block size to the start.
    #[test]
    fn the_last_cached_block_of_a_huge_object_is_readable() {
        let cache = BlockCache::new(1 << 20);
        let block = 4096u64;
        let len = u64::MAX;
        let last = (len - 1) / block;
        let prev = last - 1;
        let tail = (len - last * block) as usize;
        cache.insert(1, prev, Bytes::from(vec![1u8; block as usize]));
        cache.insert(1, last, Bytes::from(vec![2u8; tail]));
        let whole = cache
            .range(1, block, len, &(prev * block..len))
            .expect("both blocks");
        assert_eq!(whole.len(), block as usize + tail);
        assert!(whole[..block as usize].iter().all(|&b| b == 1));
        assert!(whole[block as usize..].iter().all(|&b| b == 2));
        let end = cache
            .range(1, block, len, &(len - 10..len))
            .expect("the tail");
        assert_eq!(end, Bytes::from(vec![2u8; 10]));
    }

    /// A range the cache does not hold is refused before anything is allocated for it,
    /// however long it is: the object's length comes from the server.
    #[test]
    fn a_huge_range_that_is_not_cached_allocates_nothing() {
        let cache = BlockCache::new(1 << 20);
        assert_eq!(cache.range(7, 4096, 1 << 62, &(0..1 << 62)), None);
        assert_eq!(cache.range(7, 4096, u64::MAX, &(5..u64::MAX)), None);
        // its first blocks cached, the rest not: the same
        cache.insert(7, 0, Bytes::from(vec![0u8; 4096]));
        cache.insert(7, 1, Bytes::from(vec![0u8; 4096]));
        assert_eq!(cache.range(7, 4096, 1 << 62, &(0..1 << 62)), None);
    }

    /// A block cut from a longer reply is a buffer of its own: the reply is not kept alive.
    /// A reply that is one block is kept as it is.
    #[test]
    fn blocks_own_their_bytes() {
        let cache = BlockCache::new(1 << 20);
        let reply = Bytes::from(vec![7u8; 8192]);
        cache.insert_cut(1, 0, &reply, 0..4096);
        cache.insert_cut(1, 1, &reply, 4096..8192);
        cache.insert_cut(1, 2, &reply, 0..8192);
        cache.insert_cut(1, 3, &reply, 8000..9000);
        let (a, b, whole) = (
            cache.peek(1, 0).unwrap(),
            cache.peek(1, 1).unwrap(),
            cache.peek(1, 2).unwrap(),
        );
        assert_eq!((a.len(), b.len()), (4096, 4096));
        let inside = |p: &Bytes| reply.as_ptr_range().contains(&p.as_ptr());
        assert!(!inside(&a) && !inside(&b), "copies");
        assert!(inside(&whole), "the reply itself");
        assert!(cache.peek(1, 3).is_none(), "not a range of the reply");
    }

    /// Readahead chunks are keyed apart from blocks of the same size, from the blocks of every
    /// other size, and from the flights of exact bytes (63); they take half the budget at most,
    /// `CHUNK_BYTES` at most, and fill their part only.
    #[test]
    fn chunks_have_keys_and_a_budget_of_their_own() {
        let mut keys = std::collections::HashSet::new();
        for id in [0u64, 1, 7, 1 << 40] {
            for log in 12..=26u32 {
                let size = 1u64 << log;
                assert!(keys.insert(block_key(id, size)));
                assert!(keys.insert(chunk_key(id, size)));
                assert_ne!(chunk_key(id, size) & 63, 63);
            }
        }
        for (bytes, chunks) in [(1 << 30, CHUNK_BYTES), (8 * MIB, 4 * MIB), (1, 0), (0, 0)] {
            let c = BlockCache::new(bytes);
            assert_eq!(c.chunk_usage().1, chunks, "{bytes}");
            assert_eq!(c.usage().1, bytes, "one budget for both");
        }
        let cache = BlockCache::new(256 * KIB);
        let (block, chunk) = (block_key(3, 4096), chunk_key(3, 4096));
        for k in 0..100u64 {
            cache.insert(chunk, k, Bytes::from(vec![1u8; 4096]));
        }
        cache.insert(block, 0, Bytes::from(vec![2u8; 4096]));
        let (used, budget) = cache.chunk_usage();
        assert!(used <= budget && budget == 128 * KIB, "{used} {budget}");
        assert_eq!(cache.peek(block, 0).as_deref(), Some(&[2u8; 4096][..]));
        let held: Vec<u64> = (0..100)
            .filter(|&k| cache.peek(chunk, k).is_some())
            .collect();
        assert!(!held.is_empty() && held.len() <= 31, "{held:?}");
        let r = held[0] * 4096..held[0] * 4096 + 5;
        assert!(cache.range(chunk, 4096, 100 * 4096, &r).is_some());
        assert!(cache.range(block, 4096, 100 * 4096, &r).is_none() || held[0] == 0);
        cache.clear();
        assert_eq!(cache.usage(), (0, 256 * KIB, 0));
    }

    /// Blocks and readahead chunks together stay within the one budget: both parts filled
    /// past it hold the budget at most, and their sizes add up to it (blocks given the whole
    /// budget would hold a GiB and 128 MiB by default).
    #[rstest]
    #[case::small(8 * MIB)]
    #[case::chunks_capped(512 * MIB)]
    #[case::the_default(if usize::BITS < 64 { 128 * MIB } else { 1 << 30 })]
    fn blocks_and_chunks_share_one_budget(#[case] bytes: u64) {
        let cache = BlockCache::new(bytes);
        let parts: u64 = [&cache.cache, &cache.chunks]
            .into_iter()
            .flatten()
            .map(|c| c.capacity())
            .sum();
        assert_eq!(parts, bytes, "the parts' sizes");
        // one buffer, shared: the weights count its length every time
        let block = 1 << 20;
        let b = Bytes::from(vec![0u8; block as usize]);
        let (blocks, chunks) = (block_key(1, block), chunk_key(1, block));
        for k in 0..2 * bytes / block {
            cache.insert(blocks, k, b.clone());
            cache.insert(chunks, k, b.clone());
        }
        let (used, budget, _) = cache.usage();
        assert_eq!(budget, bytes);
        assert!(used <= bytes, "{used} bytes held of {bytes}");
        assert!(
            cache.chunk_usage().0 > 0 && used > cache.chunk_usage().0,
            "both parts hold some"
        );
    }

    /// The budget holds: the bytes held stay within it, whatever is put in.
    #[test]
    fn the_budget_holds() {
        let cache = BlockCache::new(64 << 10);
        for k in 0..200u64 {
            cache.insert(1, k, Bytes::from(vec![0u8; 4096]));
            let (used, budget, _) = cache.usage();
            assert!(used <= budget + 4096 + 32, "{used} of {budget}");
        }
        let (used, budget, blocks) = cache.usage();
        assert!(used <= budget && blocks <= 16, "{used} {blocks}");
        cache.clear();
        assert_eq!(cache.usage(), (0, 64 << 10, 0));
        // no budget: no cache
        let off = BlockCache::new(0);
        off.insert(1, 0, Bytes::from_static(b"x"));
        assert!(!off.enabled() && off.peek(1, 0).is_none());
        assert_eq!(off.usage(), (0, 0, 0));
    }

    #[test]
    fn prefetches_are_bounded_and_split() {
        // ranges claiming far more than the object, one block each counted once
        let b = uncached_blocks(&[0..1 << 62, 5..15, MIB..MIB + 3], 1 << 50, MIB, |_| false);
        assert_eq!(b.len() as u64, MAX_PREFETCH_BYTES / MIB);
        assert_eq!(b, (0..64).collect::<Vec<_>>());
        // shared blocks once, cached ones skipped, past the end ignored
        let b = uncached_blocks(
            &[10..20, 20..25, 3 * MIB..5 * MIB, 100 * MIB..100 * MIB + 1],
            10 * MIB,
            MIB,
            |k| k == 4,
        );
        assert_eq!(b, [0, 3]);
        // runs of at most 8 blocks
        let blocks: Vec<u64> = (0..20).chain(30..31).collect();
        assert_eq!(runs_of(&blocks, 8), [(0, 8), (8, 16), (16, 20), (30, 31)]);
    }

    #[rstest]
    #[case::none(&[], 8, &[])]
    #[case::one(&[5], 8, &[(5, 6)])]
    #[case::split_at_the_cap(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 30], 8, &[(0, 8), (8, 16), (16, 20), (30, 31)])]
    #[case::cap_of_one(&[0, 1, 2], 1, &[(0, 1), (1, 2), (2, 3)])]
    #[case::cap_of_zero(&[0, 1, 2], 0, &[(0, 1), (1, 2), (2, 3)])]
    #[case::holes(&[1, 3, 5], 8, &[(1, 2), (3, 4), (5, 6)])]
    #[case::unbounded(&[0, 1, 2, 3], u64::MAX, &[(0, 4)])]
    #[case::exactly_the_cap(&[7, 8, 9], 3, &[(7, 10)])]
    #[case::last_block_of_the_space(&[u64::MAX - 2, u64::MAX - 1], 8, &[(u64::MAX - 2, u64::MAX)])]
    fn block_runs(#[case] blocks: &[u64], #[case] max: u64, #[case] runs: &[(u64, u64)]) {
        assert_eq!(runs_of(blocks, max), runs);
    }

    /// A range of `len` bytes at `offset`, clipped where its end would pass `u64`.
    fn at(offset: u64, len: u64) -> Range<u64> {
        offset..offset.saturating_add(len)
    }

    /// The blocks to prefetch for ranges: in order, each once, those inside the object, not
    /// cached, at most 64 MiB of blocks looked at.
    #[rstest]
    #[case::far_more_than_the_object(&[at(0, 1 << 62), at(5, 10), at(MIB, 3)], 1 << 50, MIB, None, (0..64).collect())]
    #[case::shared_cached_past_the_end(&[at(10, 10), at(20, 5), at(3 * MIB, 2 * MIB), at(100 * MIB, 1)], 10 * MIB, MIB, Some(4), vec![0, 3])]
    #[case::empty_object(&[at(0, 10)], 0, MIB, None, vec![])]
    #[case::empty_ranges(&[at(5, 0), at(MIB, 0)], 10 * MIB, MIB, None, vec![])]
    #[case::at_the_end(&[at(10 * MIB, 5)], 10 * MIB, MIB, None, vec![])]
    #[case::last_byte_to_infinity(&[at(10 * MIB - 1, u64::MAX)], 10 * MIB, MIB, None, vec![9])]
    #[case::offset_and_length_overflow(&[at(u64::MAX, u64::MAX)], u64::MAX, MIB, None, vec![])]
    #[case::block_larger_than_the_object(&[at(0, 1), at(99, 1)], 100, MIB, None, vec![0])]
    #[case::unsorted_overlapping(&[at(5 * MIB, 1), at(0, 1), at(5 * MIB + 10, 2 * MIB)], 100 * MIB, MIB, None, vec![0, 5, 6, 7])]
    #[case::block_boundary(&[at(MIB - 1, 2)], 10 * MIB, MIB, None, vec![0, 1])]
    #[case::ends_on_a_boundary(&[at(0, MIB)], 10 * MIB, MIB, None, vec![0])]
    #[case::largest_blocks(&[at(0, 1), at(200 * MIB, 1)], 1 << 30, 64 * MIB, None, vec![0])]
    #[case::smallest_blocks(&[at(0, 4 * KIB * 20_000)], 1 << 30, 4 * KIB, None, (0..16_384).collect())]
    // a range that ends before it starts holds nothing
    #[case::inverted(&[Range { start: MIB, end: 10 }], 10 * MIB, MIB, None, vec![])]
    fn uncached_blocks_of_ranges(
        #[case] ranges: &[Range<u64>],
        #[case] len: u64,
        #[case] block: u64,
        #[case] cached: Option<u64>,
        #[case] want: Vec<u64>,
    ) {
        assert_eq!(
            uncached_blocks(ranges, len, block, |k| Some(k) == cached),
            want
        );
    }

    /// Cached blocks count among the blocks looked at: a prefetch of every other block cached
    /// fetches half of 64 MiB's worth.
    #[test]
    fn cached_blocks_count_towards_the_prefetch_cap() {
        let b = uncached_blocks(&[0..100 * MIB], 1 << 30, MIB, |k| k % 2 == 0);
        assert_eq!(b, (0..64).filter(|k| k % 2 == 1).collect::<Vec<u64>>());
        assert!(uncached_blocks(&[0..100 * MIB], 1 << 30, MIB, |_| true).is_empty());
    }

    /// The bytes of a block inside the reply of its run: the last one may be short, and a
    /// block past the reply has none.
    #[rstest]
    #[case::first(5, Some(0..4096))]
    #[case::second(6, Some(4096..8192))]
    #[case::short_last(7, Some(8192..9000))]
    #[case::past_the_reply(8, None)]
    fn blocks_are_cut_from_their_run(#[case] k: u64, #[case] at: Option<Range<usize>>) {
        let reply = Bytes::from(vec![0u8; 9000]);
        assert_eq!(cut(&reply, k, 5, 4096), at);
        assert_eq!(cut(&Bytes::new(), 5, 5, 4096), None);
    }
}
