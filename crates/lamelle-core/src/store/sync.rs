//! What the store waits on without a runtime: a fair semaphore for request slots, and a channel
//! that carries one value from the request that fetched some bytes to a request that waited for
//! them. Both wake their waiter through its `Waker`, so they work on any executor and in a
//! browser. [`Changes`] wakes the fetches that wait without a place in the queue for slots.

use std::{
    collections::VecDeque,
    ops::Range,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    task::{Context, Poll, Waker},
};

use crate::core::sync::lock;

/// A counted set of slots, handed out in the order they were asked for.
pub(super) struct Semaphore {
    state: Mutex<State>,
    /// Told of every slot that becomes free.
    freed: Arc<Changes>,
}

struct State {
    free: usize,
    /// The id of the next waiter.
    next: u64,
    /// In arrival order. A freed slot goes to the first one that has none yet.
    waiting: VecDeque<Waiter>,
}

struct Waiter {
    id: u64,
    waker: Waker,
    /// A slot was given to it; it takes it at its next poll.
    granted: bool,
}

impl Semaphore {
    pub(super) fn new(slots: usize, freed: Arc<Changes>) -> Arc<Semaphore> {
        Arc::new(Semaphore {
            freed,
            state: Mutex::new(State {
                free: slots,
                next: 0,
                waiting: VecDeque::new(),
            }),
        })
    }

    /// A slot when one is free. A slot is free only when nobody waits for one: a freed slot
    /// goes to the first waiter that has none, so while requests queue there is none to take.
    /// A waiter that was given its slot and has not taken it yet does not stand in the way.
    pub(super) fn try_acquire(self: &Arc<Self>) -> Option<Permit> {
        self.try_acquire_leaving(0)
    }

    /// [`Semaphore::try_acquire`] when `left` slots stay free after it.
    pub(super) fn try_acquire_leaving(self: &Arc<Self>, left: usize) -> Option<Permit> {
        let mut s = lock(&self.state);
        if s.free <= left {
            return None;
        }
        s.free -= 1;
        Some(Permit(self.clone()))
    }

    /// A slot, once those who asked before have theirs.
    pub(super) fn acquire(self: &Arc<Self>) -> Acquire {
        Acquire {
            sem: self.clone(),
            id: None,
        }
    }

    /// Gives a slot back: to the first waiter without one, else to the free ones.
    fn release(&self) {
        let waker = {
            let mut s = lock(&self.state);
            match s.waiting.iter_mut().find(|w| !w.granted) {
                Some(w) => {
                    w.granted = true;
                    Some(w.waker.clone())
                }
                None => {
                    s.free += 1;
                    None
                }
            }
        };
        // woken once the lock is released: a waiter woken at once does not find it held
        match waker {
            Some(w) => w.wake(),
            None => self.freed.freed(),
        }
    }

    /// The slots free now: none while somebody waits for one.
    pub(super) fn free(&self) -> usize {
        lock(&self.state).free
    }
}

