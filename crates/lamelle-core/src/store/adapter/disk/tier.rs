//! The disk tier of one store: the private directory and its lock, the objects open and kept,
//! the byte budget and its eviction, the counters, and the threads behind them. Every piece of
//! state is a field of [`Disk`]: two stores share nothing, and the threads of one end when it
//! is dropped.

use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, OnceLock, PoisonError, RwLock, Weak,
        atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
        mpsc::Sender,
    },
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime},
};

use super::{
    files::{
        DirLock, file_name, is_lock_file, lock_changed, open_cache_file, options, own_files,
        private_dir, taken, try_lock,
    },
    mirror::Mirror,
    record::{FLUSH, Kept, Record, load_kept, object_key},
    spans::Spans,
    stats::DiskStats,
    writer::{self, Write},
};
use crate::core::{log, sync::lock};

#[cfg(test)]
use std::sync::atomic::AtomicUsize;

/// How long the start waits for a directory locked by another process, then how often it is
/// tried again in the background (the tier off meanwhile).
const LOCK_WAIT: Duration = Duration::from_secs(3);
const LOCK_RETRY: Duration = Duration::from_secs(30);

/// How long the end of a tier goes on recording the spans of its objects.
const LAST_RECORDS: Duration = Duration::from_secs(1);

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
    /// gets full before that, the budget becomes what the tier holds then.
    pub(crate) max_bytes: u64,
    /// Keep the cache across processes: next to each object's file, the spans it holds are
    /// recorded (at most every 2 seconds while it is open, once their bytes are on disk; then
    /// after it is closed and when the tier is dropped), and a later tier on the directory
    /// starts with them. An object replaced in the store (another size or ETag) is
    /// fetched again.
    pub(crate) keep: bool,
}

