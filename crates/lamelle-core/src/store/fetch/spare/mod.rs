//! Fetches nobody waits for yet ([`Blob::get_spare`](crate::core::io::Blob::get_spare)): they use
//! the request slots no read needs. What such a fetch lacks is admitted before it is recorded as
//! on its way, so a read never joins a request that is still waiting its turn: it sends its own,
//! and the fetch that waits joins that one.

use std::{future::poll_fn, ops::Range, sync::Arc, task::Poll};

use bytes::Bytes;
use futures_util::future::{try_join, try_join_all};

use super::source::{Request, Source};
use crate::{
    core::{
        error::{Error, Result},
        io::{Access, METADATA_BLOCK_BYTES, ToFetch},
    },
    store::{
        blob::RemoteBlob,
        blocks::{Blocks, block_span},
        flights::{Missed, Part, assemble, error_of_one},
        limiter::{Reserved, Target},
        policy::Policy,
        request::{Batch, reply_of},
    },
};

/// Most times one part of a spare fetch asks for bytes that are gone when it comes to read them.
/// Speculation then gives up.
const TRIES: usize = 3;

/// Most bytes of one request: more go out on several connections, each of which gives a share of
/// what the link can.
const REQUEST_BYTES: u64 = 2 << 20;

/// Blocks at most this far apart share a request: a scan comes to those between them with its next
/// lines.
const GAP_BYTES: u64 = 512 << 10;

impl RemoteBlob {
    /// [`RemoteBlob::fetch_ranges`] on the slots no read needs. Readahead is not told: this is no
    /// read of the file.
    ///
    /// Once woken, the future must be polled or dropped: a request slot that becomes free wakes one
    /// waiting fetch only, which keeps its turn until then, and the others wait behind it.
    pub(in crate::store) async fn fetch_spare(
        &self,
        ranges: &[Range<u64>],
        why: Access,
    ) -> Result<Vec<Bytes>> {
        self.check(ranges)?;
        let mut policy = self.policy();
        let at = Blocks::of(self.id, &policy);
        let mut out: Vec<Option<Bytes>> = ranges.iter().map(|r| self.in_memory(at, r)).collect();
        let left: Vec<usize> = (0..ranges.len()).filter(|&i| out[i].is_none()).collect();
        let wanted: Vec<Range<u64>> = left.iter().map(|&i| ranges[i].clone()).collect();
        // exactly the bytes: a block that leaves the disk meanwhile would be asked for without a
        // slot
        policy.disk_blocks = false;
        let (on_disk, absent) = self.on_disk(at, &policy, &wanted, why);
        let rest: Vec<Range<u64>> = absent.iter().map(|&i| wanted[i].clone()).collect();
        let blocks = policy.block_reads || why == Access::Metadata;
        let whole = self.whole(at, &policy, why);
        if !blocks && whole.is_some() {
            // chunks an earlier window brought are of use to this one
            let asked = ranges.iter().fold(0u64, |sum, r| {
                sum.saturating_add(r.end.saturating_sub(r.start))
            });
            self.ra.spare(asked, self.missing(&rest).bytes);
        }
        // cut into requests as the reads are, so that a read of the same ranges is recognised
        let batch = Batch::of(&rest, policy.merge_gap, blocks || whole.is_some());
        let long =
            |r: &Range<u64>| why == Access::Metadata && r.end - r.start > METADATA_BLOCK_BYTES;
        let (in_blocks, exact): (Vec<_>, Vec<_>) = batch
            .merged
            .iter()
            .partition(|q| whole.is_some() && !long(&q.range));
        let fetched = async {
            let asked: Vec<Range<u64>> = in_blocks.iter().map(|q| q.range.clone()).collect();
            let of_blocks = self.spare_blocks(whole.unwrap_or(at), &asked);
            let of_bytes = try_join_all(exact.iter().map(|q| self.spare_exact(at, &q.range)));
            let (of_blocks, of_bytes) = try_join(of_blocks, of_bytes).await?;
            let requests = in_blocks.iter().zip(of_blocks);
            let requests = requests.chain(exact.iter().zip(of_bytes));
            Ok::<_, Error>(
                requests
                    .map(|(q, b)| {
                        let members = batch.order[q.members.clone()].iter().map(|&i| absent[i]);
                        (q.range.clone(), members.collect::<Vec<_>>(), b)
                    })
                    .collect::<Vec<_>>(),
            )
        };
        let read = on_disk.into_iter().map(
            |Request {
                 range,
                 members,
                 from,
             }| async move {
                let b = match self.held(&range, from).await? {
                    Some(b) => b,
                    // evicted since
                    None => self.spare_exact(at, &range).await?,
                };
                Ok((range, members, b))
            },
        );
        let (read, fetched) = try_join(try_join_all(read), fetched).await?;
        for (m, members, b) in read.into_iter().chain(fetched) {
            for i in members {
                out[left[i]] = Some(reply_of(&m, &b, &wanted[i], &self.target.key)?);
            }
        }
        // every range is in memory or in one request
        Ok(out.into_iter().map(Option::unwrap_or_default).collect())
    }

