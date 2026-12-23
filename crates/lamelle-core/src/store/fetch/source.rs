//! Where the bytes of a read come from. [`RemoteBlob::plan`] cuts a read into requests and
//! decides, once for each, what gives its bytes; [`RemoteBlob::bytes`] waits for them. A source
//! that turns out not to hold them any more (evicted meanwhile) is replaced by a request for
//! exactly those bytes, once: nothing else in the store asks again.

use std::{ops::Range, sync::Arc};

use bytes::Bytes;
use futures_util::future::join_all;

use crate::{
    core::{
        error::Result,
        io::{Access, BoxFut},
    },
    store::{
        blob::RemoteBlob,
        blocks::Blocks,
        disk::OnDisk,
        flights::{Flight, FlightKey, Missed, Part, assemble, error_of_one, flight},
        readahead::Found,
        request::Batch,
    },
};

/// In the key of a flight, what marks exact bytes: no block size has this many bits.
const EXACT: u64 = 63;

/// What gives the bytes of a request.
pub(super) enum Source {
    /// They are here.
    Held(Bytes),
    /// The disk tier, on a thread that may block.
    Disk(BoxFut<'static, Option<Bytes>>),
    /// Blocks, or readahead chunks, cut as given: each in memory or on its way.
    Parts(Blocks, Vec<Part>),
    /// A request for exactly these bytes, or the one that is bringing them already.
    Exact,
}

/// One request of a read.
pub(super) struct Request {
    pub range: Range<u64>,
    /// The ranges of the read it serves: indices into them.
    pub members: Vec<usize>,
    pub from: Source,
}

impl RemoteBlob {
    /// The requests that serve `ranges`, and where each finds its bytes: on disk, else in the
    /// readahead chunks or the blocks in memory or on their way, else in the store. Requests for
    /// blocks are recorded as flights here, and sent when they are awaited. Readahead is told of
    /// every request.
    pub(super) fn plan(&self, ranges: &[Range<u64>], why: Access) -> Vec<Request> {
        // the policy is read once: another thread may set it while this read goes on
        let policy = self.policy();
        let at = Blocks::of(self.id, &policy);
        let ahead = self.ahead_of(at);
        let mut requests = Vec::new();

        // What is on disk is read there. Near ranges are one read only when the bytes between them
        // are on disk too: else a read with all its bytes there would send a request.
        let mut absent: Vec<usize> = Vec::new();
        if let Some(disk) = self.target.disk.as_deref() {
            let batch = Batch::of_held(ranges, policy.merge_gap, |r| disk.has(r) == Some(true));
            let asked: Vec<Range<u64>> = batch.merged.iter().map(|q| q.range.clone()).collect();
            for (q, got) in batch.merged.iter().zip(disk.read_nowait(&asked)) {
                let members = &batch.order[q.members.clone()];
                let from = match got {
                    Ok(Some(b)) => Source::Held(b),
                    Ok(None) => {
                        absent.extend(members);
                        continue;
                    }
                    Err(OnDisk) => {
                        let here = &self.store.blocks;
                        if let Some(b) = here.range(at.id, at.block, self.len, &q.range) {
                            Source::Held(b)
                        } else if policy.disk_blocks
                            && disk.has(&at.whole(&q.range, self.len)) == Some(true)
                        {
                            // a file whose tiles are many small ranges reads the blocks holding them
                            // from disk, and the next tiles find them in memory: only when they are
                            // there whole, or a read whose bytes are on disk would send a request
                            let one = std::slice::from_ref(&q.range);
                            let blocks = self.blocks_of(at, one, why);
                            match blocks.into_iter().next().flatten() {
                                Some(parts) => Source::Parts(at, parts),
                                None => Source::Disk(disk.read(q.range.clone())),
                            }
                        } else {
                            Source::Disk(disk.read(q.range.clone()))
                        }
                    }
                };
                if let Some(a) = ahead {
                    self.note(a, &q.range, Found::OnDisk, why);
                }
                requests.push(Request {
                    range: q.range.clone(),
                    members: members.to_vec(),
                    from,
                });
            }
            if absent.is_empty() {
                return requests;
            }
        } else {
            absent.extend(0..ranges.len());
        }

        // the others share requests over the policy's gap
        let rest: Vec<Range<u64>> = absent.iter().map(|&i| ranges[i].clone()).collect();
        let blocks = policy.block_reads || why == Access::Metadata;
        let batch = Batch::of(&rest, policy.merge_gap, blocks);
        // the readahead chunks first: a request they do not hold whole may start a prefetch that
        // brings its own blocks too, which it then joins
        let chunked: Vec<Option<Source>> = batch
            .merged
            .iter()
            .map(|q| {
                let a = ahead?;
                let parts = if why == Access::Metadata {
                    None
                } else {
                    self.chunked(a, &q.range)
                };
                let found = if parts.is_some() {
                    let useful = batch.order[q.members.clone()]
                        .iter()
                        .map(|&i| rest[i].end - rest[i].start)
                        .sum();
                    Found::InChunks { useful }
                } else {
                    Found::Nowhere
                };
                self.note(a, &q.range, found, why);
                parts.map(|p| Source::Parts(a.chunks, p))
            })
            .collect();
        // then blocks: in the files read by blocks, or when they all are in memory
        let in_blocks: Vec<bool> = batch
            .merged
            .iter()
            .zip(&chunked)
            .map(|(q, c)| c.is_none() && (blocks || self.cached(at, &q.range)))
            .collect();
        let need: Vec<Range<u64>> = batch
            .merged
            .iter()
            .zip(&in_blocks)
            .filter(|(_, b)| **b)
            .map(|(q, _)| q.range.clone())
            .collect();
        let mut found = self.blocks_of(at, &need, why).into_iter();
        for ((q, chunks), in_blocks) in batch.merged.iter().zip(chunked).zip(in_blocks) {
            let from = if in_blocks {
                found.next().flatten().map(|p| Source::Parts(at, p))
            } else {
                chunks
            };
            requests.push(Request {
                range: q.range.clone(),
                members: batch.order[q.members.clone()]
                    .iter()
                    .map(|&i| absent[i])
                    .collect(),
                from: from.unwrap_or(Source::Exact),
            });
        }
        requests
    }

