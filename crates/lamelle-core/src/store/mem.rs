//! A back-end of objects in memory, for tests: it counts its requests, can hold their replies
//! until told, and can fail them.

use std::{
    collections::BTreeMap,
    future::poll_fn,
    ops::Range,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, Sender, channel},
    },
    task::{Poll, Waker},
};

use bytes::Bytes;

use std::sync::Arc;

use super::{
    backend::{Backend, ObjectMeta, Opened, Remote},
    blob::RemoteBlob,
    dir::RemoteDir,
    disk::{Claimed, DiskObject, DiskStats, DiskTier, OnDisk},
    options::{DiskCache, StoreOptions},
    state::Store,
    version::object_version,
};
use crate::core::{
    cursor::{saturating_usize, wide},
    error::{Error, Result, StorageClass, StorageError},
    io::{BoxFut, Dir, Entry, Version},
    limits::Limits,
    sync::lock,
    task::{Spawn, block_on},
};

/// Bytes that tell their offset apart.
pub(crate) fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251 * 31 % 251) as u8).collect()
}

/// A spawner that runs what it is given at once, on the calling thread.
pub(crate) struct Inline;

impl Spawn for Inline {
    fn spawn(&self, fut: BoxFut<'static, ()>) {
        block_on(fut);
    }

    fn spawn_blocking(&self, fut: BoxFut<'static, ()>) {
        block_on(fut);
    }
}

/// A spawner that keeps what it is given until told to run it.
#[derive(Default)]
pub(crate) struct Parked(Mutex<Vec<BoxFut<'static, ()>>>);

impl Parked {
    /// Futures given and not run yet.
    pub(crate) fn len(&self) -> usize {
        lock(&self.0).len()
    }

    /// Runs the futures given so far.
    pub(crate) fn run(&self) {
        for f in self.take() {
            block_on(f);
        }
    }

    /// The futures given so far, for the caller to run.
    pub(crate) fn take(&self) -> Vec<BoxFut<'static, ()>> {
        std::mem::take(&mut *lock(&self.0))
    }
}

impl Spawn for Parked {
    fn spawn(&self, fut: BoxFut<'static, ()>) {
        lock(&self.0).push(fut);
    }

    fn spawn_blocking(&self, fut: BoxFut<'static, ()>) {
        lock(&self.0).push(fut);
    }
}

/// A store over one back-end in memory, for the tests of the store.
pub(crate) struct Rig {
    pub mem: Arc<MemBackend>,
    pub store: Store,
    /// The whole back-end, as the store hands it out.
    pub dir: Arc<dyn Dir>,
    /// The same directory, with its own type and a name: its files are kept on the store's disk.
    remote: RemoteDir,
}

impl Rig {
    /// A store with the default settings, whose spawner runs at once.
    pub(crate) fn new() -> Rig {
        Rig::with(StoreOptions::default(), Limits::default(), Arc::new(Inline))
    }

    pub(crate) fn with(opts: StoreOptions, limits: Limits, spawner: Arc<dyn Spawn>) -> Rig {
        let mem = Arc::new(MemBackend::default());
        let store = Store::new(opts, limits, spawner).unwrap();
        Rig::on(mem, store)
    }

    /// With a disk tier, and the fetch policies that go with it.
    pub(crate) fn with_disk(disk: Arc<dyn DiskTier>) -> Rig {
        let opts = StoreOptions::default().disk_cache(Some(DiskCache::new("not used")));
        let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
        rig.store.set_disk(disk);
        rig
    }

    /// The store `store` over the back-end `mem`.
    pub(crate) fn on(mem: Arc<MemBackend>, store: Store) -> Rig {
        Rig {
            dir: store.dir(mem.clone(), ""),
            remote: RemoteDir::new(store.inner().clone(), Remote::Handed(mem.clone()), "")
                .named("mem://rig"),
            mem,
            store,
        }
    }

