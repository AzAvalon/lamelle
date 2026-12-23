//! The byte budget of a tier: what goes when it is passed, or when the disk is full.

use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
};

use super::{Disk, debug, warn};
use crate::core::sync::lock;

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
    /// A write to the disk failed. On a full disk, the budget becomes what the tier holds, and
    /// the least recently used objects make room for the next bytes. The caller holds no lock of
    /// an object.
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
            self.budget.fetch_min(held, Ordering::Relaxed);
            self.evict();
        }
    }

    /// Drops least recently used objects until the cache is at 90 % of its budget: the objects
    /// of earlier processes not opened again first, oldest first. Returns at once while another
    /// thread evicts: the bytes added meanwhile are seen by the next call.
    pub(in super::super) fn evict(&self) {
        let Some(_flight) = SingleFlight::take(&self.evicting) else {
            return;
        };
        if !self.owns_dir() {
            return;
        }
        let target = self.budget.load(Ordering::Relaxed) / 10 * 9;
        {
            let mut kept = lock(&self.kept);
            let mut by_age: Vec<(u64, String)> =
                kept.iter().map(|(k, v)| (v.used, k.clone())).collect();
            by_age.sort_unstable();
            for (_, key) in by_age {
                if self.total.load(Ordering::Relaxed) <= target {
                    break;
                }
                if let Some(k) = kept.remove(&key) {
                    let _ = std::fs::remove_file(k.file.with_extension("spans"));
                    let _ = std::fs::remove_file(&k.file);
                    self.total.fetch_sub(k.spans.bytes(), Ordering::Relaxed);
                }
            }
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
}
