//! The threads of a tier: its start (the lock of its directory, tried again in the background
//! while another process holds it), the thread that records spans, and its end.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, PoisonError, atomic::Ordering},
    time::{Duration, Instant},
};

use super::super::{
    files::{DirLock, own_files, private_dir, try_lock},
    mirror::Mirror,
    record::{FLUSH, load_kept},
    writer,
};
use super::{Disk, debug, warn};
use crate::core::sync::lock;

/// How long the start waits for a directory locked by another process, then how often it is
/// tried again in the background (the tier off meanwhile).
pub(super) const LOCK_WAIT: Duration = Duration::from_secs(3);
pub(super) const LOCK_RETRY: Duration = Duration::from_secs(30);

/// How long the end of a tier goes on recording the spans of its objects.
const LAST_RECORDS: Duration = Duration::from_secs(1);

/// The stop of a tier's threads: they sleep on it and end once it is given.
#[derive(Default)]
pub(super) struct Stop {
    stopped: Mutex<bool>,
    wake: Condvar,
    /// Held by the flush thread while it records: it may hold the last reference to the tier.
    recording: Mutex<()>,
}

impl Stop {
    /// Sleeps `d`, or less once stopped; whether the tier is stopped.
    fn sleep(&self, d: Duration) -> bool {
        let stopped = lock(&self.stopped);
        let (stopped, _) = self
            .wake
            .wait_timeout_while(stopped, d, |s| !*s)
            .unwrap_or_else(PoisonError::into_inner);
        *stopped
    }

    pub(super) fn give(&self) {
        *lock(&self.stopped) = true;
        self.wake.notify_all();
    }

    fn is_given(&self) -> bool {
        *lock(&self.stopped)
    }
}

impl Disk {
    /// Takes the cache directory's lock and starts the tier. A directory is one tier's: a
    /// second one would truncate and remove the first one's files under its reads (zeros
    /// served). Locked by another: the tier stays off, and the lock is tried in the background,
    /// every 100 ms for [`LOCK_WAIT`], then every [`LOCK_RETRY`], the tier started once it is
    /// held (objects asked for before stay uncached). The caller never waits: the first URL
    /// open of an engine may run on an application's async task. The kernel drops the lock
    /// when its process dies; this tier drops it when it is dropped.
    pub(super) fn start(self: &Arc<Self>, base: &Path) {
        // the files go in a directory of this user's own inside the one configured
        let dir = match private_dir(base) {
            Ok(d) => d,
            Err(e) => {
                warn(format_args!("disk cache off: {}: {e}", base.display()));
                return;
            }
        };
        match try_lock(&dir) {
            DirLock::Busy(_) => {}
            l => return self.lock_and_open(dir, l),
        }
        let (me, stop) = (Arc::downgrade(self), Arc::clone(&self.stop));
        #[cfg(test)]
        let ending = self.ending();
        let retry = std::thread::Builder::new()
            .name("lamelle-disk-cache-lock".into())
            .spawn(move || {
                #[cfg(test)]
                let _ending = ending;
                let deadline = Instant::now() + LOCK_WAIT;
                let mut warned = false;
                loop {
                    let wait = if Instant::now() < deadline {
                        Duration::from_millis(100)
                    } else {
                        if !warned {
                            warned = true;
                            warn(format_args!(
                                "disk cache off: {} is used by another process (one cache \
                                 directory a process); tried again every {} s",
                                dir.display(),
                                LOCK_RETRY.as_secs()
                            ));
                        }
                        LOCK_RETRY
                    };
                    if stop.sleep(wait) {
                        return;
                    }
                    match try_lock(&dir) {
                        DirLock::Busy(_) => {}
                        l => {
                            let Some(disk) = me.upgrade() else {
                                return;
                            };
                            if warned {
                                warn(format_args!(
                                    "disk cache on: {} is this process's now",
                                    dir.display()
                                ));
                            }
                            return disk.lock_and_open(dir, l);
                        }
                    }
                }
            });
        if let Ok(h) = retry {
            lock(&self.threads).push(h);
        }
    }

    /// Keeps the lock (or warns there is none) and starts the tier in `dir`.
    fn lock_and_open(self: &Arc<Self>, dir: PathBuf, l: DirLock) {
        match l {
            DirLock::Held(f) => {
                let _ = self.dir_lock.set(f);
            }
            DirLock::NoLocks(e) => warn(format_args!(
                "disk cache: {} cannot be locked ({e}): not checked to be this process's only",
                dir.display()
            )),
            DirLock::Busy(_) => return,
        }
        self.open(dir);
    }

