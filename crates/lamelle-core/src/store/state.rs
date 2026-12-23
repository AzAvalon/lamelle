//! One store: what every back-end of an engine shares. Its block cache, its flights, its
//! request slots, the versions it has seen and the fetch policy of each format.

use std::sync::{Arc, OnceLock, Weak};

use super::{
    backend::{Backend, Remote},
    blocks::BlockCache,
    dir::RemoteDir,
    disk::DiskTier,
    flights::Flights,
    limiter::Limiter,
    options::StoreOptions,
    policy::{MERGE_GAP, PolicyTable},
    stats::{Meter, StoreStats},
    sync::Semaphore,
    trace::{Session, TraceFiles, Traces},
    tuning::StoreTuning,
    version::Versions,
};
use crate::core::{error::Result, io::Dir, limits::Limits, task::Spawn};

/// The remote state of one engine. Two stores share nothing.
#[derive(Clone)]
pub struct Store {
    inner: Arc<Inner>,
}

pub(super) struct Inner {
    /// The memory tier: blocks, one byte budget.
    pub(super) blocks: BlockCache,
    /// Fetches in the air, shared by the reads that wait for the same bytes.
    pub(super) flights: Flights,
    /// Request slots, and the merging of the requests that wait for one.
    pub(super) limiter: Limiter,
    pub(super) policy: PolicyTable,
    pub(super) versions: Versions,
    pub(super) limits: Limits,
    /// Reads ahead of sequential reads.
    pub(super) readahead: u64,
    /// What the opens of slides read, for the next opens.
    pub(super) traces: OnceLock<Arc<Traces>>,
    /// The disk tier, when the store adapter made one.
    pub(super) disk: OnceLock<Arc<dyn DiskTier>>,
    pub(super) tuning: StoreTuning,
    /// Starts the fetches nobody waits for.
    pub(super) spawner: Arc<dyn Spawn>,
}

impl Store {
    /// A store with the settings `opts`, reading within `limits`. `spawner` runs the fetches
    /// that nobody waits for (bytes a read announced it will need).
    pub fn new(opts: StoreOptions, limits: Limits, spawner: Arc<dyn Spawn>) -> Result<Store> {
        opts.check()?;
        let limiter = Limiter::new(opts.max_requests, opts.max_requests_per_backend, MERGE_GAP);
        Ok(Store {
            inner: Arc::new(Inner {
                blocks: BlockCache::with_meter(
                    opts.block_cache_bytes.as_bytes(),
                    Arc::clone(limiter.meter()),
                ),
                flights: Flights::new(),
                limiter,
                // the rows of the formats whose fetches change with the disk tier
                policy: PolicyTable::new(
                    opts.disk_cache.is_some(),
                    opts.max_block_bytes.as_bytes(),
                ),
                versions: Versions::new(),
                limits,
                readahead: opts.readahead.as_bytes(),
                traces: OnceLock::new(),
                disk: OnceLock::new(),
                tuning: StoreTuning::of(&opts),
                spawner,
            }),
        })
    }

    /// A place on one back-end: the objects under `prefix` ("" for all of it). Its blobs
    /// share this store's caches, flights and request slots.
    pub fn dir(&self, backend: Arc<dyn Backend>, prefix: &str) -> Arc<dyn Dir> {
        self.remote_dir(Remote::Handed(backend), prefix)
    }

    /// [`Store::dir`] of a back-end of either kind.
    pub(super) fn remote_dir(&self, backend: Remote, prefix: &str) -> Arc<dyn Dir> {
        Arc::new(RemoteDir::new(self.inner.clone(), backend, prefix))
    }

    /// A place on one back-end for the open of one slide at `location`: what the open reads
    /// is traced, and the trace of the last open of the slide replayed. `backend` names the
    /// back-end in the traces (`scheme://bucket`). The caller ends the session with
    /// [`Session::finish`] once the open is over.
    pub(crate) fn traced_dir(
        &self,
        backend: Remote,
        name: &str,
        prefix: &str,
        location: &str,
    ) -> (Arc<dyn Dir>, Arc<Session>) {
        let session = Arc::new(Session::new(self.traces(), name, location));
        let dir = RemoteDir::new(self.inner.clone(), backend, prefix)
            .named(name)
            .traced(Arc::clone(&session));
        (Arc::new(dir), session)
    }

    /// The store's traces, kept in memory only unless `set_trace_files` came first.
    fn traces(&self) -> Arc<Traces> {
        Arc::clone(
            self.inner
                .traces
                .get_or_init(|| Arc::new(Traces::new(None))),
        )
    }

    /// Keeps the traces in `files` too (the store adapter's directory), when no trace was
    /// made yet.
    pub(crate) fn set_trace_files(&self, files: Arc<dyn TraceFiles>) {
        let _ = self.inner.traces.set(Arc::new(Traces::new(Some(files))));
    }

    /// Keeps the bytes fetched on `disk` too (the store adapter's disk tier), for the objects
    /// opened from now on.
    pub(crate) fn set_disk(&self, disk: Arc<dyn DiskTier>) {
        let _ = self.inner.disk.set(disk);
    }

    /// The requests sent so far, their timing and sizes, what the reads made of their bytes,
    /// and what the block cache holds.
    pub fn stats(&self) -> StoreStats {
        let (requests, bytes_requested, merged) = self.inner.limiter.counts();
        let (block_cache_bytes, block_cache_budget, blocks) = self.inner.blocks.usage();
        let disk = self.inner.disk.get().map(|d| d.stats()).unwrap_or_default();
        let mut s = StoreStats {
            requests,
            bytes_requested,
            merged,
            block_cache_bytes,
            block_cache_budget,
            blocks,
            hedges: self.inner.limiter.hedges(),
            prefetches: self.inner.limiter.prefetches(),
            disk_hits: disk.hits,
            disk_hit_bytes: disk.hit_bytes,
            disk_bytes: disk.bytes,
            disk_skipped_bytes: disk.skipped,
            ..StoreStats::default()
        };
        self.inner.limiter.meter().fill(&mut s);
        s
    }

    /// The store's meter, for the adapter's clients (their HTTP attempts).
    pub(super) fn meter(&self) -> &Arc<Meter> {
        self.inner.limiter.meter()
    }

    /// Empties the memory caches of object bytes.
    pub fn clear(&self) {
        self.inner.blocks.clear();
    }

    /// The store, held weakly: what a request's task keeps.
    pub(super) fn downgrade(&self) -> Weak<Inner> {
        Arc::downgrade(&self.inner)
    }

    /// The request slots of `backend`, when back-ends have a cap of their own.
    pub(super) fn backend_slots(&self, backend: &Remote) -> Option<Arc<Semaphore>> {
        self.inner.limiter.backend_slots(backend)
    }

    #[cfg(test)]
    pub(super) fn inner(&self) -> &Arc<Inner> {
        &self.inner
    }
}
