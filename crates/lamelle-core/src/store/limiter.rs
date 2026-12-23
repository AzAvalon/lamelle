//! Request slots, and the merging of queued requests ("group commit"). A store sends at most
//! `max_requests` requests at once, and at most `max_requests_per_backend` to one back-end:
//! stores answer overload with errors, and more requests do not add throughput. When every
//! slot is taken, requests queue anyway: a request that waits records its range here, and the
//! first request of an object to get a slot takes along the queued requests for nearby bytes of
//! the same object (the merge rule of a batch), sends one GET for all of them, and hands each
//! its slice. No timer and no added latency: only requests that would have waited are merged,
//! and none waits longer than for its own slot.

use std::{
    collections::HashMap,
    future::poll_fn,
    ops::Range,
    pin::pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
};

use bytes::Bytes;
use futures_util::future::{Either, select};

use super::{
    backend::{Backend, Remote, WHOLE, whole},
    disk::DiskObject,
    flights::error_of_one,
    request::joins,
    stats::{Meter, Seen},
    sync::{Permit, Semaphore, Sender, oneshot},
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
    _backend: Option<Permit>,
    _store: Permit,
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
        Limiter {
            all: Semaphore::new(max),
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
        let (_, slots) = all
            .entry(backend.address())
            .or_insert_with(|| (backend.downgrade(), Semaphore::new(self.per_backend)));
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
            _backend: own,
            _store: self.all.try_acquire()?,
        })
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
        let want = r.end - r.start;
        self.count(want);
        let get = self.meter.get(want);
        let got = t
            .backend
            .get_blocks(&t.key, t.version.as_ref(), r.clone(), block)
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
        match self.send(t, m.clone(), size).await {
            Ok(reply) => {
                for w in along {
                    let _ = w.tx.send(Ok(split(&reply, size, &m, &w.range, w.block)));
                }
                Ok(split(&reply, size, &m, &r, block))
            }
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
/// reply of many. A request for one buffer ([`WHOLE`]) gets a slice: nothing keeps it.
fn split(reply: &[Bytes], size: usize, m: &Range<u64>, r: &Range<u64>, block: usize) -> Vec<Bytes> {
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
        return vec![part];
    }
    part.chunks(block).map(Bytes::copy_from_slice).collect()
}

#[cfg(test)]
mod tests {
    use std::task::{Context, Waker};

    use futures_util::future::join_all;
    use rstest::rstest;

    use super::*;
    use crate::{
        core::{error::StorageClass, task::block_on},
        store::{mem::MemBackend, policy::MERGE_GAP, sync::Receiver},
    };

    fn limiter() -> Limiter {
        Limiter::new(64, 0, MERGE_GAP)
    }

    fn target(mem: &Arc<MemBackend>, key: &str) -> Target {
        Target {
            backend: Remote::Handed(mem.clone()),
            key: Arc::from(key),
            version: None,
            slots: None,
            disk: None,
            seen: None,
        }
    }

    fn data(n: u32) -> Vec<u8> {
        (0..n).map(|i| (i * 31 % 251) as u8).collect()
    }

    fn cut(data: &[u8], r: &Range<u64>) -> Vec<u8> {
        data[saturating_usize(r.start)..saturating_usize(r.end)].to_vec()
    }

    fn key_of(t: &Target) -> Key {
        (t.backend.address(), t.key.clone(), t.version.clone())
    }

    fn queue_len(l: &Limiter, key: &Key) -> usize {
        lock(&l.queued).get(key).map_or(0, Vec::len)
    }