    /// Starts the tier in `dir`, whose lock it holds.
    fn open(self: &Arc<Self>, dir: PathBuf) {
        if !self.keep {
            for p in own_files(&dir) {
                let _ = std::fs::remove_file(p);
            }
        }
        #[cfg(test)]
        let writer = writer::spawn(Arc::clone(&self.writing), self.ending());
        #[cfg(not(test))]
        let writer = writer::spawn(Arc::clone(&self.writing));
        if let Some((tx, h)) = writer {
            let _ = self.writer.set(tx);
            lock(&self.threads).push(h);
        }
        if self.keep {
            let kept = load_kept(&dir, &self.clock);
            let bytes: u64 = kept.values().map(|k| k.spans.bytes()).sum();
            debug(format_args!(
                "disk cache: {} objects of earlier processes, {bytes} bytes",
                kept.len()
            ));
            self.total.fetch_add(bytes, Ordering::Relaxed);
            *lock(&self.kept) = kept;
            if bytes > self.budget.load(Ordering::Relaxed) {
                self.evict();
            }
            #[cfg(test)]
            let flusher = !self.faults.no_flusher.load(Ordering::Relaxed);
            #[cfg(not(test))]
            let flusher = true;
            if flusher {
                self.spawn_flusher();
            }
        }
        let _ = self.dir.set(dir);
    }

    /// Records the spans of the objects written to last, even when no write follows and once
    /// they are closed.
    fn spawn_flusher(self: &Arc<Self>) {
        let (me, stop) = (Arc::downgrade(self), Arc::clone(&self.stop));
        #[cfg(test)]
        let ending = self.ending();
        let flusher = std::thread::Builder::new()
            .name("lamelle-disk-cache".into())
            .spawn(move || {
                #[cfg(test)]
                let _ending = ending;
                while !stop.sleep(FLUSH / 2) {
                    // released once the references below are dropped
                    let _recording = lock(&stop.recording);
                    if stop.is_given() {
                        return;
                    }
                    let Some(disk) = me.upgrade() else {
                        return;
                    };
                    let all = disk.open_objects();
                    for m in &all {
                        // what is left is recorded when the tier ends
                        if stop.is_given() {
                            break;
                        }
                        m.flush(FLUSH);
                    }
                    // the mirrors first: the last one may hold the last reference to the tier
                    drop(all);
                    disk.record_closed(None);
                }
            });
        if let Ok(h) = flusher {
            lock(&self.threads).push(h);
        }
    }

    pub(in super::super) fn is_stopped(&self) -> bool {
        self.stop.is_given()
    }

    /// The objects open.
    pub(super) fn open_objects(&self) -> Vec<Arc<Mirror>> {
        lock(&self.mirrors)
            .values()
            .filter_map(|l| l.mirror.upgrade())
            .collect()
    }

    /// Until when the end of the tier records objects: [`LAST_RECORDS`] from the first call.
    pub(super) fn last_records(&self) -> Instant {
        *self
            .last_records
            .get_or_init(|| Instant::now() + LAST_RECORDS)
    }

    /// Records what the tier holds (`keep`), for its owner's end: the bytes on their way to the
    /// disk are waited for, and no object is begun past [`LAST_RECORDS`]. The threads of the
    /// tier, and a read on its way, may hold the last reference to it: the drop of the tier then
    /// runs on them, and a process that ends first would lose what it records.
    pub(in super::super) fn finish(&self) {
        self.stop.give();
        drop(lock(&self.stop.recording));
        #[cfg(test)]
        if self.faults.no_flusher.load(Ordering::Relaxed) {
            return;
        }
        if !self.keep {
            return;
        }
        let deadline = self.last_records();
        while self.unwritten.load(Ordering::Relaxed) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        if self.unwritten.load(Ordering::Relaxed) == 0 {
            // nothing is queued: the writer is done with the object it wrote last
            drop(lock(&self.writing));
        }
        for m in self.open_objects() {
            if Instant::now() >= deadline {
                break;
            }
            m.flush(Duration::ZERO);
        }
        self.record_closed(Some(deadline));
    }
}
