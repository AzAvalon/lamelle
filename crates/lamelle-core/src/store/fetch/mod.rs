//! The reads of a file in a store. One path, two modes chosen by the file's policy: reads that
//! fetch the blocks holding their bytes, kept in the block cache, and reads that fetch exactly
//! their bytes. Every read looks in memory first, then joins a flight already in the air, then
//! sends a request.

mod metadata;
mod prefetch;
#[cfg(test)]
mod tests;

use std::{ops::Range, sync::Arc};

use bytes::Bytes;
use futures_util::future::{join, join_all, ready, try_join, try_join_all};

use super::{
    blob::RemoteBlob,
    blocks::Blocks,
    disk::{DiskObject, OnDisk},
    flights::{Flight, FlightKey, Missed, Part, assemble, error_of_one, flight},
    policy::Policy,
    readahead::Ahead,
    request::{Batch, reply_of, within},
};
use crate::core::{
    error::{Limit, Result},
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
}
