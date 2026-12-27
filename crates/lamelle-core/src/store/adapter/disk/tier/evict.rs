//! The byte budget of a tier: what goes when it is passed, or when the disk is full.

use std::{
    fs::File,
    io,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use super::{Disk, debug, open_cache_file, options, warn};
use crate::core::sync::lock;

/// How long the budget stays at what a full disk held: whatever else filled it may be gone then.
const FULL: Duration = Duration::from_secs(60);

/// The right to run what `flag` guards, if nobody holds it; released on drop (a panic too).
pub(super) struct SingleFlight<'a>(&'a AtomicBool);

impl SingleFlight<'_> {
    pub(super) fn take(flag: &AtomicBool) -> Option<SingleFlight<'_>> {
        flag.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
            .then_some(SingleFlight(flag))
    }
}

impl Drop for SingleFlight<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Disk {
    /// A write to the disk failed. On a full disk, the budget becomes what the tier holds for a
    /// while ([`FULL`]), and the least recently used objects make room for the next bytes. The caller
    /// holds no lock of an object.
    pub(in super::super) fn write_failed(&self, e: &io::Error) {
        if self.write_warned.swap(true, Ordering::Relaxed) {
            debug(format_args!("disk cache: write failed: {e}"));
        } else {
            warn(format_args!(
                "disk cache: write failed: {e} (told once): the bytes are not kept"
            ));
        }
        if matches!(
            e.kind(),
            io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
        ) {
            let held = self.total.load(Ordering::Relaxed);
            *lock(&self.full_until) = Some(Instant::now() + FULL);
            self.budget.fetch_min(held, Ordering::Relaxed);
            self.evict();
        }
    }

    /// Gives a tier whose disk was full a while ago its whole budget again. If the disk is still
    /// full, the next write that fails lowers it again.
    fn restore_budget(&self) {
        let mut until = lock(&self.full_until);
        if until.is_some_and(|until| Instant::now() >= until) {
            *until = None;
            self.budget.store(self.max_bytes, Ordering::Relaxed);
        }
    }

    /// Drops least recently used objects until the cache is at 90 % of its budget: the objects
    /// of earlier processes not opened again first, oldest first. Returns at once while another
    /// thread evicts: the bytes added meanwhile are seen by the next call. Drops nothing when the
    /// disk was full a while ago and the cache is within its whole budget.
    pub(in super::super) fn evict(&self) {
        let Some(_flight) = SingleFlight::take(&self.evicting) else {
            return;
        };
        if !self.owns_dir() {
            return;
        }
        self.restore_budget();
        let budget = self.budget.load(Ordering::Relaxed);
        if self.total.load(Ordering::Relaxed) < budget {
            return;
        }
        let target = budget / 10 * 9;
        let kept = lock(&self.kept);
        let mut by_age: Vec<(u64, String)> =
            kept.iter().map(|(k, v)| (v.used, k.clone())).collect();
        drop(kept);
        by_age.sort_unstable();
        for (used, key) in by_age {
            if self.total.load(Ordering::Relaxed) <= target {
                break;
            }
            drop(self.remove_kept(&key, used));
        }
        let mut by_age = self.open_objects();
        by_age.sort_by_key(|m| m.used.load(Ordering::Relaxed));
        for m in by_age {
            if self.total.load(Ordering::Relaxed) <= target {
                break;
            }
            m.clear();
        }
    }

    /// Removes the object kept under `key`, unless it was `used` since. Its file loses its name here
    /// and its bytes once the handle returned is dropped: that takes long for a large file, and an
    /// object that is opened waits for the lock held here.
    pub(super) fn remove_kept(&self, key: &str, used: u64) -> Option<File> {
        let mut kept = lock(&self.kept);
        if kept.get(key)?.used != used {
            return None;
        }
        let k = kept.remove(key)?;
        let file = open_cache_file(&options(), &k.file).ok();
        let _ = std::fs::remove_file(k.file.with_extension("spans"));
        let _ = std::fs::remove_file(&k.file);
        self.total.fetch_sub(k.spans.bytes(), Ordering::Relaxed);
        file
    }
}
