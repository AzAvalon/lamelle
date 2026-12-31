//! Request slots, and the merging of queued requests ("group commit"). A store sends at most
//! `max_requests` requests at once, and at most `max_requests_per_backend` to one back-end:
//! stores answer overload with errors, and more requests do not add throughput. When every
//! slot is taken, requests queue anyway: a request that waits records its range here, and the
//! first request of an object to get a slot takes along the queued requests for nearby bytes of
//! the same object (the merge rule of a batch, with a gap of 32 KiB for every format, iSyntax
//! too), sends one GET for all of them, and hands each its slice. No timer and no added latency:
//! only requests that would have waited are merged, and none waits longer than for its own slot.

use std::{
    collections::HashMap,
    future::poll_fn,
    ops::Range,
    pin::pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use bytes::Bytes;
use futures_util::future::{Either, select};

use super::{
    backend::{Backend, Remote, WHOLE, whole},
    disk::DiskObject,
    flights::{Lands, error_of_one},
    request::joins,
    stats::{Meter, Seen},
    sync::{Changes, Permit, Semaphore, Sender, oneshot},
};
use crate::core::{
    cursor::{saturating_usize, wide},
    error::{Error, Result},
    io::Version,
    sync::lock,
    telemetry::Stamp,
};

/// What ranged GETs ask for: a version of an object. With its version, every GET requires it
/// (`If-Match`): an object replaced while open fails its reads instead of mixing bytes of two
/// versions in the caches, under the old version's key.
#[derive(Clone)]
pub(super) struct Target {
    pub backend: Remote,
    pub key: Arc<str>,
    pub version: Option<Version>,
    /// The back-end's request slots, when it has a cap of its own.
    pub slots: Option<Arc<Semaphore>>,
    /// Its bytes on disk, with the disk tier.
    pub disk: Option<Arc<dyn DiskObject>>,
    /// What its open's GETs fetched, for the bytes fetched again.
    pub seen: Option<Arc<Seen>>,
    /// The slot a spare fetch was given, for every request of this target.
    pub reserved: Option<Arc<Reserved>>,
    /// Told when the request of a flight is sent; `None` when the flight sends several.
    pub lands: Option<Lands>,
}

/// A request slot taken before a fetch knows what it must ask for. The requests of the fetch (the
/// gaps of bytes that are partly on disk) go out on it one after the other. It is given back with
/// the last target that holds it.
pub(super) struct Reserved {
    _slot: Slot,
    /// One permit: the request that is using the slot has it.
    turn: Arc<Semaphore>,
}

impl Reserved {
    pub(super) fn new(slot: Slot) -> Reserved {
        Reserved {
            _slot: slot,
            turn: Semaphore::new(1, Arc::default()),
        }
    }
}

/// A version of an object: its back-end (by address), key and version (only requests for the
/// same version merge: they share its `If-Match`).
type Key = (usize, Arc<str>, Option<Version>);

/// What a queued request is given: its bytes in the blocks it asked for, or the error of the request
/// that took it along.
type Answer = Result<Vec<Bytes>, Arc<Error>>;

/// A request waiting for a slot.
struct Waiting {
    id: u64,
    range: Range<u64>,
    /// The size of the blocks it asks for.
    block: usize,
    tx: Sender<Answer>,
}

/// The slots of one back-end, and what keeps its address its own.
type BackendSlots = (Weak<dyn Backend>, Arc<Semaphore>);

/// A request slot: one of the store's, and one of its back-end's when back-ends have a cap.
/// Taken where a request is sent.
pub(super) struct Slot {
    /// Counted among the spare ones (a spare fetch's, or a part's). Given back first: who is told
    /// that the slot is free finds the count without it.
    spare: Option<Spare>,
    _backend: Option<Permit>,
    _store: Permit,
}

/// One of the slots spare fetches and parts hold, given back when dropped.
struct Spare(Arc<AtomicUsize>);

impl Drop for Spare {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The request slots of one store and the requests waiting for them.
pub(super) struct Limiter {
    /// Requests in flight, all back-ends together.
    all: Arc<Semaphore>,
    max: usize,
    /// Requests in flight to one back-end; 0 when back-ends have no cap of their own.
    per_backend: usize,
    /// The slots of each back-end, by address. The weak reference keeps the address from
    /// being another back-end's while the entry lives.
    backends: Mutex<HashMap<usize, BackendSlots>>,
    /// The gap of the merge rule.
    gap: u64,
    queued: Mutex<HashMap<Key, Vec<Waiting>>>,
    /// The slots spare fetches hold, and the parts of long requests past their first.
    spare: Arc<AtomicUsize>,
    /// What spare fetches wait for: a slot that becomes free, a request recorded as on its way.
    changes: Arc<Changes>,
    next: AtomicU64,
    /// Ranged GETs sent, and the bytes they asked for.
    requests: AtomicU64,
    bytes: AtomicU64,
    /// Requests taken along by another.
    taken_along: AtomicU64,
    /// Second requests sent for slow ones (hedges).
    hedges: AtomicU64,
    /// Fetches started ahead of the reads, which nobody waits for.
    prefetches: AtomicU64,
    /// The timing, sizes and outcomes of the requests, and what the reads made of their bytes.
    meter: Arc<Meter>,
}

/// A request in the queue, removed from it when its caller gives up.
struct Queued<'a> {
    limiter: &'a Limiter,
    key: &'a Key,
    id: u64,
}

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        let mut queued = lock(&self.limiter.queued);
        if let Some(list) = queued.get_mut(self.key) {
            list.retain(|w| w.id != self.id);
            if list.is_empty() {
                queued.remove(self.key);
            }
        }
    }
}

