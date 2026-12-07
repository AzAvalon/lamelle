//! One value sent from a task to the future that awaits it: the result of an open started on
//! another lane.

use std::{
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};

use futures_util::task::AtomicWaker;

use crate::core::sync::lock;

struct Shared<T> {
    value: Mutex<Option<T>>,
    /// The sender is gone: with no value, it never sends one.
    closed: AtomicBool,
    waker: AtomicWaker,
    /// The receiver is gone: nobody awaits the value.
    gone: AtomicBool,
    /// The sender's task, woken when the receiver goes.
    sender_waker: AtomicWaker,
}

/// The sending half. Dropping it without a value ends the receiver with `None`.
pub(crate) struct Sender<T> {
    shared: Arc<Shared<T>>,
}

/// The receiving half: a future of the value, `None` when the sender was dropped first.
pub(crate) struct Receiver<T> {
    shared: Arc<Shared<T>>,
}

pub(crate) fn oneshot<T>() -> (Sender<T>, Receiver<T>) {
    let shared = Arc::new(Shared {
        value: Mutex::new(None),
        closed: AtomicBool::new(false),
        waker: AtomicWaker::new(),
        gone: AtomicBool::new(false),
        sender_waker: AtomicWaker::new(),
    });
    (
        Sender {
            shared: Arc::clone(&shared),
        },
        Receiver { shared },
    )
}

impl<T> Sender<T> {
    /// Sends `value`; the receiver may be gone, then the value is dropped.
    pub fn send(self, value: T) {
        *lock(&self.shared.value) = Some(value);
        // the drop below wakes the receiver
    }

    /// Ends once the receiver is dropped: the value would go nowhere.
    pub async fn receiver_gone(&self) {
        std::future::poll_fn(|cx| {
            // registered before looking, so a drop between the look and the return wakes this
            self.shared.sender_waker.register(cx.waker());
            if self.shared.gone.load(Ordering::Acquire) {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        self.shared.waker.wake();
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        self.shared.gone.store(true, Ordering::Release);
        self.shared.sender_waker.wake();
    }
}

impl<T> Future for Receiver<T> {
    type Output = Option<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
        // registered before looking, so a send between the look and the return wakes this poll
        self.shared.waker.register(cx.waker());
        if let Some(v) = lock(&self.shared.value).take() {
            return Poll::Ready(Some(v));
        }
        if self.shared.closed.load(Ordering::Acquire) {
            // a value stored before the close is seen by the look above or this one
            return Poll::Ready(lock(&self.shared.value).take());
        }
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::oneshot;
    use crate::core::task::block_on;

    #[test]
    fn a_value_sent_from_another_thread_arrives() {
        let (tx, rx) = oneshot();
        let t = thread::spawn(move || tx.send(7));
        assert_eq!(block_on(rx), Some(7));
        t.join().unwrap();
    }

    /// The sender learns that nobody awaits its value: a task on a lane stops its work.
    #[test]
    fn a_dropped_receiver_ends_receiver_gone() {
        let (tx, rx) = oneshot::<u8>();
        let t = thread::spawn(move || drop(rx));
        block_on(tx.receiver_gone());
        t.join().unwrap();
        tx.send(1);
    }

    #[test]
    fn a_dropped_sender_ends_the_receiver() {
        let (tx, rx) = oneshot::<u8>();
        let t = thread::spawn(move || drop(tx));
        assert_eq!(block_on(rx), None);
        t.join().unwrap();
    }
}
