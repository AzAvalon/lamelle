//! The store's numbers that are not settings: what the benchmarks measured. Not exposed: a
//! benchmark that must switch one asks for it in `Tuning`.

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
    /// Largest object fetched whole (64 MiB; 0 never).
    pub max_object_bytes: u64,
    /// Size of one request (2 MiB): reads of bytes being prefetched wait for their chunk, so
    /// chunks stay small enough to arrive about as fast as a read of its own would.
    pub chunk_bytes: u64,
    /// Requests in flight per object (8).
    pub parallel: usize,
}

impl Default for StoreTuning {
    /// The whole-object prefetch and the disk cache's smallest readahead.
    fn default() -> StoreTuning {
        StoreTuning {
            whole: WholePrefetch {
                max_object_bytes: max_whole_bytes(),
                chunk_bytes: 2 << 20,
                parallel: 8,
            },
            disk_chunk_bytes: 2 << 20,
            disk_ahead_bytes: 8 << 20,
        }
    }
}

/// The largest object fetched whole: 64 MiB.
#[cfg(not(test))]
const fn max_whole_bytes() -> u64 {
    64 << 20
}

/// The largest object fetched whole: 64 MiB, or 0 for the stores made inside
/// [`without_whole_prefetch`].
#[cfg(test)]
fn max_whole_bytes() -> u64 {
    if WHOLE_OFF.get() { 0 } else { 64 << 20 }
}

#[cfg(test)]
thread_local! {
    /// For the tests: the stores made on this thread fetch no object whole.
    static WHOLE_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// For the tests: runs `f`, the stores it makes (on this thread) without the whole-object
/// prefetch: they fetch only the bytes the
/// reads ask for.
#[cfg(test)]
pub(crate) fn without_whole_prefetch<T>(f: impl FnOnce() -> T) -> T {
    /// Puts the setting back, a panic too.
    struct Back(bool);
    impl Drop for Back {
        fn drop(&mut self) {
            WHOLE_OFF.set(self.0);
        }
    }
    let _back = Back(WHOLE_OFF.replace(true));
    f()
}