impl Limiter {
    /// A limiter of `max` requests in flight, `per_backend` to one back-end (0, or `max` and
    /// more: no cap of their own), merging queued requests at most `gap` bytes apart.
    pub(super) fn new(max: usize, per_backend: usize, gap: u64) -> Limiter {
        let changes = Arc::new(Changes::default());
        Limiter {
            all: Semaphore::new(max, changes.clone()),
            spare: Arc::default(),
            changes,
            max,
            per_backend,
            backends: Mutex::default(),
            gap,
            queued: Mutex::default(),
            next: AtomicU64::new(0),
            requests: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            taken_along: AtomicU64::new(0),
            hedges: AtomicU64::new(0),
            prefetches: AtomicU64::new(0),
            meter: Arc::default(),
        }
    }

    /// The store's meter: what its requests took and what the reads made of their bytes.
    pub(super) fn meter(&self) -> &Arc<Meter> {
        &self.meter
    }

    /// Requests one back-end may have in flight: its own cap, else the store's.
    pub(super) fn slots_of_one(&self) -> usize {
        if self.per_backend == 0 || self.per_backend >= self.max {
            self.max
        } else {
            self.per_backend
        }
    }

    /// The request slots of `backend`, `None` when back-ends have no cap of their own.
    pub(super) fn backend_slots(&self, backend: &Remote) -> Option<Arc<Semaphore>> {
        if self.per_backend == 0 || self.per_backend >= self.max {
            return None;
        }
        let mut all = lock(&self.backends);
        all.retain(|_, (b, _)| b.strong_count() > 0);
        let (_, slots) = all.entry(backend.address()).or_insert_with(|| {
            (
                backend.downgrade(),
                Semaphore::new(self.per_backend, self.changes.clone()),
            )
        });
        Some(slots.clone())
    }

    /// A request slot, for a back-end of slots `own` ([`Limiter::backend_slots`]). A request
    /// that finds none free is counted as waiting, and its wait timed, from that look on.
    pub(super) async fn slot(&self, own: Option<&Arc<Semaphore>>) -> Slot {
        let mut acquire = pin!(self.acquire(own));
        let mut wait = None;
        let slot = poll_fn(|cx| {
            let got = acquire.as_mut().poll(cx);
            if got.is_pending() && wait.is_none() {
                wait = Some(self.meter.wait());
            }
            got
        })
        .await;
        if let Some(w) = wait {
            w.got();
        }
        slot
    }

