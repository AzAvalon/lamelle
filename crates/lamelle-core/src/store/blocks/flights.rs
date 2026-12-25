//! The blocks of a file that a read needs: cached, on their way, or asked for in requests of
//! consecutive blocks.

use std::{ops::Range, sync::Arc};

use bytes::Bytes;
use futures_util::future::{FutureExt, join_all};

use super::{Blocks, block_span};
use crate::{
    core::{
        cursor::{saturating_usize, wide},
        io::{Access, BoxFut},
    },
    store::{
        blob::RemoteBlob,
        flights::{Flight, FlightKey, InAir, Lands, Missed, Part, flight, landing},
        limiter::Target,
        request::{MAX_REQUEST_BYTES, piece},
    },
};

/// The bytes of each request of a run of `bytes` bytes of blocks of `block` bytes that a
/// metadata read misses (a scan of a file's structures: a DICOM walk over its items). Up to
/// [`MAX_REQUEST_BYTES`], one request, as any run. Past it, the run is spread over parallel
/// requests ([`piece`]) of whole blocks.
pub(super) fn spread_run(bytes: u64, block: u64, slots: usize) -> u64 {
    if bytes <= MAX_REQUEST_BYTES {
        return MAX_REQUEST_BYTES;
    }
    let block = block.max(1);
    piece(bytes, slots).div_ceil(block).saturating_mul(block)
}

/// Whom the blocks of a run are for.
#[derive(Clone, Copy, Debug)]
pub(in crate::store) enum Spec<'a> {
    /// A read.
    Read,
    /// Speculation, `but` the blocks of the read that started it.
    Ahead { but: &'a Range<u64> },
}

/// The blocks that one request brings, `n` of them.
type Run = BoxFut<'static, Result<Arc<[Bytes]>, Missed>>;