    /// Requests queued behind full slots for nearby bytes of one object go out as one GET, and
    /// each gets exactly its bytes; a request far from them stays apart.
    #[test]
    fn queued_neighbours_share_one_request() {
        let data = data(4 << 20);
        let mem = Arc::new(MemBackend::default());
        mem.put("q", data.clone());
        let l = limiter();
        let t = target(&mem, "q");
        // every slot taken: the requests below queue
        let held: Vec<Slot> = (0..64).map(|_| l.try_slot(None).unwrap()).collect();
        assert!(l.try_slot(None).is_none());
        let mut ranges: Vec<Range<u64>> =
            (0..8u64).map(|i| i * 10_000..i * 10_000 + 5_000).collect();
        ranges.push(3 << 20..(3 << 20) + 100);
        let mut tasks: Vec<_> = ranges
            .iter()
            .map(|r| Box::pin(l.get(&t, r.clone())))
            .collect();
        let mut cx = Context::from_waker(Waker::noop());
        for task in &mut tasks {
            assert!(task.as_mut().poll(&mut cx).is_pending());
        }
        let key = key_of(&t);
        assert_eq!(queue_len(&l, &key), ranges.len());
        assert_eq!(mem.gets(), 0);
        drop(held);
        let got = block_on(join_all(tasks));
        for (r, b) in ranges.iter().zip(got) {
            assert_eq!(&b.unwrap()[..], &cut(&data, r)[..], "{r:?}");
        }
        assert_eq!(l.counts().2, 7);
        assert_eq!(queue_len(&l, &key), 0);
        assert!(!lock(&l.queued).contains_key(&key), "queue emptied");
        // one GET for the eight neighbours, one for the request far away
        assert_eq!(mem.gets(), 2);
        assert_eq!(l.counts().0, 2);
        let mut asked: Vec<Range<u64>> = mem.asked().into_iter().map(|(_, r)| r).collect();
        asked.sort_unstable_by_key(|r| r.start);
        assert_eq!(asked, [0..75_000, 3 << 20..(3 << 20) + 100]);
    }

    /// The request that gets the slot is not always the lowest range: it gets its own bytes
    /// out of the merged reply all the same.
    #[test]
    fn the_leading_request_gets_its_own_slice() {
        let data = data(100_000);
        let mem = Arc::new(MemBackend::default());
        mem.put("q", data.clone());
        let l = Limiter::new(1, 0, MERGE_GAP);
        let t = target(&mem, "q");
        let held = l.try_slot(None).unwrap();
        // the first to queue leads; it is the highest range, then the middle one
        let ranges: [Range<u64>; 3] = [20_000..25_000, 0..5_000, 10_000..15_000];
        let mut tasks: Vec<_> = ranges
            .iter()
            .map(|r| Box::pin(l.get(&t, r.clone())))
            .collect();
        let mut cx = Context::from_waker(Waker::noop());
        for task in &mut tasks {
            assert!(task.as_mut().poll(&mut cx).is_pending());
        }
        drop(held);
        let got = block_on(join_all(tasks));
        for (r, b) in ranges.iter().zip(got) {
            assert_eq!(&b.unwrap()[..], &cut(&data, r)[..], "{r:?}");
        }
        assert_eq!(mem.asked(), [("q".to_string(), 0..25_000)]);
        assert_eq!(l.counts().2, 2);
    }

    /// Requests in blocks that share a GET get blocks of their own, which keep nothing of the others,
    /// whether they are all cut at the same places or not.
    #[rstest]
    #[case::the_same_places(&[(0..2_000, 1_000), (3_000..4_000, 1_000), (5_000..5_500, 1_000)])]
    #[case::other_places(&[(0..2_000, 1_000), (2_500..4_100, 1_000)])]
    #[case::one_block_at_another_place(&[(0..2_000, 1_000), (2_500..3_500, 1_000)])]
    #[case::other_sizes(&[(0..2_000, 1_000), (2_000..2_500, 250), (4_000..4_010, WHOLE)])]
    fn blocks_of_a_shared_reply_are_their_own(#[case] asked: &[(Range<u64>, usize)]) {
        let data = data(5_500);
        let mem = Arc::new(MemBackend::default());
        mem.put("q", data.clone());
        let l = Limiter::new(1, 0, MERGE_GAP);
        let t = target(&mem, "q");
        let held = l.try_slot(None).unwrap();
        let mut tasks: Vec<_> = asked
            .iter()
            .map(|(r, block)| Box::pin(l.get_blocks(&t, r.clone(), *block)))
            .collect();
        let mut cx = Context::from_waker(Waker::noop());
        for task in &mut tasks {
            assert!(task.as_mut().poll(&mut cx).is_pending());
        }
        drop(held);
        let got = block_on(join_all(tasks));
        assert_eq!(mem.gets(), 1);
        for ((r, block), got) in asked.iter().zip(got) {
            let got = got.unwrap();
            assert_eq!(got, cut(&data, r).chunks(*block).collect::<Vec<_>>());
            if *block != WHOLE {
                assert!(got.iter().all(Bytes::is_unique), "{r:?}");
            }
        }
    }

