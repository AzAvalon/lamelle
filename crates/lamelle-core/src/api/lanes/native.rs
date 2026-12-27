//! The lanes of a native engine: threads, each running the futures it is given together on a
//! small executor of its own.

#[cfg(not(target_arch = "wasm32"))]
mod lanes {
    use std::{
        future::poll_fn,
        panic::AssertUnwindSafe,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Poll, Waker},
        thread,
    };

    use futures_util::{
        FutureExt,
        stream::{FuturesUnordered, StreamExt},
    };

    use crate::core::{
        error::{Error, Result},
        io::BoxFut,
        sync::lock,
        task::{Spawn, block_on},
    };

    /// The futures one thread runs, and how to wake it.
    struct Queue {
        state: Mutex<State>,
    }

    struct State {
        /// Given and not yet taken by the thread.
        new: Vec<BoxFut<'static, ()>>,
        /// The thread's executor, woken when a future is given or the lane closes.
        waker: Option<Waker>,
        /// The engine is gone: the thread ends when its futures have.
        closed: bool,
    }

    impl Queue {
        fn new() -> Arc<Queue> {
            Arc::new(Queue {
                state: Mutex::new(State {
                    new: Vec::new(),
                    waker: None,
                    closed: false,
                }),
            })
        }

        fn push(&self, fut: BoxFut<'static, ()>) {
            let waker = {
                let mut s = lock(&self.state);
                s.new.push(fut);
                s.waker.take()
            };
            if let Some(w) = waker {
                w.wake();
            }
        }

        fn close(&self) {
            let waker = {
                let mut s = lock(&self.state);
                s.closed = true;
                s.waker.take()
            };
            if let Some(w) = waker {
                w.wake();
            }
        }
    }

    /// Runs the futures of `queue` together until the lane is closed and they have all ended.
    /// A future that blocks the thread holds up the others of this thread only. A future that
    /// panics ends there: dropped, it closes what it held (a producer's channels, an open's
    /// sender), and the thread goes on with the others.
    fn run(queue: &Queue) {
        let mut set = FuturesUnordered::new();
        block_on(poll_fn(|cx| {
            loop {
                // the waker is stored with the futures taken, under one lock: a future given
                // after this finds it and wakes the thread
                let closed = {
                    let mut s = lock(&queue.state);
                    set.extend(
                        s.new
                            .drain(..)
                            .map(|f| AssertUnwindSafe(f).catch_unwind().map(drop)),
                    );
                    s.waker = Some(cx.waker().clone());
                    s.closed
                };
                while let Poll::Ready(Some(())) = set.poll_next_unpin(cx) {}
                if !set.is_empty() {
                    return Poll::Pending;
                }
                let s = lock(&queue.state);
                if !s.new.is_empty() {
                    // given while the set ran: take them now
                    continue;
                }
                if closed || s.closed {
                    return Poll::Ready(());
                }
                return Poll::Pending;
            }
        }));
    }

    /// One thread and its queue. The thread is never joined: it ends by itself once its lane
    /// is closed and its futures have ended.
    struct Worker {
        queue: Arc<Queue>,
        thread: Option<thread::JoinHandle<()>>,
        /// Futures given to the thread that have not ended.
        load: Arc<AtomicUsize>,
        /// Those of them that have not begun, and the one that runs now: the others wait for
        /// something, and do not hold up the thread.
        busy: Arc<AtomicUsize>,
    }

    /// One future more in a count of its thread, until it is dropped, panic or not.
    struct Counted(Arc<AtomicUsize>);

    impl Counted {
        fn one(count: &Arc<AtomicUsize>) -> Counted {
            count.fetch_add(1, Ordering::Relaxed);
            Counted(Arc::clone(count))
        }
    }

    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::Relaxed);
        }
    }

    impl Worker {
        fn start(name: String) -> std::io::Result<Worker> {
            let queue = Queue::new();
            let q = Arc::clone(&queue);
            let thread = thread::Builder::new().name(name).spawn(move || run(&q))?;
            Ok(Worker {
                queue,
                thread: Some(thread),
                load: Arc::default(),
                busy: Arc::default(),
            })
        }
    }

    /// The two lanes of a native engine. Dropped with the engine's core, from any thread (one
    /// of its own included): it closes the queues and joins nothing, and each thread ends when
    /// its futures have.
    pub(crate) struct Lanes {
        helper: Worker,
        local: Mutex<Vec<Worker>>,
        local_max: usize,
        next: AtomicUsize,
    }

    /// The lanes of an engine of `local_threads` local-I/O threads (at least one), started as
    /// they are needed; the helper thread starts now.
    ///
    /// # Errors
    ///
    /// The helper thread cannot be started.
    pub(crate) fn default_lanes(local_threads: usize) -> Result<Arc<dyn Spawn>> {
        Ok(Arc::new(Lanes::new(local_threads)?))
    }

    impl Lanes {
        fn new(local_threads: usize) -> Result<Lanes> {
            let helper = Worker::start("lamelle-helper".into()).map_err(Error::Io)?;
            Ok(Lanes {
                helper,
                local: Mutex::new(Vec::new()),
                local_max: local_threads.max(1),
                next: AtomicUsize::new(0),
            })
        }
    }

    impl Spawn for Lanes {
        fn spawn(&self, fut: BoxFut<'static, ()>) {
            self.helper.queue.push(fut);
        }

        /// One more local-I/O thread started while fewer than the maximum run; then the
        /// thread with the fewest futures that run or have not begun, and of those the one with the
        /// fewest that have not ended, the ties taken round robin. A future that blocks its thread
        /// (a whole read of a local slide decodes there) then holds up no other future while a
        /// thread is free, and those that wait (windows prepared ahead whose reads are not near yet)
        /// do not make theirs look busy. A thread that cannot start leaves the future to those that
        /// run, or to the helper when none does.
        fn spawn_blocking(&self, fut: BoxFut<'static, ()>) {
            let i = self.next.fetch_add(1, Ordering::Relaxed) % self.local_max;
            let picked = {
                let mut local = lock(&self.local);
                if i >= local.len()
                    && let Ok(w) = Worker::start(format!("lamelle-local-{}", local.len()))
                {
                    local.push(w);
                }
                let n = local.len();
                (0..n)
                    .map(|k| (i + k) % n)
                    .map(|k| &local[k])
                    .min_by_key(|w| {
                        let [busy, load] = [&w.busy, &w.load].map(|n| n.load(Ordering::Relaxed));
                        (busy, load)
                    })
                    .map(|w| {
                        // counted under the lock: two spawns at once do not pick one idle thread
                        let given = [&w.load, &w.busy].map(Counted::one);
                        (Arc::clone(&w.queue), Arc::clone(&w.busy), given)
                    })
            };
            match picked {
                Some((q, busy, [load, given])) => {
                    let (mut fut, mut given) = (fut, Some(given));
                    q.push(Box::pin(async move {
                        let _load = load;
                        poll_fn(|cx| {
                            let _busy = given.take().unwrap_or_else(|| Counted::one(&busy));
                            fut.as_mut().poll(cx)
                        })
                        .await;
                    }));
                }
                None => self.helper.queue.push(fut),
            }
        }
    }

    impl Drop for Lanes {
        fn drop(&mut self) {
            self.helper.queue.close();
            // detached, not joined: this may run on one of them
            drop(self.helper.thread.take());
            for w in lock(&self.local).iter_mut() {
                w.queue.close();
                drop(w.thread.take());
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use std::{
            future::pending,
            sync::{Arc, Mutex, atomic::Ordering, mpsc},
            thread,
            time::Duration,
        };

        use super::{Lanes, default_lanes};
        use crate::core::{io::BoxFut, sync::lock, task::Spawn};

        fn send_name(tx: mpsc::Sender<String>) -> BoxFut<'static, ()> {
            Box::pin(async move {
                let name = thread::current().name().unwrap_or("").to_string();
                tx.send(name).unwrap();
            })
        }

        /// Waits until no future given to a local-I/O thread of `lanes` is left.
        fn idle(lanes: &Lanes) {
            for _ in 0..1000 {
                let local = lanes.local.lock().unwrap();
                if local.iter().all(|w| w.load.load(Ordering::Relaxed) == 0) {
                    return;
                }
                drop(local);
                thread::sleep(Duration::from_millis(1));
            }
            panic!("a local-I/O thread stays loaded");
        }

        /// Futures run on the helper or on the local-I/O threads, by lane.
        #[test]
        fn each_lane_runs_its_futures_on_its_threads() {
            let lanes = Lanes::new(2).unwrap();
            let (tx, rx) = mpsc::channel();
            lanes.spawn(send_name(tx.clone()));
            assert_eq!(rx.recv().unwrap(), "lamelle-helper");
            let mut local: Vec<String> = (0..4)
                .map(|_| {
                    lanes.spawn_blocking(send_name(tx.clone()));
                    let name = rx.recv().unwrap();
                    idle(&lanes);
                    name
                })
                .collect();
            local.sort();
            assert_eq!(
                local,
                [
                    "lamelle-local-0",
                    "lamelle-local-0",
                    "lamelle-local-1",
                    "lamelle-local-1"
                ]
            );
        }

        /// A future goes to a local-I/O thread with nothing left to run, not to one
        /// still busy with an earlier future, whatever the round robin says.
        #[test]
        fn a_busy_local_thread_is_passed_over() {
            let lanes = Lanes::new(2).unwrap();
            let (tx, rx) = mpsc::channel();
            let (hold_tx, hold_rx) = crate::api::oneshot::oneshot::<()>();
            // the first future starts thread 0 and holds it
            lanes.spawn_blocking(Box::pin(async move {
                hold_rx.await;
            }));
            // the second starts thread 1
            lanes.spawn_blocking(send_name(tx.clone()));
            assert_eq!(rx.recv().unwrap(), "lamelle-local-1");
            for _ in 0..4 {
                idle_but(&lanes, 1);
                lanes.spawn_blocking(send_name(tx.clone()));
                assert_eq!(rx.recv().unwrap(), "lamelle-local-1");
            }
            hold_tx.send(());
        }

        /// A future goes to the thread that can run it, however many futures wait there, not to one
        /// that a single future blocks.
        #[test]
        fn futures_that_wait_are_no_load() {
            let lanes = Lanes::new(2).unwrap();
            let (hold, held) = mpsc::channel::<()>();
            let (began, begins) = mpsc::channel();
            let waits = || lanes.spawn_blocking(Box::pin(pending()));
            // on threads 0, 1 and 0
            waits();
            lanes.spawn_blocking(Box::pin(async move {
                began.send(()).unwrap();
                let _ = held.recv();
            }));
            begins.recv().unwrap();
            waits();
            for _ in 0..1000 {
                if lock(&lanes.local)[0].busy.load(Ordering::Relaxed) == 0 {
                    break;
                }
                thread::sleep(Duration::from_millis(1));
            }
            let (tx, rx) = mpsc::channel();
            lanes.spawn_blocking(send_name(tx));
            let name = rx.recv_timeout(Duration::from_secs(10));
            drop(hold);
            assert_eq!(name.unwrap(), "lamelle-local-0");
        }

        /// Waits until `left` futures given to the local-I/O threads of `lanes` are left.
        fn idle_but(lanes: &Lanes, left: usize) {
            for _ in 0..1000 {
                let local = lanes.local.lock().unwrap();
                if local
                    .iter()
                    .map(|w| w.load.load(Ordering::Relaxed))
                    .sum::<usize>()
                    == left
                {
                    return;
                }
                drop(local);
                thread::sleep(Duration::from_millis(1));
            }
            panic!("the local-I/O threads stay loaded");
        }

        /// A future that waits does not hold up the others of its thread: they run together.
        #[test]
        fn futures_of_one_thread_run_together() {
            let lanes = default_lanes(1).unwrap();
            let (tx, rx) = crate::api::oneshot::oneshot::<()>();
            let (done_tx, done_rx) = mpsc::channel();
            let d = done_tx.clone();
            lanes.spawn(Box::pin(async move {
                rx.await;
                d.send("first").unwrap();
            }));
            lanes.spawn(Box::pin(async move {
                tx.send(());
                done_tx.send("second").unwrap();
            }));
            let got: Vec<&str> = (0..2)
                .map(|_| done_rx.recv_timeout(Duration::from_secs(10)).unwrap())
                .collect();
            assert_eq!(got, ["second", "first"]);
        }

        /// Dropping the lanes ends their threads once their futures have ended, and dropping
        /// them from one of their own futures does not wait on itself.
        #[test]
        fn lanes_dropped_from_their_own_thread_end() {
            let mut lanes = Lanes::new(1).unwrap();
            let helper = lanes.helper.thread.take().unwrap();
            let lanes: Arc<dyn Spawn> = Arc::new(lanes);
            let slot = Arc::new(Mutex::new(Some(Arc::clone(&lanes))));
            drop(lanes);
            let (tx, rx) = mpsc::channel();
            let s = Arc::clone(&slot);
            let fut: BoxFut<'static, ()> = Box::pin(async move {
                // the last reference, dropped on the helper thread
                drop(s.lock().unwrap().take());
                tx.send(()).unwrap();
            });
            let spawner = slot.lock().unwrap().as_ref().map(Arc::clone).unwrap();
            spawner.spawn(fut);
            drop(spawner);
            rx.recv_timeout(Duration::from_secs(10)).unwrap();
            for _ in 0..500 {
                if helper.is_finished() {
                    helper.join().unwrap();
                    return;
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("the helper thread still runs");
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use lanes::*;