impl DiskOptions {
    /// A disk tier in `dir`, with the default budget (16 GiB), not kept across processes.
    pub(crate) fn new(dir: impl Into<PathBuf>) -> DiskOptions {
        DiskOptions {
            dir: dir.into(),
            max_bytes: 16 << 30,
            keep: false,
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
    /// [`DiskOptions::max_bytes`], or less once the disk was full ([`Disk::write_failed`]).
    pub(super) budget: AtomicU64,
    /// A write to the disk failed: warned of once.
    write_warned: AtomicBool,
    keep: bool,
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

/// Faults a test injects into a tier.
#[cfg(test)]
#[derive(Default)]
pub(super) struct Faults {
    /// The disk writer drops what it is handed, as a process killed before the bytes reached
    /// the disk.
    pub(super) writer_dead: AtomicBool,
    /// Every write fails as on a full disk.
    pub(super) disk_full: AtomicBool,
    /// The next sync of a file fails.
    pub(super) sync_fails: AtomicBool,
    /// The system refuses the reads that do not wait.
    pub(super) nowait_refused: AtomicBool,
    /// Runs once in a flush, right after the snapshot of the spans.
    pub(super) after_snapshot: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs once in a flush, after the record is written to its temporary file and before
    /// the flush takes `file_io` for its last generation check.
    pub(super) before_record_lock: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs once in a flush, under `file_io`, after the last generation check and before the
    /// rename.
    pub(super) before_rename: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs once while a closed object is recorded, after its record is written to its temporary
    /// file and before the objects kept are looked at again.
    pub(super) before_closed_lock: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// No flush thread, and nothing recorded when the tier is dropped (as a process killed):
    /// records are written only when a test asks.
    pub(super) no_flusher: AtomicBool,
    /// Each thread of the tier waits this long as it ends: a thread still running when the
    /// tier's drop returns is seen.
    pub(super) exit_delay: Mutex<Duration>,
    /// Threads of the tier that ended.
    pub(super) ended: Arc<AtomicUsize>,
    /// Runs once at the start of the drop of a mirror (its last reader gone), before the drop
    /// looks at the objects open.
    pub(super) mirror_dropped: Mutex<Option<Hook<Arc<Disk>>>>,
    /// Runs once in a read of a mirror's file: after its spans were looked at, before the file
    /// is read.
    pub(super) before_file_read: Mutex<Option<Hook<Mirror>>>,
    /// Runs once in an eviction, after the spans were swapped out and before the file is
    /// truncated.
    pub(super) during_evict_io: Mutex<Option<Hook<Mirror>>>,
    /// Runs once in the disk writer's pwrite, before the bytes are written.
    pub(super) during_pwrite: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs once in the disk writer, after the bytes are written and before their piece is
    /// taken off the bytes not on disk yet.
    pub(super) after_pwrite: Mutex<Option<Hook<Mirror>>>,
}

/// A test hook given a `T`, run once.
#[cfg(test)]
pub(super) type Hook<T> = Box<dyn FnOnce(&T) + Send>;

/// A thread of a tier ending, for the tests: dropped as the thread ends, it waits
/// [`Faults::exit_delay`], then counts the thread in [`Faults::ended`].
#[cfg(test)]
pub(super) struct Ending {
    delay: Duration,
    ended: Arc<AtomicUsize>,
}

#[cfg(test)]
impl Drop for Ending {
    fn drop(&mut self) {
        std::thread::sleep(self.delay);
        self.ended.fetch_add(1, Ordering::SeqCst);
    }
}

/// The stop of a tier's threads: they sleep on it and end once it is given.
#[derive(Default)]
struct Stop {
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

    fn give(&self) {
        *lock(&self.stopped) = true;
        self.wake.notify_all();
    }

    fn is_given(&self) -> bool {
        *lock(&self.stopped)
    }
}

/// The right to run what `flag` guards, if nobody holds it; released on drop (a panic too).
struct SingleFlight<'a>(&'a AtomicBool);

impl SingleFlight<'_> {
    fn take(flag: &AtomicBool) -> Option<SingleFlight<'_>> {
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
            write_warned: AtomicBool::new(false),
            keep: opts.keep,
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

    /// A write to the disk failed. On a full disk, the budget becomes what the tier holds, and
    /// the least recently used objects make room for the next bytes. The caller holds no lock of
    /// an object.
    pub(super) fn write_failed(&self, e: &io::Error) {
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

    /// Requests served from the tier so far, and its bytes on disk.
    pub(crate) fn stats(&self) -> DiskStats {
        DiskStats {
            hits: self.hits.load(Ordering::Relaxed),
            hit_bytes: self.hit_bytes.load(Ordering::Relaxed),
            bytes_on_disk: self.total.load(Ordering::Relaxed),
            skipped_bytes: self.skipped.load(Ordering::Relaxed),
        }
    }

    /// Takes the cache directory's lock and starts the tier. A directory is one tier's: a
    /// second one would truncate and remove the first one's files under its reads (zeros
    /// served). Locked by another: the tier stays off, and the lock is tried in the background,
    /// every 100 ms for [`LOCK_WAIT`], then every [`LOCK_RETRY`], the tier started once it is
    /// held (objects asked for before stay uncached). The caller never waits: the first URL
    /// open of an engine may run on an application's async task. The kernel drops the lock
    /// when its process dies; this tier drops it when it is dropped.
    fn start(self: &Arc<Self>, base: &Path) {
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

    pub(super) fn is_stopped(&self) -> bool {
        self.stop.is_given()
    }

    /// The objects open.
    fn open_objects(&self) -> Vec<Arc<Mirror>> {
        lock(&self.mirrors)
            .values()
            .filter_map(|l| l.mirror.upgrade())
            .collect()
    }

    /// Until when the end of the tier records objects: [`LAST_RECORDS`] from the first call.
    fn last_records(&self) -> Instant {
        *self
            .last_records
            .get_or_init(|| Instant::now() + LAST_RECORDS)
    }

    /// Records what the tier holds (`keep`), for its owner's end: the bytes on their way to the
    /// disk are waited for, and no object is begun past [`LAST_RECORDS`]. The threads of the
    /// tier, and a read on its way, may hold the last reference to it: the drop of the tier then
    /// runs on them, and a process that ends first would lose what it records.
    pub(super) fn finish(&self) {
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

    /// Drops least recently used objects until the cache is at 90 % of its budget: the objects
    /// of earlier processes not opened again first, oldest first. Returns at once while another
    /// thread evicts: the bytes added meanwhile are seen by the next call.
    pub(super) fn evict(&self) {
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

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use bytes::Bytes;
    use futures_util::FutureExt;
    use rstest::rstest;

    use super::*;

    #[test]
    fn one_eviction_at_a_time() {
        let flag = AtomicBool::new(false);
        let first = SingleFlight::take(&flag).unwrap();
        assert!(SingleFlight::take(&flag).is_none(), "another thread evicts");
        drop(first);
        assert!(SingleFlight::take(&flag).is_some(), "released when done");
        let panicked = std::thread::scope(|s| {
            s.spawn(|| {
                let _g = SingleFlight::take(&flag).unwrap();
                panic!("an eviction that panicked");
            })
            .join()
        });
        assert!(panicked.is_err());
        assert!(
            SingleFlight::take(&flag).is_some(),
            "released by a panic too"
        );
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("lamelle-unit-disk-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn bytes(n: usize, v: u8) -> Bytes {
        Bytes::from(vec![v; n])
    }

    /// Bytes written are read back, from memory before the writer is done and from the file
    /// after; reads are counted; a range with a byte missing is a miss.
    #[test]
    fn bytes_written_are_read_back() {
        let base = scratch("rw");
        let disk = Disk::new(DiskOptions::new(&base));
        let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
        assert!(Arc::ptr_eq(
            &m,
            &disk.object("s3://b", "a", 1_000, "E").unwrap()
        ));
        m.write(100, &bytes(100, 7));
        // past the object: cut at its end
        m.write(950, &bytes(100, 8));
        assert!(m.has(&(100..200)) && m.has(&(950..1_000)));
        assert!(!m.has(&(0..200)));
        assert_eq!(m.read(&(150..200)).unwrap(), vec![7; 50]);
        assert_eq!(m.read(&(950..1_000)).unwrap(), vec![8; 50]);
        assert_eq!(m.read(&(0..200)), None);
        let inverted = Range {
            start: 200,
            end: 100,
        };
        assert_eq!(m.read(&inverted), None, "an inverted range");
        let s = disk.stats();
        assert_eq!((s.hits, s.hit_bytes, s.bytes_on_disk), (2, 100, 150));
        // on disk once the writer is done
        while disk.unwritten.load(Ordering::Relaxed) > 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(lock(&m.unwritten).is_empty());
        assert_eq!(m.read(&(100..200)).unwrap(), vec![7; 100]);
        for b in m.read_nowait(&[100..150, 150..200]).into_iter().flatten() {
            assert_eq!(b.unwrap(), vec![7; 50]);
        }
        drop(m);
        drop(disk);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A request fetches the gaps nobody fetches, and waits for those another request claimed
    /// until that claim is dropped.
    #[test]
    fn claims_split_the_gaps_and_wait() {
        let base = scratch("claim");
        let disk = Disk::new(DiskOptions::new(&base));
        let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
        m.write(300, &bytes(100, 1));
        let (own, first, waits) = m.claim(&(0..500), 0);
        assert_eq!(own, vec![0..300, 400..500]);
        assert!(waits.is_empty());
        let (own, second, mut waits) = m.claim(&(200..700), 0);
        assert_eq!(own, vec![500..700]);
        assert_eq!(waits.len(), 1);
        assert!(second.is_some());
        assert_eq!((&mut waits[0]).now_or_never(), None, "the first fetch runs");
        drop(first);
        assert_eq!((&mut waits[0]).now_or_never(), Some(()));
        let (own, third, waits) = m.claim(&(600..650), 0);
        assert!(own.is_empty() && third.is_none());
        assert_eq!(waits.len(), 1, "the second fetch runs");
        drop(second);
        assert_eq!(
            futures_util::future::join_all(waits).now_or_never(),
            Some(vec![()])
        );
        drop(m);
        drop(disk);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Past the budget, the least recently used objects go whole, down to 90 % of it.
    #[test]
    fn eviction_drops_the_least_recently_used_objects() {
        let base = scratch("evict");
        let disk = Disk::new(DiskOptions {
            max_bytes: 1_000,
            ..DiskOptions::new(&base)
        });
        let objects: Vec<Arc<Mirror>> = (0..3)
            .map(|i| disk.object("s3://b", &format!("{i}"), 1_000, "E").unwrap())
            .collect();
        objects[0].write(0, &bytes(400, 1));
        objects[1].write(0, &bytes(400, 2));
        assert!(objects[0].read(&(0..10)).is_some(), "0 used after 1");
        objects[2].write(0, &bytes(400, 3));
        assert!(!objects[1].has(&(0..1)), "the least recently used");
        assert!(objects[0].has(&(0..400)) && objects[2].has(&(0..400)));
        assert_eq!(disk.stats().bytes_on_disk, 800);
        drop(objects);
        drop(disk);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A disk that gets full before the budget: the least recently used objects make room, and
    /// the cache keeps to what the disk holds from then on.
    #[test]
    fn a_full_disk_lowers_the_budget() {
        let base = scratch("full");
        let disk = Disk::new(DiskOptions::new(&base));
        let objects: Vec<Arc<Mirror>> = (0..3)
            .map(|i| disk.object("s3://b", &format!("{i}"), 1_000, "E").unwrap())
            .collect();
        let written = || {
            while disk.unwritten.load(Ordering::Relaxed) > 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
            // the writer is done with the failure too
            drop(lock(&disk.writing));
        };
        objects[0].write(0, &bytes(400, 1));
        objects[1].write(0, &bytes(400, 2));
        written();
        disk.faults.disk_full.store(true, Ordering::Relaxed);
        objects[2].write(0, &bytes(400, 3));
        written();
        assert!(!objects[2].has(&(0..1)), "not kept");
        assert!(
            !objects[0].has(&(0..1)),
            "the least recently used made room"
        );
        assert!(objects[1].has(&(0..400)));
        disk.faults.disk_full.store(false, Ordering::Relaxed);
        objects[2].write(0, &bytes(400, 3));
        assert_eq!(disk.stats().bytes_on_disk, 800);
        objects[0].write(0, &bytes(100, 1));
        assert!(disk.stats().bytes_on_disk <= 800, "past what the disk held");
        written();
        drop(objects);
        drop(disk);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A tier whose lock file is removed while it lives does nothing more to the directory: the
    /// tier that takes it reads the bytes of its objects, never the holes of a file the first
    /// one emptied.
    #[cfg(unix)]
    #[test]
    fn a_tier_that_lost_its_directory_leaves_it_alone() {
        let base = scratch("lost");
        let opts = || DiskOptions {
            keep: true,
            max_bytes: 100,
            ..DiskOptions::new(&base)
        };
        let first = Disk::with_faults(opts(), |f| f.no_flusher.store(true, Ordering::Relaxed));
        let m = first.object("s3://b", "a", 1_000, "E").unwrap();
        m.write(0, &bytes(100, 5));
        while first.unwritten.load(Ordering::Relaxed) > 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        m.flush(Duration::ZERO);
        std::fs::remove_file(private_dir(&base).unwrap().join(".lock")).unwrap();
        let second = Disk::new(opts());
        let theirs = second.object("s3://b", "a", 1_000, "E").unwrap();
        assert_eq!(theirs.read(&(0..100)).unwrap(), vec![5; 100]);
        // over 90 % of its budget: the first would empty the file both have open
        first.evict();
        assert_eq!(theirs.read(&(0..100)).unwrap(), vec![5; 100], "holes");
        assert!(first.object("s3://b", "b", 1_000, "E").is_none(), "off");
        m.write(100, &bytes(100, 6));
        assert!(!m.has(&(100..200)), "kept nothing more");
        // and the first trusts nothing the second may have emptied
        theirs.clear();
        assert_eq!(m.read(&(0..100)), None, "holes");
        let got = m.read_nowait(&[0..50, 50..100]);
        assert!(got.iter().all(|g| matches!(g, Ok(None))), "holes");
        drop((m, theirs));
        drop(first);
        drop(second);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A lock file removed, moved away or replaced ends the reads of the tier that held it, one
    /// on its way too: its bytes, read before the check, are not given.
    #[cfg(unix)]
    #[rstest]
    #[case::removed("removed", |lock: &Path| std::fs::remove_file(lock).unwrap())]
    #[case::moved("moved", |lock: &Path| std::fs::rename(lock, lock.with_file_name("x")).unwrap())]
    #[case::replaced("replaced", |lock: &Path| {
        let new = lock.with_file_name("new");
        File::create(&new).unwrap();
        std::fs::rename(new, lock).unwrap();
    })]
    fn reads_end_with_the_lock_file(
        #[case] name: &str,
        #[case] take: fn(&Path),
        #[values(false, true)] nowait: bool,
    ) {
        let base = scratch(&format!("lock-{name}-{nowait}"));
        let disk = Disk::new(DiskOptions::new(&base));
        let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
        m.write(0, &bytes(100, 5));
        while disk.unwritten.load(Ordering::Relaxed) > 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(m.read(&(0..100)).unwrap(), vec![5; 100]);
        // past the clock tick of the last change of the lock file
        std::thread::sleep(Duration::from_millis(50));
        let lock_file = private_dir(&base).unwrap().join(".lock");
        *lock(&disk.faults.before_file_read) = Some(Box::new(move |_| take(&lock_file)));
        if nowait {
            let got = m.read_nowait(&[0..50, 50..100]);
            assert!(!got.iter().any(|g| matches!(g, Ok(Some(_)))), "given");
        } else {
            assert_eq!(m.read(&(0..100)), None, "given");
        }
        assert_eq!(m.read(&(0..100)), None, "given later");
        assert_eq!(disk.stats().hits, 1, "the read before");
        drop(m);
        drop(disk);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Without `keep`, the cache's own files of a directory go when the tier starts; other files
    /// stay. With `keep`, an object's bytes come back after a restart.
    #[test]
    fn a_new_tier_empties_or_keeps_the_directory() {
        let base = scratch("start");
        let dir = private_dir(&base).unwrap();
        let own = dir.join("0123456789abcdef0123456789abcdef");
        std::fs::write(&own, "old").unwrap();
        std::fs::write(dir.join("notes.txt"), "mine").unwrap();
        let disk = Disk::new(DiskOptions::new(&base));
        assert!(!own.exists());
        assert!(dir.join("notes.txt").exists());
        drop(disk);

        let opts = || DiskOptions {
            keep: true,
            ..DiskOptions::new(&base)
        };
        let disk = Disk::with_faults(opts(), |f| f.no_flusher.store(true, Ordering::Relaxed));
        let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
        m.write(0, &bytes(100, 5));
        while disk.unwritten.load(Ordering::Relaxed) > 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        *lock(&m.record.as_ref().unwrap().written) = Instant::now().checked_sub(FLUSH).unwrap();
        m.flush(FLUSH);
        drop(m);
        drop(disk);
        let disk = Disk::new(opts());
        assert_eq!(disk.stats().bytes_on_disk, 100);
        let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
        assert_eq!(m.read(&(0..100)).unwrap(), vec![5; 100]);
        assert!(
            disk.object("s3://b", "a", 1_000, "F")
                .unwrap()
                .read(&(0..1))
                .is_none()
        );
        drop(m);
        drop(disk);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A directory is one tier's: a second tier on it is off, and its retry thread ends when it
    /// is dropped. A directory that cannot be made leaves the tier off.
    #[test]
    fn a_directory_is_one_tiers() {
        let base = scratch("lock");
        let first = Disk::new(DiskOptions::new(&base));
        assert!(first.object("s3://b", "a", 10, "E").is_some());
        let second = Disk::new(DiskOptions::new(&base));
        assert!(second.object("s3://b", "a", 10, "E").is_none());
        assert_eq!(lock(&second.threads).len(), 1, "the retry thread");
        let t = Instant::now();
        drop(second);
        assert!(t.elapsed() < LOCK_RETRY / 10, "the retry thread stopped");
        drop(first);
        let file = base.join("a-file");
        std::fs::write(&file, "x").unwrap();
        let off = Disk::new(DiskOptions::new(&file));
        assert!(off.object("s3://b", "a", 10, "E").is_none());
        assert_eq!(off.stats(), DiskStats::default());
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Every thread of a tier ends with it: its drop returns once its disk writer,
    /// its flush thread (`keep`) and its lock retry thread have ended, however long they take.
    #[test]
    fn the_threads_of_a_tier_end_with_it() {
        let base = scratch("threads");
        let opts = DiskOptions {
            keep: true,
            ..DiskOptions::new(&base)
        };
        let slow = |f: &Faults| *lock(&f.exit_delay) = Duration::from_millis(300);
        let first = Disk::with_faults(opts.clone(), slow);
        assert!(first.object("s3://b", "a", 10, "E").is_some(), "on");
        // the directory is the first's: the second is off, retrying the lock
        let second = Disk::with_faults(opts, slow);
        assert_eq!(
            lock(&first.threads).len(),
            2,
            "the writer and the flush thread"
        );
        assert_eq!(lock(&second.threads).len(), 1, "the retry thread");
        let ended = |d: &Disk| Arc::clone(&d.faults.ended);
        let (first_ended, second_ended) = (ended(&first), ended(&second));
        drop(second);
        assert_eq!(
            second_ended.load(Ordering::SeqCst),
            1,
            "the retry thread ended"
        );
        drop(first);
        assert_eq!(
            first_ended.load(Ordering::SeqCst),
            2,
            "the writer and flusher ended"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A tier on a directory another holds never waits for it (the first URL open of an engine
    /// may run on an application's async task): it starts off at once, and
    /// on as soon as the lock is free, within the background tries of the first 3 seconds.
    #[test]
    fn a_busy_directory_is_not_waited_for() {
        let base = scratch("busy");
        let first = Disk::new(DiskOptions::new(&base));
        let t = Instant::now();
        let second = Disk::new(DiskOptions::new(&base));
        assert!(t.elapsed() < LOCK_WAIT / 10, "waited {:?}", t.elapsed());
        assert!(second.object("s3://b", "a", 10, "E").is_none());
        drop(first);
        let deadline = Instant::now() + LOCK_WAIT;
        while second.object("s3://b", "a", 10, "E").is_none() {
            assert!(Instant::now() < deadline, "not on once the lock was free");
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(second);
        std::fs::remove_dir_all(&base).unwrap();
    }
}
