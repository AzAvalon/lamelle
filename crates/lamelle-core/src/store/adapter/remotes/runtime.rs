//! The private runtime of an engine's requests.

use crate::core::{
    error::{Error, Result},
    log,
};

/// The private runtime of an engine's requests. Dropping it shuts it down without waiting:
/// the last owner may be one of its own tasks.
pub(super) struct IoRuntime {
    rt: Option<tokio::runtime::Runtime>,
    pub(super) handle: tokio::runtime::Handle,
}

impl IoRuntime {
    pub(super) fn new(threads: usize) -> Result<IoRuntime> {
        log::debug!("object-store I/O runtime started: {threads} threads");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads.max(1))
            .thread_name("lamelle-io")
            .enable_all()
            .build()
            .map_err(Error::Io)?;
        Ok(IoRuntime {
            handle: rt.handle().clone(),
            rt: Some(rt),
        })
    }

    pub(super) fn handle(&self) -> tokio::runtime::Handle {
        self.handle.clone()
    }

    /// The time its threads have been busy so far (nanoseconds): tokio's own count, from
    /// waking to parking.
    pub(super) fn busy_ns(&self) -> u64 {
        let m = self.handle.metrics();
        (0..m.num_workers()).fold(0u64, |n, w| {
            let busy = m.worker_total_busy_duration(w).as_nanos();
            n.saturating_add(u64::try_from(busy).unwrap_or(u64::MAX))
        })
    }
}

impl Drop for IoRuntime {
    fn drop(&mut self) {
        if let Some(rt) = self.rt.take() {
            rt.shutdown_background();
        }
    }
}
