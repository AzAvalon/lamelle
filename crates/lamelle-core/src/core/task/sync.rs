//! Runtime-independent admission for tasks and store requests, and a channel
//! that carries one value from the request that fetched some bytes to a request that waited for
//! them. Both wake their waiter through its `Waker`, so they work on any executor and in a
//! browser.

use std::{
    collections::VecDeque,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
};

use crate::core::sync::lock;

/// A counted set of slots, handed out in the order they were asked for.
pub(crate) struct Semaphore {
    limit: usize,
    state: Mutex<State>,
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
    pub(crate) fn new(slots: usize) -> Arc<Semaphore> {
        Arc::new(Semaphore {
            limit: slots,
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
    pub(crate) fn try_acquire(self: &Arc<Self>) -> Option<Permit> {
        let mut s = lock(&self.state);
        if s.free == 0 {
            return None;
        }
        s.free -= 1;
        Some(Permit(self.clone()))
    }

    /// A slot, once those who asked before have theirs.
    pub(crate) fn acquire(self: &Arc<Self>) -> Acquire {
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
        if let Some(w) = waker {
            w.wake();
        }
    }

    pub(crate) fn stats(&self) -> TaskStats {
        let state = lock(&self.state);
        TaskStats {
            limit: self.limit,
            active: self.limit - state.free,
            waiting: state.waiting.iter().filter(|w| !w.granted).count(),
        }
    }

    #[cfg(test)]
    fn free(&self) -> usize {
        lock(&self.state).free
    }
}

/// One slot of a [`Semaphore`], given back when dropped.
pub(crate) struct Permit(Arc<Semaphore>);

/// Admission for engine-spawned demand tasks, excluding storage and decode jobs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TaskStats {
    /// Maximum simultaneous grants.
    pub limit: usize,
    /// Grants held by tasks or reserved for woken callers.
    pub active: usize,
    /// Caller futures still waiting for a grant.
    pub waiting: usize,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// The wait for a slot. Dropped before it got one, it leaves the queue; dropped with a slot it
/// had not taken yet, it hands the slot on.
pub(crate) struct Acquire {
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

/// A channel for one value. The receiver gets `None` when the sender is dropped without
/// sending.
pub(crate) fn oneshot<T>() -> (Sender<T>, Receiver<T>) {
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

pub(crate) struct Sender<T>(Arc<Mutex<Chan<T>>>);

impl<T> Sender<T> {
    /// Hands `value` to the receiver; gives it back when the receiver is gone.
    pub(crate) fn send(self, value: T) -> Result<(), T> {
        let mut c = lock(&self.0);
        if c.receiver_gone {
            return Err(value);
        }
        c.value = Some(value);
        Ok(())
        // the receiver is woken when `self` drops, below
    }

    /// Nobody waits for the value any more.
    pub(crate) fn is_closed(&self) -> bool {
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

pub(crate) struct Receiver<T>(Arc<Mutex<Chan<T>>>);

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
        let sem = Semaphore::new(2);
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
        let sem = Semaphore::new(1);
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
        let sem = Semaphore::new(1);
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
        let sem = Semaphore::new(2);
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

    /// Threads taking and giving back slots never hold more than there are, and none is lost.
    #[test]
    fn slots_hold_under_threads() {
        let sem = Semaphore::new(3);
        let held = Arc::new(AtomicUsize::new(0));
        thread::scope(|s| {
            for _ in 0..8 {
                let (sem, held) = (sem.clone(), held.clone());
                s.spawn(move || {
                    for _ in 0..200 {
                        let p = block_on(sem.acquire());
                        assert!(held.fetch_add(1, Ordering::SeqCst) < 3);
                        thread::yield_now();
                        held.fetch_sub(1, Ordering::SeqCst);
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
