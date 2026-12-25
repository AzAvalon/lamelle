//! What an open fetches before a read asks for it: a small object whole onto disk, and the
//! ranges a format's reader says it will need.

use std::{ops::Range, sync::Arc};

use futures_util::future::join_all;

use crate::{
    core::io::Access,
    store::{
        blob::RemoteBlob,
        blocks::{Spec, block_span, runs_of, uncached_blocks},
        flights::Flight,
        readahead::Prefetches,
        request::MAX_REQUEST_BYTES,
    },
};

impl RemoteBlob {
    /// With the disk tier, an object of `DiskCache::whole_object_bytes` at most is fetched whole
    /// onto disk in the background from byte `from` on, in parallel chunks: a small slide then
    /// reads from local disk after a few round trips, instead of paying the store's latency on
    /// every miss. Bytes already on disk or being fetched are skipped (the disk tier claims them);
    /// failures are left to the reads that need the bytes.
    pub(in crate::store) fn prefetch_whole(&self, from: u64) {
        use futures_util::StreamExt;

        let Some(disk) = self.target.disk.as_deref() else {
            return;
        };
        let (len, w) = (self.len, self.store.tuning.whole);
        if from >= len || len > w.max_object_bytes {
            return;
        }
        let chunk = w.chunk_bytes.max(4 << 10);
        // stepped in u64: a chunk of 4 GiB or more is no `usize` step on 32-bit targets; a
        // chunk on disk already is not read back (a reopen of an object on disk reads nothing)
        let chunks: Vec<Range<u64>> = (0..(len - from).div_ceil(chunk))
            .map(|k| from + k * chunk)
            .map(|a| a..(a + chunk).min(len))
            // this prefetch runs once, at open, as the header's bytes are written: a chunk whose
            // spans lock is busy here is kept (not lost for good); its turn fetches only what
            // is still missing then
            .filter(|c| disk.has(c) != Some(true))
            .collect();
        if chunks.is_empty() {
            return;
        }
        let t = self.target.clone();
        let inner = Arc::downgrade(&self.store);
        self.store.spawner.spawn(Box::pin(async move {
            futures_util::stream::iter(chunks)
                .map(|c| {
                    let (inner, t) = (inner.clone(), t.clone());
                    async move {
                        // the parts not on disk nor being fetched, nothing read back from disk
                        // (a reopen of an object on disk reads nothing back)
                        if let Some(inner) = inner.upgrade() {
                            let _ = inner.fetch_to_disk(&t, c).await;
                        }
                    }
                })
                .buffer_unordered(w.parallel.max(1))
                .for_each(|()| async {})
                .await;
        }));
    }

    /// The work that loads the blocks holding `ranges` into the block cache, in one batch of
    /// concurrent requests (neighbouring blocks share one); nobody waits for them. Blocks
    /// already cached are skipped, and at most 64 MiB of blocks are looked at: the ranges
    /// come from the file.
    #[must_use = "the work is not started"]
    pub(in crate::store) fn prefetch(&self, ranges: &[Range<u64>]) -> Prefetches {
        if !self.store.blocks.enabled() {
            return Prefetches::new();
        }
        let at = self.blocks();
        let (id, block) = (at.id, at.block);
        let blocks = uncached_blocks(ranges, self.len, block, |k| {
            self.store.blocks.peek(id, k).is_some()
        });
        if blocks.is_empty() {
            return Prefetches::new();
        }
        let runs = runs_of(&blocks, (MAX_REQUEST_BYTES / block).max(1));
        let wanted: Vec<Range<u64>> = runs
            .iter()
            .map(|&(a, b)| {
                block_span(a, block, self.len).start
                    ..block_span(b.saturating_sub(1), block, self.len).end
            })
            .collect();
        let (parts, requests) = self.blocks_started(
            &self.target,
            at,
            &wanted,
            Access::Tiles,
            Spec::Ahead { but: &(0..0) },
        );
        self.store.limiter.count_prefetches(requests);
        let flights: Vec<Flight> = parts
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(Result::err)
            .collect();
        if flights.is_empty() {
            return Prefetches::new();
        }
        vec![Box::pin(async move {
            join_all(flights).await;
        })]
    }
}