    /// Opens `path`; panics when it cannot.
    pub(crate) fn open(&self, path: &str) -> Arc<RemoteBlob> {
        block_on(self.remote.open_remote(path)).unwrap()
    }

    /// The file `f`, with its own type.
    pub(crate) fn blob<'a>(&self, f: &'a Arc<RemoteBlob>) -> &'a RemoteBlob {
        f
    }
}

struct Object {
    bytes: Bytes,
    etag: Option<String>,
}

impl Object {
    fn meta(&self) -> ObjectMeta {
        let len = wide(self.bytes.len());
        ObjectMeta {
            len,
            version: object_version(self.etag.as_deref(), len),
        }
    }
}

/// Objects in memory behind the [`Backend`] trait.
#[derive(Default)]
pub(crate) struct MemBackend {
    objects: Mutex<BTreeMap<String, Object>>,
    /// The entity tag of the next object put.
    serial: AtomicU64,
    heads: AtomicU64,
    opens: AtomicU64,
    unchanged: AtomicU64,
    gets: AtomicU64,
    lists: AtomicU64,
    /// Bytes the ranged GETs asked for.
    bytes: AtomicU64,
    /// The ranges of the ranged GETs, in arrival order.
    asked: Mutex<Vec<(String, Range<u64>)>>,
    gate: Mutex<Gate>,
    /// Ranged GETs touching one of these fail.
    failing: Mutex<Vec<Range<u64>>>,
    /// The next ranged GETs that fail.
    fail_next: AtomicU64,
    /// Ranged GETs answer one byte short.
    short: AtomicBool,
    /// Opens answer one byte more than asked.
    long_first: AtomicBool,
    /// HEAD requests wait before they answer, until released.
    heads_held: AtomicBool,
    /// Entries every listing answers besides its own.
    strays: Mutex<Vec<Entry>>,
    /// Opens answer "unchanged", asked or not.
    always_unchanged: AtomicBool,
    flying: AtomicU64,
    most: AtomicU64,
}

#[derive(Default)]
struct Gate {
    held: bool,
    waiting: Vec<Waker>,
}

/// One request in flight, until dropped.
struct Flying<'a>(&'a MemBackend);

impl Drop for Flying<'_> {
    fn drop(&mut self) {
        self.0.flying.fetch_sub(1, Ordering::SeqCst);
    }
}

impl MemBackend {
    /// Puts `bytes` at `key`, as a new version with an entity tag of its own.
    pub(crate) fn put(&self, key: &str, bytes: impl Into<Bytes>) {
        let n = self.serial.fetch_add(1, Ordering::Relaxed);
        self.put_tagged(key, bytes, Some(&format!("\"{n}\"")));
    }

    /// Puts `bytes` at `key` with the entity tag `etag`, or none.
    pub(crate) fn put_tagged(&self, key: &str, bytes: impl Into<Bytes>, etag: Option<&str>) {
        lock(&self.objects).insert(
            key.to_string(),
            Object {
                bytes: bytes.into(),
                etag: etag.map(str::to_string),
            },
        );
    }

    pub(crate) fn heads(&self) -> u64 {
        self.heads.load(Ordering::Relaxed)
    }

    /// Opens sent, those answered without a body included.
    pub(crate) fn opens(&self) -> u64 {
        self.opens.load(Ordering::Relaxed)
    }

    /// Opens answered without a body: the object had not changed.
    pub(crate) fn unchanged(&self) -> u64 {
        self.unchanged.load(Ordering::Relaxed)
    }

    /// Ranged GETs sent: one for each range asked.
    pub(crate) fn gets(&self) -> u64 {
        self.gets.load(Ordering::Relaxed)
    }

    pub(crate) fn lists(&self) -> u64 {
        self.lists.load(Ordering::Relaxed)
    }

    /// Every request sent.
    pub(crate) fn requests(&self) -> u64 {
        self.heads() + self.opens() + self.gets() + self.lists()
    }

