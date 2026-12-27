//! The disk tier of one store: the private directory and its lock, the objects open and kept,
//! the byte budget and its eviction, the counters, and the threads behind them. Every piece of
//! state is a field of [`Disk`]: two stores share nothing, and the threads of one end when it
//! is dropped.

mod evict;
#[cfg(test)]
mod faults;
#[cfg(test)]
mod tests;
mod threads;

use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    fs::File,
    io,
    path::PathBuf,
    sync::{
        Arc, Mutex, OnceLock, RwLock, Weak,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
        mpsc::Sender,
    },
    thread::JoinHandle,
    time::{Instant, SystemTime},
};

#[cfg(test)]
pub(super) use self::faults::{Ending, Faults};
use self::threads::Stop;
use super::{
    files::{file_name, is_lock_file, lock_changed, open_cache_file, options, taken},
    mirror::Mirror,
    record::{Kept, Record, object_key},
    spans::Spans,
    writer::Write,
};
use crate::{
    core::{log, size::ByteSize, sync::lock},
    store::{DiskStats, options::DISK_CACHE_BYTES},
};

/// A warning event (feature `tracing`).
pub(super) fn warn(args: fmt::Arguments<'_>) {
    log::warning!("{args}");
}

/// A debug event (feature `tracing`).
fn debug(args: fmt::Arguments<'_>) {
    log::debug!("{args}");
}

/// Where the disk tier keeps its files, and how many bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiskOptions {
    /// Directory of the cache. The files go in `lamelle-<uid>` inside it (mode 0700; `dir`
    /// itself is not changed, and may be open to others, as `/tmp` is). A tier holds an
    /// exclusive lock on `lamelle-<uid>/.lock` while it lives: a second one is off until it
    /// gets it, tried in the background every 100 ms for 3 seconds (then with a warning)
    /// and every 30 seconds after. On a filesystem
    /// without locks, the tier is on unlocked, with a warning. The cache's own files in it are
    /// removed when the tier starts, unless `keep`; other files are left alone. A tier whose
    /// lock file was removed or replaced is off for good, with a warning, and touches no file of
    /// the directory any more: another tier may have it.
    pub(crate) dir: PathBuf,
    /// Byte budget: past it, the least recently used objects are dropped whole. On a disk that
    /// gets full before that, the budget becomes what the tier holds then, for a minute.
    pub(crate) max_bytes: u64,
    /// Keep the cache across processes: next to each object's file, the spans it holds are
    /// recorded (at most every 2 seconds while it is open, once their bytes are on disk; then
    /// after it is closed and when the tier is dropped), and a later tier on the directory
    /// starts with them. An object replaced in the store (another size or ETag) is
    /// fetched again.
    pub(crate) keep: bool,
    /// Most bytes fetched and not on disk yet, held in memory meanwhile: past it, the bytes
    /// fetched are not kept (see [`max_unwritten`]).
    pub(crate) max_unwritten: u64,
}

/// The most bytes waiting for the disk of a store whose block cache holds `block_cache` bytes: a
/// quarter of it, 16 MiB at least and 256 MiB at most. They are memory on top of that cache, so a
/// store told to use little of it holds little here too.
pub(crate) fn max_unwritten(block_cache: u64) -> u64 {
    (block_cache / 4).clamp(16 << 20, 256 << 20)
}

impl DiskOptions {
    /// A disk tier in `dir`, with the default budget (16 GiB), not kept across processes.
    pub(crate) fn new(dir: impl Into<PathBuf>) -> DiskOptions {
        DiskOptions {
            dir: dir.into(),
            max_bytes: DISK_CACHE_BYTES.as_bytes(),
            keep: false,
            max_unwritten: max_unwritten(ByteSize::gib(1).as_bytes()),
        }
    }
}

