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
        io::{Access, METADATA_BLOCK_BYTES},
    },
    store::{
        blob::RemoteBlob,
        blocks::{Blocks, block_span},
        flights::{Missed, Part, assemble, error_of_one},
        limiter::{Reserved, Target},
        request::{Batch, MAX_REQUEST_BYTES, reply_of},
    },
};

/// Most times one part of a spare fetch asks for bytes that are gone when it comes to read them.
/// Speculation then gives up.
const TRIES: usize = 3;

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
        // cut into requests as the reads are, so that a read of the same ranges is recognised
        let batch = Batch::of(&rest, policy.merge_gap, blocks);
        let fetched = batch.merged.iter().map(|q| async {
            let long =
                why == Access::Metadata && q.range.end - q.range.start > METADATA_BLOCK_BYTES;
            let b = if blocks && !long && self.store.blocks.enabled() {
                self.spare_blocks(at, &q.range).await?
            } else {
                self.spare_exact(at, &q.range).await?
            };
            let members = batch.order[q.members.clone()].iter().map(|&i| absent[i]);
            Ok::<_, Error>((q.range.clone(), members.collect::<Vec<_>>(), b))
        });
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
        let (read, fetched) = try_join(try_join_all(read), try_join_all(fetched)).await?;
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

    /// The bytes of `m` in a file read by blocks. Each run of blocks that are neither in memory nor
    /// on their way is admitted as the one request it is.
    async fn spare_blocks(&self, at: Blocks, m: &Range<u64>) -> Result<Bytes> {
        if m.is_empty() {
            return Ok(Bytes::new());
        }
        let most = (MAX_REQUEST_BYTES / at.block).max(1);
        let mut runs: Vec<(bool, Range<u64>)> = Vec::new();
        for k in at.holding(m) {
            let known = self
                .at_hand(at, &block_span(k, at.block, self.len))
                .is_some();
            match runs.last_mut() {
                Some((same, r)) if *same == known && (known || r.end - r.start < most) => {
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
        let parts: Vec<Part> = parts.into_iter().flatten().map(Ok).collect();
        assemble(m, at.block, parts)
            .await
            .map_err(|_| Error::NotAdmitted)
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
