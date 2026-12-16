//! Counters of the requests a store sent, and what its block cache holds.

/// Requests sent by a store since it was built, all back-ends and objects together. Counters
/// only grow: the requests of a piece of work are the difference of two snapshots.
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
}