    /// The bytes of `r` when they are in memory: in its blocks, or in its readahead chunks.
    fn in_memory(&self, at: Blocks, r: &Range<u64>) -> Option<Bytes> {
        let blocks = &self.store.blocks;
        blocks.range(at.id, at.block, self.len, r).or_else(|| {
            let chunks = self.ahead_of(at)?.chunks;
            blocks.range(chunks.id, chunks.block, self.len, r)
        })
    }

    /// The blocks or chunks fetched whole for ranges read as `why`; `None` when their exact bytes
    /// are. A file read by exact ranges gives its tiles in its readahead chunks, or in its blocks if
    /// they are smaller: the windows of the next lines share them, and side by side they share a
    /// request.
    fn whole(&self, at: Blocks, policy: &Policy, why: Access) -> Option<Blocks> {
        if policy.block_reads || why == Access::Metadata {
            return self.store.blocks.enabled().then_some(at);
        }
        let chunks = self.ahead_of(at)?.chunks;
        let smallest = if at.block < chunks.block { at } else { chunks };
        self.ra.spare_pays().then_some(smallest)
    }

    /// What a spare fetch of the tiles `ranges` would ask the store for now, and read from the disk
    /// tier. A range past the end of the file counts for nothing: its fetch fails.
    pub(in crate::store) fn missing(&self, ranges: &[Range<u64>]) -> ToFetch {
        let policy = self.policy();
        let at = Blocks::of(self.id, &policy);
        let whole = self.whole(at, &policy, Access::Tiles);
        let chunks = self.ahead_of(at).map(|a| a.chunks);
        let disk = self.target.disk.as_deref();
        let is_on_disk = |r: &Range<u64>| disk.is_some_and(|d| d.has(r) == Some(true));
        let mut need = ToFetch::default();
        let mut on_disk: Vec<Range<u64>> = Vec::new();
        let mut blocks: Vec<u64> = Vec::new();
        for r in ranges {
            if r.is_empty()
                || r.end > self.len
                || self.at_hand(at, r).is_some()
                || chunks.is_some_and(|chunks| self.at_hand(chunks, r).is_some())
            {
                continue;
            }
            if is_on_disk(r) {
                on_disk.push(r.clone());
                continue;
            }
            if let Some(whole) = whole {
                blocks.extend(whole.holding(r));
            } else if self.exact_flight(r).is_none() {
                need.bytes = need.bytes.saturating_add(r.end - r.start);
            }
        }
        // near ones are one read, which holds the bytes between them too
        for read in Batch::of_held(&on_disk, policy.merge_gap, is_on_disk).merged {
            let bytes = read.range.end - read.range.start;
            need.on_disk = need.on_disk.saturating_add(bytes);
        }
        // what is sent between them is not counted: it is no more than those that are missing
        blocks.sort_unstable();
        blocks.dedup();
        let at = whole.unwrap_or(at);
        for k in blocks {
            let r = block_span(k, at.block, self.len);
            if self.at_hand(at, &r).is_none() {
                need.bytes = need.bytes.saturating_add(r.end - r.start);
            }
        }
        need
    }

    /// `blocks` in order, each once, with those between two that are missing and near: as many as are
    /// missing at most.
    fn joined(&self, at: Blocks, mut blocks: Vec<u64>) -> Vec<u64> {
        blocks.sort_unstable();
        blocks.dedup();
        let is_missing = |k: &u64| {
            let r = block_span(*k, at.block, self.len);
            self.at_hand(at, &r).is_none()
        };
        let missing: Vec<u64> = blocks.iter().copied().filter(is_missing).collect();
        let most = GAP_BYTES / at.block;
        let between: Vec<u64> = missing
            .windows(2)
            .filter(|pair| pair[1] - pair[0] - 1 <= most)
            .flat_map(|pair| pair[0] + 1..pair[1])
            .filter(is_missing)
            .take(missing.len())
            .collect();
        blocks.extend(between);
        blocks.sort_unstable();
        // one that is wanted and here may be between two that are missing
        blocks.dedup();
        blocks
    }