    /// The bytes of `m`, from `from`, else from the store. A failed request is not sent again:
    /// its error is the read's.
    pub(super) async fn bytes(&self, m: Range<u64>, from: Source) -> Result<Bytes> {
        // nothing to ask for: stores refuse empty GETs
        if m.is_empty() {
            return Ok(Bytes::new());
        }
        let got = match from {
            Source::Held(b) => Some(b),
            Source::Disk(read) => read.await,
            Source::Parts(at, parts) => {
                send(&parts).await;
                match assemble(&m, at.block, parts).await {
                    Ok(b) => {
                        self.taken(at, &m);
                        Some(b)
                    }
                    Err(Missed::Failed(e)) => return Err(error_of_one(e)),
                    Err(Missed::Absent) => None,
                }
            }
            Source::Exact => None,
        };
        match got {
            Some(b) => Ok(b),
            None => self.exact(m).await,
        }
    }

    /// A read took the blocks or chunks (cut as `at`) holding `m`: those speculation brought
    /// count as used ([`StoreStats::prefetch_used_bytes`](crate::store::StoreStats)).
    pub(super) fn taken(&self, at: Blocks, m: &Range<u64>) {
        for k in at.holding(m) {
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

/// Waits for the flights among `parts` together: each sends its request when it is first polled,
/// and a request must not wait for the reply of another.
pub(super) async fn send(parts: &[Part]) {
    join_all(parts.iter().filter_map(|p| p.as_ref().err().cloned())).await;
}