    /// [`Limiter::slot`], not measured.
    async fn acquire(&self, own: Option<&Arc<Semaphore>>) -> Slot {
        // the back-end's first: a request waiting for its back-end holds none of the store's
        let own = match own {
            Some(s) => Some(s.acquire().await),
            None => None,
        };
        Slot {
            spare: None,
            _backend: own,
            _store: self.all.acquire().await,
        }
    }

    /// A request slot when one is free and nobody waits for one (the semaphores are fair:
    /// while requests queue, a freed slot goes to the first of them).
    pub(super) fn try_slot(&self, own: Option<&Arc<Semaphore>>) -> Option<Slot> {
        let own = match own {
            Some(s) => Some(s.try_acquire()?),
            None => None,
        };
        Some(Slot {
            spare: None,
            _backend: own,
            _store: self.all.try_acquire()?,
        })
    }

    /// The most request slots spare fetches and parts hold at once, whatever the back-ends: three
    /// quarters of those one back-end may use, rounded down, so that a read finds one that is not
    /// waiting for speculation. None when there is only one.
    pub(super) fn spare_slots(&self) -> usize {
        let slots = self.slots_of_one();
        slots - slots.div_ceil(4)
    }

    /// A request slot for a spare fetch: when one is free, which it is only while no read waits
    /// for it, and spare fetches and parts hold fewer than [`Limiter::spare_slots`].
    pub(super) fn try_spare(&self, own: Option<&Arc<Semaphore>>) -> Option<Slot> {
        // looked at before one is taken: a slot taken and given back would tell the caller of a
        // change, and it would look again for ever
        if self.all.free() == 0 || own.is_some_and(|s| s.free() == 0) {
            return None;
        }
        let spare = self.count_spare()?;
        let mut slot = self.try_slot(own)?;
        slot.spare = Some(spare);
        Some(slot)
    }

    /// A request slot for a part of a long request, past its first: when one is free and a quarter
    /// of the slots, rounded up, stay free after it, the store's and the back-end's. It counts as a
    /// spare one, so a spare fetch sent in parts stays within [`Limiter::spare_slots`].
    pub(super) fn try_part(&self, own: Option<&Arc<Semaphore>>) -> Option<Slot> {
        let spare = self.count_spare()?;
        let own = match own {
            Some(s) => Some(s.try_acquire_leaving(self.per_backend.div_ceil(4))?),
            None => None,
        };
        Some(Slot {
            spare: Some(spare),
            _backend: own,
            _store: self.all.try_acquire_leaving(self.max.div_ceil(4))?,
        })
    }