    /// The bytes of `ranges`, from whole blocks. Each run of blocks that are neither in memory nor on
    /// their way is admitted as the one request it is.
    async fn spare_blocks(&self, at: Blocks, ranges: &[Range<u64>]) -> Result<Vec<Bytes>> {
        let blocks = self.joined(at, ranges.iter().flat_map(|m| at.holding(m)).collect());
        let most = (REQUEST_BYTES / at.block).max(1);
        let mut runs: Vec<(bool, Range<u64>)> = Vec::new();
        for &k in &blocks {
            let known = self
                .at_hand(at, &block_span(k, at.block, self.len))
                .is_some();
            match runs.last_mut() {
                Some((same, r))
                    if *same == known && r.end == k && (known || r.end - r.start < most) =>
                {
                    r.end = k + 1;
                }
                _ => runs.push((known, k..k + 1)),
            }
        }
        let parts = try_join_all(runs.into_iter().map(|(_, r)| async move {
            let r = block_span(r.start, at.block, self.len).start
                ..block_span(r.end - 1, at.block, self.len).end;
            self.spare_run(at, &r).await
        }))
        .await?;
        let bytes: Vec<Bytes> = parts.into_iter().flatten().collect();
        let mut out = Vec::with_capacity(ranges.len());
        for m in ranges.iter() {
            if m.is_empty() {
                out.push(Bytes::new());
                continue;
            }
            let of = at.holding(m);
            let parts: Vec<Part> = blocks
                .iter()
                .zip(&bytes)
                .skip(blocks.partition_point(|&k| k < of.start))
                .take_while(|(k, _)| **k < of.end)
                .map(|(_, b)| Ok(b.clone()))
                .collect();
            let whole = assemble(m, at.block, parts).await;
            out.push(whole.map_err(|_| Error::NotAdmitted)?);
        }
        Ok(out)
    }

    /// The blocks of `r` (whole blocks), each here.
    async fn spare_run(&self, at: Blocks, r: &Range<u64>) -> Result<Vec<Bytes>> {
        for _ in 0..TRIES {
            let parts = match self.admitted(r, || self.at_hand(at, r)).await? {
                Admitted::AtHand(parts) => parts,
                Admitted::Slot(t) => {
                    let ranges = std::slice::from_ref(r);
                    match self
                        .blocks_of(&t, at, ranges, Access::Tiles)
                        .pop()
                        .flatten()
                    {
                        Some(parts) => parts,
                        None => continue,
                    }
                }
            };
            let got = try_join_all(parts.into_iter().map(|p| async {
                match p {
                    Ok(b) => Ok(b),
                    Err(f) => f.await,
                }
            }));
            match got.await {
                Ok(got) => return Ok(got),
                Err(Missed::Failed(e)) => return Err(error_of_one(e)),
                Err(Missed::Absent) => {}
            }
        }
        Err(Error::NotAdmitted)
    }

    /// Exactly the bytes of `m`.
    async fn spare_exact(&self, at: Blocks, m: &Range<u64>) -> Result<Bytes> {
        if m.is_empty() {
            return Ok(Bytes::new());
        }
        let ahead = self.ahead_of(at);
        let here = || {
            let chunks =
                ahead.and_then(|a| Some(Source::Parts(a.chunks, self.at_hand(a.chunks, m)?)));
            let blocks = || Some(Source::Parts(at, self.at_hand(at, m)?));
            let flight = || Some(Source::Flight(self.exact_flight(m)?));
            let disk = || {
                let d = self.target.disk.as_deref()?;
                (d.has(m) == Some(true)).then(|| Source::Disk(d.read(m.clone())))
            };
            chunks.or_else(blocks).or_else(flight).or_else(disk)
        };
        for _ in 0..TRIES {
            let from = match self.admitted(m, here).await? {
                Admitted::AtHand(from) => from,
                Admitted::Slot(t) => Source::Flight(self.exact(&t, m)),
            };
            if let Some(b) = self.held(m, from).await? {
                return Ok(b);
            }
        }
        Err(Error::NotAdmitted)
    }

    /// What `here` finds of the bytes `r`, looked for again when a request for some of them is
    /// recorded, or a request slot no read needs, held by the target the requests are then sent
    /// for. It leaves nothing behind when it is dropped.
    async fn admitted<T>(
        &self,
        r: &Range<u64>,
        here: impl Fn() -> Option<T>,
    ) -> Result<Admitted<T>> {
        let limiter = &self.store.limiter;
        let own = self.target.slots.as_ref();
        let mut changes = limiter.changes().listener(self.id, r.clone());
        poll_fn(|cx| {
            // before the looks: a change after them is told
            let turn = changes.listen(cx);
            if let Some(found) = here() {
                if turn {
                    changes.pass();
                }
                return Poll::Ready(Ok(Admitted::AtHand(found)));
            }
            if limiter.spare_slots() == 0 {
                return Poll::Ready(Err(Error::NotAdmitted));
            }
            match limiter.try_spare(own) {
                Some(slot) => Poll::Ready(Ok(Admitted::Slot(Target {
                    reserved: Some(Arc::new(Reserved::new(slot))),
                    ..self.target.clone()
                }))),
                None => {
                    // the slot may be of use for another back-end
                    if turn && own.is_some_and(|s| s.free() == 0) {
                        changes.pass();
                    }
                    Poll::Pending
                }
            }
        })
        .await
    }
}

/// What a spare fetch gets.
enum Admitted<T> {
    /// The bytes are here, or on their way.
    AtHand(T),
    /// It may send a request for this target.
    Slot(Target),
}

#[cfg(test)]
mod tests;