    /// A queue of its own: the key of an object nobody reads.
    fn queue_of(l: &Limiter, ranges: &[(u64, u64)]) -> (Key, Vec<Receiver<Answer>>) {
        let mem = Remote::Handed(Arc::new(MemBackend::default()));
        let key: Key = (mem.address(), Arc::from("take-along"), None);
        let mut rxs = Vec::new();
        let mut q = lock(&l.queued);
        for (i, &(a, b)) in ranges.iter().enumerate() {
            let (tx, rx) = oneshot();
            q.entry(key.clone()).or_default().push(Waiting {
                id: i as u64,
                range: a..b,
                block: WHOLE,
                tx,
            });
            rxs.push(rx);
        }
        (key, rxs)
    }

    fn ranges_of(v: &[Waiting]) -> Vec<(u64, u64)> {
        let mut r: Vec<(u64, u64)> = v.iter().map(|w| (w.range.start, w.range.end)).collect();
        r.sort_unstable();
        r
    }

    /// The queued requests a request takes along: the run of merging ranges (the rule of a
    /// batch, 32 KiB apart by default) it falls in, in offset order, and only that run.
    /// `ranges[me]` is the request that got a slot.
    #[rstest]
    #[case::neighbours(&[(0, 10), (20, 30), (100, 110), (10_000_000, 10_000_010)], 2, &[(0, 10), (20, 30)], &[(10_000_000, 10_000_010)])]
    #[case::alone_far_away(&[(0, 10), (20, 30), (5_000_000, 5_000_010)], 2, &[], &[(0, 10), (20, 30)])]
    #[case::first_of_a_run(&[(0, 10), (20, 30), (5_000_000, 5_000_010)], 0, &[(20, 30)], &[(5_000_000, 5_000_010)])]
    #[case::last_of_a_run(&[(5_000_000, 5_000_010), (0, 10), (20, 30)], 2, &[(0, 10)], &[(5_000_000, 5_000_010)])]
    #[case::at_the_gap(&[(0, 10), (10 + 32 * 1024, 10 + 32 * 1024 + 1)], 0, &[(10 + 32 * 1024, 10 + 32 * 1024 + 1)], &[])]
    #[case::one_past_the_gap(&[(0, 10), (11 + 32 * 1024, 12 + 32 * 1024)], 0, &[], &[(11 + 32 * 1024, 12 + 32 * 1024)])]
    #[case::overlapping(&[(0, 100), (50, 60), (0, 100)], 1, &[(0, 100), (0, 100)], &[])]
    #[case::alone(&[(0, 10)], 0, &[], &[])]
    // the useful bytes of the run add up: 60 KiB of gap is bridged after 70 KiB of ranges
    #[case::useful_bytes_add_up(&[(0, 40_000), (50_000, 80_000), (140_000, 140_010)], 0, &[(50_000, 80_000), (140_000, 140_010)], &[])]
    #[case::useful_bytes_of_one_range_do_not_bridge(&[(0, 40_000), (100_000, 100_010)], 0, &[], &[(100_000, 100_010)])]
    #[case::past_the_merge_cap(&[(0, 10), (20, (8 << 20) + 1)], 0, &[], &[(20, (8 << 20) + 1)])]
    fn queued_requests_taken_along(
        #[case] ranges: &[(u64, u64)],
        #[case] me: usize,
        #[case] along: &[(u64, u64)],
        #[case] left: &[(u64, u64)],
    ) {
        let l = limiter();
        let (key, _rxs) = queue_of(&l, ranges);
        let r = ranges[me].0..ranges[me].1;
        let got = l.take_along(&key, me as u64, &r).unwrap();
        assert_eq!(ranges_of(&got), along);
        assert_eq!(l.counts().2, along.len() as u64);
        let q = lock(&l.queued);
        match q.get(&key) {
            Some(rest) => assert_eq!(ranges_of(rest), left),
            None => assert!(left.is_empty(), "queue removed, {left:?} expected"),
        }
    }