/// The disk tier of a store. Every object read gets a sparse local file of its size, and the
/// bytes fetched for it are written there at their offsets; a later request for bytes already on
/// disk reads them from the file (the page cache, when memory allows) instead of the store.
///
/// An object is identified by its store, path, size and ETag, so a replaced object never serves
/// old bytes. Its file is created readable by its owner only, without following symbolic links.
/// A closed object's file is closed too: its spans move to the objects kept, and the next open
/// of the same version takes them back. Past the budget, the least recently used objects are
/// dropped whole (the objects of earlier processes first).
///
/// Writes happen behind the reads: a fetch hands its bytes to the disk writer thread and returns
/// them at once. Until they are on disk they are read from memory, and with `keep` they are not
/// recorded. Writing them in the fetch stalled its I/O thread, and every request behind it,
/// whenever the disk was slower than the store.
///
/// Reads hold no lock while they wait for the disk: a request first reads without blocking
/// (`preadv2` with `RWF_NOWAIT` on Linux: bytes in the page cache), and bytes only on disk are
/// read on a thread that may block ([`Mirror::read_nowait`]).
pub(crate) struct Disk {
    /// [`DiskOptions::max_bytes`], or less after the disk was full ([`Disk::write_failed`]).
    pub(super) budget: AtomicU64,
    /// [`DiskOptions::max_bytes`].
    max_bytes: u64,
    /// Until when the budget stays lower, after the disk was full.
    full_until: Mutex<Option<Instant>>,
    /// A write to the disk failed: warned of once.
    write_warned: AtomicBool,
    keep: bool,
    /// [`DiskOptions::max_unwritten`].
    pub(super) max_unwritten: u64,
    /// The cache directory, set once this tier holds its lock and has started; unset while the
    /// tier is off.
    dir: OnceLock<PathBuf>,
    /// The lock on the cache directory, held while the tier lives.
    dir_lock: OnceLock<File>,
    /// The lock file is no longer the one locked: the tier is off ([`Disk::owns_dir`]).
    lost: AtomicBool,
    /// When the lock file had last changed ([`lock_changed`]) at the last check that found it in
    /// its place.
    lock_seen: AtomicI64,
    /// The disk writer, once the tier is on (unset if its thread could not start).
    pub(super) writer: OnceLock<Sender<Write>>,
    /// Last uses of objects count up on it.
    clock: AtomicU64,
    /// Bytes on disk, all objects.
    pub(super) total: AtomicU64,
    /// Requests served from disk, and their bytes.
    pub(super) hits: AtomicU64,
    pub(super) hit_bytes: AtomicU64,
    /// Bytes handed to the disk writer and not on disk yet, every object together, with
    /// [`WRITE_COST`](super::writer::WRITE_COST) for each write.
    pub(super) unwritten: AtomicU64,
    /// Bytes not kept because the disk was behind.
    pub(super) skipped: AtomicU64,
    /// An eviction running: once the cache passes its budget, every fetch thread adding bytes
    /// calls [`Disk::evict`]; one at a time evicts (the others went over the kept objects again,
    /// and each dropped objects down to the target on a stale total, evicting far more than
    /// needed).
    evicting: AtomicBool,
    /// The objects open (read by a blob of this store): a dropped one leaves its spans to
    /// `kept`.
    pub(super) mirrors: Mutex<HashMap<String, Live>>,
    /// Objects on disk without an open mirror, by key: of earlier processes (`keep`), or closed
    /// since.
    pub(super) kept: Mutex<HashMap<String, Kept>>,
    /// The threads of the tier, and their stop.
    threads: Mutex<Vec<JoinHandle<()>>>,
    stop: Arc<Stop>,
    /// Held by the disk writer while it writes, and until it dropped the object written, which
    /// may hold the last reference to the tier.
    writing: Arc<Mutex<()>>,
    /// Until when the end of the tier records objects, set where the end begins.
    last_records: OnceLock<Instant>,
    #[cfg(test)]
    pub(super) faults: Faults,
}

/// An object open: where its bytes are (read without upgrading `mirror`, whose last reference
/// dropped under the lock would deadlock in its `Drop`), and the mirror.
pub(super) struct Live {
    path: PathBuf,
    pub(super) mirror: Weak<Mirror>,
}

impl Disk {
    /// A disk tier in `opts.dir`. Never fails: a directory it cannot use leaves the tier off,
    /// with a warning (every [`Disk::object`] is then `None`). A directory locked by another
    /// process leaves it off until the lock is had, tried in the background: it never waits.
    pub(crate) fn new(opts: DiskOptions) -> Arc<Disk> {
        let disk = Arc::new(Disk::off(&opts));
        disk.start(&opts.dir);
        disk
    }

