//! The reads of a file in a store. One path, two modes chosen by the file's policy: reads that
//! fetch the blocks holding their bytes, kept in the block cache, and reads that fetch exactly
//! their bytes. Every read looks in memory first, then joins a flight already in the air, then
//! sends a request.

use std::{ops::Range, sync::Arc};

use bytes::Bytes;
use futures_util::future::{join, join_all, ready, try_join, try_join_all};

use super::{
    blob::RemoteBlob,
    blocks::{Blocks, MAX_RUN_BYTES, Spec, block_span, runs_of, uncached_blocks},
    disk::{DiskObject, OnDisk},
    flights::{Flight, FlightKey, Missed, Part, assemble, error_of_one, flight},
    policy::Policy,
    readahead::Ahead,
    request::{Batch, reply_of, short, spread, within},
};
use crate::core::{
    cursor::{saturating_usize, wide},
    error::{Error, Limit, Result},
    io::{Access, BoxFut, METADATA_BLOCK_BYTES},
};

/// In the key of a flight, what marks exact bytes: no block size has this many bits.
const EXACT: u64 = 63;

/// Most bytes of one range of a metadata read that the blocks holding it serve, kept in the
/// block cache (headers, directories, small tables: their neighbours are read next). A longer
/// range (a long header, a seek table, a large tile table) is read exactly and not kept, as the
/// small-read size: its parse keeps what it needs, and nothing reads those bytes again.
pub(super) const META_BLOCK_BYTES: u64 = METADATA_BLOCK_BYTES;

/// The bytes of one request of a batch: the whole request, or each of its ranges.
enum Served {
    Whole(Bytes),
    Apart(Vec<Bytes>),
}

/// The bytes of each of `members` (indices into `ranges`) of the request `m`, whose blocks of
/// `chunk` bytes from the one holding `m.start` are `parts`: a slice of its block when a range
/// lies in one, else put together from its own blocks only. `None` when a block failed or is
/// short: the request is then read as one.
async fn apart(
    ranges: &[Range<u64>],
    members: &[usize],
    m: &Range<u64>,
    chunk: u64,
    parts: &[Part],
) -> Option<Vec<Bytes>> {
    // the flights of a request are awaited together: each sends its request when it is first
    // polled, and a request must not wait for the reply of another
    join_all(parts.iter().filter_map(|p| p.as_ref().err().cloned())).await;
    let mut got = Vec::with_capacity(parts.len());
    for p in parts {
        got.push(match p {
            Ok(b) => b.clone(),
            Err(f) => f.clone().await.ok()?,
        });
    }
    let first = m.start / chunk;
    let mut out = Vec::with_capacity(members.len());
    for &i in members {
        let r = &ranges[i];
        if r.is_empty() {
            out.push(Bytes::new());
            continue;
        }
        let k0 = usize::try_from(r.start / chunk - first).ok()?;
        let k1 = usize::try_from((r.end - 1) / chunk - first).ok()?;
        let own: Vec<Part> = got.get(k0..=k1)?.iter().cloned().map(Ok).collect();
        out.push(assemble(r, chunk, own).await.ok()?);
    }
    Some(out)
}

impl RemoteBlob {
    /// Fetches many ranges concurrently. Ranges at most the policy's gap apart share a
    /// request. Files with block reads, and the metadata ranges of [`META_BLOCK_BYTES`] at
    /// most, fetch the blocks holding the ranges instead (only overlapping ranges merge), and
    /// so do ranges whose blocks an earlier read brought in. Longer metadata ranges are read
    /// exactly ([`Self::exact_metadata`]). Results are slices of the replies (no copy, except
    /// requests across blocks).
    pub(super) async fn fetch_ranges(
        &self,
        ranges: &[Range<u64>],
        why: Access,
    ) -> Result<Vec<Bytes>> {
        let asked = ranges
            .iter()
            .fold(0u64, |n, r| n.saturating_add(r.end.saturating_sub(r.start)));
        self.store.limiter.meter().asked(asked);
        let key = &self.target.key;
        // a range past the end of the object (offsets from a file's tables, not bounded by
        // its reader) fails the fetch, as it fails a local read: nothing is fetched for it
        within(ranges, self.len, key)?;
        // the object's length comes from the server: within it is not a bound
        for r in ranges {
            self.store
                .limits
                .within(Limit::ReadBytes, r.end - r.start)?;
        }
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        if why != Access::Metadata {
            return self.fetch_batch(ranges, why).await;
        }
        for r in ranges {
            self.ra.read_as_metadata(r);
        }
        let large = |r: &Range<u64>| r.end - r.start > META_BLOCK_BYTES;
        if !ranges.iter().any(large) {
            return self.fetch_batch(ranges, why).await;
        }
        // the long ranges exactly, the others through blocks, all sent together
        let (long, short): (Vec<usize>, Vec<usize>) =
            (0..ranges.len()).partition(|&i| large(&ranges[i]));
        let pick =
            |ix: &[usize]| -> Vec<Range<u64>> { ix.iter().map(|&i| ranges[i].clone()).collect() };
        let (long_ranges, short_ranges) = (pick(&long), pick(&short));
        let (got_long, got_short) = try_join(
            self.exact_metadata(&long_ranges),
            self.fetch_batch(&short_ranges, why),
        )
        .await?;
        let mut out = vec![Bytes::new(); ranges.len()];
        for (i, b) in long
            .into_iter()
            .zip(got_long)
            .chain(short.into_iter().zip(got_short))
        {
            out[i] = b;
        }
        Ok(out)
    }

