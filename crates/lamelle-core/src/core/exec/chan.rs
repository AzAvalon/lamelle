//! What a read and the producer it detached say to each other.

use std::{
    collections::VecDeque,
    future::poll_fn,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Poll, Waker},
};

use crate::core::sync::lock;

/// Sets its flag when dropped: the work done for a read sees that the read is gone, and stops.
pub(crate) struct StopOnDrop(pub(crate) Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// A queue from the producer to the read, or back. Closing it ends `recv` with `None` once the
/// queue is empty.
pub(super) struct Chan<T> {
    inner: Arc<Mutex<ChanInner<T>>>,
}

pub(super) struct ChanInner<T> {
    q: VecDeque<T>,
    waker: Option<Waker>,
    closed: bool,
}

impl<T> Clone for Chan<T> {
    fn clone(&self) -> Chan<T> {
        Chan {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T> Chan<T> {
    pub(super) fn new() -> Chan<T> {
        Chan {
            inner: Arc::new(Mutex::new(ChanInner {
                q: VecDeque::new(),
                waker: None,
                closed: false,
            })),
        }
    }

    pub(super) fn push(&self, value: T) {
        let waker = {
            let mut g = lock(&self.inner);
            g.q.push_back(value);
            g.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    pub(super) fn close(&self) {
        let waker = {
            let mut g = lock(&self.inner);
            g.closed = true;
            g.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    pub(super) async fn recv(&self) -> Option<T> {
        poll_fn(|cx| {
            let mut g = lock(&self.inner);
            if let Some(v) = g.q.pop_front() {
                return Poll::Ready(Some(v));
            }
            if g.closed {
                return Poll::Ready(None);
            }
            g.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }

    /// Waits until the channel is closed, by the side that waits for nothing else on it.
    pub(super) async fn closed(&self) {
        poll_fn(|cx| {
            let mut g = lock(&self.inner);
            if g.closed {
                return Poll::Ready(());
            }
            g.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await;
    }
}

/// Closes its channel when dropped: the other side then stops waiting.
pub(super) struct CloseOnDrop<T>(pub(super) Chan<T>);

impl<T> Drop for CloseOnDrop<T> {
    fn drop(&mut self) {
        self.0.close();
    }
}