/// The flight of each block of `run`.
fn parts_of(run: Run, n: usize) -> impl Iterator<Item = Flight> {
    let run = run.shared();
    (0..n).map(move |i| {
        let run = run.clone();
        flight(async move { run.await?.get(i).cloned().ok_or(Missed::Absent) })
    })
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

    /// The blocks (or readahead chunks) holding `r`, cut as `at`, when each is in memory or on its
    /// way: a read of `r` asks for nothing more. Stops at the first that is neither.
    pub(in crate::store) fn at_hand(&self, at: Blocks, r: &Range<u64>) -> Option<Vec<Part>> {
        let mut parts = Vec::new();
        let mut air = None;
        for k in at.holding(r) {
            if let Some(b) = self.store.blocks.get(at.id, k) {
                parts.push(Ok(b));
                continue;
            }
            let air = air.get_or_insert_with(|| self.store.flights.table());
            parts.push(Err(air.get(&self.block_flight(at, k))?));
        }
        Some(parts)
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
        if !self.store.blocks.enabled() || r.start >= r.end || r.end > self.len {
            return (None, r.clone(), None);
        }
        self.read_ends(at, r, self.uncached(at, r))
    }

    /// The part of `r` between the cached blocks at its start and those at its end.
    pub(super) fn uncached(&self, at: Blocks, r: &Range<u64>) -> Range<u64> {
        let (block, len) = (at.block, self.len);
        let cached = |k: u64| self.store.blocks.peek(at.id, k).is_some();
        let mut lo = r.start;
        while lo < r.end && cached(lo / block) {
            lo = block_span(lo / block, block, len).end.min(r.end);
        }
        let mut hi = r.end;
        while hi > lo && cached((hi - 1) / block) {
            hi = block_span((hi - 1) / block, block, len).start.max(lo);
        }
        lo..hi
    }

    /// The bytes of `r` before and after `left`, from the cached blocks, and what is left then: an
    /// end with a block evicted since it was looked for is asked for.
    pub(super) fn read_ends(
        &self,
        at: Blocks,
        r: &Range<u64>,
        left: Range<u64>,
    ) -> (Option<Bytes>, Range<u64>, Option<Bytes>) {
        let read = |end: Range<u64>| self.store.blocks.range(at.id, at.block, self.len, &end);
        let head = (left.start > r.start)
            .then(|| read(r.start..left.start))
            .flatten();
        let tail = (left.end < r.end && left.end > left.start)
            .then(|| read(left.end..r.end))
            .flatten();
        let start = if head.is_some() { left.start } else { r.start };
        let end = if tail.is_some() { left.end } else { r.end };
        (head, start..end, tail)
    }

    /// What brings block `k` of this file, cut as `at`.
    pub(in crate::store) fn block_flight(&self, at: Blocks, k: u64) -> FlightKey {
        let r = block_span(k, at.block, self.len);
        (at.id, r.start, r.end)
    }

    /// Starts a request to `target` for each run of consecutive `missing` blocks (sorted, cut as
    /// `at`), each run up to `max_run` bytes (one block at least), and records its flights in `air`;
    /// the new flights go to `started`, which the caller holds until somebody waits for them.
    /// `spec` says which blocks are speculation's. Returns the requests and the bytes asked
    /// for.
    #[allow(
        clippy::too_many_arguments,
        reason = "the table is locked by the caller"
    )]
    pub(in crate::store) fn start_runs(
        &self,
        target: &Target,
        at: Blocks,
        missing: &[u64],
        max_run: u64,
        air: &mut InAir,
        started: &mut Vec<Flight>,
        spec: Spec<'_>,
    ) -> (u64, u64) {
        let store = &self.store;
        let (id, len, block) = (at.id, self.len, at.block);
        let most = saturating_usize((max_run / block).max(1));
        let runs = missing
            .chunk_by(|a, b| *b == a + 1)
            .flat_map(|run| run.chunks(most));
        let own = match spec {
            Spec::Read => 0..u64::MAX,
            Spec::Ahead { but } => but.clone(),
        };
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
            let lands = Lands::default();
            let t = Target {
                lands: Some(lands.clone()),
                ..target.clone()
            };
            // weak: a flight that waits to be run (a prefetch in its spawner's queue) does not
            // keep the store alive; it holds the store only while its request is in the air
            let (inner, landed) = (Arc::downgrade(store), keys.clone());
            let own = own.clone();
            let run: Run = Box::pin(async move {
                let inner = inner.upgrade().ok_or(Missed::Absent)?;
                let got = inner.fetch_blocks(&t, r, saturating_usize(block)).await;
                if let Ok(blocks) = &got {
                    for (k, b) in (first..=last).zip(blocks) {
                        inner.blocks.insert_as(id, k, b.clone(), !own.contains(&k));
                    }
                }
                inner.flights.landed(serial, landed.into_iter());
                got.map(Arc::from).map_err(|e| Missed::Failed(Arc::new(e)))
            });
            let (inner, keep) = (Arc::downgrade(store), self.alive.keeper(&store.spawner));
            let again = keys.clone();
            let run = landing(run, lands, move |run| {
                keep(Box::pin(async move {
                    let parts: Vec<Flight> = parts_of(run, again.len()).collect();
                    if let Some(inner) = inner.upgrade() {
                        let mut air = inner.flights.table();
                        for (key, part) in again.iter().zip(&parts) {
                            air.again(*key, serial, part);
                        }
                    }
                    join_all(parts).await;
                    // late, it did not say so itself
                    if let Some(inner) = inner.upgrade() {
                        inner.flights.landed(serial, again.into_iter());
                    }
                }));
            });
            for (key, part) in keys.iter().zip(parts_of(run, keys.len())) {
                air.insert(*key, serial, &part);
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
    /// run of blocks is one request up to [`MAX_REQUEST_BYTES`]; for a metadata read (`why`), a
    /// longer run is spread over parallel requests ([`spread_run`]), for any other read cut
    /// into requests of `MAX_REQUEST_BYTES`.
    pub(in crate::store) fn blocks_of(
        &self,
        target: &Target,
        at: Blocks,
        ranges: &[Range<u64>],
        why: Access,
    ) -> Vec<Option<Vec<Part>>> {
        self.blocks_started(target, at, ranges, why, Spec::Read).0
    }

    /// [`blocks_of`](Self::blocks_of) for a read or for speculation (`spec`), and the
    /// requests it started.
    pub(in crate::store) fn blocks_started(
        &self,
        target: &Target,
        at: Blocks,
        ranges: &[Range<u64>],
        why: Access,
        spec: Spec<'_>,
    ) -> (Vec<Option<Vec<Part>>>, u64) {
        let store = &self.store;
        if self.profile.get().is_none() {
            self.note_early(at, ranges);
        }
        if !store.blocks.enabled() {
            return (vec![None; ranges.len()], 0);
        }
        let (id, len, block) = (at.id, self.len, at.block);
        // the blocks of a range, none for an empty one or past the end
        let span = |r: &Range<u64>| at.holding(&(r.start..r.end.min(len)));
        // every block cached (the hits of headers and tile tables read again): no lock taken,
        // the reads of every other file go on
        let cached: Option<Vec<_>> = ranges
            .iter()
            .map(|r| {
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
                    .start_runs(target, at, run, max_run, &mut air, &mut started, spec)
                    .0;
            }
        } else {
            // runs of consecutive blocks, each up to MAX_REQUEST_BYTES (one block at least)
            requests += self
                .start_runs(
                    target,
                    at,
                    &missing,
                    MAX_REQUEST_BYTES,
                    &mut air,
                    &mut started,
                    spec,
                )
                .0;
        }
        let out = ranges
            .iter()
            .map(|r| {
                span(r)
                    .map(|b| match store.blocks.get(id, b) {
                        Some(v) => Some(Ok(v)),
                        None => air.get(&self.block_flight(at, b)).map(Err),
                    })
                    .collect()
            })
            .collect();
        drop(air);
        if requests > 0 {
            let asked = missing.iter().map(|&b| block_span(b, block, len));
            store.limiter.changes().recorded(self.id, asked);
        }
        drop(started);
        (out, requests)
    }
}
