//! The browser has one thread. A job runs on it, before the runner's `spawn` returns.

/// Whether windows are prepared before their reads. Decoding one would hold up the reads the
/// browser's thread serves.
#[cfg(target_arch = "wasm32")]
pub const PREPARES: bool = false;

#[cfg(target_arch = "wasm32")]
mod inline {
    use crate::core::error::Result;

    use super::super::runner::{Runner, UnitJob};

    /// Runs each job on the calling thread. One slot: nothing runs beside the caller.
    pub struct InlineRunner;

    impl Runner for InlineRunner {
        fn spawn(&self, job: Box<dyn UnitJob>) {
            job.run();
        }

        fn threads(&self) -> usize {
            1
        }
    }

    /// Ignores `threads`: the browser cannot start any.
    ///
    /// # Errors
    ///
    /// Never. The signature matches the native runner.
    pub fn runner(_threads: usize) -> Result<Box<dyn Runner>> {
        Ok(Box::new(InlineRunner))
    }
}

#[cfg(target_arch = "wasm32")]
pub use inline::*;

#[cfg(target_arch = "wasm32")]
mod caller {
    use crate::core::cache::{Outcome, Waiter};

    /// The browser's thread never waits: the waiter is handed back, to be awaited.
    pub fn wait_caller(waiter: Waiter) -> Result<Outcome, Waiter> {
        Err(waiter)
    }
}

#[cfg(target_arch = "wasm32")]
pub use caller::*;