    /// Requests whose caller is gone leave the queue and are not taken along; a request no
    /// longer queued (another took it) gets `None`.
    #[test]
    fn gone_and_taken_requests() {
        let l = limiter();
        let (key, mut rxs) = queue_of(&l, &[(0, 10), (20, 30), (40, 50)]);
        // the caller of 20..30 gave up
        drop(rxs.remove(1));
        let got = l.take_along(&key, 0, &(0..10)).unwrap();
        assert_eq!(ranges_of(&got), [(40, 50)]);
        assert!(!lock(&l.queued).contains_key(&key), "emptied");
        assert!(l.take_along(&key, 0, &(0..10)).is_none());
        let (key, _rxs) = queue_of(&l, &[(0, 10)]);
        assert!(
            l.take_along(&key, 7, &(0..10)).is_none(),
            "an id never queued"
        );
    }

    /// A back-end's slots: while its only one is taken, its next request waits, other
    /// back-ends' do not; without a cap of its own (the default) a back-end has none.
    #[test]
    fn requests_to_one_store_wait_for_its_slots() {
        let a = Remote::Handed(Arc::new(MemBackend::default()));
        let b = Remote::Handed(Arc::new(MemBackend::default()));
        assert!(limiter().backend_slots(&a).is_none());
        assert!(Limiter::new(64, 64, MERGE_GAP).backend_slots(&a).is_none());
        let l = Limiter::new(64, 1, MERGE_GAP);
        let one = l.backend_slots(&a).unwrap();
        assert!(Arc::ptr_eq(&one, &l.backend_slots(&a).unwrap()));
        let other = l.backend_slots(&b).unwrap();
        assert!(!Arc::ptr_eq(&one, &other));
        let first = block_on(l.slot(Some(&one)));
        assert!(
            l.try_slot(Some(&one)).is_none(),
            "the back-end's slot is taken"
        );
        assert!(
            l.try_slot(Some(&other)).is_some(),
            "another back-end's request goes"
        );
        assert!(l.try_slot(None).is_some());
        drop(first);
        assert!(l.try_slot(Some(&one)).is_some());
    }

    /// A request that fails fails those it took along with its error: none is sent again.
    #[test]
    fn a_failed_request_fails_those_it_took_along() {
        let data = data(100_000);
        let mem = Arc::new(MemBackend::default());
        mem.put("q", data.clone());
        let l = Limiter::new(1, 0, MERGE_GAP);
        let t = target(&mem, "q");
        let held = l.try_slot(None).unwrap();
        let ranges: Vec<Range<u64>> = (0..3u64).map(|i| i * 1000..i * 1000 + 10).collect();
        let mut tasks: Vec<_> = ranges
            .iter()
            .map(|r| Box::pin(l.get(&t, r.clone())))
            .collect();
        let mut cx = Context::from_waker(Waker::noop());
        for task in &mut tasks {
            assert!(task.as_mut().poll(&mut cx).is_pending());
        }
        mem.fail_next(1);
        drop(held);
        let got = block_on(join_all(tasks));
        for b in &got {
            assert!(
                matches!(b, Err(Error::Storage(e)) if e.class == StorageClass::Server),
                "{b:?}"
            );
        }
        assert_eq!(mem.gets(), 1);
        // the store answers again: so do the requests
        assert_eq!(
            &block_on(l.get(&t, ranges[1].clone())).unwrap()[..],
            &cut(&data, &ranges[1])[..]
        );
    }

