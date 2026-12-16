//! What starts a decode: a native pool, or the calling thread in the browser.

/// One job for a [`Runner`](Runner). A closure, boxed so the pool can queue it.
pub(super) trait UnitJob: Send {
    /// Runs the job. The box is consumed: a job runs at most once.
    fn run(self: Box<Self>);
}

impl<F: FnOnce() + Send> UnitJob for F {
    fn run(self: Box<Self>) {
        (*self)();
    }
}

/// Starts jobs. One implementation per target, behind this trait.
pub(super) trait Runner: Send + Sync {
    /// Runs `job` on a pool thread, or on the calling thread where the target has none.
    fn spawn(&self, job: Box<dyn UnitJob>);
    /// Threads that run jobs. The pool has this many slots.
    fn threads(&self) -> usize;
}
