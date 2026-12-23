//! The persistent record of an object's spans (`keep`): `<file>.spans` next to its bytes, a
//! header line, the object's key, then one `start end` line per span. A later disk tier on the
//! same directory starts with the spans recorded.

#[cfg(test)]
mod tests;

use std::{
    collections::{HashMap, HashSet},
    fmt::Write as _,
    io::{self, Read as _, Write as _},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use super::{
    files::{open_cache_file, open_local, options, own_files},
    mirror::{Mirror, read_lock},
    spans::Spans,
    tier::{Disk, warn},
};
use crate::core::sync::lock;

/// The spans file of a mirror kept across processes.
pub(super) struct Record {
    pub(super) path: PathBuf,
    pub(super) key: String,
    pub(super) dirty: AtomicBool,
    pub(super) written: Mutex<Instant>,
}

/// Spans are recorded at most this often: a process that dies loses the record of the bytes it
/// fetched in its last seconds, not the bytes recorded before.
pub(super) const FLUSH: Duration = Duration::from_secs(2);

/// First line of a spans file.
pub(super) const SPANS_HEADER: &str = "lamelle disk cache 1";

/// Largest spans file read: a line per span (about 20 bytes), a few KiB for most objects; an
/// object read in a million scattered pieces is 20 MiB.
const MAX_SPANS_FILE: u64 = 64 << 20;

/// An object of an earlier process (`keep`), or one closed in this one, not open now.
pub(super) struct Kept {
    pub(super) file: PathBuf,
    pub(super) spans: Spans,
    /// Its last use: an object of an earlier process comes before every object of this one. No
    /// two uses are the same, so it also tells one closing of an object from the next.
    pub(super) used: u64,
    /// Bytes were written since its spans were last recorded (`keep`).
    pub(super) unrecorded: bool,
}

/// The objects recorded in `dir`: every spans file whose object file is there with the size of
/// its key. The cache's other files (a file without a record, a record without its file, an
/// unreadable one, a record being written when its process died) are removed: their bytes cannot
/// be trusted. Files of other names are left alone. Their last uses are taken from `clock`,
/// oldest first.
pub(super) fn load_kept(dir: &Path, clock: &AtomicU64) -> HashMap<String, Kept> {
    let mut kept: Vec<(String, Kept, SystemTime)> = Vec::new();
    // the object files and spans files kept
    let mut files = HashSet::new();
    let entries = own_files(dir);
    for p in &entries {
        if p.extension().is_none_or(|e| e != "spans") {
            continue;
        }
        let file = p.with_extension("");
        if let Some((key, spans, mtime)) = read_spans(p, &file) {
            files.insert(file.clone());
            files.insert(p.clone());
            let k = Kept {
                file,
                spans,
                used: 0,
                unrecorded: false,
            };
            kept.push((key, k, mtime));
        }
    }
    for p in &entries {
        if !files.contains(p) {
            let _ = std::fs::remove_file(p);
        }
    }
    // oldest first: their last uses count up, below every use of this tier
    kept.sort_by_key(|(_, _, mtime)| *mtime);
    kept.into_iter()
        .map(|(key, mut k, _)| {
            k.used = clock.fetch_add(1, Ordering::Relaxed);
            (key, k)
        })
        .collect()
}

/// A spans file: (key, spans, time written), when it is well formed and its object file has the
/// size of its key.
fn read_spans(path: &Path, file: &Path) -> Option<(String, Spans, SystemTime)> {
    // no link followed, no FIFO waited on, and a whole record of a sane size, or none
    let mut text = String::new();
    open_local(path, false)
        .ok()?
        .take(MAX_SPANS_FILE + 1)
        .read_to_string(&mut text)
        .ok()?;
    if text.len() as u64 > MAX_SPANS_FILE {
        return None;
    }
    let mut lines = text.lines();
    if lines.next()? != SPANS_HEADER {
        return None;
    }
    let key = lines.next()?.to_string();
    // keys of another shape (older records): the size is the second field from the end
    let len = key_len(&key).or_else(|| key.rsplit('#').nth(1)?.parse().ok())?;
    let object = std::fs::symlink_metadata(file).ok()?;
    if !object.is_file() || object.len() != len {
        return None;
    }
    let mut spans = Spans::default();
    for l in lines {
        let (a, b) = l.split_once(' ')?;
        let (a, b): (u64, u64) = (a.parse().ok()?, b.parse().ok()?);
        if a >= b || b > len {
            return None;
        }
        spans.add(a..b);
    }
    let mtime = std::fs::metadata(path).ok()?.modified().ok()?;
    Some((key, spans, mtime))
}

/// The identity of an object in the cache, one line of the spans file: every field escaped
/// (no line break) and the text ones prefixed by their length, so that no two objects share a
/// key whatever their names or ETags hold (a `#` in either).
pub(super) fn object_key(store: &str, path: &str, len: u64, etag: &str) -> String {
    let esc = |t: &str| {
        t.replace('\\', "\\\\")
            .replace('\n', "\\n")
            .replace('\r', "\\r")
    };
    let (store, path, etag) = (esc(store), esc(path), esc(etag));
    format!(
        "{}:{store}/{}:{path}#{len}#{}:{etag}",
        store.len(),
        path.len(),
        etag.len()
    )
}

/// The object size in a key of [`object_key`]: its text fields skipped by their lengths (an ETag
/// or a path may hold `#`).
fn key_len(key: &str) -> Option<u64> {
    // "<n>:<n bytes>": what follows
    fn field(s: &str) -> Option<&str> {
        let (n, rest) = s.split_once(':')?;
        rest.get(n.parse::<usize>().ok()?..)
    }
    let rest = field(key)?.strip_prefix('/')?;
    let rest = field(rest)?.strip_prefix('#')?;
    rest.split_once('#')?.0.parse().ok()
}

/// Writes the record of `spans`, the bytes on disk of the object `key`, to `tmp`: the caller
/// renames it to its place, whole.
fn write_record(tmp: &Path, key: &str, spans: &Spans) -> io::Result<()> {
    let mut text = format!("{SPANS_HEADER}\n{key}\n");
    for (a, b) in &spans.0 {
        // writing to a String cannot fail
        let _ = writeln!(text, "{a} {b}");
    }
    open_cache_file(options().create(true).truncate(true), tmp)?.write_all(text.as_bytes())
}

impl Disk {
    /// Records the spans of the closed objects (`keep`) written to since they were last
    /// recorded, the bytes first; begins no object past `deadline`, or without one once the tier
    /// is stopped. An object whose bytes cannot be put on the disk is dropped. On the flush
    /// thread, or once it has ended.
    pub(super) fn record_closed(&self, deadline: Option<Instant>) {
        if !self.owns_dir() {
            return;
        }
        let closed: Vec<(String, PathBuf, Spans, u64)> = lock(&self.kept)
            .iter()
            .filter(|(_, k)| k.unrecorded)
            .map(|(key, k)| (key.clone(), k.file.clone(), k.spans.clone(), k.used))
            .collect();
        for (key, file, spans, used) in closed {
            if deadline.map_or_else(|| self.is_stopped(), |d| Instant::now() >= d) {
                return;
            }
            let path = file.with_extension("spans");
            let tmp = path.with_extension("spans.tmp");
            let synced = open_cache_file(&options(), &file).and_then(|f| f.sync_data());
            #[cfg(test)]
            let synced = if self.faults.sync_fails.swap(false, Ordering::Relaxed) {
                Err(io::Error::other("told to fail"))
            } else {
                synced
            };
            let lost = synced.is_err();
            let written = synced.and_then(|()| write_record(&tmp, &key, &spans));
            #[cfg(test)]
            if let Some(hook) = lock(&self.faults.before_closed_lock).take() {
                hook();
            }
            // An eviction, and an object opened again, take it off the objects kept first, and
            // only then empty its file: while it is still there, closed that same time, its
            // spans are the file's. The lock is held across the rename to keep it so.
            let mut kept = lock(&self.kept);
            let Some(k) = kept.get_mut(&key).filter(|k| k.used == used) else {
                drop(kept);
                let _ = std::fs::remove_file(&tmp);
                continue;
            };
            // a failure is not tried again every second: the next process fetches the bytes again
            k.unrecorded = false;
            let recorded = written.and_then(|()| std::fs::rename(&tmp, &path));
            if lost {
                // A failed sync may leave bytes that never reach the disk, and the next one
                // would not tell: the object goes, with its earlier record.
                self.total.fetch_sub(k.spans.bytes(), Ordering::Relaxed);
                kept.remove(&key);
                let _ = std::fs::remove_file(&path);
                let _ = std::fs::remove_file(&file);
            }
            drop(kept);
            if let Err(e) = recorded {
                warn(format_args!(
                    "disk cache: cannot record {}: {e}",
                    path.display()
                ));
            }
        }
    }
}

impl Mirror {
    /// The spans whose bytes are on disk, and whether some listed spans are not (still with the
    /// disk writer). One snapshot under one lock: the spans and the bytes not written yet are
    /// read together, so a span a write adds meanwhile is either in both or in neither, and a
    /// span recorded is never one whose bytes are still in memory.
    pub(super) fn snapshot(&self) -> (Spans, bool) {
        let have = read_lock(&self.have);
        let unwritten = lock(&self.unwritten);
        let holes: Vec<Range<u64>> = unwritten
            .iter()
            .map(|(&o, (_, b))| o..o + b.len() as u64)
            .collect();
        (have.without(&holes), !holes.is_empty())
    }

    /// Records the spans on disk (`keep`), when some are not recorded yet and the last record is
    /// `age` old or older. The bytes reach the disk first: a span recorded is never one whose
    /// bytes a crash could lose.
    pub(super) fn flush(&self, age: Duration) {
        let Some(r) = &self.record else {
            return;
        };
        if !self.disk.owns_dir() {
            return;
        }
        // one thread records; the others go on
        let Ok(mut written) = r.written.try_lock() else {
            return;
        };
        if !r.dirty.load(Ordering::Relaxed) || written.elapsed() < age {
            return;
        }
        r.dirty.store(false, Ordering::Relaxed);
        // taken with the snapshot: an eviction that bumps it before the rename must not
        // resurrect a record of the truncated file
        let generation = self.generation.load(Ordering::Acquire);
        // the spans whose bytes are written (not those still with the disk writer), then synced
        let (spans, pending) = self.snapshot();
        if pending {
            // recorded again once they are written
            r.dirty.store(true, Ordering::Relaxed);
        }
        #[cfg(test)]
        if let Some(hook) = lock(&self.disk.faults.after_snapshot).take() {
            hook();
        }
        if let Err(e) = self.sync_file() {
            warn(format_args!(
                "disk cache: sync failed: {e}: the object is dropped"
            ));
            // The bytes may never reach the disk, and the next sync would not tell: none of
            // them is kept, nor recorded later.
            self.clear();
            *written = Instant::now();
            return;
        }
        let tmp = r.path.with_extension("spans.tmp");
        if self.generation.load(Ordering::Acquire) != generation {
            let _ = std::fs::remove_file(&tmp);
            return;
        }
        let recorded = write_record(&tmp, &r.key, &spans).and_then(|()| {
            // `clear` bumps the generation and removes the record under `file_io`. Held across
            // the last check and the rename, it keeps a cleared object's record from coming
            // back with spans of the truncated file. An eviction and a fetch writing bytes
            // (`Mirror::write`) wait for it; `has` and `try_get` take no `file_io`.
            #[cfg(test)]
            if let Some(hook) = lock(&self.disk.faults.before_record_lock).take() {
                hook();
            }
            let _io = lock(&self.file_io);
            if self.generation.load(Ordering::Acquire) != generation {
                let _ = std::fs::remove_file(&tmp);
                return Ok(());
            }
            #[cfg(test)]
            if let Some(hook) = lock(&self.disk.faults.before_rename).take() {
                hook();
            }
            std::fs::rename(&tmp, &r.path)
        });
        if let Err(e) = recorded {
            warn(format_args!(
                "disk cache: cannot record {}: {e}",
                r.path.display()
            ));
        }
        *written = Instant::now();
    }
}