    /// Bytes the ranged GETs asked for.
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    /// The ranges of the ranged GETs so far, in arrival order.
    pub(crate) fn asked(&self) -> Vec<(String, Range<u64>)> {
        lock(&self.asked).clone()
    }

    /// From now on requests wait before they answer, until [`MemBackend::release`].
    pub(crate) fn hold(&self) {
        lock(&self.gate).held = true;
    }

    /// Lets the requests held answer, and those after them.
    pub(crate) fn release(&self) {
        self.heads_held.store(false, Ordering::SeqCst);
        let waiting = {
            let mut g = lock(&self.gate);
            g.held = false;
            std::mem::take(&mut g.waiting)
        };
        for w in waiting {
            w.wake();
        }
    }

    /// Requests in flight now: sent and not answered.
    pub(crate) fn flying(&self) -> u64 {
        self.flying.load(Ordering::SeqCst)
    }

    /// The most requests in flight at once so far.
    pub(crate) fn most_flying(&self) -> u64 {
        self.most.load(Ordering::SeqCst)
    }

    /// Ranged GETs touching `range` fail from now on.
    pub(crate) fn fail_touching(&self, range: Range<u64>) {
        lock(&self.failing).push(range);
    }

    /// The next `n` ranged GETs fail.
    pub(crate) fn fail_next(&self, n: u64) {
        self.fail_next.store(n, Ordering::SeqCst);
    }

    /// Ranged GETs answer one byte short from now on, or whole again.
    pub(crate) fn answer_short(&self, on: bool) {
        self.short.store(on, Ordering::SeqCst);
    }

    /// Opens answer one byte more than asked from now on: a store that ignores the range.
    pub(crate) fn answer_long_first(&self, on: bool) {
        self.long_first.store(on, Ordering::SeqCst);
    }

    /// Opens answer "unchanged" from now on, even to a request that named no version.
    pub(crate) fn answer_unchanged(&self, on: bool) {
        self.always_unchanged.store(on, Ordering::SeqCst);
    }

    /// From now on HEAD requests, and only they, wait before they answer, until
    /// [`MemBackend::release`].
    pub(crate) fn hold_heads(&self) {
        self.heads_held.store(true, Ordering::SeqCst);
    }

    /// Every listing answers `entry` too from now on: a store that lists what was not asked.
    pub(crate) fn list_also(&self, entry: Entry) {
        lock(&self.strays).push(entry);
    }

    fn fly(&self) -> Flying<'_> {
        let now = self.flying.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        Flying(self)
    }

    /// Waits while requests are held.
    async fn pass(&self) {
        poll_fn(|cx| {
            let mut g = lock(&self.gate);
            if !g.held {
                return Poll::Ready(());
            }
            g.waiting.push(cx.waker().clone());
            Poll::Pending
        })
        .await;
    }

    fn failure(key: &str, class: StorageClass, why: &str) -> Error {
        Error::Storage(StorageError::of(class, key).with_source(why.to_string()))
    }

    fn get_now(
        &self,
        key: &str,
        version: Option<&Version>,
        ranges: &[Range<u64>],
    ) -> Result<Vec<Bytes>> {
        let objects = lock(&self.objects);
        let o = objects.get(key).ok_or_else(|| Error::not_found(key))?;
        if let Some(v) = version
            && o.meta().version.as_ref() != Some(v)
        {
            return Err(Self::failure(
                key,
                StorageClass::Changed,
                "precondition failed",
            ));
        }
        let took = self
            .fail_next
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1));
        if took.is_ok() {
            return Err(Self::failure(key, StorageClass::Server, "told to fail"));
        }
        let failing = lock(&self.failing);
        let short = usize::from(self.short.load(Ordering::SeqCst));
        ranges
            .iter()
            .map(|r| {
                if failing.iter().any(|f| r.start < f.end && f.start < r.end) {
                    return Err(Self::failure(key, StorageClass::Server, "a failing range"));
                }
                // a store answers the part of a range that the object holds
                let end = saturating_usize(r.end).min(o.bytes.len());
                let start = saturating_usize(r.start).min(end);
                let end = end.saturating_sub(short).max(start);
                Ok(o.bytes.slice(start..end))
            })
            .collect()
    }

    fn list_now(&self, prefix: &str, max: usize) -> Vec<Entry> {
        let below = if prefix.is_empty() {
            String::new()
        } else {
            format!("{prefix}/")
        };
        let objects = lock(&self.objects);
        let mut out: Vec<Entry> = Vec::new();
        for (key, o) in objects
            .range(below.clone()..)
            .take_while(|(k, _)| k.starts_with(&below))
        {
            if out.len() >= max {
                break;
            }
            let entry = match key[below.len()..].split_once('/') {
                Some((dir, _)) => Entry {
                    path: format!("{below}{dir}"),
                    len: 0,
                    is_dir: true,
                },
                None => Entry {
                    path: key.clone(),
                    len: wide(o.bytes.len()),
                    is_dir: false,
                },
            };
            if out.last() != Some(&entry) {
                out.push(entry);
            }
        }
        out
    }
}

