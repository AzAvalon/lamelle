//! Waiting for the library without blocking Python: the GIL is released while a call runs, and
//! a signal (Ctrl-C) is seen within [`SIGNAL_CHECK`]. The fork guard.

use std::{
    future::Future,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    thread::{self, Thread},
    time::{Duration, Instant},
};

use pyo3::prelude::*;

use crate::error::raise;

/// How long the GIL stays released between two checks for a signal.
const SIGNAL_CHECK: Duration = Duration::from_millis(50);

/// Wakes the thread that waits.
struct Unpark(Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Runs `fut` to its end on this thread, the GIL released. The work runs on the engine's
/// threads; this thread waits, and every [`SIGNAL_CHECK`] takes the GIL to let Python handle a
/// signal. When a handler raises (Ctrl-C raises `KeyboardInterrupt`), `fut` is dropped, which
/// cancels the call, and the exception is returned. `fut` and what it holds (a slide, an engine)
/// are dropped with the GIL released: an `async move` block drops its captures as it ends.
pub(crate) fn wait<F>(py: Python<'_>, fut: F) -> PyResult<F::Output>
where
    F: Future + Send,
    F::Output: Send,
{
    let mut fut = pin!(Some(fut));
    let waker = Waker::from(Arc::new(Unpark(thread::current())));
    loop {
        let done = py.detach(|| {
            let mut cx = Context::from_waker(&waker);
            let until = Instant::now() + SIGNAL_CHECK;
            loop {
                let running = fut.as_mut().as_pin_mut()?;
                if let Poll::Ready(v) = running.poll(&mut cx) {
                    return Some(v);
                }
                let now = Instant::now();
                if now >= until {
                    return None;
                }
                thread::park_timeout(until - now);
            }
        });
        if let Some(v) = done {
            return Ok(v);
        }
        if let Err(raised) = py.check_signals() {
            py.detach(|| fut.set(None));
            return Err(raised);
        }
    }
}

/// Forks of this process made through `os.fork` (counted by `os.register_at_fork`, from the
/// package's `__init__.py`): 0 in the process that imported the module, more in its children.
static FORKS: AtomicU32 = AtomicU32::new(0);

/// Called in a child after `os.fork`: every engine made before is now another process's.
#[pyfunction]
pub(crate) fn after_fork() {
    FORKS.fetch_add(1, Ordering::Relaxed);
}

/// The process an engine was made in. An engine's threads do not survive a `fork`: a child
/// that uses an engine (or a slide) of its parent gets `lamelle.ForkError` instead of a hang.
/// Told by the fork count, not the process id: no system call on every read.
#[derive(Clone, Copy)]
pub(crate) struct Born {
    forks: u32,
    pid: u32,
}

impl Born {
    pub(crate) fn here() -> Born {
        Born {
            forks: FORKS.load(Ordering::Relaxed),
            pid: std::process::id(),
        }
    }

    /// An error when this is not the process the engine was made in, as `os.fork` tells it
    /// (no system call: the reads of local slides run on the calling thread, which a fork
    /// keeps).
    pub(crate) fn check(self, py: Python<'_>) -> PyResult<()> {
        if self.forks == FORKS.load(Ordering::Relaxed) {
            return Ok(());
        }
        Err(self.error(py))
    }

    /// [`Born::check`], and the process id as well: for a call that waits on the engine's
    /// threads (an open, a read of a store), which a fork made outside `os.fork`
    /// (from C) would leave without threads.
    pub(crate) fn check_threads(self, py: Python<'_>) -> PyResult<()> {
        self.check(py)?;
        if self.pid == std::process::id() {
            return Ok(());
        }
        Err(self.error(py))
    }

    /// Whether this is the process the engine was made in, however it was forked.
    pub(crate) fn is_here(self) -> bool {
        self.forks == FORKS.load(Ordering::Relaxed) && self.pid == std::process::id()
    }

    fn error(self, py: Python<'_>) -> PyErr {
        raise(
            py,
            "ForkError",
            format!(
                "this engine or slide was made in process {}, before a fork; this is process \
                 {}. Open the slide in the worker process (after the fork), or start workers \
                 with the 'spawn' or 'forkserver' method",
                self.pid,
                std::process::id()
            ),
        )
    }
}