    /// [`Self::fetch_ranges`] of checked ranges. With the disk tier, the ranges of tiles that are
    /// on disk are read there. Near ones are one read only when the bytes between them are on disk
    /// too ([`Batch::of_held`]): else a read with all its bytes there would send a request.
    async fn fetch_batch(&self, ranges: &[Range<u64>], why: Access) -> Result<Vec<Bytes>> {
        let disk = self.target.disk.as_deref();
        let Some(disk) = disk.filter(|_| why != Access::Metadata) else {
            return self.fetch_absent(ranges, why).await;
        };
        let policy = self.policy();
        let batch = Batch::of_held(ranges, policy.merge_gap, |r| {
            disk.has_if_free(r) == Some(true)
        });
        let asked: Vec<Range<u64>> = batch.merged.iter().map(|q| q.range.clone()).collect();
        let ahead = self.ahead_of(Blocks::of(self.id, &policy));
        let mut absent: Vec<usize> = Vec::new();
        let mut kept = Vec::new();
        for (q, got) in batch.merged.iter().zip(disk.read_nowait(&asked)) {
            let read: BoxFut<'static, Option<Bytes>> = match got {
                Ok(Some(b)) => Box::pin(ready(Some(b))),
                Err(OnDisk) if !self.whole_on_disk(disk, &policy, &q.range) => {
                    disk.read(q.range.clone())
                }
                Ok(None) | Err(OnDisk) => {
                    absent.extend(&batch.order[q.members.clone()]);
                    continue;
                }
            };
            self.note_kept(ahead, &q.range, why);
            kept.push(async move { (q, read.await) });
        }
        if kept.is_empty() {
            return self.fetch_absent(ranges, why).await;
        }
        let rest: Vec<Range<u64>> = absent.iter().map(|&i| ranges[i].clone()).collect();
        let (kept, rest) = join(join_all(kept), self.fetch_absent(&rest, why)).await;
        let mut out = vec![Bytes::new(); ranges.len()];
        for (i, b) in absent.into_iter().zip(rest?) {
            out[i] = b;
        }
        for (q, got) in kept {
            let b = match got {
                Some(b) => b,
                // evicted since: from the store
                None => self.exact(q.range.clone()).await?,
            };
            for &i in &batch.order[q.members.clone()] {
                out[i] = reply_of(&q.range, &b, &ranges[i], &self.target.key)?;
            }
        }
        Ok(out)
    }

    /// Whether a read of `r` from disk takes the blocks holding it (`Policy::disk_blocks`): only
    /// when they are there whole, or a read whose bytes are on disk would send a request.
    fn whole_on_disk(&self, disk: &dyn DiskObject, policy: &Policy, r: &Range<u64>) -> bool {
        let at = Blocks::of(self.id, policy);
        policy.disk_blocks && disk.has_if_free(&at.whole(r, self.len)) == Some(true)
    }

    /// Notes a read of `r` that the disk tier answers. In chunks readahead brought there, it is a
    /// scan going on. Bytes an earlier read kept say nothing of the bytes after them: a file read
    /// at random before holds bytes near every read, and reading ahead of each would fetch the
    /// file. That read is only remembered, and the first one near it that the disk misses reads
    /// ahead.
    fn note_kept(&self, ahead: Option<Ahead>, r: &Range<u64>, why: Access) {
        let Some(a) = ahead.filter(|_| !r.is_empty()) else {
            return;
        };
        let brought = self.prefetched(a, r);
        if brought {
            self.ra.served(r.end - r.start);
        }
        if brought || why == Access::Scan {
            self.note(a, r, false, why == Access::Scan);
        } else {
            self.remember(r);
        }
    }

    /// [`Self::fetch_batch`] of ranges that are not all on disk and in memory, in the file's mode
    /// (blocks for a metadata read).
    async fn fetch_absent(&self, ranges: &[Range<u64>], why: Access) -> Result<Vec<Bytes>> {
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        let key = &self.target.key;
        // the policy is read once: another thread may set it while this read goes on
        let policy = self.policy();
        let at = Blocks::of(self.id, &policy);
        let blocks = policy.block_reads || why == Access::Metadata;
        let batch = Batch::of(ranges, policy.merge_gap, blocks);
        // readahead: the requests whose chunks are all cached or on their way are served from
        // them; every request of a read of tiles is noted, and a sequential one prefetches
        // what follows it
        let ahead = if why == Access::Metadata {
            if self.ahead_of(at).is_some() {
                for q in &batch.merged {
                    self.remember(&q.range);
                }
            }
            None
        } else {
            self.ahead_of(at)
        };
        let disk = self.target.disk.as_deref();
        let chunked: Vec<Option<(Blocks, Vec<Part>)>> = batch
            .merged
            .iter()
            .map(|q| {
                // a request for nothing asks for nothing, and says nothing of a scan
                let a = ahead.filter(|_| !q.range.is_empty())?;
                let parts = self.chunked(a, &q.range);
                // with the disk tier, a request read from disk was served by readahead all
                // the same when readahead brought its chunks there
                let on_disk =
                    parts.is_none() && disk.is_some_and(|d| d.has_if_free(&q.range) == Some(true));
                if parts.is_some() || (on_disk && self.prefetched(a, &q.range)) {
                    let useful = batch.order[q.members.clone()]
                        .iter()
                        .map(|&i| ranges[i].end - ranges[i].start)
                        .sum();
                    self.ra.served(useful);
                }
                self.note(
                    a,
                    &q.range,
                    parts.is_none() && !on_disk,
                    why == Access::Scan,
                );
                parts.map(|p| (a.chunks, p))
            })
            .collect();
        // with the disk tier: bytes on disk and in memory (the page cache) are read here,
        // exactly; bytes only on disk are read exactly too, or as the blocks holding them for
        // the files whose tiles are many small ranges the next tiles read again
        // (`Policy::disk_blocks`: NDPI), kept in the block cache
        let asked: Vec<Range<u64>> = batch
            .merged
            .iter()
            .zip(&chunked)
            .filter(|(_, c)| c.is_none())
            .map(|(q, _)| q.range.clone())
            .collect();
        let mut from_disk = disk
            .map(|d| d.read_nowait(&asked))
            .unwrap_or_default()
            .into_iter();
        let mut ready: Vec<Option<Bytes>> = vec![None; batch.merged.len()];
        // which requests read blocks: all of them in that mode, else those whose blocks a
        // prefetch or an earlier read brought in
        let as_blocks: Vec<bool> = batch
            .merged
            .iter()
            .zip(&chunked)
            .zip(&mut ready)
            .map(|((q, c), ready)| {
                if c.is_some() {
                    return false;
                }
                let mut b = blocks;
                match from_disk.next() {
                    Some(Ok(Some(got))) => {
                        *ready = Some(got);
                        return false;
                    }
                    Some(Err(OnDisk)) => {
                        b = disk.is_some_and(|d| self.whole_on_disk(d, &policy, &q.range));
                    }
                    Some(Ok(None)) | None => {}
                }
                b || self.cached(at, &q.range)
            })
            .collect();
        let need: Vec<Range<u64>> = batch
            .merged
            .iter()
            .zip(&as_blocks)
            .filter(|(_, b)| **b)
            .map(|(q, _)| q.range.clone())
            .collect();
        let mut found = self.blocks_of(at, &need, why).into_iter();
        let from: Vec<Option<(Blocks, Vec<Part>)>> = as_blocks
            .iter()
            .zip(chunked)
            .map(|(&b, c)| {
                if b {
                    found.next().flatten().map(|p| (at, p))
                } else {
                    c
                }
            })
            .collect();
        let order = &batch.order;
        let requests =
            batch
                .merged
                .iter()
                .zip(from)
                .zip(ready)
                .map(|((q, parts), ready)| async move {
                    if let Some(b) = ready {
                        return Ok(Served::Whole(b));
                    }
                    // the short ranges of a metadata read merged over several blocks (the 64 KiB
                    // windows of a scan piece): each cut from its own blocks, not from a copy of
                    // the whole request. Tiles keep the one copy: their ranges overlap (a shared
                    // header), which a cut per range would copy again for each
                    let members = &order[q.members.clone()];
                    if why == Access::Metadata
                        && let Some((chunks, parts)) = &parts
                        && members.len() > 1
                        && parts.len() > 1
                        && let Some(each) =
                            apart(ranges, members, &q.range, chunks.block, parts).await
                    {
                        self.taken(*chunks, &q.range);
                        return Ok(Served::Apart(each));
                    }
                    self.request(q.range.clone(), parts)
                        .await
                        .map(Served::Whole)
                });
        let got = try_join_all(requests).await?;
        let mut out = vec![Bytes::new(); ranges.len()];
        for (q, served) in batch.merged.iter().zip(got) {
            let members = &batch.order[q.members.clone()];
            match served {
                Served::Apart(each) => {
                    for (&i, b) in members.iter().zip(each) {
                        out[i] = b;
                    }
                }
                Served::Whole(b) => {
                    for &i in members {
                        out[i] = reply_of(&q.range, &b, &ranges[i], key)?;
                    }
                }
            }
        }
        Ok(out)
    }

    /// The bytes of one request of a batch: from its blocks or chunks (cut as given) when it
    /// has them, else exactly. A failed request for its blocks is not sent again: its error is
    /// the read's.
    async fn request(&self, m: Range<u64>, parts: Option<(Blocks, Vec<Part>)>) -> Result<Bytes> {
        // nothing to ask for: stores refuse empty GETs
        if m.is_empty() {
            return Ok(Bytes::new());
        }
        if let Some((chunks, parts)) = parts {
            // the flights of a request are awaited together: each sends its request when it
            // is first polled, and a request must not wait for the reply of another
            join_all(parts.iter().filter_map(|p| p.as_ref().err().cloned())).await;
            match assemble(&m, chunks.block, parts).await {
                Ok(b) => {
                    self.taken(chunks, &m);
                    return Ok(b);
                }
                Err(Missed::Failed(e)) => return Err(error_of_one(e)),
                // some of its blocks left the cache
                Err(Missed::Absent) => {}
            }
        }
        self.exact(m).await
    }

    /// A read took the blocks or chunks (cut as `at`) holding `m`: those speculation brought
    /// count as used ([`StoreStats::prefetch_used_bytes`](super::StoreStats)).
    fn taken(&self, at: Blocks, m: &Range<u64>) {
        if m.is_empty() {
            return;
        }
        for k in m.start / at.block..=(m.end - 1) / at.block {
            self.store.blocks.taken(at.id, k);
        }
    }

    /// Exactly the bytes of `m`: from the flight that is bringing them when there is one,
    /// else from a request of its own, which the reads that ask for the same bytes meanwhile
    /// join. When that request fails, every one of them gets its error.
    async fn exact(&self, m: Range<u64>) -> Result<Bytes> {
        let key: FlightKey = (self.id << 6 | EXACT, m.start, m.end);
        let bytes: Flight = {
            let mut air = self.store.flights.table();
            match air.get(&key) {
                Some(f) => f,
                None => {
                    let serial = air.serial();
                    let (inner, t) = (Arc::downgrade(&self.store), self.target.clone());
                    let r = m.clone();
                    let f = flight(async move {
                        let inner = inner.upgrade().ok_or(Missed::Absent)?;
                        let got = inner.fetch(&t, r).await;
                        inner.flights.landed(serial, [key].into_iter());
                        got.map_err(|e| Missed::Failed(Arc::new(e)))
                    });
                    air.insert(key, serial, &f);
                    f
                }
            }
        };
        match bytes.await {
            Ok(b) => Ok(b),
            Err(Missed::Failed(e)) => Err(error_of_one(e)),
            Err(Missed::Absent) => self.store.fetch(&self.target, m).await,
        }
    }

    /// The long ranges of a metadata read (over [`META_BLOCK_BYTES`] each), exactly: nothing
    /// is kept in the block cache. Ranges join into runs as exact ranges do, a run without a
    /// cap on its length. A run is served from disk or from its blocks when it is all there
    /// (an earlier read, a prefetch, the blocks of a replayed open), and joins its blocks'
    /// flights when they are all cached or on their way. Otherwise the cached blocks at its
    /// ends are taken off and the rest is sent as parallel requests ([`spread`]), each a flight
    /// of exact bytes ([`Self::exact`]): the reads asking the same bytes at once share it, and
    /// it goes through the disk tier and the request slots as any request.
    async fn exact_metadata(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>> {
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        let policy = self.policy();
        let at = Blocks::of(self.id, &policy);
        let batch = Batch::runs(ranges, policy.merge_gap);
        let slots = self.store.limiter.slots_of_one();
        let disk = self.target.disk.as_deref();
        let plans: Vec<Run> = batch
            .merged
            .iter()
            .map(|q| {
                let r = &q.range;
                if let Some(d) = disk
                    && let Some(Ok(Some(b))) = d.read_nowait(std::slice::from_ref(r)).pop()
                {
                    return Run::Ready(b);
                }
                if let Some(b) = self.store.blocks.range(at.id, at.block, self.len, r) {
                    return Run::Ready(b);
                }
                if self.held_or_flying(at, r)
                    && let Some(parts) = self
                        .blocks_of(at, std::slice::from_ref(r), Access::Metadata)
                        .pop()
                        .flatten()
                {
                    return Run::Blocks(parts);
                }
                let (head, rest, tail) = self.cached_ends(at, r);
                let members: Vec<Range<u64>> = batch.order[q.members.clone()]
                    .iter()
                    .map(|&i| ranges[i].start.max(rest.start)..ranges[i].end.min(rest.end))
                    .filter(|m| m.start < m.end)
                    .collect();
                let pieces = if rest.is_empty() {
                    Vec::new()
                } else {
                    spread(&rest, &members, slots)
                };
                Run::Pieces { head, pieces, tail }
            })
            .collect();
        // every request of the read is awaited together: each sends when first polled
        let runs = batch.merged.iter().zip(plans).map(|(q, plan)| async move {
            let start = q.range.start;
            Ok::<_, Error>(match plan {
                Run::Ready(b) => vec![(start, b)],
                Run::Blocks(parts) => {
                    vec![(
                        start,
                        self.request(q.range.clone(), Some((at, parts))).await?,
                    )]
                }
                Run::Pieces { head, pieces, tail } => {
                    let got = try_join_all(pieces.iter().map(|p| self.exact(p.clone()))).await?;
                    let mut segs = Vec::with_capacity(got.len() + 2);
                    if let Some(h) = head {
                        segs.push((start, h));
                    }
                    segs.extend(pieces.iter().map(|p| p.start).zip(got));
                    if let Some(t) = tail {
                        segs.push((q.range.end - wide(t.len()), t));
                    }
                    segs
                }
            })
        });
        let got = try_join_all(runs).await?;
        let key = &self.target.key;
        let mut out = vec![Bytes::new(); ranges.len()];
        for (q, segs) in batch.merged.iter().zip(&got) {
            for &i in &batch.order[q.members.clone()] {
                out[i] = from_segments(&ranges[i], segs, key)?;
            }
        }
        Ok(out)
    }

    /// With the disk tier, a small object (64 MiB at most) is fetched whole onto disk in the
    /// background from byte `from` on, in parallel chunks: a small slide then reads from local
    /// disk after a few round trips, instead of paying the store's latency on every miss.
    /// Bytes already on disk or being fetched are skipped (the disk tier claims them); failures
    /// are left to the reads that need the bytes.
    pub(super) fn prefetch_whole(&self, from: u64) {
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
            .filter(|c| disk.has_if_free(c) != Some(true))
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

    /// Starts loading the blocks holding `ranges` into the block cache, in one batch of
    /// concurrent requests (neighbouring blocks share one); nobody waits for them. Blocks
    /// already cached are skipped, and at most 64 MiB of blocks are looked at: the ranges
    /// come from the file.
    pub(super) fn prefetch(&self, ranges: &[Range<u64>]) {
        if !self.store.blocks.enabled() {
            return;
        }
        let at = self.blocks();
        let (id, block) = (at.id, at.block);
        let blocks = uncached_blocks(ranges, self.len, block, |k| {
            self.store.blocks.peek(id, k).is_some()
        });
        if blocks.is_empty() {
            return;
        }
        let runs = runs_of(&blocks, (MAX_RUN_BYTES / block).max(1));
        let wanted: Vec<Range<u64>> = runs
            .iter()
            .map(|&(a, b)| {
                block_span(a, block, self.len).start
                    ..block_span(b.saturating_sub(1), block, self.len).end
            })
            .collect();
        let (parts, requests) = self.blocks_started(at, &wanted, Access::Tiles, Spec::AHEAD);
        self.store.limiter.count_prefetches(requests);
        let flights: Vec<Flight> = parts
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(Result::err)
            .collect();
        if flights.is_empty() {
            return;
        }
        // ended with the file, as readahead's prefetches
        self.store
            .spawner
            .spawn(self.alive.bound(Box::pin(async move {
                join_all(flights).await;
            })));
    }
}

/// How a run of an exact metadata read gets its bytes.
enum Run {
    /// All of it, from disk or from cached blocks.
    Ready(Bytes),
    /// From its blocks, cached or on their way.
    Blocks(Vec<Part>),
    /// The cached blocks at its ends, and the requests for the rest.
    Pieces {
        head: Option<Bytes>,
        pieces: Vec<Range<u64>>,
        tail: Option<Bytes>,
    },
}

/// The bytes of `r` from `segs`, the bytes of a run by start (each at its offset, none
/// overlapping): a slice of the one holding `r`, else a copy of the parts of those it crosses.
/// Bytes of `r` that no part holds are a short read.
fn from_segments(r: &Range<u64>, segs: &[(u64, Bytes)], location: &str) -> Result<Bytes> {
    let end_of = |(at, b): &(u64, Bytes)| at.saturating_add(wide(b.len()));
    if let Some(seg) = segs.iter().find(|s| s.0 <= r.start && r.end <= end_of(s)) {
        let a = saturating_usize(r.start - seg.0);
        return Ok(seg.1.slice(a..a + saturating_usize(r.end - r.start)));
    }
    let mut out = Vec::new();
    let mut pos = r.start;
    for s in segs {
        let end = end_of(s);
        if end <= pos || s.0 >= r.end {
            continue;
        }
        if s.0 > pos {
            break;
        }
        if out.is_empty() {
            // every part is in memory already: no larger than what the replies hold
            out.reserve_exact(saturating_usize(r.end - r.start));
        }
        let a = saturating_usize(pos - s.0);
        let z = saturating_usize(end.min(r.end) - s.0);
        out.extend_from_slice(&s.1[a..z]);
        pos = end.min(r.end);
    }
    if pos != r.end {
        return Err(short(location, r, out.len()));
    }
    Ok(Bytes::from(out))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        pin::pin,
        sync::Mutex,
        task::{Context, Waker},
    };

    use rstest::rstest;

    use super::*;
    use crate::{
        core::{
            cursor::saturating_usize,
            error::{CorruptKind, StorageClass},
            io::{Advice, Blob, ProfileId, read, read_many},
            limits::Limits,
            size::ByteSize,
            sync::lock,
            task::block_on,
        },
        store::{
            Backend, StoreOptions,
            mem::{Inline, Parked, Rig, pattern},
            state::Store,
            trace::TraceFiles,
        },
    };

    /// The blocks of files whose format is not known.
    const BLOCK: u64 = 1 << 20;
    const KIB: u64 = 1 << 10;
    const MIB: u64 = 1 << 20;

    fn cut(data: &[u8], r: &Range<u64>) -> Vec<u8> {
        data[saturating_usize(r.start)..saturating_usize(r.end)].to_vec()
    }

    fn fetch(f: &RemoteBlob, ranges: &[Range<u64>]) -> Vec<Bytes> {
        block_on(f.get(ranges, Access::Tiles)).unwrap()
    }

    #[test]
    fn reads_cross_threads() {
        fn send<T: Send>(_: &T) {}
        let rig = Rig::new();
        rig.mem.put("f", pattern(1000));
        let f = rig.open("f");
        let ranges = [0..10];
        send(&f.get(&ranges, Access::Tiles));
        send(&rig.dir.open("f"));
        send(&rig.dir.list("", 10));
    }

    #[test]
    fn prefetched_blocks_serve_small_reads() {
        let data = pattern(saturating_usize(7 * BLOCK));
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        let len = f.len();
        let ranges = vec![
            3 * BLOCK + 10..3 * BLOCK + 110,
            5 * BLOCK - 5..5 * BLOCK + 5, // across blocks 4 and 5
            len - 1000..len,
            len + 10..len + 20, // past the end: ignored
        ];
        f.advise(Advice::WillNeed(ranges.clone()));
        let blocks = &rig.store.inner().blocks;
        let id = rig.blob(&f).block_id();
        let last = (len - 1) / BLOCK;
        for b in [3, 4, 5, last] {
            let blk = blocks.peek(id, b).expect("block prefetched");
            assert_eq!(
                &blk[..],
                &cut(&data, &(b * BLOCK..((b + 1) * BLOCK).min(len)))[..]
            );
        }
        assert!(blocks.peek(id, 1).is_none(), "only the blocks asked for");
        let gets = rig.mem.gets();
        for r in &ranges[..3] {
            assert_eq!(f.try_get(r.clone()).as_deref(), Some(&cut(&data, r)[..]));
            let got = block_on(read(&*f, r.clone(), Access::Metadata)).unwrap();
            assert_eq!(&got[..], &cut(&data, r)[..]);
        }
        assert_eq!(rig.mem.gets(), gets, "served by the blocks");
        // one prefetch per request it starts (blocks 3 to 5 and the last block: one run, one
        // GET); blocks already cached start none
        let started = rig.store.stats().prefetches;
        assert_eq!((started, gets), (1, 1));
        f.advise(Advice::WillNeed(ranges[..3].to_vec()));
        assert_eq!(rig.store.stats().prefetches, started);
    }

    /// A prefetch that nobody runs yet is joined by the read that needs its bytes, and its
    /// failure leaves the read to ask by itself.
    #[test]
    fn reads_join_a_prefetch_in_the_air() {
        let data = pattern(saturating_usize(4 * BLOCK));
        let parked = Arc::new(Parked::default());
        let rig = Rig::with(StoreOptions::default(), Limits::default(), parked.clone());
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::VMS));
        f.advise(Advice::WillNeed(vec![2 * BLOCK..2 * BLOCK + 10]));
        assert_eq!((parked.len(), rig.mem.gets()), (1, 0), "not started yet");
        let r = 2 * BLOCK + 5..2 * BLOCK + 50;
        assert_eq!(
            &fetch(&f, std::slice::from_ref(&r))[0][..],
            &cut(&data, &r)[..]
        );
        assert_eq!(rig.mem.gets(), 1, "the read drove the prefetch's request");
        parked.run();
        assert_eq!(rig.mem.gets(), 1);
        // a prefetch that fails: the read asks again and gets its bytes
        f.advise(Advice::WillNeed(vec![3 * BLOCK..3 * BLOCK + 10]));
        rig.mem.fail_next(1);
        parked.run();
        assert_eq!(rig.mem.gets(), 2);
        let r = 3 * BLOCK + 5..3 * BLOCK + 50;
        assert_eq!(
            &fetch(&f, std::slice::from_ref(&r))[0][..],
            &cut(&data, &r)[..]
        );
        assert_eq!(rig.mem.gets(), 3);
    }

    #[test]
    fn small_and_large_reads_return_the_right_bytes() {
        let data = pattern(saturating_usize(5 * BLOCK));
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        for (off, len) in [
            (0u64, 10u64),
            (BLOCK - 3, 6),
            (1 << 20, (64 << 10) + 1),
            (3 * BLOCK + 7, BLOCK + 9),
        ] {
            for why in [Access::Metadata, Access::Tiles, Access::Scan] {
                let got = block_on(read(&*f, off..off + len, why)).unwrap();
                assert_eq!(&got[..], &cut(&data, &(off..off + len))[..], "{off}+{len}");
            }
        }
    }

    /// Merged requests (nearby ranges, overlapping ranges, ranges past the merge cap) still
    /// hand every range exactly its bytes.
    #[test]
    fn merged_fetches_slice_back_every_range() {
        let data = pattern(20 << 20);
        let ranges: Vec<Range<u64>> = vec![
            5000..9000,
            0..100,
            100..200,
            150..170,
            9100..12000,
            (9 << 20)..(19 << 20),
            1_000_000..1_000_001,
            40..40,
        ];
        for profile in [ProfileId::DEFAULT, ProfileId::VMS] {
            let rig = Rig::new();
            rig.mem.put("f", data.clone());
            let f = rig.open("f");
            f.advise(Advice::Profile(profile));
            let got = fetch(&f, &ranges);
            for (r, b) in ranges.iter().zip(&got) {
                assert_eq!(&b[..], &cut(&data, r)[..], "{r:?}");
            }
        }
    }

    #[test]
    fn merged_bytes_and_cached_repeats() {
        // Only the explicit WillNeed below should speculate, not the access-pattern detector.
        let opts = StoreOptions::default().readahead(false);
        let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
        rig.mem.put("f", pattern(saturating_usize(4 * BLOCK)));
        let f = rig.open("f");
        let ranges = [BLOCK..BLOCK + 4096, BLOCK + 8192..BLOCK + 12288];
        let before = rig.store.stats();
        drop(f.get(&ranges, Access::Tiles));
        assert_eq!(rig.store.stats().bytes_asked, before.bytes_asked);
        let cold = fetch(&f, &ranges);
        let after = rig.store.stats();
        assert_eq!(after.requests - before.requests, 1);
        assert_eq!(after.bytes_requested - before.bytes_requested, 12288);
        assert_eq!(after.bytes_asked - before.bytes_asked, 8192);

        // Exact tile GETs do not populate the cache. Warm two blocks explicitly.
        f.advise(Advice::WillNeed(vec![BLOCK..3 * BLOCK]));
        let warm = rig.store.stats();
        assert_eq!(warm.prefetched_bytes - after.prefetched_bytes, 2 * BLOCK);
        for _ in 0..2 {
            assert_eq!(fetch(&f, &ranges), cold);
        }
        rig.store.clear();
        let end = rig.store.stats();
        assert_eq!(end.requests, warm.requests);
        assert_eq!(end.bytes_asked - warm.bytes_asked, 2 * 8192);
        assert_eq!(end.prefetch_used_bytes - warm.prefetch_used_bytes, BLOCK);
        assert_eq!(
            end.prefetch_unused_bytes - warm.prefetch_unused_bytes,
            BLOCK
        );
    }

    /// Every GET counts in the statistics with the bytes it asked for.
    #[test]
    fn requests_count_in_the_stats() {
        let rig = Rig::new();
        rig.mem.put("f", pattern(3 << 20));
        assert_eq!(rig.store.stats().requests, 0);
        let f = rig.open("f");
        fetch(&f, &[1 << 20..2 << 20]);
        let s = rig.store.stats();
        assert_eq!((s.requests, s.bytes_requested), (2, BLOCK + (1 << 20)));
        assert_eq!((rig.mem.opens(), rig.mem.gets()), (1, 1));
        // the first block is held: its bytes and its entry
        assert_eq!((s.blocks, s.block_cache_bytes), (1, BLOCK + 32));
        rig.store.clear();
        assert_eq!(rig.store.stats().blocks, 0);
    }

    /// A file takes the fetch policy of its format.
    #[test]
    fn files_take_their_format_profile() {
        let rig = Rig::new();
        rig.mem.put("f", pattern(1000));
        rig.mem.put("h", pattern(3 << 20));
        rig.mem.put("g", pattern(1000));
        let f = rig.open("f");
        let src = rig.blob(&f);
        assert_eq!(src.policy(), Default::default(), "before: the default");
        assert!(!src.policy().block_reads);
        f.advise(Advice::Profile(ProfileId::NDPI));
        // block reads in 256 KiB blocks, no readahead
        assert!(src.policy().block_reads);
        assert_eq!((src.block(), src.policy().max_ahead_bytes), (256 << 10, 0));
        f.advise(Advice::Profile(ProfileId::APERIO));
        assert_eq!(src.block(), 256 << 10, "set once");
        // the first block (1 MiB) serves as the four 256 KiB blocks it holds
        let h = rig.open("h");
        h.advise(Advice::Profile(ProfileId::NDPI));
        let src = rig.blob(&h);
        let blocks = &rig.store.inner().blocks;
        for k in 0..4u64 {
            let b = blocks.peek(src.block_id(), k).expect("re-sliced block");
            assert_eq!(
                &b[..],
                &cut(&pattern(3 << 20), &(k << 18..(k + 1) << 18))[..]
            );
        }
        assert!(blocks.peek(src.block_id(), 4).is_none());
        let gets = rig.mem.gets();
        assert!(h.try_get(100..(1 << 20) - 5).is_some());
        assert_eq!(rig.mem.gets(), gets);
        // SVS files read 1 MiB blocks
        let g = rig.open("g");
        g.advise(Advice::Profile(ProfileId::APERIO));
        assert_eq!(rig.blob(&g).block(), 1 << 20);
    }

    /// With `max_block_bytes`, the open fetches a first block of that size, and a tile read
    /// of an SVS file fetches the small blocks holding the tile instead of a whole 1 MiB block.
    #[test]
    fn blocks_capped_by_the_settings() {
        let data = pattern(saturating_usize(4 * MIB));
        let opts = StoreOptions::default()
            .max_block_bytes(ByteSize::bytes(64 * KIB))
            .readahead(false);
        let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        assert_eq!(
            rig.store.stats().bytes_requested,
            64 * KIB,
            "the first block"
        );
        f.advise(Advice::Profile(ProfileId::APERIO));
        let src = rig.blob(&f);
        assert!(src.policy().block_reads);
        assert_eq!(src.block(), 64 * KIB);
        // a 100 KiB tile across blocks 32 to 33 (2 MiB + 10 KiB onwards)
        let tile = 2 * MIB + 10 * KIB..2 * MIB + 110 * KIB;
        let got = fetch(&f, std::slice::from_ref(&tile));
        assert_eq!(&got[0][..], &cut(&data, &tile)[..]);
        assert_eq!(rig.store.stats().bytes_requested, 64 * KIB + 128 * KIB);
    }

    /// Files with block reads (VMS's profile) fetch the blocks holding their ranges: every
    /// range gets its bytes (inside one block, across blocks, at the end of the file), the
    /// blocks stay cached for the next reads, and large reads come from them too.
    #[test]
    fn block_reads_fetch_and_keep_whole_blocks() {
        let data = pattern(saturating_usize(11 * BLOCK + 1234));
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::VMS));
        let src = rig.blob(&f);
        assert!(src.policy().block_reads);
        assert_eq!(src.block(), BLOCK);
        let id = src.block_id();
        let len = f.len();
        let ranges: Vec<Range<u64>> = vec![
            BLOCK + 10..BLOCK + 2000,
            9 * BLOCK + 100..9 * BLOCK + 200,
            3 * BLOCK - 50..3 * BLOCK + 50, // across blocks 2 and 3
            len - 300..len,
            BLOCK + 500..BLOCK + 600, // inside the first one
            7..7,
        ];
        let got = fetch(&f, &ranges);
        for (r, b) in ranges.iter().zip(&got) {
            assert_eq!(&b[..], &cut(&data, r)[..], "{r:?}");
        }
        // blocks 1 to 3 in one request, 9 and the last one in one each
        assert_eq!(rig.mem.gets(), 3);
        let blocks = &rig.store.inner().blocks;
        for b in [1, 2, 3, 9, (len - 1) / BLOCK] {
            let blk = blocks.peek(id, b).expect("block cached");
            assert_eq!(
                &blk[..],
                &cut(&data, &(b * BLOCK..((b + 1) * BLOCK).min(len)))[..]
            );
        }
        assert!(blocks.peek(id, 5).is_none(), "only the blocks needed");
        // the same ranges again: from the cache
        fetch(&f, &ranges);
        assert_eq!(rig.mem.gets(), 3);
        // a large read: from blocks 4 to 6
        let r = 4 * BLOCK + 3..6 * BLOCK + 10;
        assert_eq!(
            &fetch(&f, std::slice::from_ref(&r))[0][..],
            &cut(&data, &r)[..]
        );
        assert_eq!(rig.mem.gets(), 4);
        assert_eq!(rig.store.inner().flights.len(), 0, "every flight landed");
    }

    /// The two modes of one path: exact ranges are fetched as they are and not kept;
    /// metadata reads go through blocks whatever the policy.
    #[test]
    fn exact_reads_keep_nothing_and_metadata_reads_blocks() {
        let data = pattern(saturating_usize(4 * BLOCK));
        // without readahead: the same read twice continues itself, and readahead keeps its
        // chunks (here of the block size) in the block cache
        let opts = StoreOptions::default().readahead(false);
        let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::ISYNTAX));
        let src = rig.blob(&f);
        assert!(!src.policy().block_reads);
        let r = 2 * BLOCK + 100..2 * BLOCK + 300;
        for n in 1..=2 {
            assert_eq!(
                &fetch(&f, std::slice::from_ref(&r))[0][..],
                &cut(&data, &r)[..]
            );
            assert_eq!(rig.mem.gets(), n, "fetched again: not kept");
        }
        assert_eq!(rig.mem.asked()[0].1, r, "exactly its bytes");
        assert!(f.try_get(r.clone()).is_none());
        // a metadata read of the same bytes: the block, kept
        let got = block_on(f.get(std::slice::from_ref(&r), Access::Metadata)).unwrap();
        assert_eq!(&got[0][..], &cut(&data, &r)[..]);
        assert_eq!(rig.mem.asked()[2].1, 2 * BLOCK..3 * BLOCK);
        assert!(f.try_get(r.clone()).is_some());
        // and the blocks an earlier read brought in serve the tile reads after it
        fetch(&f, std::slice::from_ref(&r));
        assert_eq!(rig.mem.gets(), 3);
    }

    /// Ranges whose blocks are all cached are served without the table of flights: a read
    /// held behind that lock still gets them.
    #[test]
    fn cached_blocks_are_served_without_the_flights_lock() {
        let data = pattern(saturating_usize(4 * BLOCK));
        let rig = Rig::new();
        rig.mem.put("cached", data.clone());
        let f = rig.open("cached");
        f.advise(Advice::Profile(ProfileId::VMS));
        let r = BLOCK + 10..2 * BLOCK + 20;
        assert_eq!(
            &fetch(&f, std::slice::from_ref(&r))[0][..],
            &cut(&data, &r)[..]
        );
        let inner = rig.store.inner().clone();
        let held = inner.flights.table();
        let (tx, rx) = std::sync::mpsc::channel();
        let f2 = f.clone();
        let rig2 = &rig;
        std::thread::scope(|s| {
            s.spawn(move || {
                let blob = rig2.blob(&f2);
                let parts = blob
                    .blocks_of(blob.blocks(), std::slice::from_ref(&r), Access::Tiles)
                    .pop()
                    .flatten();
                let _ = tx.send(parts.is_some_and(|p| p.iter().all(Result::is_ok)));
            });
            let got = rx.recv_timeout(std::time::Duration::from_secs(10));
            drop(held);
            assert_eq!(got, Ok(true));
        });
    }

    /// An object replaced while it is open: reads of bytes not cached fail (the GETs require
    /// the version opened) instead of returning bytes of the new version.
    #[test]
    fn a_replaced_object_fails_its_reads() {
        let rig = Rig::new();
        rig.mem.put("f", pattern(3 << 20));
        let f = rig.open("f");
        let first = block_on(read(&*f, 10..110, Access::Metadata)).unwrap();
        assert_eq!(&first[..], &pattern(3 << 20)[10..110]);
        let other: Vec<u8> = (0..3 << 20).map(|i: u32| (i % 7) as u8).collect();
        rig.mem.put("f", other);
        // a large read (an exact range, not cached)
        for why in [Access::Tiles, Access::Metadata] {
            match block_on(f.get(&[2 << 20..(2 << 20) + 100_000], why)) {
                Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::Changed),
                other => panic!("{:?}", other.map(|v| v.len())),
            }
        }
        // cached bytes still serve the version opened
        let again = block_on(read(&*f, 10..110, Access::Metadata)).unwrap();
        assert_eq!(&again[..], &pattern(3 << 20)[10..110]);
    }

    /// A walk through the file in small steps, two ranges a read: the same bytes in both
    /// modes.
    #[test]
    fn sequential_reads_return_the_right_bytes() {
        let data = pattern(8 << 20);
        for profile in [ProfileId::DEFAULT, ProfileId::APERIO] {
            let rig = Rig::new();
            rig.mem.put("f", data.clone());
            let f = rig.open("f");
            f.advise(Advice::Profile(profile));
            let mut off = 0u64;
            while off < (6 << 20) {
                let len = 70_000 + off % 9_000;
                let ranges = [off..off + len, off + len + 10..off + len + 400];
                let got = fetch(&f, &ranges);
                assert_eq!(&got[0][..], &cut(&data, &ranges[0])[..]);
                assert_eq!(&got[1][..], &cut(&data, &ranges[1])[..]);
                off += len + 400;
            }
        }
    }

    /// Sequential reads with readahead send fewer requests than without, in both read modes,
    /// and get the same bytes; readahead's chunks serve them.
    #[rstest]
    #[case::exact_ranges(ProfileId::DEFAULT)]
    #[case::blocks(ProfileId::APERIO)]
    #[case::isyntax(ProfileId::ISYNTAX)]
    fn sequential_reads_send_fewer_requests_with_readahead(#[case] profile: ProfileId) {
        let data = pattern(8 << 20);
        let gets = |readahead: bool| {
            let opts = StoreOptions::default().readahead(readahead);
            let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
            rig.mem.put("f", data.clone());
            let f = rig.open("f");
            f.advise(Advice::Profile(profile));
            let before = rig.mem.gets();
            let mut off = 0u64;
            while off < (6 << 20) {
                let len = 70_000 + off % 9_000;
                let ranges = [off..off + len, off + len + 10..off + len + 400];
                let got = fetch(&f, &ranges);
                assert_eq!(&got[0][..], &cut(&data, &ranges[0])[..]);
                assert_eq!(&got[1][..], &cut(&data, &ranges[1])[..]);
                off += len + 400;
            }
            (rig.mem.gets() - before, f.ra.hits())
        };
        let (on, hits) = gets(true);
        let (off, no_hits) = gets(false);
        assert_eq!(no_hits, 0);
        assert!(hits > 0, "no read served from readahead");
        if profile == ProfileId::APERIO {
            // blocks of 1 MiB ahead of reads of 70 KB: the requests start early, they are not
            // fewer; the ones past the last read are the price
            assert!(on <= off + 2, "{on} requests with readahead, {off} without");
        } else {
            assert!(on < off, "{on} requests with readahead, {off} without");
        }
    }

    /// Reads far apart (random access) do not read ahead; a read marked as a scan, or any
    /// read of a file advised `Sequential`, does at once.
    #[rstest]
    #[case::random(Access::Tiles, false, false)]
    #[case::scan(Access::Scan, false, true)]
    #[case::advised(Access::Tiles, true, true)]
    fn what_starts_readahead(#[case] why: Access, #[case] advised: bool, #[case] ahead: bool) {
        let data = pattern(16 << 20);
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::DEFAULT));
        if advised {
            f.advise(Advice::Sequential);
        }
        for k in [9u64, 2, 13, 5] {
            let r = k << 20..(k << 20) + 50_000;
            let got = block_on(f.get(std::slice::from_ref(&r), why)).unwrap();
            assert_eq!(&got[0][..], &cut(&data, &r)[..]);
        }
        assert_eq!(f.ra.fetched() > 0, ahead);
    }

    /// A first read of tiles right after a metadata read (a level's tiles after its tables)
    /// continues it and reads ahead at once, because every read is noted: its
    /// chunks ahead go out with it, not one round trip later. The metadata read itself starts
    /// nothing, and a read of tiles far from it does not read ahead.
    #[rstest]
    #[case::next_to_the_tables(9 << 20, true)]
    #[case::far_from_them(2 << 20, false)]
    fn a_read_after_metadata_continues_it(#[case] tiles_at: u64, #[case] ahead: bool) {
        let data = pattern(16 << 20);
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::DEFAULT));
        let tables = (9 << 20) - 50_000..9 << 20;
        block_on(f.get(std::slice::from_ref(&tables), Access::Metadata)).unwrap();
        assert_eq!(f.ra.fetched(), 0, "a metadata read reads ahead");
        let r = tiles_at..tiles_at + 50_000;
        let got = block_on(f.get(std::slice::from_ref(&r), Access::Tiles)).unwrap();
        assert_eq!(&got[0][..], &cut(&data, &r)[..]);
        assert_eq!(f.ra.fetched() > 0, ahead);
    }

    /// A scan's first tiles sit in the block its level's tables came in, and are
    /// answered from memory (`read_many`: `try_get_batch`). Before any prefetch started on the
    /// file, they continue the tables and read ahead at once. The
    /// tables read again from memory start nothing: what the file read as metadata is only
    /// remembered. Nor does the next table, in the block the first one brought in: a metadata
    /// batch takes no part in readahead. The batch's later reads are not credited
    /// to the prefetch its first one started.
    #[rstest]
    #[case::tiles(Access::Tiles, false, 50_000, true)]
    #[case::scan(Access::Scan, false, 50_000, true)]
    #[case::tables_again(Access::Metadata, true, 0, false)]
    #[case::next_table(Access::Metadata, false, 2000, false)]
    fn a_read_from_memory_reads_ahead_unless_metadata(
        #[case] why: Access,
        #[case] tables_again: bool,
        #[case] len: u64,
        #[case] ahead: bool,
    ) {
        let data = pattern(16 << 20);
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::BIF));
        // the level's tables: their block comes in with them
        let tables = (9 << 20) + 1000..(9 << 20) + 3000;
        block_on(f.get(std::slice::from_ref(&tables), Access::Metadata)).unwrap();
        let gets = rig.mem.gets();
        assert!(!f.ra.started());
        // the first tiles, right after the tables in the same block, or the tables again
        let r = if tables_again {
            tables.clone()
        } else {
            tables.end..tables.end + len
        };
        // and the tiles after them in the same batch
        let next = r.end..r.end + len;
        let batch = [r.clone(), next.clone()];
        let got = block_on(read_many(&*f, &batch, why)).unwrap();
        assert_eq!(&got[0][..], &cut(&data, &r)[..]);
        assert_eq!(&got[1][..], &cut(&data, &next)[..]);
        assert_eq!(f.ra.fetched() > 0, ahead, "{why:?}");
        assert_eq!(f.ra.started(), ahead, "{why:?}");
        // the batch's blocks came with the tables: none of its reads is readahead's
        assert_eq!(f.ra.hits(), 0, "{why:?}");
        if !ahead {
            assert_eq!(rig.mem.gets(), gets, "a metadata read from memory fetched");
        }
    }

    /// With block reads, a sequential read that misses its block sends it in the request of
    /// the blocks it reads ahead: one GET, not one for the
    /// read and one for the readahead after it. The read's own block is not counted as read
    /// ahead.
    #[test]
    fn a_missed_block_goes_out_with_its_readahead() {
        let data = pattern(16 << 20);
        let rig = Rig::with(StoreOptions::default(), Limits::default(), Arc::new(Inline));
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::APERIO));
        f.advise(Advice::Sequential);
        let before = rig.mem.gets();
        // the end of its 1 MiB block: the blocks ahead start right after it
        let r = (5 << 20) - 50_000..5 << 20;
        let got = fetch(&f, std::slice::from_ref(&r));
        assert_eq!(&got[0][..], &cut(&data, &r)[..]);
        assert_eq!(rig.mem.gets() - before, 1, "{:?}", rig.mem.asked());
        let (_, asked) = rig.mem.asked().pop().unwrap();
        assert!(
            asked.start == 4 << 20 && asked.end > 5 << 20,
            "one request from the read's block on: {asked:?}"
        );
        assert_eq!(f.ra.fetched(), asked.end - asked.start - (1 << 20));
    }

    /// A sequential miss whose blocks ahead are all cached sends its own blocks as a read,
    /// not as a prefetch (a prefetch that can save nothing turns readahead off).
    #[test]
    fn a_miss_with_nothing_ahead_to_fetch_is_no_prefetch() {
        let data = pattern(32 << 20);
        let rig = Rig::with(StoreOptions::default(), Limits::default(), Arc::new(Inline));
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::APERIO));
        f.advise(Advice::Sequential);
        let r = (4 << 20) + 10..(5 << 20) - 50_000;
        // the blocks after the read's, cached
        f.prefetch(&[5 << 20..14 << 20]);
        let (before, p0) = (rig.mem.gets(), f.ra.prefetches());
        let got = fetch(&f, std::slice::from_ref(&r));
        assert_eq!(&got[0][..], &cut(&data, &r)[..]);
        assert_eq!(
            (rig.mem.gets() - before, f.ra.prefetches() - p0),
            (1, 0),
            "{:?}",
            rig.mem.asked()
        );
    }

    /// A long sequential miss sends its own blocks in runs as long as a read's
    /// (`MAX_RUN_BYTES`), not in the prefetch's 4 MiB: a 6 MiB read is one request.
    #[test]
    fn a_long_miss_keeps_the_runs_of_a_read() {
        let data = pattern(32 << 20);
        let rig = Rig::with(StoreOptions::default(), Limits::default(), Arc::new(Inline));
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::APERIO));
        f.advise(Advice::Sequential);
        let r = (4 << 20) + 10..(10 << 20) - 50_000;
        let got = fetch(&f, std::slice::from_ref(&r));
        assert_eq!(&got[0][..], &cut(&data, &r)[..]);
        let asked = rig.mem.asked();
        assert!(
            asked
                .iter()
                .any(|(_, a)| a.start <= 4 << 20 && a.end >= 10 << 20),
            "the read's blocks split: {asked:?}"
        );
    }

    /// Metadata reads never read ahead.
    #[test]
    fn metadata_reads_do_not_read_ahead() {
        let rig = Rig::new();
        rig.mem.put("f", pattern(8 << 20));
        let f = rig.open("f");
        f.advise(Advice::Sequential);
        let mut off = 0;
        while off < 4 << 20 {
            block_on(f.get(&[off..off + 70_000], Access::Metadata)).unwrap();
            off += 70_000;
        }
        assert_eq!(f.ra.fetched(), 0);
    }

    /// Ranges of one batch merge exactly up to the gap: one GET, or two one byte further.
    #[rstest]
    #[case::at_the_gap(32 * KIB, 1)]
    #[case::past_the_gap(32 * KIB + 1, 2)]
    #[case::adjacent(0, 1)]
    fn fetch_ranges_merge_up_to_the_gap(#[case] apart: u64, #[case] gets: u64) {
        let len = 3 * MIB;
        let data = pattern(saturating_usize(len));
        let rig = Rig::new();
        rig.mem.put("g", data.clone());
        let f = rig.open("g");
        let before = rig.mem.gets();
        let a = len - 200 * KIB..len - 200 * KIB + 10;
        let b = a.end + apart..len;
        let got = fetch(&f, &[b.clone(), a.clone()]);
        assert_eq!(&got[0][..], &cut(&data, &b)[..]);
        assert_eq!(&got[1][..], &cut(&data, &a)[..]);
        assert_eq!(rig.mem.gets() - before, gets);
    }

    /// Empty ranges and duplicates get exactly their bytes, in the order asked, and an empty
    /// range sends nothing.
    #[test]
    fn fetch_ranges_of_empty_and_duplicate_ranges() {
        let data = pattern(saturating_usize(3 * MIB));
        let rig = Rig::new();
        rig.mem.put("d", data.clone());
        let f = rig.open("d");
        let r = 2 * MIB..2 * MIB + 7;
        let ranges = vec![
            r.clone(),
            0..0,
            r.clone(),
            3 * MIB..3 * MIB,
            2 * MIB + 3..2 * MIB + 4,
        ];
        let got = fetch(&f, &ranges);
        assert_eq!(got.len(), 5);
        for (r, b) in ranges.iter().zip(&got) {
            assert_eq!(&b[..], &cut(&data, r)[..], "{r:?}");
        }
        assert_eq!(rig.mem.gets(), 1);
        assert!(fetch(&f, &[]).is_empty());
        assert!(
            fetch(&f, &[5..5, 3 * MIB..3 * MIB])
                .iter()
                .all(Bytes::is_empty)
        );
        assert_eq!(rig.mem.gets(), 1, "nothing asked for no bytes");
    }

    /// A range past the end of the object, or ending before it starts, fails the fetch with
    /// the other ranges, as a local read past the end fails: nothing is asked of the store.
    #[rstest]
    #[case::past_the_end(3 * MIB..3 * MIB + 1, "read of 1 bytes at 3145728 past the end")]
    #[case::starts_past_the_end(40 * MIB..40 * MIB + 100, "read of 100 bytes at 41943040 past")]
    #[case::empty_past_the_end(40 * MIB..40 * MIB, "read of 0 bytes at 41943040 past")]
    #[case::inverted(Range { start: 10, end: 5 }, "read of 0 bytes at 10 past the end")]
    fn fetch_ranges_past_the_end_fail(#[case] bad: Range<u64>, #[case] want: &str) {
        let rig = Rig::new();
        rig.mem.put("d", pattern(saturating_usize(3 * MIB)));
        let f = rig.open("d");
        let requests = rig.mem.requests();
        let ranges = vec![0..10, bad, MIB..MIB + 10];
        for why in [Access::Tiles, Access::Metadata] {
            match block_on(f.get(&ranges, why)) {
                Err(Error::Corrupt(c)) => {
                    assert_eq!(c.what, CorruptKind::OutOfRange);
                    assert!(c.detail.contains(want), "{}", c.detail);
                    assert!(c.detail.ends_with("(3145728 bytes)"), "{}", c.detail);
                }
                other => panic!("{:?}", other.map(|v| v.len())),
            }
        }
        assert!(f.try_get(ranges[1].clone()).is_none());
        f.advise(Advice::WillNeed(ranges));
        assert_eq!(
            rig.mem.requests(),
            requests + 1,
            "the block of 1 MiB..: the rest is known"
        );
    }

    /// A read longer than the limit on one read is refused before anything is asked: the
    /// object's length, which comes from the server, is no bound.
    #[test]
    fn reads_past_the_read_limit_are_refused() {
        let limits = Limits {
            read_bytes: ByteSize::kib(64),
            ..Limits::default()
        };
        let rig = Rig::with(StoreOptions::default(), limits, Arc::new(Parked::default()));
        rig.mem.put("f", pattern(saturating_usize(3 * MIB)));
        let f = rig.open("f");
        let requests = rig.mem.requests();
        for why in [Access::Tiles, Access::Metadata] {
            match block_on(f.get(&[0..10, MIB..MIB + (64 << 10) + 1], why)) {
                Err(Error::LimitExceeded { limit, value, max }) => {
                    assert_eq!(
                        (limit, value, max),
                        (Limit::ReadBytes, (64 << 10) + 1, 64 << 10)
                    );
                }
                other => panic!("{:?}", other.map(|v| v.len())),
            }
        }
        assert_eq!(rig.mem.requests(), requests);
        assert!(block_on(f.get(&[MIB..MIB + (64 << 10)], Access::Tiles)).is_ok());
    }

    /// The last block of an object as long as the server may claim (`u64::MAX`). A prefetch and
    /// a read ask for that block, up to the object's end; its short answer is the read's error. The end used to overflow, so the request wrapped or the read panicked.
    #[test]
    fn the_last_block_of_a_huge_object_is_asked_whole() {
        let len = u64::MAX;
        let start = (len - 1) / BLOCK * BLOCK;
        let tail = len - 10..len;
        let rig = Rig::new();
        rig.mem.put("f", pattern(64));
        let mut f = rig.open("f");
        Arc::get_mut(&mut f).unwrap().len = len;
        f.advise(Advice::WillNeed(vec![tail.clone()]));
        assert_eq!(
            rig.mem.asked(),
            [("f".to_string(), start..len)],
            "the prefetch"
        );

        let rig = Rig::new();
        rig.mem.put("f", pattern(64));
        let mut f = rig.open("f");
        Arc::get_mut(&mut f).unwrap().len = len;
        match block_on(f.get(std::slice::from_ref(&tail), Access::Metadata)) {
            Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::ShortRead),
            other => panic!("{:?}", other.map(|v| v.len())),
        }
        let asked: Vec<Range<u64>> = rig.mem.asked().into_iter().map(|(_, r)| r).collect();
        assert_eq!(asked, [start..len]);
    }

    /// A profile advised while a read is under way: the read's blocks are filed under the
    /// size it read them with, and a read of the new, smaller blocks never takes one of them
    /// for its own (it would cut the wrong bytes out of a longer block, and no length check
    /// would tell).
    #[test]
    fn a_profile_set_during_a_read_mixes_no_blocks() {
        use std::sync::{
            Barrier,
            atomic::{AtomicU64, Ordering},
        };
        let data = Bytes::from(pattern(8 << 20));
        let opts = StoreOptions {
            block_cache_bytes: ByteSize::mib(64),
            ..StoreOptions::default()
        };
        let (mut wrong, mut joined) = (0u32, 0u32);
        let spin = AtomicU64::new(0);
        for iter in 0..3_000u64 {
            let rig = Rig::with(opts.clone(), Limits::default(), Arc::new(Parked::default()));
            rig.mem.put("f", data.clone());
            let f = rig.open("f");
            rig.mem.hold();
            let barrier = Barrier::new(2);
            let r1 = [5 * MIB + 5..5 * MIB + 50];
            let mut cx = Context::from_waker(Waker::noop());
            let mut one = Box::pin(f.get(&r1, Access::Metadata));
            std::thread::scope(|s| {
                s.spawn(|| {
                    barrier.wait();
                    // a varying short delay, so that the advice lands inside the read
                    for _ in 0..(iter % 64) {
                        spin.fetch_add(1, Ordering::Relaxed);
                    }
                    f.advise(Advice::Profile(ProfileId::NDPI));
                });
                barrier.wait();
                assert!(one.as_mut().poll(&mut cx).is_pending());
            });
            // block 5 of the new 256 KiB blocks: bytes 1.25 MiB to 1.5 MiB
            let r2 = [5 * (256 * KIB) + 7..5 * (256 * KIB) + 70];
            let mut two = Box::pin(f.get(&r2, Access::Metadata));
            let before = rig.mem.gets();
            assert!(two.as_mut().poll(&mut cx).is_pending());
            if rig.mem.gets() == before {
                joined += 1;
            }
            rig.mem.release();
            let got = block_on(two).unwrap();
            if got[0][..] != cut(&data, &r2[0])[..] {
                wrong += 1;
            }
            let first = block_on(one).unwrap();
            assert_eq!(&first[0][..], &cut(&data, &r1[0])[..]);
        }
        assert_eq!(
            (wrong, joined),
            (0, 0),
            "wrong bytes, flights of another size joined"
        );
    }

    /// One request of blocks is 8 MiB at most: a long run of missing blocks goes out as
    /// several requests, sent together.
    #[test]
    fn runs_of_blocks_are_cut_at_8_mib() {
        let data = pattern(saturating_usize(21 * BLOCK));
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::VMS));
        let r = BLOCK + 10..21 * BLOCK - 10;
        rig.mem.hold();
        {
            let ranges = [r.clone()];
            let mut read = pin!(f.get(&ranges, Access::Tiles));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(read.as_mut().poll(&mut cx).is_pending());
            assert_eq!(rig.mem.flying(), 3, "sent together");
            rig.mem.release();
            assert_eq!(&block_on(read).unwrap()[0][..], &cut(&data, &r)[..]);
        }
        let asked: Vec<Range<u64>> = rig.mem.asked().into_iter().map(|(_, r)| r).collect();
        assert_eq!(
            asked,
            [
                BLOCK..9 * BLOCK,
                9 * BLOCK..17 * BLOCK,
                17 * BLOCK..21 * BLOCK
            ]
        );
    }

    /// A long metadata read is exact and spread over parallel requests of 2 MiB at least, all
    /// sent at once, 32 at most and within the store's request slots; a range up to twice the
    /// piece is one request. A tile read of the same bytes (block reads) still cuts its runs
    /// at 8 MiB.
    #[rstest]
    #[case::one_request(4 * MIB, 64, 1, 4 * MIB)]
    #[case::two_past_twice_the_piece(4 * MIB + 2, 64, 2, 2 * MIB + 1)]
    #[case::eight_mib(8 * MIB, 64, 4, 2 * MIB)]
    #[case::spread(64 * MIB, 64, 32, 2 * MIB)]
    #[case::spread_short(20 * MIB, 64, 10, 2 * MIB)]
    #[case::at_most_32(80 * MIB, 64, 32, 5 * MIB / 2)]
    #[case::within_the_slots(64 * MIB, 8, 8, 8 * MIB)]
    #[case::one_slot(20 * MIB, 1, 1, 20 * MIB)]
    fn long_metadata_reads_are_spread_over_parallel_requests(
        #[case] len: u64,
        #[case] slots: usize,
        #[case] requests: u64,
        #[case] largest: u64,
    ) {
        let data = pattern(saturating_usize(len + 2 * BLOCK));
        let rig = Rig::with(
            StoreOptions::default().max_requests(slots),
            Limits {
                read_bytes: ByteSize::gib(1),
                ..Limits::default()
            },
            Arc::new(Inline),
        );
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        // no readahead: the tile read below asks only its own blocks
        f.advise(Advice::Profile(ProfileId::VMS));
        // past the first block, which the open brought
        let r = BLOCK..BLOCK + len;
        let want = cut(&data, &r);
        rig.mem.hold();
        {
            let ranges = [r.clone()];
            let mut read = pin!(f.get(&ranges, Access::Metadata));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(read.as_mut().poll(&mut cx).is_pending());
            assert_eq!(rig.mem.flying(), requests.min(wide(slots)), "sent together");
            rig.mem.release();
            assert!(block_on(read).unwrap()[0][..] == want[..]);
        }
        let asked: Vec<Range<u64>> = rig.mem.asked().into_iter().map(|(_, r)| r).collect();
        assert_eq!(asked.len() as u64, requests);
        assert_eq!(asked.iter().map(|a| a.end - a.start).max(), Some(largest));
        assert_eq!(
            asked.iter().map(|a| a.end - a.start).sum::<u64>(),
            len,
            "each byte once"
        );
        assert_eq!(
            rig.store.stats().blocks,
            1,
            "nothing kept but the open's block"
        );
        // a tile read: runs of 8 MiB
        let before = rig.mem.gets();
        assert!(fetch(&f, std::slice::from_ref(&r))[0][..] == want[..]);
        assert_eq!(rig.mem.gets() - before, len.div_ceil(8 * MIB));
    }

    /// The threshold of a metadata read through blocks: a range of 64 KiB is read as the block
    /// holding it and kept (the next read is served from it); one byte more is read exactly,
    /// kept nowhere, and asked for again by the next read. The same for a file of exact ranges
    /// (iSyntax), one of block reads (Aperio) and one whose format is not known yet.
    #[rstest]
    fn metadata_reads_past_64_kib_are_exact_and_not_kept(
        #[values(ProfileId::DEFAULT, ProfileId::ISYNTAX, ProfileId::APERIO)] profile: ProfileId,
        #[values(64 * KIB, 64 * KIB + 1)] len: u64,
    ) {
        let data = pattern(saturating_usize(4 * BLOCK));
        let opts = StoreOptions::default().readahead(false);
        let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        if profile != ProfileId::DEFAULT {
            f.advise(Advice::Profile(profile));
        }
        let block = rig.blob(&f).block();
        let r = 2 * BLOCK + 100..2 * BLOCK + 100 + len;
        let kept = len <= META_BLOCK_BYTES;
        let blocks = rig.store.stats().blocks;
        for n in 1..=2u64 {
            let got = block_on(f.get(std::slice::from_ref(&r), Access::Metadata)).unwrap();
            assert_eq!(&got[0][..], &cut(&data, &r)[..]);
            assert_eq!(rig.mem.gets(), if kept { 1 } else { n }, "read {n}");
        }
        let asked = rig.mem.asked()[0].1.clone();
        if kept {
            // the blocks holding it, whole
            let first = r.start / block * block;
            assert_eq!(asked, first..(r.end - 1) / block * block + block);
            assert!(f.try_get(r.clone()).is_some());
            assert!(rig.store.stats().blocks > blocks);
        } else {
            assert_eq!(asked, r, "exactly its bytes");
            assert!(f.try_get(r.clone()).is_none());
            assert_eq!(rig.store.stats().blocks, blocks, "no block kept");
        }
    }

    /// A batch of short and long metadata ranges: the short ones through blocks (kept), the
    /// long ones exactly, every range its bytes in the order asked, all sent together.
    #[test]
    fn a_metadata_batch_mixes_both_modes() {
        let data = pattern(saturating_usize(6 * BLOCK));
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::ISYNTAX));
        let ranges = [
            3 * BLOCK..3 * BLOCK + 200 * KIB,
            2 * BLOCK + 10..2 * BLOCK + 20,
            5 * BLOCK + 7..5 * BLOCK + 7 + 64 * KIB,
            10..20,
        ];
        rig.mem.hold();
        {
            let mut read = pin!(f.get(&ranges, Access::Metadata));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(read.as_mut().poll(&mut cx).is_pending());
            assert_eq!(rig.mem.flying(), 3, "sent together");
            rig.mem.release();
            let got = block_on(read).unwrap();
            for (r, b) in ranges.iter().zip(&got) {
                assert_eq!(&b[..], &cut(&data, r)[..], "{r:?}");
            }
        }
        let mut asked: Vec<Range<u64>> = rig.mem.asked().into_iter().map(|(_, r)| r).collect();
        asked.sort_by_key(|r| r.start);
        assert_eq!(
            asked,
            [
                2 * BLOCK..3 * BLOCK,
                ranges[0].clone(),
                5 * BLOCK..6 * BLOCK
            ]
        );
        assert!(f.try_get(ranges[1].clone()).is_some());
        assert!(f.try_get(ranges[0].clone()).is_none());
    }

    /// The ranges of a long metadata read (a seek table read in chunks) are each one request
    /// once each holds the least bytes of one: no range is cut, no copy. The cached block at
    /// the start of a read is not asked again; the bytes before and after it are joined.
    #[test]
    fn long_metadata_ranges_are_requests_of_their_own() {
        let chunk = 5 * MIB / 2;
        let data = pattern(saturating_usize(20 * chunk));
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::ISYNTAX));
        let table: Vec<Range<u64>> = (2..20).map(|k| k * chunk..(k + 1) * chunk).collect();
        let got = block_on(f.get(&table, Access::Metadata)).unwrap();
        for (r, b) in table.iter().zip(&got) {
            assert_eq!(&b[..], &cut(&data, r)[..]);
        }
        let asked: Vec<Range<u64>> = rig.mem.asked().into_iter().map(|(_, r)| r).collect();
        let mut sorted = asked.clone();
        sorted.sort_by_key(|r| r.start);
        assert_eq!(sorted, table, "one request a range");
        // a read from byte 0, whose first block came with the open
        let gets = rig.mem.gets();
        let windows = [0..4 * MIB, 4 * MIB..8 * MIB];
        let got = block_on(f.get(&windows, Access::Metadata)).unwrap();
        for (r, b) in windows.iter().zip(&got) {
            assert_eq!(&b[..], &cut(&data, r)[..]);
        }
        let mut asked: Vec<Range<u64>> = rig.mem.asked()[saturating_usize(gets)..]
            .iter()
            .map(|(_, r)| r.clone())
            .collect();
        asked.sort_by_key(|r| r.start);
        assert_eq!(asked, [BLOCK..4 * MIB, 4 * MIB..8 * MIB]);
        assert_eq!(
            rig.store.stats().blocks,
            1,
            "nothing kept but the open's block"
        );
    }

    /// A long metadata read whose blocks are all cached, or all cached or on their way (a
    /// prefetch, a replayed open), is served by them and asks for nothing more.
    #[test]
    fn long_metadata_reads_use_the_blocks_at_hand() {
        let data = pattern(saturating_usize(6 * BLOCK));
        let parked = Arc::new(Parked::default());
        let rig = Rig::with(StoreOptions::default(), Limits::default(), parked.clone());
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::ISYNTAX));
        let r = BLOCK + 5..3 * BLOCK + 7;
        // blocks 1 to 3 on their way
        f.advise(Advice::WillNeed(vec![r.clone()]));
        assert_eq!((parked.len(), rig.mem.gets()), (1, 0));
        let got = block_on(f.get(std::slice::from_ref(&r), Access::Metadata)).unwrap();
        assert_eq!(&got[0][..], &cut(&data, &r)[..]);
        assert_eq!(rig.mem.gets(), 1, "the prefetch's one request");
        parked.run();
        // cached now
        let got = block_on(f.get(std::slice::from_ref(&r), Access::Metadata)).unwrap();
        assert_eq!(&got[0][..], &cut(&data, &r)[..]);
        assert_eq!(rig.mem.gets(), 1);
    }

    /// Two long metadata reads of the same bytes at once share their requests; every request
    /// counts in the statistics with the bytes it asked for.
    #[test]
    fn long_metadata_reads_of_the_same_bytes_share_their_requests() {
        let data = pattern(saturating_usize(12 * BLOCK));
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        let before = rig.store.stats();
        let r = [BLOCK..11 * BLOCK];
        let mut cx = Context::from_waker(Waker::noop());
        rig.mem.hold();
        let (mut one, mut two) = (
            pin!(f.get(&r, Access::Metadata)),
            pin!(f.get(&r, Access::Metadata)),
        );
        assert!(one.as_mut().poll(&mut cx).is_pending());
        assert!(two.as_mut().poll(&mut cx).is_pending());
        assert_eq!(rig.mem.gets(), 5, "10 MiB as five requests, once");
        rig.mem.release();
        assert_eq!(&block_on(two).unwrap()[0][..], &cut(&data, &r[0])[..]);
        assert_eq!(&block_on(one).unwrap()[0][..], &cut(&data, &r[0])[..]);
        assert_eq!(rig.mem.gets(), 5);
        let s = rig.store.stats();
        assert_eq!(
            (
                s.requests - before.requests,
                s.bytes_requested - before.bytes_requested
            ),
            (5, 10 * BLOCK)
        );
        assert_eq!(rig.store.inner().flights.len(), 0, "every flight landed");
    }

    /// A long metadata read whose request fails fails with the store's error, cleanly: nothing
    /// is kept, and the next read asks again and gets its bytes. The requests wait for a slot
    /// as any request does.
    #[test]
    fn a_failed_long_metadata_read_leaves_nothing_behind() {
        let data = pattern(saturating_usize(8 * BLOCK));
        let opts = StoreOptions {
            max_requests: 1,
            ..StoreOptions::default()
        };
        let rig = Rig::with(opts, Limits::default(), Arc::new(Parked::default()));
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        let r = [BLOCK..7 * BLOCK];
        rig.mem.fail_next(1);
        match block_on(f.get(&r, Access::Metadata)) {
            Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::Server),
            other => panic!("{:?}", other.map(|v| v.len())),
        }
        assert_eq!(rig.store.inner().flights.len(), 0);
        let got = block_on(f.get(&r, Access::Metadata)).unwrap();
        assert_eq!(&got[0][..], &cut(&data, &r[0])[..]);
        assert_eq!(rig.mem.gets(), 2, "one slot: one request each");
        assert_eq!(rig.mem.most_flying(), 1);
        assert_eq!(rig.store.stats().blocks, 1);
    }

    /// Reads that need the same blocks at once share one request.
    #[test]
    fn reads_of_the_same_blocks_share_one_request() {
        let data = pattern(saturating_usize(4 * BLOCK));
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::VMS));
        rig.mem.hold();
        let (a, b) = (
            [2 * BLOCK + 5..2 * BLOCK + 50],
            [2 * BLOCK + 500..3 * BLOCK + 9],
        );
        let (mut one, mut two) = (
            pin!(f.get(&a, Access::Tiles)),
            pin!(f.get(&b, Access::Tiles)),
        );
        let mut cx = Context::from_waker(Waker::noop());
        assert!(one.as_mut().poll(&mut cx).is_pending());
        assert!(two.as_mut().poll(&mut cx).is_pending());
        // block 2 for the first, block 3 for the second, which waits for block 2 too
        assert_eq!(rig.mem.gets(), 2);
        rig.mem.release();
        assert_eq!(&block_on(one).unwrap()[0][..], &cut(&data, &a[0])[..]);
        assert_eq!(&block_on(two).unwrap()[0][..], &cut(&data, &b[0])[..]);
        assert_eq!(rig.mem.gets(), 2);
        assert_eq!(rig.store.inner().flights.len(), 0);
    }

    /// A failed request for the blocks of a read is the read's error: it is not sent again, for
    /// the read that sent it nor for those that waited for it.
    #[test]
    fn a_failed_request_for_blocks_is_sent_once() {
        let data = pattern(saturating_usize(4 * BLOCK));
        for why in [Access::Tiles, Access::Metadata] {
            let rig = Rig::new();
            rig.mem.put("f", data.clone());
            let f = rig.open("f");
            f.advise(Advice::Profile(ProfileId::VMS));
            let (a, b) = (
                [2 * BLOCK + 5..2 * BLOCK + 50],
                [2 * BLOCK + 500..2 * BLOCK + 900],
            );
            rig.mem.hold();
            let (mut one, mut two) = (pin!(f.get(&a, why)), pin!(f.get(&b, why)));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(one.as_mut().poll(&mut cx).is_pending());
            assert!(two.as_mut().poll(&mut cx).is_pending());
            rig.mem.fail_next(1);
            rig.mem.release();
            for got in [block_on(one), block_on(two)] {
                match got {
                    Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::Server),
                    other => panic!("{:?}", other.map(|v| v.len())),
                }
            }
            assert_eq!(rig.mem.gets(), 1);
            assert_eq!(rig.store.inner().flights.len(), 0);
            // a later read sends its own request
            assert_eq!(&fetch(&f, &a)[0][..], &cut(&data, &a[0])[..]);
            assert_eq!(rig.mem.gets(), 2);
        }
    }

    /// Reads of the same exact bytes at once share one request, and its error when it fails.
    #[test]
    fn reads_of_the_same_bytes_share_one_request() {
        let data = pattern(saturating_usize(4 * BLOCK));
        // without readahead: the second read continues the first, and the prefetch it starts
        // would run at once on this thread (the inline spawner) behind the held replies
        let opts = StoreOptions::default().readahead(false);
        let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        let r = [2 * BLOCK + 5..2 * BLOCK + 50];
        let mut cx = Context::from_waker(Waker::noop());
        {
            rig.mem.hold();
            let (mut one, mut two) = (
                pin!(f.get(&r, Access::Tiles)),
                pin!(f.get(&r, Access::Tiles)),
            );
            assert!(one.as_mut().poll(&mut cx).is_pending());
            assert!(two.as_mut().poll(&mut cx).is_pending());
            assert_eq!(rig.mem.gets(), 1);
            rig.mem.release();
            assert_eq!(&block_on(two).unwrap()[0][..], &cut(&data, &r[0])[..]);
            assert_eq!(&block_on(one).unwrap()[0][..], &cut(&data, &r[0])[..]);
            assert_eq!(rig.mem.gets(), 1);
        }
        rig.mem.hold();
        let (mut one, mut two) = (
            pin!(f.get(&r, Access::Tiles)),
            pin!(f.get(&r, Access::Tiles)),
        );
        assert!(one.as_mut().poll(&mut cx).is_pending());
        assert!(two.as_mut().poll(&mut cx).is_pending());
        rig.mem.fail_next(1);
        rig.mem.release();
        for got in [block_on(one), block_on(two)] {
            match got {
                Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::Server),
                other => panic!("{:?}", other.map(|v| v.len())),
            }
        }
        assert_eq!(rig.mem.gets(), 2);
        assert_eq!(rig.store.inner().flights.len(), 0);
    }

    /// A read given up while its request is in the air drops the request and frees its slot;
    /// the next read of the same bytes sends its own.
    #[test]
    fn a_read_given_up_frees_its_slot() {
        let data = pattern(saturating_usize(4 * BLOCK));
        let opts = StoreOptions {
            max_requests: 1,
            ..StoreOptions::default()
        };
        for profile in [ProfileId::DEFAULT, ProfileId::VMS] {
            let rig = Rig::with(opts.clone(), Limits::default(), Arc::new(Parked::default()));
            rig.mem.put("f", data.clone());
            let f = rig.open("f");
            f.advise(Advice::Profile(profile));
            let r = [2 * BLOCK + 5..2 * BLOCK + 50];
            rig.mem.hold();
            {
                let mut gone = pin!(f.get(&r, Access::Tiles));
                let mut cx = Context::from_waker(Waker::noop());
                assert!(gone.as_mut().poll(&mut cx).is_pending());
                assert_eq!(rig.mem.flying(), 1);
            }
            assert_eq!(rig.mem.flying(), 0, "the request is dropped");
            rig.mem.release();
            assert_eq!(&fetch(&f, &r)[0][..], &cut(&data, &r[0])[..]);
            assert_eq!(rig.mem.gets(), 2);
        }
    }

    /// Without a block cache every read asks the store, and gets the right bytes.
    #[test]
    fn reads_without_a_block_cache() {
        let data = pattern(saturating_usize(3 * BLOCK));
        let opts = StoreOptions {
            block_cache_bytes: ByteSize::ZERO,
            ..StoreOptions::default()
        };
        let rig = Rig::with(opts, Limits::default(), Arc::new(Parked::default()));
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::VMS));
        let r = BLOCK + 5..2 * BLOCK + 50;
        for n in 1..=2 {
            for why in [Access::Tiles, Access::Metadata] {
                let got = block_on(f.get(std::slice::from_ref(&r), why)).unwrap();
                assert_eq!(&got[0][..], &cut(&data, &r)[..]);
            }
            assert_eq!(rig.mem.gets(), 2 * n);
        }
        assert!(f.try_get(0..10).is_none());
        f.advise(Advice::WillNeed(vec![0..10]));
        assert_eq!(rig.store.stats().blocks, 0);
    }

    /// A store that answers short or fails: the read fails with the store's error, and a
    /// later read works.
    #[test]
    fn failed_and_short_replies_fail_the_read() {
        let data = pattern(saturating_usize(3 * BLOCK));
        for profile in [ProfileId::DEFAULT, ProfileId::VMS] {
            let rig = Rig::new();
            rig.mem.put("f", data.clone());
            let f = rig.open("f");
            f.advise(Advice::Profile(profile));
            let r = [BLOCK + 5..BLOCK + 50];
            rig.mem.answer_short(true);
            match block_on(f.get(&r, Access::Tiles)) {
                Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::ShortRead),
                other => panic!("{:?}", other.map(|v| v.len())),
            }
            rig.mem.answer_short(false);
            rig.mem.fail_touching(BLOCK..BLOCK + 10);
            match block_on(f.get(&r, Access::Tiles)) {
                Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::Server),
                other => panic!("{:?}", other.map(|v| v.len())),
            }
            let ok = [2 * BLOCK + 5..2 * BLOCK + 50];
            assert_eq!(&fetch(&f, &ok)[0][..], &cut(&data, &ok[0])[..]);
            assert_eq!(rig.store.inner().flights.len(), 0);
            let (used, budget, _) = rig.store.inner().blocks.usage();
            assert!(used <= budget);
        }
    }

    /// `read_many` of the core: bytes in memory are answered without a request, the others
    /// in one batch.
    #[test]
    fn batches_fetch_what_memory_lacks() {
        let data = pattern(saturating_usize(3 * BLOCK));
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        let ranges = [10..20, 2 * BLOCK..2 * BLOCK + 10, 500..600];
        let got = block_on(read_many(&*f, &ranges, Access::Metadata)).unwrap();
        for (r, b) in ranges.iter().zip(&got) {
            assert_eq!(&b[..], &cut(&data, r)[..]);
        }
        assert_eq!(rig.mem.gets(), 1, "block 2; block 0 came with the open");
    }

    /// A traced open reads one long metadata range; the next open of the object,
    /// which replays the open's trace, reads it again. The long range is read exactly both
    /// times: the replay does not bring it into the block cache.
    #[test]
    fn a_replay_keeps_no_block_of_a_long_metadata_read() {
        let rig = Rig::new();
        let data = pattern(saturating_usize(12 * BLOCK));
        rig.mem.put("s/a", data.clone());
        let backend: Arc<dyn Backend> = rig.mem.clone();
        let r = [3 * BLOCK..5 * BLOCK + 17];
        let (dir, s) = rig
            .store
            .traced_dir(Arc::clone(&backend), "mem://x", "s", "s");
        let f = block_on(dir.open("a")).unwrap();
        f.advise(Advice::Profile(ProfileId::ISYNTAX));
        block_on(f.get(&r, Access::Metadata)).unwrap();
        s.finish(true);
        let first = rig.store.stats().blocks;
        drop((f, dir, s));
        let (dir, s) = rig.store.traced_dir(backend, "mem://x", "s", "s");
        let f = block_on(dir.open("a")).unwrap();
        f.advise(Advice::Profile(ProfileId::ISYNTAX));
        let got = block_on(f.get(&r, Access::Metadata)).unwrap();
        assert_eq!(&got[0][..], &cut(&data, &r[0])[..]);
        s.finish(true);
        assert_eq!(
            rig.store.stats().blocks,
            first,
            "the reopen cached the long range"
        );
    }

    /// Traces kept apart from any store: what a second process finds.
    #[derive(Default)]
    struct Shelf(Mutex<HashMap<String, String>>);

    impl TraceFiles for Shelf {
        fn load(&self, key: &[&str]) -> Option<Vec<String>> {
            let body = lock(&self.0).get(&key.join("\n")).cloned()?;
            Some(body.lines().map(String::from).collect())
        }

        fn save(&self, key: &[&str], body: &str) {
            lock(&self.0).insert(key.join("\n"), body.to_string());
        }
    }

    /// An open's adjacent short metadata reads come back from its trace as one long range,
    /// whose blocks a later open (another store: nothing cached) still prefetches; the open's
    /// long metadata read is not prefetched.
    #[test]
    fn a_replay_prefetches_merged_short_reads_and_no_long_one() {
        let shelf = Arc::new(Shelf::default());
        let one = Rig::new();
        one.store.set_trace_files(shelf.clone());
        one.mem.put("s/a", pattern(saturating_usize(12 * BLOCK)));
        let backend: Arc<dyn Backend> = one.mem.clone();
        let short = [
            3 * MIB..3 * MIB + 64 * KIB,
            3 * MIB + 64 * KIB..3 * MIB + 128 * KIB,
        ];
        let long = [6 * MIB..8 * MIB + 17];
        let (dir, s) = one.store.traced_dir(backend, "mem://x", "s", "s");
        let f = block_on(dir.open("a")).unwrap();
        block_on(f.get(&short, Access::Metadata)).unwrap();
        block_on(f.get(&long, Access::Metadata)).unwrap();
        s.finish(true);
        drop((f, dir, s));
        let store = Store::new(StoreOptions::default(), Limits::default(), Arc::new(Inline));
        let two = Rig::on(Arc::clone(&one.mem), store.unwrap());
        two.store.set_trace_files(shelf);
        let before = saturating_usize(two.mem.gets());
        let backend: Arc<dyn Backend> = two.mem.clone();
        let (dir, s) = two.store.traced_dir(backend, "mem://x", "s", "s");
        let _f = block_on(dir.open("a")).unwrap();
        let asked: Vec<Range<u64>> = two.mem.asked()[before..]
            .iter()
            .map(|(_, r)| r.clone())
            .collect();
        assert!(
            asked
                .iter()
                .any(|a| a.start <= short[0].start && short[1].end <= a.end),
            "{asked:?}"
        );
        assert!(
            asked
                .iter()
                .all(|a| a.end <= long[0].start || long[0].end <= a.start),
            "{asked:?}"
        );
        s.finish(true);
    }

    /// The cached block at the end of a long metadata read is not asked for again,
    /// and its bytes join the request's at the right offset, also when the file's last block
    /// is short.
    #[rstest]
    fn a_cached_tail_is_trimmed(#[values(0, 300)] short: u64) {
        let len = 6 * BLOCK - short;
        let data = pattern(saturating_usize(len));
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::ISYNTAX));
        let block = rig.blob(&f).block();
        let last = (len - 1) / block;
        // the last block, cached by a short read
        block_on(f.get(&[last * block + 1..last * block + 9], Access::Metadata)).unwrap();
        let gets = saturating_usize(rig.mem.gets());
        let r = [last * block - 3 * MIB + 7..len - 5];
        let got = block_on(f.get(&r, Access::Metadata)).unwrap();
        assert!(got[0][..] == cut(&data, &r[0])[..], "bytes");
        let asked: Vec<Range<u64>> = rig.mem.asked()[gets..]
            .iter()
            .map(|(_, r)| r.clone())
            .collect();
        assert!(asked.iter().all(|a| a.end <= last * block), "{asked:?}");
    }

    /// Adjacent short metadata ranges over several blocks (the 64 KiB windows a
    /// scan piece is asked in) are one request of blocks, but each range is cut from its own
    /// block: a slice of the cached block, not of a copy of the whole request.
    #[test]
    fn merged_ranges_are_cut_from_their_own_blocks() {
        let data = pattern(saturating_usize(4 * BLOCK));
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        let window = 64 * KIB;
        let ranges: Vec<Range<u64>> = (0..6)
            .map(|k| BLOCK - 3 * window + k * window..BLOCK - 2 * window + k * window)
            .collect();
        let got = block_on(f.get(&ranges, Access::Metadata)).unwrap();
        assert_eq!(rig.mem.gets(), 1, "blocks 0 and 1 in one request");
        for (r, b) in ranges.iter().zip(&got) {
            assert_eq!(&b[..], &cut(&data, r)[..]);
            let held = f.try_get(r.clone()).unwrap();
            assert_eq!(b.as_ptr(), held.as_ptr(), "{r:?}: a copy");
        }
    }
}