impl Backend for MemBackend {
    fn head<'a>(&'a self, key: &'a str) -> BoxFut<'a, Result<ObjectMeta>> {
        Box::pin(async move {
            let _flying = self.fly();
            self.heads.fetch_add(1, Ordering::Relaxed);
            self.pass().await;
            poll_fn(|cx| {
                if !self.heads_held.load(Ordering::SeqCst) {
                    return Poll::Ready(());
                }
                lock(&self.gate).waiting.push(cx.waker().clone());
                Poll::Pending
            })
            .await;
            let objects = lock(&self.objects);
            let o = objects.get(key).ok_or_else(|| Error::not_found(key))?;
            Ok(o.meta())
        })
    }

    fn open<'a>(
        &'a self,
        key: &'a str,
        first: u64,
        unless: Option<&'a Version>,
    ) -> BoxFut<'a, Result<Opened>> {
        Box::pin(async move {
            let _flying = self.fly();
            self.opens.fetch_add(1, Ordering::Relaxed);
            self.pass().await;
            let objects = lock(&self.objects);
            let o = objects.get(key).ok_or_else(|| Error::not_found(key))?;
            let meta = o.meta();
            if self.always_unchanged.load(Ordering::SeqCst) {
                return Ok(Opened::Unchanged);
            }
            if unless.is_some() && meta.version.as_ref() == unless {
                self.unchanged.fetch_add(1, Ordering::Relaxed);
                return Ok(Opened::Unchanged);
            }
            // an empty object has no first byte to ask for: stores refuse the range
            if o.bytes.is_empty() {
                return Err(Self::failure(
                    key,
                    StorageClass::Client,
                    "range not satisfiable",
                ));
            }
            let long = u64::from(self.long_first.load(Ordering::SeqCst));
            let end = saturating_usize(first.saturating_add(long)).min(o.bytes.len());
            Ok(Opened::Fresh {
                meta,
                first: o.bytes.slice(..end),
            })
        })
    }

    fn get_ranges<'a>(
        &'a self,
        key: &'a str,
        version: Option<&'a Version>,
        ranges: &'a [Range<u64>],
    ) -> BoxFut<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            let _flying = self.fly();
            self.gets.fetch_add(wide(ranges.len()), Ordering::Relaxed);
            let bytes: u64 = ranges.iter().map(|r| r.end.saturating_sub(r.start)).sum();
            self.bytes.fetch_add(bytes, Ordering::Relaxed);
            lock(&self.asked).extend(ranges.iter().map(|r| (key.to_string(), r.clone())));
            self.pass().await;
            self.get_now(key, version, ranges)
        })
    }

    fn list<'a>(&'a self, prefix: &'a str, max: usize) -> BoxFut<'a, Result<Vec<Entry>>> {
        Box::pin(async move {
            let _flying = self.fly();
            self.lists.fetch_add(1, Ordering::Relaxed);
            self.pass().await;
            let mut out = self.list_now(prefix, max);
            out.extend(lock(&self.strays).iter().cloned());
            Ok(out)
        })
    }
}

