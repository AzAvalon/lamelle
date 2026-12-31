//! Where the bytes of a read come from. [`RemoteBlob::plan`] cuts a read into requests and
//! decides, once for each, what gives its bytes; [`RemoteBlob::bytes`] waits for them. A source
//! that turns out not to hold them any more (evicted meanwhile) is replaced by a request for
//! exactly those bytes, once: nothing else in the store asks again.

use std::{
    ops::Range,
    sync::{Arc, atomic::Ordering},
};

use bytes::Bytes;
use futures_util::future::{FutureExt, join_all};

use crate::{
    core::{
        error::Result,
        io::{Access, BoxFut},
    },
    store::{
        blob::RemoteBlob,
        blocks::Blocks,
        disk::OnDisk,
        flights::{
            Flight, FlightKey, Lands, Missed, Part, assemble, error_of_one, flight, landing,
        },
        limiter::Target,
        policy::Policy,
        readahead::{Found, Prefetches},
        request::Batch,
    },
};

/// In the key of a flight, what marks exact bytes: no block size has this many bits.
const EXACT: u64 = 63;

/// Ranges at most this far apart are read from disk together, in files read from disk as blocks.
const DISK_GAP: u64 = 4 << 10;

/// What gives the bytes of a request.
pub(super) enum Source {
    /// They are here.
    Held(Bytes),
    /// The disk tier, on a thread that may block.
    Disk(BoxFut<'static, Option<Bytes>>),
    /// Blocks, or readahead chunks, cut as given: each in memory or on its way.
    Parts(Blocks, Vec<Part>),
    /// A request on its way for exactly these bytes.
    Flight(Flight),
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
    /// every request: what it fetches ahead of them is for the caller to start.
    pub(super) fn plan(&self, ranges: &[Range<u64>], why: Access) -> (Vec<Request>, Prefetches) {
        // the policy is read once: another thread may set it while this read goes on
        let policy = self.policy();
        let at = Blocks::of(self.id, &policy);
        let ahead = self.ahead_of(at);
        let (mut requests, absent) = self.on_disk(at, &policy, ranges, why);
        let mut prefetches = Prefetches::new();
        if let Some(a) = ahead {
            for q in &requests {
                prefetches.extend(self.note(a, &q.range, Found::OnDisk, why));
            }
        }
        if absent.is_empty() {
            return (requests, prefetches);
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
                    self.at_hand(a.chunks, &q.range)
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
                prefetches.extend(self.note(a, &q.range, found, why));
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
        let mut found = self.blocks_of(&self.target, at, &need, why).into_iter();
        let from_disk = requests.len();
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
        // blocks that are all in memory are not waited for
        let waits = |q: &Request| match &q.from {
            Source::Parts(_, parts) => parts.iter().any(Result::is_err),
            _ => true,
        };
        if requests[from_disk..].iter().any(waits) {
            self.waits.fetch_add(1, Ordering::Relaxed);
        }
        (requests, prefetches)
    }

    /// The requests that the disk tier serves, and the ranges it does not (indices into `ranges`).
    /// Near ranges are one read only when the bytes between them are on disk too
    /// ([`Batch::of_held`]): else a read with all its bytes there would send a request.
    pub(super) fn on_disk(
        &self,
        at: Blocks,
        policy: &Policy,
        ranges: &[Range<u64>],
        why: Access,
    ) -> (Vec<Request>, Vec<usize>) {
        let Some(disk) = self.target.disk.as_deref() else {
            return (Vec::new(), (0..ranges.len()).collect());
        };
        // bytes that are not in the page cache come as whole blocks here. Of those that are, only the
        // ones asked for: the bytes between them can be eight times those of a tile
        let gap = if policy.disk_blocks {
            DISK_GAP.min(policy.merge_gap)
        } else {
            policy.merge_gap
        };
        let batch = Batch::of_held(ranges, gap, |r| disk.has(r) == Some(true));
        let asked: Vec<Range<u64>> = batch.merged.iter().map(|q| q.range.clone()).collect();
        let mut requests = Vec::new();
        let mut absent = Vec::new();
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
                        let blocks = self.blocks_of(&self.target, at, one, why);
                        match blocks.into_iter().next().flatten() {
                            Some(parts) => Source::Parts(at, parts),
                            None => Source::Disk(disk.read(q.range.clone())),
                        }
                    } else {
                        Source::Disk(disk.read(q.range.clone()))
                    }
                }
            };
            requests.push(Request {
                range: q.range.clone(),
                members: members.to_vec(),
                from,
            });
        }
        (requests, absent)
    }

    /// The bytes of `m`, from `from`, else from the store. A failed request is not sent again:
    /// its error is the read's.
    pub(super) async fn bytes(&self, m: Range<u64>, from: Source) -> Result<Bytes> {
        if let Some(b) = self.held(&m, from).await? {
            return Ok(b);
        }
        self.waits.fetch_add(1, Ordering::Relaxed);
        // like the bytes of any source, those of the flight may be gone when it lands: the store
        // it was sent for was dropped
        match self
            .held(&m, Source::Flight(self.exact(&self.target, &m)))
            .await?
        {
            Some(b) => Ok(b),
            None => self.store.fetch(&self.target, m).await,
        }
    }

    /// The bytes of `m`, if `from` still holds them when they are read.
    pub(super) async fn held(&self, m: &Range<u64>, from: Source) -> Result<Option<Bytes>> {
        // nothing to ask for: stores refuse empty GETs
        if m.is_empty() {
            return Ok(Some(Bytes::new()));
        }
        let got = match from {
            Source::Held(b) => return Ok(Some(b)),
            Source::Disk(read) => return Ok(read.await),
            Source::Exact => return Ok(None),
            Source::Flight(f) => f.await,
            Source::Parts(at, parts) => {
                send(&parts).await;
                let got = assemble(m, at.block, parts).await;
                if got.is_ok() {
                    self.taken(at, m);
                }
                got
            }
        };
        match got {
            Ok(b) => Ok(Some(b)),
            Err(Missed::Failed(e)) => Err(error_of_one(e)),
            Err(Missed::Absent) => Ok(None),
        }
    }

    /// A read took the blocks or chunks (cut as `at`) holding `m`: those speculation brought
    /// count as used ([`StoreStats::prefetch_used_bytes`](crate::store::StoreStats)).
    pub(super) fn taken(&self, at: Blocks, m: &Range<u64>) {
        for k in at.holding(m) {
            self.store.blocks.taken(at.id, k);
        }
    }

    /// The request on its way for exactly the bytes of `m`.
    pub(super) fn exact_flight(&self, m: &Range<u64>) -> Option<Flight> {
        self.store.flights.table().get(&self.exact_key(m))
    }

    fn exact_key(&self, m: &Range<u64>) -> FlightKey {
        (self.id << 6 | EXACT, m.start, m.end)
    }

    /// The request on its way for exactly the bytes of `m`, else a new one to `target`, which the
    /// reads that ask for the same bytes meanwhile join. When it fails, each gets its error.
    pub(super) fn exact(&self, target: &Target, m: &Range<u64>) -> Flight {
        let key = self.exact_key(m);
        let mut air = self.store.flights.table();
        if let Some(f) = air.get(&key) {
            return f;
        }
        let serial = air.serial();
        let lands = Lands::default();
        // without the disk tier nothing keeps the bytes of an exact range: it is cut with its readers
        let t = Target {
            lands: target.disk.is_some().then(|| lands.clone()),
            ..target.clone()
        };
        let (inner, r) = (Arc::downgrade(&self.store), m.clone());
        let work: BoxFut<'static, Result<Bytes, Missed>> = Box::pin(async move {
            let inner = inner.upgrade().ok_or(Missed::Absent)?;
            let got = inner.fetch(&t, r).await;
            inner.flights.landed(serial, [key].into_iter());
            got.map_err(|e| Missed::Failed(Arc::new(e)))
        });
        let (store, keep) = (
            Arc::downgrade(&self.store),
            self.alive.keeper(&self.store.spawner),
        );
        let f = flight(landing(work, lands, move |work| {
            keep(Box::pin(async move {
                let f = work.shared();
                if let Some(store) = store.upgrade() {
                    store.flights.table().again(key, serial, &f);
                }
                let _ = f.await;
                // late, it did not say so itself
                if let Some(store) = store.upgrade() {
                    store.flights.landed(serial, [key].into_iter());
                }
            }));
        }));
        air.insert(key, serial, &f);
        drop(air);
        let changes = self.store.limiter.changes();
        changes.recorded(self.id, std::iter::once(m.clone()));
        f
    }
}

/// Waits for the flights among `parts` together: each sends its request when it is first polled,
/// and a request must not wait for the reply of another.
pub(super) async fn send(parts: &[Part]) {
    join_all(parts.iter().filter_map(|p| p.as_ref().err().cloned())).await;
}
