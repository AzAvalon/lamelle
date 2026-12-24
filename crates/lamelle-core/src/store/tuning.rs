//! The store's numbers: what the benchmarks measured, and what the settings say. Those that are
//! not settings are not exposed: a benchmark that must switch one asks for it in `Tuning`.

use super::options::StoreOptions;
use crate::core::size::ByteSize;

/// The numbers of one store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StoreTuning {
    /// With the disk tier: small objects fetched whole onto disk when opened.
    pub whole: WholePrefetch,
    /// With the disk tier: the least readahead chunk and lookahead (2 MiB and 8 MiB). Chunks
    /// prefetched that leave memory before use are read from disk instead of being fetched
    /// again, so the small chunks a format needs without the disk tier only multiply requests.
    pub disk_chunk_bytes: u64,
    pub disk_ahead_bytes: u64,
}

/// Small objects fetched whole onto disk in the background as soon as they are opened, in
/// parallel chunks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WholePrefetch {
    /// Largest object fetched whole (`DiskCache::whole_object_bytes`, within its budget; 0 never).
    pub max_object_bytes: u64,
    /// Size of one request (2 MiB): reads of bytes being prefetched wait for their chunk, so
    /// chunks stay small enough to arrive about as fast as a read of its own would.
    pub chunk_bytes: u64,
    /// Requests in flight per object (8).
    pub parallel: usize,
}

impl StoreTuning {
    /// The numbers of a store with the settings `opts`.
    pub(crate) fn of(opts: &StoreOptions) -> StoreTuning {
        // an object that does not fit the disk's budget would be evicted as it comes
        let whole = opts
            .disk_cache
            .as_ref()
            .map(|d| d.whole_object_bytes.min(d.max_bytes));
        StoreTuning {
            whole: WholePrefetch {
                max_object_bytes: whole.unwrap_or(ByteSize::ZERO).as_bytes(),
                chunk_bytes: 2 << 20,
                parallel: 8,
            },
            disk_chunk_bytes: 2 << 20,
            disk_ahead_bytes: 8 << 20,
        }
    }
}