/// A disk tier in memory. It keeps what it is given, unless told otherwise.
#[derive(Default)]
pub(crate) struct MemDisk {
    objects: Mutex<BTreeMap<String, Arc<MemCopy>>>,
    ways: Arc<Ways>,
}

/// How a [`MemDisk`] answers.
#[derive(Default)]
struct Ways {
    /// Writes are not kept: the disk is behind.
    behind: AtomicBool,
    /// The spans are locked: what is there cannot be told without waiting.
    busy: AtomicBool,
    /// The bytes are not in the system's memory: a read of them may block.
    cold: AtomicBool,
    /// The next look at the spans says so to the first, and goes on when the second says so.
    stop: Mutex<Option<(Sender<()>, Receiver<()>)>>,
    /// The ranges read once found to be on disk, not in memory.
    read: Mutex<Vec<Range<u64>>>,
}

/// The copy of one object: its pieces, by offset, none overlapping.
#[derive(Default)]
pub(crate) struct MemCopy {
    pieces: Mutex<BTreeMap<u64, Bytes>>,
    ways: Arc<Ways>,
}

impl MemDisk {
    /// Forgets the bytes of every object, as an eviction does.
    pub(crate) fn evict(&self) {
        for copy in lock(&self.objects).values() {
            lock(&copy.pieces).clear();
        }
    }

    /// Keeps nothing of what is written from now on, as a disk that is behind, or keeps it again.
    pub(crate) fn fall_behind(&self, on: bool) {
        self.ways.behind.store(on, Ordering::SeqCst);
    }

    /// Cannot tell what is there from now on: another thread has the spans.
    pub(crate) fn be_busy(&self) {
        self.ways.busy.store(true, Ordering::SeqCst);
    }

    /// Answers that its bytes are on disk, not in memory, from now on, or gives them at once.
    pub(crate) fn be_cold(&self, on: bool) {
        self.ways.cold.store(on, Ordering::SeqCst);
    }

    /// What was read once found to be on disk, not in memory.
    pub(crate) fn read(&self) -> Vec<Range<u64>> {
        lock(&self.ways.read).clone()
    }

    /// The next look at the spans waits, as one waits while an eviction removes the file: told by
    /// the first when it does, to be told by the second to go on.
    pub(crate) fn stop_next_look(&self) -> (Receiver<()>, Sender<()>) {
        let (entered, told) = channel();
        let (go, wait) = channel();
        *lock(&self.ways.stop) = Some((entered, wait));
        (told, go)
    }
}

impl DiskTier for MemDisk {
    fn object(
        &self,
        backend: &str,
        key: &str,
        len: u64,
        version: &Version,
    ) -> Option<Arc<dyn DiskObject>> {
        let name = format!("{backend} {key} {len} {version:?}");
        let new = || {
            Arc::new(MemCopy {
                pieces: Mutex::default(),
                ways: self.ways.clone(),
            })
        };
        let copy: Arc<dyn DiskObject> = lock(&self.objects).entry(name).or_insert_with(new).clone();
        Some(copy)
    }

    fn stats(&self) -> DiskStats {
        DiskStats::default()
    }
}

impl MemCopy {
    /// The parts of `r` no piece holds.
    fn gaps(&self, r: &Range<u64>) -> Vec<Range<u64>> {
        let mut gaps = Vec::new();
        let mut at = r.start;
        for (&start, b) in lock(&self.pieces).range(..r.end) {
            if start > at {
                gaps.push(at..start);
            }
            at = at.max(start + wide(b.len()));
        }
        if at < r.end {
            gaps.push(at..r.end);
        }
        gaps
    }