    /// The caller of a request that took others along gives it up: they ask alone.
    #[test]
    fn a_request_given_up_leaves_those_it_took_along_to_ask_alone() {
        let data = data(100_000);
        let mem = Arc::new(MemBackend::default());
        mem.put("q", data.clone());
        let l = Limiter::new(1, 0, MERGE_GAP);
        let t = target(&mem, "q");
        let held = l.try_slot(None).unwrap();
        let mut leads = Box::pin(l.get(&t, 0..10));
        let mut taken = Box::pin(l.get(&t, 1000..1010));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(leads.as_mut().poll(&mut cx).is_pending());
        assert!(taken.as_mut().poll(&mut cx).is_pending());
        mem.hold();
        drop(held);
        assert!(leads.as_mut().poll(&mut cx).is_pending());
        assert_eq!(queue_len(&l, &key_of(&t)), 0, "taken along");
        drop(leads);
        mem.release();
        assert_eq!(
            &block_on(taken).unwrap()[..],
            &cut(&data, &(1000..1010))[..]
        );
    }

    /// A caller that gives up while queued leaves the queue, and holds no slot.
    #[test]
    fn a_request_given_up_leaves_the_queue() {
        let mem = Arc::new(MemBackend::default());
        mem.put("q", data(1000));
        let l = Limiter::new(1, 0, MERGE_GAP);
        let t = target(&mem, "q");
        let held = l.try_slot(None).unwrap();
        let key = key_of(&t);
        {
            let mut task = Box::pin(l.get(&t, 0..10));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(task.as_mut().poll(&mut cx).is_pending());
            assert_eq!(queue_len(&l, &key), 1);
        }
        assert!(!lock(&l.queued).contains_key(&key));
        drop(held);
        assert!(l.try_slot(None).is_some(), "the slot is free again");
        assert_eq!(mem.gets(), 0);
    }

    /// A reply shorter than the range asked is an error, for the request and for those it
    /// took along.
    #[test]
    fn short_replies_are_refused() {
        let mem = Arc::new(MemBackend::default());
        mem.put("q", data(1000));
        mem.answer_short(true);
        let l = limiter();
        let t = target(&mem, "q");
        match block_on(l.get(&t, 10..20)) {
            Err(Error::Storage(e)) => {
                assert_eq!(e.class, StorageClass::ShortRead)
            }
            other => panic!("{other:?}"),
        }
        // past the end of the object: the store answers what it has
        mem.answer_short(false);
        assert!(block_on(l.get(&t, 990..1010)).is_err());
        assert_eq!(
            &block_on(l.get(&t, 990..1000)).unwrap()[..],
            &data(1000)[990..]
        );
    }

    /// A GET is in the air until its reply, timed and sized once answered, counted failed when
    /// it fails, and cancelled when its caller gives up before its reply.
    #[test]
    fn gets_answered_failed_and_given_up() {
        use crate::store::StoreStats;

        let stats = |l: &Limiter| {
            let mut s = StoreStats::default();
            l.meter().fill(&mut s);
            s
        };
        let mem = Arc::new(MemBackend::default());
        mem.put("q", data(1000));
        let l = limiter();
        let t = target(&mem, "q");
        block_on(l.get(&t, 0..10)).unwrap();
        mem.fail_next(1);
        assert!(block_on(l.get(&t, 0..10)).is_err());
        mem.hold();
        {
            let mut task = Box::pin(l.get(&t, 10..30));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(task.as_mut().poll(&mut cx).is_pending());
            assert_eq!(stats(&l).in_flight, 1);
        }
        mem.release();
        let s = stats(&l);
        assert_eq!((s.in_flight, s.peak_in_flight), (0, 1));
        assert_eq!(
            (s.service.count(), s.sizes.sum(), s.failed, s.cancelled),
            (1, 10, 1, 1)
        );
    }

    /// Requests are counted with the bytes they ask for.
    #[test]
    fn requests_count() {
        let mem = Arc::new(MemBackend::default());
        mem.put("q", data(1000));
        let l = limiter();
        let t = target(&mem, "q");
        block_on(l.get(&t, 0..10)).unwrap();
        block_on(l.get(&t, 100..400)).unwrap();
        assert_eq!(l.counts(), (2, 310, 0));
    }
}