    /// [`Disk::new`] with the faults `set` injects before the tier starts.
    #[cfg(test)]
    pub(super) fn with_faults(opts: DiskOptions, set: impl FnOnce(&Faults)) -> Arc<Disk> {
        let disk = Arc::new(Disk::off(&opts));
        set(&disk.faults);
        disk.start(&opts.dir);
        disk
    }

    fn off(opts: &DiskOptions) -> Disk {
        Disk {
            budget: AtomicU64::new(opts.max_bytes),
            max_bytes: opts.max_bytes,
            full_until: Mutex::new(None),
            write_warned: AtomicBool::new(false),
            keep: opts.keep,
            max_unwritten: opts.max_unwritten,
            dir: OnceLock::new(),
            dir_lock: OnceLock::new(),
            lost: AtomicBool::new(false),
            lock_seen: AtomicI64::new(i64::MIN),
            writer: OnceLock::new(),
            clock: AtomicU64::new(0),
            total: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            hit_bytes: AtomicU64::new(0),
            unwritten: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            evicting: AtomicBool::new(false),
            mirrors: Mutex::new(HashMap::new()),
            kept: Mutex::new(HashMap::new()),
            threads: Mutex::new(Vec::new()),
            stop: Arc::new(Stop::default()),
            writing: Arc::default(),
            last_records: OnceLock::new(),
            #[cfg(test)]
            faults: Faults::default(),
        }
    }

    /// What a thread of this tier holds until it ends, for the tests.
    #[cfg(test)]
    pub(super) fn ending(&self) -> Ending {
        Ending {
            delay: *lock(&self.faults.exit_delay),
            ended: Arc::clone(&self.faults.ended),
        }
    }