    fn bytes(&self, r: &Range<u64>) -> Option<Bytes> {
        if !self.gaps(r).is_empty() {
            return None;
        }
        let mut out = Vec::new();
        for (&start, b) in lock(&self.pieces).range(..r.end) {
            let at = r.start + wide(out.len());
            let from = saturating_usize(at.saturating_sub(start));
            let to = saturating_usize(r.end - start).min(b.len());
            out.extend_from_slice(b.get(from..to).unwrap_or_default());
        }
        Some(out.into())
    }
}

impl DiskObject for MemCopy {
    fn has(&self, r: &Range<u64>) -> Option<bool> {
        let stop = lock(&self.ways.stop).take();
        if let Some((entered, go)) = stop {
            let _ = entered.send(());
            let _ = go.recv();
        }
        (!self.ways.busy.load(Ordering::SeqCst)).then(|| self.gaps(r).is_empty())
    }

    fn read_nowait(
        &self,
        ranges: &[Range<u64>],
    ) -> Vec<std::result::Result<Option<Bytes>, OnDisk>> {
        let cold = self.ways.cold.load(Ordering::SeqCst);
        ranges
            .iter()
            .map(|r| match self.bytes(r) {
                Some(_) if cold => Err(OnDisk),
                read => Ok(read),
            })
            .collect()
    }

    fn read_parts_nowait(
        &self,
        parts: &[Range<u64>],
    ) -> std::result::Result<Option<Vec<Bytes>>, OnDisk> {
        self.read_nowait(parts).into_iter().collect()
    }

    fn read_parts(&self, parts: Vec<Range<u64>>) -> BoxFut<'static, Option<Vec<Bytes>>> {
        let read = parts.iter().map(|r| self.bytes(r)).collect();
        lock(&self.ways.read).extend(parts);
        Box::pin(async move { read })
    }

    fn claim(&self, r: &Range<u64>, _: u64) -> Claimed {
        Claimed {
            gaps: self.gaps(r),
            guard: None,
            waits: Vec::new(),
        }
    }

    fn write(&self, offset: u64, data: &Bytes) {
        if self.ways.behind.load(Ordering::SeqCst) {
            return;
        }
        let mut pieces = lock(&self.pieces);
        // the bytes take the place of those there, as in a file: no two pieces overlap
        let end = offset + wide(data.len());
        let over: Vec<u64> = pieces
            .range(..end)
            .filter(|(start, b)| *start + wide(b.len()) > offset)
            .map(|(start, _)| *start)
            .collect();
        for start in over {
            let Some(b) = pieces.remove(&start) else {
                continue;
            };
            if start < offset {
                pieces.insert(start, b.slice(..saturating_usize(offset - start)));
            }
            if start + wide(b.len()) > end {
                pieces.insert(end, b.slice(saturating_usize(end - start)..));
            }
        }
        pieces.insert(offset, data.clone());
    }
}

#[cfg(test)]
mod tests {
    use std::{pin::pin, sync::Arc, task::Context};

    use super::*;
    use crate::core::task::block_on;