    /// One more slot among the spare ones, when there may be one more.
    fn count_spare(&self) -> Option<Spare> {
        let most = self.spare_slots();
        self.spare
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < most).then_some(n + 1)
            })
            .ok()?;
        Some(Spare(self.spare.clone()))
    }

    /// The changes a spare fetch waits for.
    pub(super) fn changes(&self) -> &Arc<Changes> {
        &self.changes
    }

    /// Counts one request of `bytes` bytes.
    pub(super) fn count(&self, bytes: u64) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    /// Counts one hedge of a request of `bytes` bytes: a request sent too.
    pub(super) fn count_hedge(&self, bytes: u64) {
        self.count(bytes);
        self.hedges.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts `n` fetches started ahead of the reads.
    pub(super) fn count_prefetches(&self, n: u64) {
        self.prefetches.fetch_add(n, Ordering::Relaxed);
    }

    /// Fetches started ahead of the reads.
    pub(super) fn prefetches(&self) -> u64 {
        self.prefetches.load(Ordering::Relaxed)
    }

    /// Hedges sent.
    pub(super) fn hedges(&self) -> u64 {
        self.hedges.load(Ordering::Relaxed)
    }

    /// (ranged GETs sent, the bytes they asked for, requests another took along).
    pub(super) fn counts(&self) -> (u64, u64, u64) {
        (
            self.requests.load(Ordering::Relaxed),
            self.bytes.load(Ordering::Relaxed),
            self.taken_along.load(Ordering::Relaxed),
        )
    }

    /// One ranged GET of `r`, merged with the requests queued for nearby bytes of the same
    /// object when it has to wait for a slot.
    pub(super) async fn get(&self, t: &Target, r: Range<u64>) -> Result<Bytes> {
        self.get_blocks(t, r, WHOLE).await.map(whole)
    }

    /// [`Limiter::get`] in blocks of `block` bytes (the last one may be shorter), each a buffer
    /// of its own: filled as the body arrives, or copied from the reply when the GET serves
    /// requests that are not cut at the same places ([`split`]).
    pub(super) async fn get_blocks(
        &self,
        t: &Target,
        r: Range<u64>,
        block: usize,
    ) -> Result<Vec<Bytes>> {
        if let Some(reserved) = &t.reserved {
            let _turn = reserved.turn.acquire().await;
            return self.send(t, r, block).await;
        }
        if let Some(_slot) = self.try_slot(t.slots.as_ref()) {
            return self.send(t, r, block).await;
        }
        let key: Key = (t.backend.address(), t.key.clone(), t.version.clone());
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let since = Stamp::now();
        let (tx, rx) = oneshot();
        lock(&self.queued)
            .entry(key.clone())
            .or_default()
            .push(Waiting {
                id,
                range: r.clone(),
                block,
                tx,
            });
        let queued = Queued {
            limiter: self,
            key: &key,
            id,
        };
        let mut rx = pin!(rx);
        let slot = {
            let wait = pin!(self.slot(t.slots.as_ref()));
            match select(wait, rx.as_mut()).await {
                Either::Left((p, _)) => Some(p),
                // another request took this one along: it waited for that one's GET
                Either::Right((Some(got), _)) => {
                    self.meter.waited(since.elapsed_ns());
                    return got.map_err(error_of_one);
                }
                // its caller gave it up: alone, below
                Either::Right((None, _)) => None,
            }
        };
        if let Some(slot) = slot {
            match self.take_along(&key, id, &r) {
                Some(along) => return self.lead(t, r, block, along, slot).await,
                // taken along between the slot and the lock: its bytes are on their way
                None => {
                    drop(slot);
                    if let Some(got) = rx.await {
                        return got.map_err(error_of_one);
                    }
                }
            }
        }
        drop(queued);
        let _slot = self.slot(t.slots.as_ref()).await;
        self.send(t, r, block).await
    }

    /// One ranged GET of the version `t` in blocks of `block` bytes, counted and timed; the
    /// caller holds a request slot. The reply must be the range asked, whole: another one is
    /// never cached nor sliced.
    async fn send(&self, t: &Target, r: Range<u64>, block: usize) -> Result<Vec<Bytes>> {
        // a second request of a flight whose readers left during the first
        if t.lands.as_ref().is_some_and(Lands::given_up) {
            return Err(Error::Cancelled);
        }
        let want = r.end - r.start;
        self.count(want);
        let get = self.meter.get(want);
        let got = t
            .backend
            .get_blocks(
                &t.key,
                t.version.as_ref(),
                r.clone(),
                block,
                t.lands.as_ref(),
            )
            .await;
        match &got {
            Ok(_) => {
                get.answered(want);
                if let Some(seen) = &t.seen {
                    self.meter.refetched(seen.fetched(&r));
                }
            }
            Err(_) => get.failed(),
        }
        got
    }

    /// Removes request `id` from the queue of `key`, with the queued requests that merge with
    /// it by the rule of a batch (ranges in increasing order, each joining the request before
    /// it); `None` when another request already took it along.
    fn take_along(&self, key: &Key, id: u64, r: &Range<u64>) -> Option<Vec<Waiting>> {
        let mut queued = lock(&self.queued);
        let list = queued.get_mut(key)?;
        let me = list.iter().position(|w| w.id == id)?;
        list.swap_remove(me);
        // requests whose caller is gone need nothing
        list.retain(|w| !w.tx.is_closed());
        // (range, index in the queue; None: this request)
        let mut all: Vec<(Range<u64>, Option<usize>)> = list
            .iter()
            .enumerate()
            .map(|(i, w)| (w.range.clone(), Some(i)))
            .chain([(r.clone(), None)])
            .collect();
        all.sort_unstable_by_key(|(x, _)| x.start);
        // the run of merged ranges this request falls in
        let mut run: Vec<Option<usize>> = Vec::new();
        let (mut m, mut useful, mut mine) = (0..0, 0, false);
        for (x, who) in all {
            let len = x.end - x.start;
            if !run.is_empty() && joins(&m, &x, useful, self.gap) {
                m.end = m.end.max(x.end);
                useful += len;
            } else if mine {
                break;
            } else {
                run.clear();
                (m, useful) = (x, len);
            }
            mine |= who.is_none();
            run.push(who);
        }
        let mut taken: Vec<usize> = run.into_iter().flatten().collect();
        // swap_remove from the back: the indices still to take stay valid
        taken.sort_unstable_by(|a, b| b.cmp(a));
        self.taken_along
            .fetch_add(taken.len() as u64, Ordering::Relaxed);
        let along = taken.into_iter().map(|i| list.swap_remove(i)).collect();
        if list.is_empty() {
            queued.remove(key);
        }
        Some(along)
    }

    /// Sends one GET for `r` and the requests taken along, on the slot `r` got; hands each
    /// its bytes, or the error of the GET.
    async fn lead(
        &self,
        t: &Target,
        r: Range<u64>,
        block: usize,
        along: Vec<Waiting>,
        _slot: Slot,
    ) -> Result<Vec<Bytes>> {
        if along.is_empty() {
            return self.send(t, r, block).await;
        }
        let m = along.iter().fold(r.clone(), |m, w| {
            m.start.min(w.range.start)..m.end.max(w.range.end)
        });
        // when they are all cut at the same places, the body fills the blocks each of them keeps
        let fills = along
            .iter()
            .map(|w| (&w.range, w.block))
            .chain([(&r, block)])
            .all(|(x, b)| b == block && at_blocks(&m, x, block));
        let size = if fills { block } else { WHOLE };
        // the disk tier holds what it is handed until it is written: a part of the reply alone
        let is_kept = t.disk.is_some();
        match self.send(t, m.clone(), size).await {
            Ok(reply) => {
                for w in along {
                    let _ =
                        w.tx.send(Ok(split(&reply, size, &m, &w.range, w.block, is_kept)));
                }
                Ok(split(&reply, size, &m, &r, block, is_kept))
            }
            // given up, it was not sent again: those taken along send their own
            Err(e) if t.lands.as_ref().is_some_and(Lands::given_up) => Err(e),
            Err(e) => {
                let e = Arc::new(e);
                for w in along {
                    let _ = w.tx.send(Err(Arc::clone(&e)));
                }
                Err(error_of_one(e))
            }
        }
    }
}