/// One slot of a [`Semaphore`], given back when dropped.
pub(super) struct Permit(Arc<Semaphore>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// The wait for a slot. Dropped before it got one, it leaves the queue; dropped with a slot it
/// had not taken yet, it hands the slot on.
pub(super) struct Acquire {
    sem: Arc<Semaphore>,
    /// Its place in the queue, once it had to wait.
    id: Option<u64>,
}

impl Future for Acquire {
    type Output = Permit;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Permit> {
        let sem = self.sem.clone();
        let mut s = lock(&sem.state);
        let Some(id) = self.id else {
            // a free slot means nobody waits without one (`release`): taking it passes nobody
            if s.free > 0 {
                s.free -= 1;
                return Poll::Ready(Permit(sem.clone()));
            }
            let id = s.next;
            s.next += 1;
            s.waiting.push_back(Waiter {
                id,
                waker: cx.waker().clone(),
                granted: false,
            });
            self.id = Some(id);
            return Poll::Pending;
        };
        let Some(at) = s.waiting.iter().position(|w| w.id == id) else {
            // never happens: a waiter leaves the queue only here and in `drop`
            self.id = None;
            drop(s);
            cx.waker().wake_by_ref();
            return Poll::Pending;
        };
        if s.waiting[at].granted {
            s.waiting.remove(at);
            self.id = None;
            return Poll::Ready(Permit(sem.clone()));
        }
        if !s.waiting[at].waker.will_wake(cx.waker()) {
            s.waiting[at].waker = cx.waker().clone();
        }
        Poll::Pending
    }
}

impl Drop for Acquire {
    fn drop(&mut self) {
        let Some(id) = self.id else { return };
        let granted = {
            let mut s = lock(&self.sem.state);
            let at = s.waiting.iter().position(|w| w.id == id);
            at.and_then(|at| s.waiting.remove(at))
                .is_some_and(|w| w.granted)
        };
        if granted {
            self.sem.release();
        }
    }
}

/// What spare fetches wait for: a slot that becomes free, or a request for bytes they want. A free
/// slot wakes one of them, the first that was not woken for one already; a request wakes those
/// whose bytes it brings some of. One that is woken for a slot and does not take it passes the turn
/// on, dropped or not, so that no free slot is left while one of them could take it.
#[derive(Default)]
pub(super) struct Changes {
    /// How many wait: a change nobody waits for costs one load.
    count: AtomicUsize,
    waiting: Mutex<Listening>,
}

#[derive(Default)]
struct Listening {
    next: u64,
    /// In arrival order.
    all: Vec<Waits>,
}

struct Waits {
    id: u64,
    waker: Waker,
    /// The bytes wanted: a range of the object of this id.
    object: u64,
    range: Range<u64>,
    /// Woken for a slot since it last listened.
    turn: bool,
}

impl Changes {
    /// A slot is free. It was given back before, so that who is woken finds it.
    fn freed(&self) {
        self.turn_from(0);
    }

    /// Gives the turn to the first that has none, from the one of id `from` on.
    fn turn_from(&self, from: u64) {
        if self.count.load(SeqCst) == 0 {
            return;
        }
        let waker = {
            let mut waiting = lock(&self.waiting);
            let next = waiting.all.iter_mut().find(|w| w.id >= from && !w.turn);
            next.map(|w| {
                w.turn = true;
                w.waker.clone()
            })
        };
        if let Some(w) = waker {
            w.wake();
        }
    }

    /// Requests for the bytes `ranges` of the object `object` are recorded as on their way.
    pub(super) fn recorded(&self, object: u64, ranges: impl Iterator<Item = Range<u64>> + Clone) {
        if self.count.load(SeqCst) == 0 {
            return;
        }
        let brings = |w: &&Waits| {
            w.object == object
                && ranges
                    .clone()
                    .any(|r| r.start < w.range.end && w.range.start < r.end)
        };
        let wakers: Vec<Waker> = lock(&self.waiting)
            .all
            .iter()
            .filter(brings)
            .map(|w| w.waker.clone())
            .collect();
        for w in wakers {
            w.wake();
        }
    }

    /// The wait for the bytes `range` of the object `object`, told of nothing until it first
    /// listens.
    pub(super) fn listener(self: &Arc<Self>, object: u64, range: Range<u64>) -> Listener {
        Listener {
            changes: self.clone(),
            object,
            range,
            id: None,
        }
    }
}

/// One wait of [`Changes`], until it is dropped.
pub(super) struct Listener {
    changes: Arc<Changes>,
    object: u64,
    range: Range<u64>,
    id: Option<u64>,
}

impl Listener {
    /// Wakes the task of `cx` from now on, at the changes that are for it. To call before each look
    /// at what may change. Whether it was woken for a free slot: if it takes none, it owes a
    /// [`Listener::pass`].
    pub(super) fn listen(&mut self, cx: &Context<'_>) -> bool {
        let mut waiting = lock(&self.changes.waiting);
        let known = self
            .id
            .and_then(|id| waiting.all.iter_mut().find(|w| w.id == id));
        if let Some(w) = known {
            w.waker.clone_from(cx.waker());
            return std::mem::take(&mut w.turn);
        }
        let id = waiting.next;
        waiting.next += 1;
        waiting.all.push(Waits {
            id,
            waker: cx.waker().clone(),
            object: self.object,
            range: self.range.clone(),
            turn: false,
        });
        self.changes.count.store(waiting.all.len(), SeqCst);
        self.id = Some(id);
        false
    }

    /// Leaves the free slot it was woken for to the next one. Those before it looked, or will,
    /// after the slot was free.
    pub(super) fn pass(&self) {
        if let Some(id) = self.id {
            self.changes.turn_from(id + 1);
        }
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let turn = {
            let mut waiting = lock(&self.changes.waiting);
            let at = waiting.all.iter().position(|w| Some(w.id) == self.id);
            let gone = at.map(|at| waiting.all.remove(at));
            self.changes.count.store(waiting.all.len(), SeqCst);
            gone.is_some_and(|w| w.turn)
        };
        if turn {
            self.pass();
        }
    }
}

/// A channel for one value. The receiver gets `None` when the sender is dropped without
/// sending.
pub(super) fn oneshot<T>() -> (Sender<T>, Receiver<T>) {
    let chan = Arc::new(Mutex::new(Chan {
        value: None,
        waker: None,
        sender_gone: false,
        receiver_gone: false,
    }));
    (Sender(chan.clone()), Receiver(chan))
}

struct Chan<T> {
    value: Option<T>,
    waker: Option<Waker>,
    sender_gone: bool,
    receiver_gone: bool,
}

pub(super) struct Sender<T>(Arc<Mutex<Chan<T>>>);

impl<T> Sender<T> {
    /// Hands `value` to the receiver; gives it back when the receiver is gone.
    pub(super) fn send(self, value: T) -> Result<(), T> {
        let mut c = lock(&self.0);
        if c.receiver_gone {
            return Err(value);
        }
        c.value = Some(value);
        Ok(())
        // the receiver is woken when `self` drops, below
    }

    /// Nobody waits for the value any more.
    pub(super) fn is_closed(&self) -> bool {
        lock(&self.0).receiver_gone
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        let waker = {
            let mut c = lock(&self.0);
            c.sender_gone = true;
            c.waker.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }
}

pub(super) struct Receiver<T>(Arc<Mutex<Chan<T>>>);

impl<T> Future for Receiver<T> {
    type Output = Option<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        let mut c = lock(&self.0);
        if let Some(v) = c.value.take() {
            return Poll::Ready(Some(v));
        }
        if c.sender_gone {
            return Poll::Ready(None);
        }
        c.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        lock(&self.0).receiver_gone = true;
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::pin,
        sync::atomic::{AtomicUsize, Ordering},
        task::Wake,
        thread,
    };

    use super::*;
    use crate::core::task::block_on;

    /// A waker counting its wakes.
    #[derive(Default)]
    struct Count(AtomicUsize);

    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn poll<F: Future>(f: Pin<&mut F>, wakes: &Arc<Count>) -> Poll<F::Output> {
        let waker = Waker::from(wakes.clone());
        f.poll(&mut Context::from_waker(&waker))
    }

    /// Slots are taken while free, and come back when their permits drop.
    #[test]
    fn slots_are_counted() {
        let sem = Semaphore::new(2, Arc::default());
        let a = sem.try_acquire().unwrap();
        let b = block_on(sem.acquire());
        assert!(sem.try_acquire().is_none());
        drop(a);
        assert_eq!(sem.free(), 1);
        let c = sem.try_acquire().unwrap();
        drop((b, c));
        assert_eq!(sem.free(), 2);
    }

    /// Waiters get their slots in the order they asked, and while one waits, a free slot is
    /// not taken past it.
    #[test]
    fn waiters_are_served_in_order() {
        let sem = Semaphore::new(1, Arc::default());
        let held = sem.try_acquire().unwrap();
        let wakes = Arc::new(Count::default());
        let (mut first, mut second) = (pin!(sem.acquire()), pin!(sem.acquire()));
        assert!(poll(first.as_mut(), &wakes).is_pending());
        assert!(poll(second.as_mut(), &wakes).is_pending());
        drop(held);
        assert_eq!(wakes.0.load(Ordering::Relaxed), 1, "the first waiter only");
        assert!(
            sem.try_acquire().is_none(),
            "the slot is the first waiter's"
        );
        assert!(poll(second.as_mut(), &wakes).is_pending());
        let Poll::Ready(p) = poll(first.as_mut(), &wakes) else {
            panic!("the first waiter has the slot");
        };
        assert!(sem.try_acquire().is_none(), "the second still waits");
        drop(p);
        assert!(poll(second.as_mut(), &wakes).is_ready());
    }

    /// A waiter that gives up leaves the queue; one that gives up with a slot it had not taken
    /// hands it to the next.
    #[test]
    fn waiters_that_give_up_lose_no_slot() {
        let sem = Semaphore::new(1, Arc::default());
        let held = sem.try_acquire().unwrap();
        let wakes = Arc::new(Count::default());
        {
            let mut gone = pin!(sem.acquire());
            assert!(poll(gone.as_mut(), &wakes).is_pending());
        }
        drop(held);
        assert_eq!(sem.free(), 1, "nobody waited any more");
        let held = sem.try_acquire().unwrap();
        let mut next = pin!(sem.acquire());
        {
            let mut granted = pin!(sem.acquire());
            assert!(poll(granted.as_mut(), &wakes).is_pending());
            assert!(poll(next.as_mut(), &wakes).is_pending());
            drop(held);
            // granted, and dropped before it polled again
        }
        let got = poll(next.as_mut(), &wakes);
        assert!(got.is_ready());
        assert_eq!(sem.free(), 0);
        drop(got);
        assert_eq!(sem.free(), 1);
    }

    /// A slot freed while the only waiter already has its own is free for the next request:
    /// it does not wait behind a waiter that needs nothing more.
    #[test]
    fn a_free_slot_is_taken_past_a_waiter_that_has_its_own() {
        let sem = Semaphore::new(2, Arc::default());
        let (a, b) = (sem.try_acquire().unwrap(), sem.try_acquire().unwrap());
        let wakes = Arc::new(Count::default());
        let mut w = pin!(sem.acquire());
        assert!(poll(w.as_mut(), &wakes).is_pending());
        drop(a); // given to w
        drop(b); // nobody without a slot: free
        assert_eq!(sem.free(), 1);
        let mut x = pin!(sem.acquire());
        let got = poll(x.as_mut(), &wakes);
        assert!(got.is_ready(), "x waits while a slot is free");
        assert!(sem.try_acquire().is_none(), "w's slot is not free");
        drop(got);
        // and w, never polled again, holds nobody back
        assert!(sem.try_acquire().is_some());
        assert!(poll(w.as_mut(), &wakes).is_ready());
    }

    /// Counts of the wakes of listeners of 10 bytes each of the object 7, one after the other, and
    /// the listeners, which have listened.
    fn listening(changes: &Arc<Changes>, n: u64) -> (Vec<Arc<Count>>, Vec<Listener>) {
        let counts: Vec<Arc<Count>> = (0..n).map(|_| Arc::default()).collect();
        let mut listeners: Vec<Listener> = (0..n)
            .map(|i| changes.listener(7, i * 10..(i + 1) * 10))
            .collect();
        for (l, c) in listeners.iter_mut().zip(&counts) {
            for _ in 0..2 {
                assert!(!l.listen(&Context::from_waker(&Waker::from(c.clone()))));
            }
        }
        (counts, listeners)
    }

    fn told(counts: &[Arc<Count>]) -> Vec<usize> {
        counts.iter().map(|c| c.0.load(Ordering::Relaxed)).collect()
    }

    /// A slot that becomes free wakes one listener, the first without a turn, and none when it goes
    /// to a waiter of the semaphore. A listener that leaves or takes no slot passes its turn on.
    #[test]
    fn a_free_slot_wakes_one_listener() {
        let changes = Arc::new(Changes::default());
        let sem = Semaphore::new(1, changes.clone());
        let (counts, mut listeners) = listening(&changes, 5);
        let held = sem.try_acquire().unwrap();
        let mut next = pin!(sem.acquire());
        assert!(poll(next.as_mut(), &Arc::default()).is_pending());
        drop(held);
        assert_eq!(told(&counts), [0; 5], "the slot went to the waiter");
        drop(poll(next.as_mut(), &Arc::default()));
        assert_eq!(told(&counts), [1, 0, 0, 0, 0]);
        drop(sem.try_acquire());
        assert_eq!(told(&counts), [1, 1, 0, 0, 0]);
        // the first looks, and takes none
        let waker = Waker::from(counts[0].clone());
        assert!(listeners[0].listen(&Context::from_waker(&waker)));
        listeners[0].pass();
        assert_eq!(told(&counts), [1, 1, 1, 0, 0]);
        // the third leaves before it looks, the last without a turn
        drop(listeners.remove(2));
        assert_eq!(told(&counts), [1, 1, 1, 1, 0]);
        drop(listeners.pop());
        assert_eq!(told(&counts), [1, 1, 1, 1, 0]);
        // the first listens again: it comes before those that were not woken
        drop(sem.try_acquire());
        assert_eq!(told(&counts), [2, 1, 1, 1, 0]);
    }

    /// A request recorded wakes those that want some of its bytes, in its object only.
    #[test]
    fn a_request_wakes_those_that_want_its_bytes() {
        let changes = Arc::new(Changes::default());
        let (counts, _listeners) = listening(&changes, 4);
        changes.recorded(7, [9..11, 30..31].into_iter());
        assert_eq!(told(&counts), [1, 1, 0, 1]);
        changes.recorded(8, std::iter::once(0..40));
        changes.recorded(7, std::iter::once(40..50));
        assert_eq!(told(&counts), [1, 1, 0, 1]);
    }

    /// Threads taking and giving back slots never hold more than there are, and none is lost.
    #[test]
    fn slots_hold_under_threads() {
        let sem = Semaphore::new(3, Arc::default());
        let held = Arc::new(AtomicUsize::new(0));
        thread::scope(|s| {
            for _ in 0..8 {
                let (sem, held) = (sem.clone(), held.clone());
                s.spawn(move || {
                    for _ in 0..200 {
                        let p = block_on(sem.acquire());
                        assert!(held.fetch_add(1, SeqCst) < 3);
                        thread::yield_now();
                        held.fetch_sub(1, SeqCst);
                        drop(p);
                    }
                });
            }
        });
        assert_eq!(sem.free(), 3);
    }

    /// A value sent is received; a sender dropped gives `None`; a receiver dropped closes the
    /// channel and the value comes back.
    #[test]
    fn one_value_crosses_the_channel() {
        let (tx, rx) = oneshot();
        assert!(!tx.is_closed());
        tx.send(7).unwrap();
        assert_eq!(block_on(rx), Some(7));

        let (tx, rx) = oneshot::<u8>();
        drop(tx);
        assert_eq!(block_on(rx), None);

        let (tx, rx) = oneshot();
        drop(rx);
        assert!(tx.is_closed());
        assert_eq!(tx.send(7), Err(7));
    }

    /// A receiver that waits is woken by the value, and by the sender leaving.
    #[test]
    fn a_waiting_receiver_is_woken() {
        let wakes = Arc::new(Count::default());
        let (tx, rx) = oneshot();
        let mut rx = pin!(rx);
        assert!(poll(rx.as_mut(), &wakes).is_pending());
        tx.send(1).unwrap();
        assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
        assert_eq!(poll(rx.as_mut(), &wakes), Poll::Ready(Some(1)));

        let (tx, rx) = oneshot::<u8>();
        let mut rx = pin!(rx);
        assert!(poll(rx.as_mut(), &wakes).is_pending());
        drop(tx);
        assert_eq!(wakes.0.load(Ordering::Relaxed), 2);
        assert_eq!(poll(rx.as_mut(), &wakes), Poll::Ready(None));
    }

    /// Across threads: the receiver parks until the value comes.
    #[test]
    fn a_value_sent_from_another_thread() {
        let (tx, rx) = oneshot();
        let t = thread::spawn(move || tx.send(vec![1u8, 2, 3]));
        assert_eq!(block_on(rx), Some(vec![1, 2, 3]));
        t.join().unwrap().unwrap();
    }
}
