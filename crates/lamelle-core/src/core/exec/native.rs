//! The native decode pool: a rayon pool private to one [`DecodePool`](super::pool::DecodePool).

/// Whether windows are prepared before their reads.
#[cfg(not(target_arch = "wasm32"))]
pub const PREPARES: bool = true;

#[cfg(not(target_arch = "wasm32"))]
mod rayon_pool {
    use crate::core::{
        error::{Error, Result},
        log,
    };

    use super::super::runner::{Runner, UnitJob};

    /// The threads of one core. Not process-wide: dropping the pool joins these threads.
    pub struct RayonRunner {
        pool: rayon::ThreadPool,
        threads: usize,
    }

    impl Runner for RayonRunner {
        fn spawn(&self, job: Box<dyn UnitJob>) {
            self.pool.spawn(move || job.run());
        }

        fn threads(&self) -> usize {
            self.threads
        }
    }

    /// `threads` workers, or one per core when `threads` is 0.
    ///
    /// # Errors
    ///
    /// The OS refused to start a thread.
    pub fn runner(threads: usize) -> Result<Box<dyn Runner>> {
        let threads = if threads == 0 { cores() } else { threads };
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("lamelle-{i}"))
            .build()
            .map_err(|e| Error::Io(std::io::Error::other(e)))?;
        log::debug!("decode pool started: {threads} threads");
        Ok(Box::new(RayonRunner { pool, threads }))
    }

    /// One thread per core, or 4 when the OS does not say.
    fn cores() -> usize {
        std::thread::available_parallelism().map_or(4, |n| n.get())
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use rayon_pool::*;

#[cfg(not(target_arch = "wasm32"))]
mod caller {
    use crate::core::{
        cache::{Outcome, Waiter},
        task::block_on,
    };

    /// A `Caller` read waits on its own thread, which is dedicated to the read, until the claim
    /// resolves. Every claim resolves (published, failed or abandoned on drop), so the wait
    /// needs no deadline. Never `Err` on a native target.
    pub fn wait_caller(waiter: Waiter) -> Result<Outcome, Waiter> {
        Ok(block_on(waiter))
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use caller::*;
