//! Faults the tests inject into a tier, and what they watch of its threads.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use super::super::mirror::Mirror;
use super::Disk;
/// Faults a test injects into a tier.
#[derive(Default)]
pub(in super::super) struct Faults {
    /// The disk writer drops what it is handed, as a process killed before the bytes reached
    /// the disk.
    pub(in super::super) writer_dead: AtomicBool,
    /// Every write fails as on a full disk.
    pub(in super::super) disk_full: AtomicBool,
    /// The next sync of a file fails.
    pub(in super::super) sync_fails: AtomicBool,
    /// The system refuses the reads that do not wait.
    pub(in super::super) nowait_refused: AtomicBool,
    /// Runs once in a flush, right after the snapshot of the spans.
    pub(in super::super) after_snapshot: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs once in a flush, after the record is written to its temporary file and before
    /// the flush takes `file_io` for its last generation check.
    pub(in super::super) before_record_lock: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs once in a flush, under `file_io`, after the last generation check and before the
    /// rename.
    pub(in super::super) before_rename: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs once while a closed object is recorded, after its record is written to its temporary
    /// file and before the objects kept are looked at again.
    pub(in super::super) before_closed_lock: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// No flush thread, and nothing recorded when the tier is dropped (as a process killed):
    /// records are written only when a test asks.
    pub(in super::super) no_flusher: AtomicBool,
    /// Each thread of the tier waits this long as it ends: a thread still running when the
    /// tier's drop returns is seen.
    pub(in super::super) exit_delay: Mutex<Duration>,
    /// Threads of the tier that ended.
    pub(in super::super) ended: Arc<AtomicUsize>,
    /// Runs once at the start of the drop of a mirror (its last reader gone), before the drop
    /// looks at the objects open.
    pub(in super::super) mirror_dropped: Mutex<Option<Hook<Arc<Disk>>>>,
    /// Runs once in a read of a mirror's file: after its spans were looked at, before the file
    /// is read.
    pub(in super::super) before_file_read: Mutex<Option<Hook<Mirror>>>,
    /// Runs once in an eviction, after the spans were swapped out and before the file is
    /// truncated.
    pub(in super::super) during_evict_io: Mutex<Option<Hook<Mirror>>>,
    /// Runs once in the disk writer's pwrite, before the bytes are written.
    pub(in super::super) during_pwrite: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs once in the disk writer, after the bytes are written and before their piece is
    /// taken off the bytes not on disk yet.
    pub(in super::super) after_pwrite: Mutex<Option<Hook<Mirror>>>,
}

/// A test hook given a `T`, run once.
pub(in super::super) type Hook<T> = Box<dyn FnOnce(&T) + Send>;

/// A thread of a tier ending, for the tests: dropped as the thread ends, it waits
/// [`Faults::exit_delay`], then counts the thread in [`Faults::ended`].
pub(in super::super) struct Ending {
    pub(super) delay: Duration,
    pub(super) ended: Arc<AtomicUsize>,
}

impl Drop for Ending {
    fn drop(&mut self) {
        std::thread::sleep(self.delay);
        self.ended.fetch_add(1, Ordering::SeqCst);
    }
}
