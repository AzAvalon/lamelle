//! What the unit tests of several modules share: an engine, a future that must not wait, a
//! spawner that counts. The slides and temporary directories are in `lamelle-testkit`.

use std::{
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
};

use crate::{
    api::{Engine, lanes::default_lanes},
    core::{io::BoxFut, task::Spawn},
};

/// An engine of two threads and the default settings.
pub(crate) fn engine() -> Engine {
    Engine::builder().threads(2).build().unwrap()
}

/// The output of `f`, which completes on its first poll; a panic when it would wait.
pub(crate) fn now<F: Future>(f: F) -> F::Output {
    match pin!(f).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(v) => v,
        Poll::Pending => panic!("the future waited"),
    }
}

/// The default spawner of two threads, counting the futures given to each of its lanes.
pub(crate) struct Counting {
    inner: Arc<dyn Spawn>,
    awaiting: AtomicUsize,
    blocking: AtomicUsize,
}

impl Counting {
    pub(crate) fn new() -> Arc<Counting> {
        Arc::new(Counting {
            inner: default_lanes(2).unwrap(),
            awaiting: AtomicUsize::new(0),
            blocking: AtomicUsize::new(0),
        })
    }

    /// How many futures that only await were spawned.
    pub(crate) fn awaiting(&self) -> usize {
        self.awaiting.load(Ordering::SeqCst)
    }

    /// How many futures that may block their thread were spawned.
    pub(crate) fn blocking(&self) -> usize {
        self.blocking.load(Ordering::SeqCst)
    }
}

impl Spawn for Counting {
    fn spawn(&self, fut: BoxFut<'static, ()>) {
        self.awaiting.fetch_add(1, Ordering::SeqCst);
        self.inner.spawn(fut);
    }

    fn spawn_blocking(&self, fut: BoxFut<'static, ()>) {
        self.blocking.fetch_add(1, Ordering::SeqCst);
        self.inner.spawn_blocking(fut);
    }
}