    /// The next use on the clock.
    pub(super) fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed)
    }

    /// The tier was found to have lost its directory ([`Disk::owns_dir`]).
    pub(super) fn is_off(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }

    /// Whether the directory is still this tier's: its lock file is the one it locked. Once it is
    /// not, the tier is off: another one may read and write the same files, so this one creates,
    /// empties, removes and records none, and trusts no byte it reads from them. A directory
    /// without locks is taken to be this tier's.
    pub(super) fn owns_dir(&self) -> bool {
        if self.is_off() {
            return false;
        }
        let (Some(dir), Some(held)) = (self.dir.get(), self.dir_lock.get()) else {
            return true;
        };
        // before the look at its path: a change after it is seen by the next read
        let changed = lock_changed(held);
        if is_lock_file(held, dir) {
            if let Some(at) = changed {
                self.lock_seen.store(at, Ordering::Relaxed);
            }
            return true;
        }
        if !self.lost.swap(true, Ordering::Relaxed) {
            warn(format_args!(
                "disk cache off: the lock file of {} was removed",
                dir.display()
            ));
        }
        false
    }

    /// [`Disk::owns_dir`] for reads, which check it after each batch: the path of the lock
    /// file is looked up only when the file changed since it was last found in its place.
    /// Another tier empties a file only once it locked a new lock file, and the one held was
    /// removed, renamed or replaced before that, which changes it.
    ///
    /// Not seen here: a lock file moved away, not removed, within the same tick of the clock (a
    /// few milliseconds) as its last change, or on a file system that does not note a rename.
    /// The next object opened, eviction or record finds it by its path.
    pub(super) fn owns_dir_still(&self) -> bool {
        if self.is_off() {
            return false;
        }
        let Some(held) = self.dir_lock.get() else {
            return true;
        };
        lock_changed(held) == Some(self.lock_seen.load(Ordering::Relaxed)) || self.owns_dir()
    }

    /// Requests served from the tier so far, and its bytes on disk.
    pub(crate) fn stats(&self) -> DiskStats {
        DiskStats {
            hits: self.hits.load(Ordering::Relaxed),
            hit_bytes: self.hit_bytes.load(Ordering::Relaxed),
            bytes: self.total.load(Ordering::Relaxed),
            skipped: self.skipped.load(Ordering::Relaxed),
        }
    }

    /// The mirror of an object, created empty on first use. `None` while the tier is off.
    pub(crate) fn object(
        self: &Arc<Self>,
        store: &str,
        path: &str,
        len: u64,
        etag: &str,
    ) -> Option<Arc<Mirror>> {
        let dir = self.dir.get()?;
        if !self.owns_dir() {
            return None;
        }
        if let Some(held) = self.dir_lock.get() {
            // a cleaner of old files goes by their dates
            let _ = held.set_modified(SystemTime::now());
        }
        let key = object_key(store, path, len, etag);
        let mut all = lock(&self.mirrors);
        if let Some(m) = all.get(&key).and_then(|l| l.mirror.upgrade()) {
            return Some(m);
        }
        // an object of an earlier process, or closed since: its file and spans as they were
        let kept = lock(&self.kept).remove(&key);
        let reopened = kept.and_then(|k| {
            let f = open_cache_file(&options(), &k.file).ok();
            if f.is_none() {
                self.total.fetch_sub(k.spans.bytes(), Ordering::Relaxed);
            }
            Some((f?, k.file, k.spans, k.unrecorded))
        });
        let (file, file_path, spans, unrecorded) = match reopened {
            Some(r) => r,
            None => {
                let file_path = dir.join(file_name(&key));
                // the name of an object open now: not truncated under it, this one goes uncached
                let live = all.iter().map(|(k, l)| (k.as_str(), l.path.as_path()));
                if taken(live, &key, &file_path) {
                    warn(format_args!(
                        "disk cache: {} is another object's",
                        file_path.display()
                    ));
                    return None;
                }
                // another key of an earlier process with the same file name: its bytes go
                lock(&self.kept).retain(|_, k| {
                    let other = k.file == file_path;
                    if other {
                        self.total.fetch_sub(k.spans.bytes(), Ordering::Relaxed);
                    }
                    !other
                });
                // a record left beside the file lists bytes the new, empty file does not hold:
                // it goes first, whenever this process may die
                match std::fs::remove_file(file_path.with_extension("spans")) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => {
                        warn(format_args!(
                            "disk cache: cannot remove the record of {}: {e}",
                            file_path.display()
                        ));
                        return None;
                    }
                    _ => {}
                }
                let file = open_cache_file(options().create(true).truncate(true), &file_path)
                    .and_then(|f| f.set_len(len).map(|()| f));
                match file {
                    Ok(f) => (f, file_path, Spans::default(), false),
                    Err(e) => {
                        warn(format_args!(
                            "disk cache: cannot create {}: {e}",
                            file_path.display()
                        ));
                        return None;
                    }
                }
            }
        };
        let record = self.keep.then(|| Record {
            path: file_path.with_extension("spans"),
            key: key.clone(),
            dirty: AtomicBool::new(unrecorded),
            written: Mutex::new(Instant::now()),
        });
        let m = Arc::new(Mirror {
            disk: Arc::clone(self),
            file,
            key: key.clone(),
            path: file_path,
            len,
            record,
            have: RwLock::new(spans),
            file_io: Mutex::new(()),
            used: AtomicU64::new(self.tick()),
            pending: Mutex::new(Vec::new()),
            unwritten: Mutex::new(BTreeMap::new()),
            writes: AtomicU64::new(0),
            generation: AtomicU64::new(0),
        });
        all.insert(
            key,
            Live {
                path: m.path.clone(),
                mirror: Arc::downgrade(&m),
            },
        );
        Some(m)
    }
}

/// The tier gone (every mirror of it too): its threads stop and are joined, so none outlives it
/// by more than the step it was in; the spans not recorded yet are (`keep`); the directory's
/// lock is released. The files stay: the next tier on the directory removes them, or with
/// `keep` takes them back.
impl Drop for Disk {
    fn drop(&mut self) {
        // the writer ends once its sender is gone: nothing is queued (a queued write holds a
        // mirror, which holds the tier)
        drop(self.writer.take());
        self.stop.give();
        let me = std::thread::current().id();
        for h in std::mem::take(&mut *lock(&self.threads)) {
            // the last reference may be dropped by one of the tier's own threads: it ends on
            // its own once this returns
            if h.thread().id() != me {
                let _ = h.join();
            }
        }
        #[cfg(test)]
        if self.faults.no_flusher.load(Ordering::Relaxed) {
            return;
        }
        // the drop may run on an application's async task: no object is begun past the deadline
        self.record_closed(Some(self.last_records()));
    }
}