/// Whether `r`, inside `m`, is made of whole blocks of `m` cut every `block` bytes from its start.
fn at_blocks(m: &Range<u64>, r: &Range<u64>, block: usize) -> bool {
    let whole = |p: u64| (p - m.start).is_multiple_of(wide(block));
    whole(r.start) && (r.end == m.end || whole(r.end))
}

/// The bytes `r` in blocks of `block` bytes, from the reply to a GET of `m` in blocks of `size`:
/// blocks of the reply when it was cut as `r` is, else copies, so that a block kept does not keep a
/// reply of many. A request for one buffer ([`WHOLE`]) gets a slice, unless something keeps it
/// (`is_kept`).
fn split(
    reply: &[Bytes],
    size: usize,
    m: &Range<u64>,
    r: &Range<u64>,
    block: usize,
    is_kept: bool,
) -> Vec<Bytes> {
    // the reply is all of `m`, which holds `r`; checked against what is there all the same
    let at = |p: u64| saturating_usize(p - m.start);
    if size == block && at_blocks(m, r, block) {
        let (a, z) = (at(r.start) / size, at(r.end).div_ceil(size));
        return reply.get(a..z).unwrap_or_default().to_vec();
    }
    let part = reply.first().map_or_else(Bytes::new, |b| {
        b.slice(at(r.start).min(b.len())..at(r.end).min(b.len()))
    });
    if block == WHOLE {
        let is_all = r == m;
        return vec![if is_kept && !is_all {
            Bytes::copy_from_slice(&part)
        } else {
            part
        }];
    }
    part.chunks(block).map(Bytes::copy_from_slice).collect()
}

#[cfg(test)]
mod tests;
