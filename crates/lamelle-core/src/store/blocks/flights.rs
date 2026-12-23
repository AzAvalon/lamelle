//! The blocks of a file that a read needs: cached, on their way, or asked for in requests of
//! consecutive blocks.

use std::{ops::Range, sync::Arc};

use bytes::Bytes;
use futures_util::future::FutureExt;

use super::{Blocks, block_span};
use crate::{
    core::{
        cursor::{saturating_usize, wide},
        io::{Access, BoxFut},
    },
    store::{
        blob::RemoteBlob,
        flights::{Flight, FlightKey, InAir, Missed, Part, flight},
        request::{SPREAD_PIECE_BYTES, SPREAD_REQUESTS},
    },
};

/// Most bytes in one request of blocks.
pub(in crate::store) const MAX_RUN_BYTES: u64 = 8 << 20;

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

/// A speculative run may include the current read's own blocks (`first..=last`).
#[derive(Clone, Copy, Debug)]
pub(in crate::store) enum Spec {
    Read,
    Ahead { first: u64, last: u64 },
}

impl Spec {
    pub(in crate::store) const AHEAD: Spec = Spec::Ahead { first: 1, last: 0 };

    fn ahead(self, k: u64) -> bool {
        match self {
            Spec::Read => false,
            Spec::Ahead { first, last } => !(first..=last).contains(&k),
        }
    }
}

impl RemoteBlob {
    /// How this file is cut into blocks now (as its format says, once known).
    pub(in crate::store) fn blocks(&self) -> Blocks {
        Blocks::of(self.id, &self.policy())
    }

    /// The size of this file's blocks now.
    #[cfg(test)]
    pub(in crate::store) fn block(&self) -> u64 {
        self.blocks().block
    }

    /// The id of this file's blocks in the block cache now.
    #[cfg(test)]
    pub(in crate::store) fn block_id(&self) -> u64 {
        self.blocks().id
    }

    /// Every block of `r` (not empty, within the file), cut as `at`, is cached or on its way:
    /// a read of `r` joins them and asks for nothing more. Stops at the first block that is
    /// neither.
    pub(in crate::store) fn held_or_flying(&self, at: Blocks, r: &Range<u64>) -> bool {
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
    pub(in crate::store) fn cached_ends(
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
    pub(in crate::store) fn block_flight(&self, at: Blocks, k: u64) -> FlightKey {
        let r = block_span(k, at.block, self.len);
        (at.id, r.start, r.end)
    }

    /// Starts a request for each run of consecutive `missing` blocks (sorted, cut as `at`),
    /// each run up to `max_run` bytes (one block at least), and records its flights in `air`;
    /// the new flights go to `started`, which the caller holds until somebody waits for them.
    /// `spec` says which blocks are speculation's. Returns the requests and the bytes asked
    /// for.
    pub(in crate::store) fn start_runs(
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
            let run: BoxFut<'static, Result<Arc<[Bytes]>, Missed>> = Box::pin(async move {
                let inner = inner.upgrade().ok_or(Missed::Absent)?;
                let got = inner.fetch_blocks(&t, r, saturating_usize(block)).await;
                if let Ok(blocks) = &got {
                    for (k, b) in (first..=last).zip(blocks) {
                        inner.blocks.insert_as(id, k, b.clone(), spec.ahead(k));
                    }
                }
                inner.flights.landed(serial, landed.into_iter());
                got.map(Arc::from).map_err(|e| Missed::Failed(Arc::new(e)))
            });
            let run = run.shared();
            for (i, key) in keys.into_iter().enumerate() {
                let run = run.clone();
                let part = flight(async move { run.await?.get(i).cloned().ok_or(Missed::Absent) });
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
    pub(in crate::store) fn blocks_of(
        &self,
        at: Blocks,
        ranges: &[Range<u64>],
        why: Access,
    ) -> Vec<Option<Vec<Part>>> {
        self.blocks_started(at, ranges, why, Spec::Read).0
    }

    /// [`blocks_of`](Self::blocks_of) for a read or for speculation (`spec`), and the
    /// requests it started.
    pub(in crate::store) fn blocks_started(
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
