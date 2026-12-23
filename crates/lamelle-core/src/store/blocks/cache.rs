//! The block cache of a store.

use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

use bytes::Bytes;
use quick_cache::{Weighter, sync::Cache};

use super::{CHUNK_BYTES, CHUNKS, block_span};
use crate::{
    core::cursor::{saturating_usize, wide},
    store::stats::Meter,
};

/// The cache of blocks of one store: (block key of a version, block) -> its bytes, within one
/// byte budget. Every block owns its bytes: a block cut from a longer reply is copied, so that
/// the budget counts the memory held and a block never keeps a whole reply alive.
///
/// The readahead chunks of files that read exact ranges (keys of [`chunk_key`]) take a part of
/// the budget of their own, [`CHUNK_BYTES`] at most: a scan's chunks, read once, never push
/// out the blocks of the other files (headers, tile tables), and a file read ahead holds no
/// more than 128 MiB. Blocks take the rest.
pub(in crate::store) struct BlockCache {
    pub(super) cache: Option<ByteCache>,
    pub(super) chunks: Option<ByteCache>,
    bytes: u64,
    /// Of these, those for readahead chunks.
    chunk_budget: u64,
    meter: Arc<Meter>,
}

type ByteCache = Cache<(u64, u64), Block, BlockWeight>;

#[derive(Clone)]
pub(super) struct Block {
    pub(super) bytes: Bytes,
    pub(super) ahead: Option<Arc<Speculated>>,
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
pub(super) struct Speculated {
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

/// A cache of `bytes` bytes, or none.
fn byte_cache(bytes: u64) -> Option<ByteCache> {
    // the estimated item count, for blocks of 256 KiB (fewer of larger ones fit)
    let items = saturating_usize((bytes >> 18).max(16));
    (bytes > 0).then(|| Cache::with_weighter(items, bytes, BlockWeight))
}

#[derive(Clone)]
pub(super) struct BlockWeight;

impl Weighter<(u64, u64), Block> for BlockWeight {
    fn weight(&self, _: &(u64, u64), v: &Block) -> u64 {
        wide(v.bytes.len()) + 32
    }
}

impl BlockCache {
    #[cfg(test)]
    pub(super) fn new(bytes: u64) -> BlockCache {
        Self::with_meter(bytes, Arc::default())
    }

    /// A cache of `bytes` bytes, readahead chunks of [`CHUNK_BYTES`] at most, half of it at
    /// most, included; 0 disables it.
    pub(in crate::store) fn with_meter(bytes: u64, meter: Arc<Meter>) -> BlockCache {
        let chunks = (bytes / 2).min(CHUNK_BYTES);
        BlockCache {
            cache: byte_cache(bytes - chunks),
            chunks: byte_cache(chunks),
            bytes,
            chunk_budget: chunks,
            meter,
        }
    }

    pub(in crate::store) fn enabled(&self) -> bool {
        self.cache.is_some()
    }

    /// The most bytes of readahead chunks kept.
    pub(in crate::store) fn chunk_budget(&self) -> u64 {
        self.chunk_budget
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
    pub(in crate::store) fn get(&self, id: u64, k: u64) -> Option<Bytes> {
        Some(self.part(id)?.get(&(id, k))?.bytes)
    }

    /// Block `k` of the blocks `id`, not counted as used.
    pub(in crate::store) fn peek(&self, id: u64, k: u64) -> Option<Bytes> {
        Some(self.part(id)?.peek(&(id, k))?.bytes)
    }

    /// Keeps `bytes`, a buffer of its own, as block `k` of the blocks `id`.
    pub(in crate::store) fn insert(&self, id: u64, k: u64, bytes: Bytes) {
        self.insert_as(id, k, bytes, false);
    }

    pub(super) fn insert_as(&self, id: u64, k: u64, bytes: Bytes, ahead: bool) {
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
    pub(in crate::store) fn taken(&self, id: u64, k: u64) {
        if let Some(b) = self.part(id).and_then(|c| c.peek(&(id, k))) {
            b.taken();
        }
    }

    /// Keeps the bytes `at` of `reply` as block `k` of the blocks `id`: the reply itself when
    /// they are all of it, a copy otherwise.
    pub(in crate::store) fn insert_cut(&self, id: u64, k: u64, reply: &Bytes, at: Range<usize>) {
        let Some(part) = reply.get(at.clone()) else {
            return;
        };
        let own = if at.start == 0 && at.end == reply.len() {
            reply.clone()
        } else {
            Bytes::copy_from_slice(part)
        };
        self.insert(id, k, own);
    }

    #[cfg(test)]
    pub(super) fn remove(&self, id: u64, k: u64) {
        if let Some(c) = self.part(id) {
            c.remove(&(id, k));
        }
    }

    /// Empties the cache.
    pub(in crate::store) fn clear(&self) {
        for c in [&self.cache, &self.chunks].into_iter().flatten() {
            c.clear();
        }
    }

    /// (bytes held, entries and their overhead included; the budget; blocks held), readahead
    /// chunks included.
    pub(in crate::store) fn usage(&self) -> (u64, u64, u64) {
        let (mut used, mut held) = (0, 0);
        for c in [&self.cache, &self.chunks].into_iter().flatten() {
            used += c.weight();
            held += wide(c.len());
        }
        (used, if self.enabled() { self.bytes } else { 0 }, held)
    }

    /// (bytes held, the budget) of the readahead chunks' part.
    #[cfg(test)]
    pub(in crate::store) fn chunk_usage(&self) -> (u64, u64) {
        self.chunks
            .as_ref()
            .map_or((0, 0), |c| (c.weight(), c.capacity()))
    }

    /// The bytes of `r` of an object of `len` bytes from its blocks `id` of `block` bytes, when
    /// every block holding them is cached with the length that block has in such an object:
    /// a slice of the block when they are in one, a copy otherwise. A read takes them: the
    /// blocks speculation brought are marked used.
    pub(in crate::store) fn range(
        &self,
        id: u64,
        block: u64,
        len: u64,
        r: &Range<u64>,
    ) -> Option<Bytes> {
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