    /// Objects answer their bytes and their version; requests are counted.
    #[test]
    fn objects_answer_and_requests_count() {
        let b = MemBackend::default();
        b.put("d/a", &b"0123456789"[..]);
        b.put_tagged("d/sub/b", &b"xy"[..], None);
        let meta = block_on(b.head("d/a")).unwrap();
        assert_eq!(meta.len, 10);
        let v = meta.version.clone().unwrap();
        let got = block_on(b.get_ranges("d/a", Some(&v), &[2..4, 8..12])).unwrap();
        assert_eq!(got, ["23", "89"], "the second clipped at the end");
        assert_eq!((b.heads(), b.gets(), b.bytes(), b.requests()), (1, 2, 6, 3));
        assert_eq!(
            b.asked(),
            [("d/a".to_string(), 2..4), ("d/a".to_string(), 8..12)]
        );
        assert!(block_on(b.head("d/sub/b")).unwrap().version.is_none());
        assert!(matches!(
            block_on(b.head("none")),
            Err(Error::NotFound { .. })
        ));
        // the first bytes; unchanged; an empty object refuses the range
        let Opened::Fresh { meta: m, first } = block_on(b.open("d/a", 4, None)).unwrap() else {
            panic!("a first open");
        };
        assert_eq!((m, &first[..]), (meta, &b"0123"[..]));
        assert_eq!(
            block_on(b.open("d/a", 4, Some(&v))).unwrap(),
            Opened::Unchanged
        );
        assert_eq!((b.opens(), b.unchanged()), (2, 1));
        b.put("empty", Bytes::new());
        assert!(block_on(b.open("empty", 4, None)).is_err());
        assert_eq!(block_on(b.head("empty")).unwrap().len, 0);
    }

    /// A replaced object fails the GETs that name its old version.
    #[test]
    fn a_replaced_object_refuses_its_old_version() {
        let b = MemBackend::default();
        b.put("o", vec![1u8; 8]);
        let v = block_on(b.head("o")).unwrap().version.unwrap();
        b.put("o", vec![2u8; 8]);
        match block_on(b.get_ranges("o", Some(&v), &[0..4])) {
            Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::Changed),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            block_on(b.get_ranges("o", None, &[0..2])).unwrap(),
            [&[2u8, 2][..]]
        );
    }

    /// Failures told, and short answers.
    #[test]
    fn requests_fail_and_answer_short_when_told() {
        let b = MemBackend::default();
        b.put("o", vec![1u8; 100]);
        b.fail_next(1);
        assert!(block_on(b.get_ranges("o", None, &[0..4])).is_err());
        assert!(block_on(b.get_ranges("o", None, &[0..4])).is_ok());
        b.fail_touching(10..20);
        assert!(block_on(b.get_ranges("o", None, &[19..30])).is_err());
        assert!(block_on(b.get_ranges("o", None, &[20..30])).is_ok());
        b.answer_short(true);
        let got = block_on(b.get_ranges("o", None, &[20..30, 40..40])).unwrap();
        assert_eq!((got[0].len(), got[1].len()), (9, 0));
    }

    /// Held requests are in flight until released.
    #[test]
    fn held_requests_wait_for_their_release() {
        let b = MemBackend::default();
        b.put("o", vec![1u8; 100]);
        b.hold();
        let ranges = [0..4];
        let mut get = pin!(b.get_ranges("o", None, &ranges));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(get.as_mut().poll(&mut cx).is_pending());
        assert_eq!((b.flying(), b.gets()), (1, 1));
        b.release();
        assert!(get.as_mut().poll(&mut cx).is_ready());
        assert_eq!((b.flying(), b.most_flying()), (0, 1));
    }

    /// A listing holds what is directly under its prefix, directories once, up to `max`.
    #[test]
    fn listings_hold_direct_children() {
        let b = Arc::new(MemBackend::default());
        for key in ["d/a.dcm", "d/b.dcm", "d/sub/c.dcm", "d/sub/e.dcm", "dd.dcm"] {
            b.put(key, vec![1u8; 3]);
        }
        let names = |prefix: &str, max| -> Vec<(String, bool)> {
            block_on(b.list(prefix, max))
                .unwrap()
                .into_iter()
                .map(|e| (e.path, e.is_dir))
                .collect()
        };
        assert_eq!(
            names("d", 10),
            [
                ("d/a.dcm".to_string(), false),
                ("d/b.dcm".to_string(), false),
                ("d/sub".to_string(), true)
            ]
        );
        assert_eq!(
            names("", 10),
            [("d".to_string(), true), ("dd.dcm".to_string(), false)]
        );
        assert_eq!(names("d", 2).len(), 2);
        assert!(names("none", 10).is_empty());
        assert_eq!(b.lists(), 4);
    }
}
