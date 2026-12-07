//! Running a future to completion on the calling thread. Native targets only: a browser's
//! thread must never wait.

#[cfg(not(target_arch = "wasm32"))]
mod park {
    use std::{
        pin::pin,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        task::{Context, Poll, Wake, Waker},
        thread::{self, Thread},
    };

    /// Wakes the thread blocked in [`block_on`].
    struct Parker {
        thread: Thread,
        /// Set by a wake, cleared by the poll it causes: a wake between the poll and the park
        /// is never lost, and a spurious unpark only polls again once the flag is set.
        woken: AtomicBool,
    }

    impl Wake for Parker {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            if !self.woken.swap(true, Ordering::Release) {
                self.thread.unpark();
            }
        }
    }

    /// Runs `fut` to completion, parking the calling thread while it waits. No runtime: a
    /// future that waits on something must be woken by whoever makes it ready. One allocation
    /// for the waker per call, none per poll.
    pub fn block_on<F: Future>(fut: F) -> F::Output {
        let mut fut = pin!(fut);
        let parker = Arc::new(Parker {
            thread: thread::current(),
            woken: AtomicBool::new(false),
        });
        let waker = Waker::from(parker.clone());
        let mut cx = Context::from_waker(&waker);
        loop {
            if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
                return v;
            }
            while !parker.woken.swap(false, Ordering::Acquire) {
                thread::park();
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use std::{
            sync::{Mutex, atomic::AtomicUsize},
            time::Duration,
        };

        use super::*;
        use crate::core::io::{Access, MemBlob, read};

        /// Pending until `ready` is set by another thread, which then wakes the last waker
        /// it was given.
        struct Gate {
            ready: AtomicBool,
            waker: Mutex<Option<Waker>>,
            polls: AtomicUsize,
        }

        impl Gate {
            fn new() -> Arc<Gate> {
                Arc::new(Gate {
                    ready: AtomicBool::new(false),
                    waker: Mutex::new(None),
                    polls: AtomicUsize::new(0),
                })
            }

            fn open(&self) {
                self.ready.store(true, Ordering::SeqCst);
                if let Some(w) = self.waker.lock().unwrap().take() {
                    w.wake();
                }
            }

            async fn wait(&self) {
                std::future::poll_fn(|cx| {
                    self.polls.fetch_add(1, Ordering::SeqCst);
                    *self.waker.lock().unwrap() = Some(cx.waker().clone());
                    if self.ready.load(Ordering::SeqCst) {
                        Poll::Ready(())
                    } else {
                        Poll::Pending
                    }
                })
                .await;
            }
        }

        #[test]
        fn ready_futures_complete_on_the_first_poll() {
            assert_eq!(block_on(async { 7 }), 7);
            let b = MemBlob::new(&b"abc"[..]);
            assert_eq!(block_on(read(&b, 1..3, Access::Metadata)).unwrap(), "bc");
        }

        /// A future woken from another thread: the caller parks until then, and is polled
        /// again only after the wake.
        #[test]
        fn a_wake_from_another_thread_ends_the_park() {
            let gate = Gate::new();
            let g = gate.clone();
            let opener = thread::spawn(move || {
                thread::sleep(Duration::from_millis(20));
                g.open();
            });
            block_on(gate.wait());
            opener.join().unwrap();
            let polls = gate.polls.load(Ordering::SeqCst);
            assert!((1..=2).contains(&polls), "{polls} polls");
        }

        /// A future that wakes itself before returning `Pending` is polled again at once.
        #[test]
        fn self_wakes_are_not_lost() {
            let mut left = 1000;
            let n = block_on(std::future::poll_fn(|cx| {
                if left == 0 {
                    return Poll::Ready(1000);
                }
                left -= 1;
                cx.waker().wake_by_ref();
                cx.waker().wake_by_ref();
                Poll::Pending
            }));
            assert_eq!(n, 1000);
        }

        /// Wakers cloned and woken many times, from many threads, while the caller parks.
        #[test]
        #[cfg_attr(miri, ignore = "many threads: slow under Miri")]
        fn concurrent_wakes_finish_every_wait() {
            for _ in 0..20 {
                let gate = Gate::new();
                let wakers: Vec<_> = (0..4)
                    .map(|_| {
                        let g = gate.clone();
                        thread::spawn(move || {
                            for _ in 0..50 {
                                if let Some(w) = g.waker.lock().unwrap().clone() {
                                    w.wake();
                                }
                                thread::yield_now();
                            }
                        })
                    })
                    .collect();
                let g = gate.clone();
                let opener = thread::spawn(move || {
                    thread::sleep(Duration::from_millis(2));
                    g.open();
                });
                block_on(gate.wait());
                opener.join().unwrap();
                for w in wakers {
                    w.join().unwrap();
                }
            }
        }

        /// A `block_on` inside another one parks on its own waker.
        #[test]
        fn nested_calls_work() {
            assert_eq!(block_on(async { block_on(async { 3 }) + 1 }), 4);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(unused_imports, reason = "block_on is not used by every build")]
pub use park::*;
