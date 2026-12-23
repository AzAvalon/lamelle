//! A directory and a file in a store.

use std::{
    ops::Range,
    sync::{Arc, Mutex, OnceLock},
};

use bytes::Bytes;
use futures_util::future::{AbortHandle, Abortable, FutureExt, Shared, join_all, pending, select};

use super::{
    backend::{ObjectMeta, Opened, Remote},
    blocks::{Blocks, block_key, block_size},
    disk::read_disk,
    fetch::META_BLOCK_BYTES,
    limiter::Target,
    policy::Policy,
    readahead::Readahead,
    state::Inner,
    stats::Seen,
    sync::Semaphore,
    trace::{Recorder, Session},
};
use crate::core::{
    cursor::wide,
    error::{CorruptKind, Error, ErrorKind, Result, StorageClass, StorageError, corrupt},
    io::{
        Access, Advice, Blob, BoxFut, Dir, Entry, Version,
        path::{jail_key, join},
    },
    sync::lock,
};

/// The objects of one back-end under a prefix.
#[derive(Clone)]
pub(super) struct RemoteDir {
    store: Arc<Inner>,
    backend: Remote,
    /// Without a slash at its end; "" for the whole back-end.
    prefix: String,
    /// The back-end's request slots, when back-ends have a cap of their own.
    slots: Option<Arc<Semaphore>>,
    /// The open of a slide this directory serves, which traces what it reads.
    session: Option<Arc<Session>>,
    /// The back-end's name (`scheme://bucket`), which keys its objects on disk; a directory
    /// without one keeps nothing on disk.
    name: Option<Arc<str>>,
    /// The replay of the session's slide trace, started by the first open.
    replay: Arc<OnceLock<Shared<BoxFut<'static, ()>>>>,
}

impl RemoteDir {
    pub(super) fn new(store: Arc<Inner>, backend: Remote, prefix: &str) -> RemoteDir {
        let slots = store.limiter.backend_slots(&backend);
        RemoteDir {
            store,
            backend,
            prefix: prefix.trim_end_matches('/').to_string(),
            slots,
            session: None,
            name: None,
            replay: Arc::default(),
        }
    }

    /// This directory, its back-end named `name` (`scheme://bucket`) for the disk tier.
    pub(super) fn named(mut self, name: &str) -> RemoteDir {
        self.name = Some(Arc::from(name));
        self
    }

    /// This directory, for the open of one slide: what it opens and reads is traced.
    pub(super) fn traced(mut self, session: Arc<Session>) -> RemoteDir {
        self.session = Some(session);
        self
    }

    /// Opens every object of the session's slide trace at once, the first time it is called;
    /// later calls wait for the same replay. Failures are left to the parse, which asks again.
    async fn replayed(&self) {
        let Some(s) = &self.session else {
            return;
        };
        let Some(steps) = s.replayed.clone() else {
            return;
        };
        let replay = self.replay.get_or_init(|| {
            // the replay's own directory has a replay cell of its own: the future kept in this
            // directory's cell must not hold the cell itself, or an open given up before the
            // replay ends keeps the directory, its session and the store alive for ever
            let dir = RemoteDir {
                replay: Arc::default(),
                ..self.clone()
            };
            let session = Arc::clone(s);
            let fut: BoxFut<'static, ()> = Box::pin(async move {
                let opened = join_all(steps.iter().map(|p| dir.open_remote(p))).await;
                let mut pre = lock(&session.preopened);
                for (p, b) in steps.iter().zip(opened) {
                    if let Ok(b) = b {
                        pre.insert(p.clone(), b);
                    }
                }
            });
            fut.shared()
        });
        replay.clone().await;
    }

    /// The key of `path`, which must stay inside the directory.
    fn key(&self, path: &str) -> Result<String> {
        let path = jail_key(path)?;
        Ok(if path.is_empty() {
            self.prefix.clone()
        } else {
            join(&self.prefix, path)
        })
    }

    /// The path, relative to the directory, of the key `key` under it.
    fn relative<'k>(&self, key: &'k str) -> Option<&'k str> {
        if self.prefix.is_empty() {
            return Some(key);
        }
        key.strip_prefix(&self.prefix)?.strip_prefix('/')
    }

    /// Opens with one request: the first block (every format reads its header there), whose
    /// reply also gives the object's size and version. No HEAD round trip. An object opened
    /// before whose first block is still cached, or on disk, is asked for it only if it changed
    /// (`If-None-Match`): unchanged, its bytes there serve this open too.
    pub(super) async fn open_remote(&self, path: &str) -> Result<Arc<RemoteBlob>> {
        if jail_key(path)?.is_empty() {
            return Err(Error::not_found(path));
        }
        let key = self.key(path)?;
        let (store, backend) = (&self.store, &self.backend);
        // the first block, of the size of a file whose format is not known yet
        let block = block_size(&store.policy.unknown());
        // its bytes on disk, when the store keeps them and the object names its version
        let on_disk = |len: u64, version: &Version| {
            let (d, name) = (store.disk.get()?, self.name.as_ref()?);
            d.object(name, &key, len, version)
        };
        let known = store.versions.last(backend, &key).and_then(|k| {
            if store.blocks.peek(block_key(k.id, block), 0).is_some() {
                return Some((k, None));
            }
            let d = on_disk(k.len, &k.version)?;
            let held = d.has_if_free(&(0..block.min(k.len))) == Some(true);
            held.then_some((k, Some(d)))
        });
        let asked = key.as_str();
        let ask = |unless: Option<Version>| async move {
            let _slot = store.limiter.slot(self.slots.as_ref()).await;
            let get = store.limiter.meter().get(block);
            let opened = backend.backend().open(asked, block, unless.as_ref()).await;
            match &opened {
                Ok(Opened::Fresh { first, .. }) => get.answered(wide(first.len())),
                // not modified: no body
                Ok(Opened::Unchanged) => get.answered(0),
                Err(_) => get.failed(),
            }
            opened
        };
        let mut opened = ask(known.as_ref().map(|(k, _)| k.version.clone())).await;
        // the first block when it comes from disk, for an object that did not change
        let mut kept = Bytes::new();
        if let (Ok(Opened::Unchanged), Some((k, Some(d)))) = (&opened, &known) {
            match read_disk(d.as_ref(), &(0..block.min(k.len))).await {
                Some(b) => kept = b,
                // evicted meanwhile: asked for whole, one request more
                None => {
                    store.limiter.count(0);
                    opened = ask(None).await;
                }
            }
        }
        // the copy on disk stays open until the file has it below
        let (known, _on_disk) = known.unzip();
        let (meta, first) = match (opened, known) {
            (Ok(Opened::Fresh { meta, first }), _) => (meta, first),
            // unchanged since it was last opened: its first block is cached
            (Ok(Opened::Unchanged), Some(k)) => (
                ObjectMeta {
                    len: k.len,
                    version: Some(k.version),
                },
                Bytes::new(),
            ),
            (Ok(Opened::Unchanged), None) => {
                return Err(wrong_reply(
                    &key,
                    "unchanged, to a request that named no version",
                ));
            }
            (Err(e), _) if e.kind() == ErrorKind::NotFound => return Err(e),
            // refused, or failed after the back-end's own retries: a HEAD would fare no better
            (Err(Error::Storage(e)), _)
                if matches!(
                    e.class,
                    StorageClass::Denied
                        | StorageClass::Changed
                        | StorageClass::Timeout
                        | StorageClass::Server
                ) =>
            {
                return Err(Error::Storage(e));
            }
            // an empty object has no first byte to ask for; its version still names it
            // (If-Match, the caches' keys)
            (Err(_), _) => {
                let _slot = store.limiter.slot(self.slots.as_ref()).await;
                (backend.backend().head(&key).await?, Bytes::new())
            }
        };
        // the first block, within what was asked: a longer reply is never cached
        if wide(first.len()) > block.min(meta.len) {
            return Err(wrong_reply(
                &key,
                format!(
                    "{} bytes for the first {block} of an object of {}",
                    first.len(),
                    meta.len
                ),
            ));
        }
        store.limiter.count(wide(first.len()));
        let fetched = wide(first.len());
        let id = store
            .versions
            .id(backend, &key, meta.len, meta.version.as_ref());
        let disk = meta.version.as_ref().and_then(|v| on_disk(meta.len, v));
        if let Some(d) = &disk {
            d.write(0, &first);
        }
        let first = if first.is_empty() { kept } else { first };
        let first_len = wide(first.len());
        // the first block, fetched by the open
        let seen = Seen::new(meta.len);
        seen.fetched(&(0..fetched));
        let blob = RemoteBlob {
            trace: Recorder::default(),
            store: store.clone(),
            target: Target {
                backend: backend.clone(),
                key: Arc::from(key),
                version: meta.version,
                slots: self.slots.clone(),
                disk,
                seen: Some(Arc::new(seen)),
            },
            len: meta.len,
            id,
            profile: OnceLock::new(),
            early: Mutex::new(vec![0]),
            ra: Readahead::default(),
            alive: Alive::default(),
        };
        if wide(first.len()) == meta.len.min(block) && !first.is_empty() {
            store.blocks.insert(blob.blocks().id, 0, first);
        }
        // the first block holds the header every format reads first
        blob.ra.read_as_metadata(&(0..block.min(meta.len)));
        let blob = Arc::new(blob);
        blob.prefetch_whole(first_len);
        if let Some(s) = &self.session
            && let Some(ranges) = s.object(
                &blob,
                &blob.target.key,
                meta.len,
                blob.target.version.as_ref(),
            )
        {
            // what the last open of this object read, all at once; read as metadata, as the
            // open it replays read them (readahead does not take them for tiles)
            for r in &ranges {
                blob.ra.read_as_metadata(r);
            }
            blob.prefetch(&ranges);
        }
        Ok(blob)
    }

    /// What is directly in `path`: at most `max` entries, more is an error. One request,
    /// which stops one entry past `max`.
    async fn list_dir(&self, path: &str, max: usize) -> Result<Vec<Entry>> {
        let key = self.key(path)?;
        let listed = {
            let _slot = self.store.limiter.slot(self.slots.as_ref()).await;
            self.backend
                .backend()
                .list(&key, max.saturating_add(1))
                .await?
        };
        if listed.len() > max {
            return Err(corrupt(
                CorruptKind::OutOfRange,
                format!("{path:?}: more than {max} entries"),
            ));
        }
        let mut out = Vec::with_capacity(listed.len());
        for e in listed {
            // an entry outside the directory listed is not one of its files
            let Some(rel) = self.relative(&e.path) else {
                return Err(wrong_reply(&key, "a listing with a key outside its prefix"));
            };
            if jail_key(rel).is_err() || rel.is_empty() {
                continue;
            }
            out.push(Entry {
                path: rel.to_string(),
                ..e
            });
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    /// Whether some object lies below `path`: the first entry of its listing only. An entry
    /// outside `path` is a wrong reply, as in [`Self::list_dir`]: it does not make `path` a
    /// directory.
    async fn has_below(&self, path: &str) -> Result<bool> {
        let key = self.key(path)?;
        let listed = {
            let _slot = self.store.limiter.slot(self.slots.as_ref()).await;
            self.backend.backend().list(&key, 1).await?
        };
        for e in &listed {
            if self.relative(&e.path).is_none() {
                return Err(wrong_reply(&key, "a listing with a key outside its prefix"));
            }
        }
        Ok(!listed.is_empty())
    }
}

/// A reply that is not an answer to the request sent.
#[cold]
fn wrong_reply(key: &str, what: impl Into<String>) -> Error {
    Error::Storage(StorageError::of(StorageClass::Other, key).with_source(what.into()))
}

impl Dir for RemoteDir {
    fn open<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<Arc<dyn Blob>>> {
        Box::pin(async move {
            if let Some(s) = &self.session {
                self.replayed().await;
                s.step(path);
                let pre = lock(&s.preopened).remove(path);
                if let Some(b) = pre {
                    let blob: Arc<dyn Blob> = b;
                    return Ok(blob);
                }
            }
            let blob: Arc<dyn Blob> = self.open_remote(path).await?;
            Ok(blob)
        })
    }

    fn list<'a>(&'a self, path: &'a str, max: usize) -> BoxFut<'a, Result<Vec<Entry>>> {
        Box::pin(self.list_dir(path, max))
    }

    fn is_dir<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<bool>> {
        Box::pin(self.has_below(path))
    }
}

/// One version of an object in a store.
pub(super) struct RemoteBlob {
    pub(super) store: Arc<Inner>,
    /// The version ranged GETs ask for.
    pub(super) target: Target,
    pub(super) len: u64,
    /// The id of the object's version (`version`): its cached blocks are those of every open
    /// of this version.
    pub(super) id: u64,
    /// The fetch policy of the file's format, set once it is known.
    pub(super) profile: OnceLock<Policy>,
    /// Blocks read before the policy was set (blocks of the default size): if the format's
    /// blocks are smaller, they are cut into those.
    early: Mutex<Vec<u64>>,
    /// What its last reads were, and whether reading ahead of them pays.
    pub(super) ra: Readahead,
    /// The ranges its open awaits, while its open traces them.
    pub(super) trace: Recorder,
    /// Ends the prefetches it started when it is dropped.
    pub(super) alive: Alive,
}

/// The life of a file, for the work it starts that nobody waits for (its prefetches): dropped
/// with the file, it ends that work, whether it waits in the spawner's queue (never sent) or is
/// in the air (its request cancelled). A flight a reader joined meanwhile is the reader's too,
/// and goes on for it.
pub(super) struct Alive {
    end: AbortHandle,
    /// Ready once the file is dropped.
    gone: Shared<BoxFut<'static, ()>>,
}

impl Default for Alive {
    fn default() -> Alive {
        let (end, on) = AbortHandle::new_pair();
        let gone: BoxFut<'static, ()> = Box::pin(Abortable::new(pending::<()>(), on).map(|_| ()));
        Alive {
            end,
            gone: gone.shared(),
        }
    }
}

impl Drop for Alive {
    fn drop(&mut self) {
        self.end.abort();
    }
}

impl Alive {
    /// `work`, ended once the file is dropped: never started when the file is gone before
    /// it runs.
    pub(super) fn bound(&self, work: BoxFut<'static, ()>) -> BoxFut<'static, ()> {
        let gone = self.gone.clone();
        // the file's end first: work that waited past it never starts
        Box::pin(select(gone, work).map(|_| ()))
    }
}

/// Most blocks remembered as read before the format was known.
const MAX_EARLY: usize = 4096;

impl RemoteBlob {
    /// The fetch policy of the file's format, the table's unknown-format one until it is known.
    pub(super) fn policy(&self) -> Policy {
        self.profile
            .get()
            .copied()
            .unwrap_or_else(|| self.store.policy.unknown())
    }

    /// Sets the policy of the file's format (once, before reads; later calls are ignored).
    pub(super) fn set_policy(&self, p: Policy) {
        let old = self.blocks();
        if self.profile.set(p).is_err() {
            return;
        }
        // smaller blocks than before: the blocks the open fetched before its format was known
        // (the header, the directories) go on serving as the smaller blocks they hold
        let early = std::mem::take(&mut *lock(&self.early));
        let Blocks { id, block } = self.blocks();
        let (old_id, old_block) = (old.id, old.block);
        if block >= old_block {
            return;
        }
        let per = old_block / block;
        let step = usize::try_from(block).unwrap_or(usize::MAX);
        for b in early {
            if let Some(old) = self.store.blocks.peek(old_id, b) {
                for (k, a) in (0..old.len()).step_by(step).enumerate() {
                    let z = a.saturating_add(step).min(old.len());
                    self.store
                        .blocks
                        .insert_cut(id, b * per + wide(k), &old, a..z);
                }
            }
        }
    }

    /// Notes the blocks of `ranges`, cut as `at`, as read before the policy was set.
    /// A block is kept once: mentioning it again must not use up one of the [`MAX_EARLY`]
    /// places, or a later block is dropped and not cut when the format's size is set.
    pub(super) fn note_early(&self, at: Blocks, ranges: &[Range<u64>]) {
        let block = at.block;
        let mut early = lock(&self.early);
        for r in ranges {
            if r.start >= r.end || r.start >= self.len {
                continue;
            }
            for b in r.start / block..=(r.end.min(self.len) - 1) / block {
                if early.contains(&b) {
                    continue;
                }
                if early.len() >= MAX_EARLY {
                    return;
                }
                early.push(b);
            }
        }
    }

    /// Every block of `r`, cut as `at`, is in the block cache.
    pub(super) fn cached(&self, at: Blocks, r: &Range<u64>) -> bool {
        let Blocks { id, block } = at;
        r.start < r.end
            && self.store.blocks.enabled()
            && (r.start / block..=(r.end.min(self.len) - 1) / block)
                .all(|b| self.store.blocks.peek(id, b).is_some())
    }
}

impl Blob for RemoteBlob {
    fn len(&self) -> u64 {
        self.len
    }

    /// The object version: without one, every open gets a new id, and versions cannot be
    /// told apart.
    fn version(&self) -> Option<Version> {
        self.target.version.clone()
    }

    /// The back-end's name of the object (a binding's URL), when it gives one.
    fn place(&self) -> Option<String> {
        self.target.backend.backend().place(&self.target.key)
    }

    /// The bytes of `range` when every block holding them is cached, or every readahead chunk:
    /// a slice of the block when they are in one, no copy. Readahead notes what it answers once
    /// it has started on the file, and may start fetching ahead of it; nothing here waits.
    fn try_get(&self, range: Range<u64>) -> Option<Bytes> {
        let at = self.blocks();
        let blocks = &self.store.blocks;
        if let Some(b) = blocks.range(at.id, at.block, self.len, &range) {
            self.store.limiter.meter().asked(wide(b.len()));
            if self.ra.started()
                && let Some(a) = self.ahead_of(at)
            {
                self.note_answered(a, &range, a.chunks == at, true);
            }
            return Some(b);
        }
        // the chunks of a file that reads exact ranges, kept apart from its blocks
        if !self.ra.started() {
            return None;
        }
        let a = self.ahead_of(at).filter(|a| a.chunks != at)?;
        let b = blocks.range(a.chunks.id, a.chunks.block, self.len, &range)?;
        self.store.limiter.meter().asked(wide(b.len()));
        self.note_answered(a, &range, true, true);
        Some(b)
    }

    /// [`Blob::try_get`] of one read's batch (`read_many`). A batch answered whole from memory
    /// before readahead started on the file is noted too, as every read
    /// of tiles is: a scan's first tiles, in the block its level's tables came in, then read
    /// ahead at once (a BIF scan sent three more serial requests without it). A metadata
    /// batch (`why`), and what the file read as metadata, is only remembered
    /// ([`Self::note_answered`]): metadata reads take no part in readahead. A batch
    /// that misses is noted where it is fetched, which sends its blocks and those ahead in one
    /// request.
    fn try_get_batch(&self, ranges: &[Range<u64>], why: Access) -> Vec<Option<Bytes>> {
        let started = self.ra.started();
        let got: Vec<Option<Bytes>> = ranges.iter().map(|r| self.try_get(r.clone())).collect();
        if started || !got.iter().all(Option::is_some) {
            return got;
        }
        let Some(a) = self.ahead_of(self.blocks()) else {
            return got;
        };
        for r in ranges {
            if why == Access::Metadata {
                self.remember(r);
            } else {
                self.note_answered(a, r, a.chunks == self.blocks(), false);
            }
        }
        got
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], why: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        // a long metadata range is read exactly: a replay must not bring it in as blocks
        let longest = if why == Access::Metadata {
            META_BLOCK_BYTES
        } else {
            u64::MAX
        };
        self.trace.note(ranges, longest);
        Box::pin(self.fetch_ranges(ranges, why))
    }

    fn advise(&self, advice: Advice) {
        match advice {
            Advice::Profile(id) => self.set_policy(self.store.policy.get(id)),
            // what an open says it will need is part of its trace, as what it awaits
            Advice::WillNeed(ranges) => {
                self.trace.note(&ranges, u64::MAX);
                self.prefetch(&ranges);
            }
            Advice::Sequential => self.ra.set_sequential(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::pin,
        task::{Context, Waker},
    };

    use super::*;
    use crate::{
        core::{
            io::{ProfileId, read},
            limits::Limits,
            task::block_on,
        },
        store::{
            Session, StoreOptions,
            backend::Remote,
            mem::{Inline, MemBackend, Rig, pattern},
            state::Store,
        },
    };

    const BLOCK: u64 = 1 << 20;

    #[test]
    fn open_gives_the_size_of_small_large_and_empty_objects() {
        let rig = Rig::new();
        rig.mem.put("small", pattern(1000));
        rig.mem.put("large", pattern(3 << 20));
        rig.mem.put("empty", Vec::new());
        for (name, len) in [("small", 1000), ("large", 3 << 20), ("empty", 0)] {
            assert_eq!(rig.open(name).len(), len, "{name}");
        }
        // one request each, and a HEAD for the empty object, which has no first byte
        assert_eq!(
            (rig.mem.opens(), rig.mem.heads(), rig.mem.gets()),
            (3, 1, 0)
        );
        let f = rig.open("small");
        let got = block_on(read(&*f, 990..1000, Access::Metadata)).unwrap();
        assert_eq!(&got[..], &pattern(1000)[990..]);
        assert_eq!(rig.mem.gets(), 0, "the first block came with the open");
        // opened from a HEAD (no first byte), an object keeps its version: one id every open
        let (a, b) = (rig.open("empty"), rig.open("empty"));
        assert_eq!(a.id, b.id);
        assert!(a.version().is_some());
        let heads = rig.mem.heads();
        match block_on(rig.dir.open("missing")) {
            Err(e) => assert_eq!(e.kind(), ErrorKind::NotFound),
            Ok(_) => panic!("a missing object opened"),
        }
        assert_eq!(
            rig.mem.heads(),
            heads,
            "no HEAD for an object that is not there"
        );
        // the directory itself is no file
        assert!(matches!(
            block_on(rig.dir.open("")),
            Err(Error::NotFound { .. })
        ));
    }

    /// An object opened again, unchanged: one conditional request answered without a body,
    /// and its cached blocks serve the reads; replaced: fetched again, and its new bytes are
    /// read.
    #[test]
    fn reopening_asks_only_whether_the_object_changed() {
        let rig = Rig::new();
        rig.mem.put("f", pattern(3 << 20));
        let f = rig.open("f");
        let got = block_on(read(&*f, 100..1100, Access::Metadata)).unwrap();
        assert_eq!(&got[..], &pattern(3 << 20)[100..1100]);
        let first = f.version();
        assert!(first.is_some());
        let id = f.id;
        drop(f);
        let f = rig.open("f");
        assert_eq!((rig.mem.opens(), rig.mem.unchanged()), (2, 1));
        assert_eq!(f.version(), first, "one version, the same for every open");
        assert_eq!((f.len(), f.id), (3 << 20, id));
        let got = block_on(read(&*f, 100..1100, Access::Metadata)).unwrap();
        assert_eq!(&got[..], &pattern(3 << 20)[100..1100]);
        assert_eq!(rig.mem.gets(), 0, "the first block, still cached");
        // replaced: the new bytes
        let other: Vec<u8> = (0..3 << 20).map(|i: u32| (i % 7) as u8).collect();
        rig.mem.put("f", other.clone());
        let f = rig.open("f");
        let got = block_on(read(&*f, 100..1100, Access::Metadata)).unwrap();
        assert_eq!(&got[..], &other[100..1100]);
        assert_eq!(rig.mem.unchanged(), 1, "the new version is fetched");
        assert!(
            f.version().is_some() && f.version() != first && f.id != id,
            "a new version"
        );
        // without its first block cached, no conditional request: there is nothing to keep
        rig.store.clear();
        let opens = rig.mem.opens();
        let f = rig.open("f");
        assert_eq!((rig.mem.opens() - opens, rig.mem.unchanged()), (1, 1));
        assert!(f.try_get(0..10).is_some(), "fetched again");
    }

    /// An object without a version, or with a weak entity tag: a new id at every open,
    /// nothing kept across opens, no condition on its requests.
    #[test]
    fn objects_without_a_version_are_new_at_every_open() {
        for etag in [None, Some("W/\"1\"")] {
            let rig = Rig::new();
            rig.mem.put_tagged("f", pattern(3 << 20), etag);
            let (a, b) = (rig.open("f"), rig.open("f"));
            assert!(a.version().is_none() && b.version().is_none());
            assert_ne!(a.id, b.id);
            assert_eq!((rig.mem.opens(), rig.mem.unchanged()), (2, 0));
            // replaced meanwhile: nothing tells, the read goes on
            rig.mem.put_tagged("f", vec![9u8; 3 << 20], etag);
            let got = block_on(a.get(&[(2 << 20)..(2 << 20) + 4], Access::Tiles)).unwrap();
            assert_eq!(&got[0][..], &[9u8; 4]);
        }
    }

    /// A store that answers more than the first block, or "unchanged" to a request that named
    /// no version, is refused: nothing of its reply is kept.
    #[test]
    fn wrong_replies_to_an_open_are_refused() {
        let rig = Rig::new();
        rig.mem.put("f", pattern(3 << 20));
        rig.mem.answer_long_first(true);
        match block_on(rig.dir.open("f")) {
            Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::Other),
            other => panic!("{:?}", other.map(|b| b.len())),
        }
        rig.mem.answer_long_first(false);
        rig.mem.answer_unchanged(true);
        match block_on(rig.dir.open("f")) {
            Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::Other),
            other => panic!("{:?}", other.map(|b| b.len())),
        }
        assert_eq!(rig.store.stats().blocks, 0);
        rig.mem.answer_unchanged(false);
        assert_eq!(rig.open("f").len(), 3 << 20);
        // a short object answers all of itself: that is its first block
        rig.mem.put("s", pattern(10));
        rig.mem.answer_long_first(true);
        assert_eq!(rig.open("s").len(), 10);
    }

    fn paths(dir: &dyn Dir, path: &str, max: usize) -> Result<Vec<(String, u64, bool)>> {
        Ok(block_on(dir.list(path, max))?
            .into_iter()
            .map(|e| (e.path, e.len, e.is_dir))
            .collect())
    }

    /// A listing holds what is directly in its directory, with paths relative to the
    /// directory of the store; a directory is a prefix with some object below it.
    #[test]
    fn listings_and_directories() {
        let rig = Rig::new();
        for name in [
            "s/d/a.dcm",
            "s/d/b.dcm",
            "s/d/sub/c.dcm",
            "s/e/sub/f.dcm",
            "s/dd.dcm",
            "t",
        ] {
            rig.mem.put(name, vec![1u8; 3]);
        }
        let dir = rig.store.dir(rig.mem.clone(), "s/");
        let file = |p: &str| (p.to_string(), 3, false);
        let sub = |p: &str| (p.to_string(), 0, true);
        assert_eq!(
            paths(&*dir, "d", 10).unwrap(),
            [file("d/a.dcm"), file("d/b.dcm"), sub("d/sub")]
        );
        assert_eq!(
            paths(&*dir, "", 10).unwrap(),
            [sub("d"), file("dd.dcm"), sub("e")]
        );
        assert!(paths(&*dir, "none", 10).unwrap().is_empty());
        for (path, is) in [("d", true), ("e", true), ("e/sub", true), ("f", false)] {
            assert_eq!(block_on(dir.is_dir(path)).unwrap(), is, "{path}");
        }
        assert!(!block_on(dir.is_dir("d/a.dcm")).unwrap());
        // the files open by the same paths
        let f = block_on(dir.open("d/sub/c.dcm")).unwrap();
        assert_eq!(f.len(), 3);
        // the whole back-end
        assert_eq!(paths(&*rig.dir, "", 10).unwrap(), [sub("s"), file("t")]);
    }

    /// A listing of more entries than asked is refused, and stops one entry past the most.
    #[test]
    fn listings_stop_past_their_limit() {
        let rig = Rig::new();
        for i in 0..5 {
            rig.mem.put(&format!("t/{i}"), vec![1u8; 2]);
        }
        assert_eq!(paths(&*rig.dir, "t", 5).unwrap().len(), 5);
        match paths(&*rig.dir, "t", 4) {
            Err(Error::Corrupt(c)) => {
                assert_eq!(c.what, CorruptKind::OutOfRange);
                assert!(c.detail.contains("more than 4 entries"), "{}", c.detail);
            }
            other => panic!("{other:?}"),
        }
        assert!(paths(&*rig.dir, "t", usize::MAX).is_ok());
    }

    /// Paths that leave the directory are refused before any request; keys that would name
    /// something outside are left out of a listing.
    #[test]
    fn paths_stay_inside_the_directory() {
        let rig = Rig::new();
        rig.mem.put("s/a", vec![1u8; 3]);
        rig.mem.put("secret", vec![1u8; 3]);
        rig.mem.put("s/../secret", vec![1u8; 3]);
        rig.mem.put("s//x", vec![1u8; 3]);
        let dir = rig.store.dir(rig.mem.clone(), "s");
        for bad in [
            "../secret",
            "a/../../secret",
            "/secret",
            "a//b",
            "a\\..\\..\\secret",
            ".",
        ] {
            for r in [
                block_on(dir.open(bad)).map(|_| ()),
                block_on(dir.list(bad, 10)).map(|_| ()),
                block_on(dir.is_dir(bad)).map(|_| ()),
            ] {
                match r {
                    Err(Error::Corrupt(c)) => assert_eq!(c.what, CorruptKind::PathOutside),
                    other => panic!("{bad}: {other:?}"),
                }
            }
        }
        assert_eq!(rig.mem.requests(), 0);
        // a `\` is a character of a key: `a\b` is a file of its own
        assert!(matches!(
            block_on(dir.open("a\\b")),
            Err(Error::NotFound { .. })
        ));
        assert_eq!(
            paths(&*dir, "", 10).unwrap(),
            [("a".to_string(), 3, false)],
            "the keys with `..` and an empty segment are left out"
        );
    }

    /// A store that lists a key outside the directory asked is not believed: the listing
    /// fails, and nothing of it is handed out.
    #[test]
    fn a_listing_with_a_key_outside_its_directory_is_refused() {
        let rig = Rig::new();
        rig.mem.put("s/a", vec![1u8; 3]);
        rig.mem.put("secret", vec![1u8; 3]);
        let dir = rig.store.dir(rig.mem.clone(), "s");
        assert_eq!(paths(&*dir, "", 10).unwrap().len(), 1);
        rig.mem.list_also(Entry {
            path: "secret".to_string(),
            len: 3,
            is_dir: false,
        });
        match paths(&*dir, "", 10) {
            Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::Other),
            other => panic!("{other:?}"),
        }
        // nor does that key make an empty directory one with something below it
        match block_on(dir.is_dir("empty")) {
            Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::Other),
            other => panic!("{other:?}"),
        }
        // a key that only starts like the directory is outside it too
        let rig = Rig::new();
        rig.mem.put("s/a", vec![1u8; 3]);
        rig.mem.list_also(Entry {
            path: "s2/x".to_string(),
            len: 3,
            is_dir: false,
        });
        let dir = rig.store.dir(rig.mem.clone(), "s");
        assert!(matches!(paths(&*dir, "", 10), Err(Error::Storage(_))));
    }

    /// The HEAD of an open (an empty object) takes a request slot of its own: while it is in
    /// the air, with the only slot, the next request waits.
    #[test]
    fn the_head_of_an_open_takes_a_request_slot() {
        let opts = StoreOptions {
            max_requests: 1,
            ..StoreOptions::default()
        };
        let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
        rig.mem.put("f", pattern(1000));
        rig.mem.put("empty", Vec::new());
        rig.mem.hold_heads();
        let mut cx = Context::from_waker(Waker::noop());
        let (mut empty, mut other) = (pin!(rig.dir.open("empty")), pin!(rig.dir.open("f")));
        assert!(empty.as_mut().poll(&mut cx).is_pending());
        assert_eq!(
            (rig.mem.opens(), rig.mem.heads()),
            (1, 1),
            "the HEAD is in the air"
        );
        assert!(other.as_mut().poll(&mut cx).is_pending());
        assert_eq!(rig.mem.opens(), 1, "the next open waits for the slot");
        rig.mem.release();
        assert_eq!(block_on(empty).unwrap().len(), 0);
        assert_eq!(block_on(other).unwrap().len(), 1000);
        assert_eq!(rig.mem.most_flying(), 1);
    }

    /// Two stores share nothing: what one cached, the other fetches.
    #[test]
    fn two_stores_share_nothing() {
        let one = Rig::new();
        one.mem.put("f", pattern(3 << 20));
        let other = Store::new(StoreOptions::default(), Limits::default(), Arc::new(Inline));
        let two = Rig::on(one.mem.clone(), other.unwrap());
        let (a, b) = (one.open("f"), two.open("f"));
        assert_eq!(one.mem.unchanged(), 0, "the second store knows no version");
        let r = [BLOCK + 5..BLOCK + 50];
        block_on(a.get(&r, Access::Metadata)).unwrap();
        assert!(a.try_get(r[0].clone()).is_some());
        assert!(b.try_get(r[0].clone()).is_none());
        block_on(b.get(&r, Access::Metadata)).unwrap();
        assert_eq!(one.mem.gets(), 2);
        assert_eq!(
            (one.store.stats().requests, two.store.stats().requests),
            (2, 2)
        );
        one.store.clear();
        assert!(b.try_get(r[0].clone()).is_some(), "the other store's cache");
    }

    /// Opens, listings and HEADs take a request slot: with the only one taken they wait.
    #[test]
    fn opens_and_listings_take_a_request_slot() {
        let opts = StoreOptions {
            max_requests: 1,
            ..StoreOptions::default()
        };
        let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
        rig.mem.put("f", pattern(1000));
        rig.mem.put("empty", Vec::new());
        let held = rig.store.inner().limiter.try_slot(None).unwrap();
        let mut cx = Context::from_waker(Waker::noop());
        let (mut open, mut list, mut is_dir, mut empty) = (
            pin!(rig.dir.open("f")),
            pin!(rig.dir.list("", 10)),
            pin!(rig.dir.is_dir("f")),
            pin!(rig.dir.open("empty")),
        );
        assert!(open.as_mut().poll(&mut cx).is_pending());
        assert!(list.as_mut().poll(&mut cx).is_pending());
        assert!(is_dir.as_mut().poll(&mut cx).is_pending());
        assert!(empty.as_mut().poll(&mut cx).is_pending());
        assert_eq!(rig.mem.requests(), 0);
        drop(held);
        assert_eq!(block_on(open).unwrap().len(), 1000);
        assert_eq!(block_on(list).unwrap().len(), 2);
        assert!(!block_on(is_dir).unwrap());
        assert_eq!(block_on(empty).unwrap().len(), 0);
        assert_eq!(rig.mem.most_flying(), 1, "one slot: one request at a time");
        assert_eq!(rig.mem.heads(), 1);
    }

    /// The directories of one back-end share its request slots.
    #[test]
    fn directories_of_one_backend_share_its_slots() {
        let opts = StoreOptions {
            max_requests_per_backend: 1,
            ..StoreOptions::default()
        };
        let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
        rig.mem.put("a/f", pattern(1000));
        rig.mem.put("b/f", pattern(1000));
        let (a, b) = (
            rig.store.dir(rig.mem.clone(), "a"),
            rig.store.dir(rig.mem.clone(), "b"),
        );
        rig.mem.hold();
        let mut cx = Context::from_waker(Waker::noop());
        let (mut one, mut two) = (pin!(a.open("f")), pin!(b.open("f")));
        assert!(one.as_mut().poll(&mut cx).is_pending());
        assert!(two.as_mut().poll(&mut cx).is_pending());
        assert_eq!(
            rig.mem.flying(),
            1,
            "the second waits for the back-end's slot"
        );
        // another back-end is not held back
        let other = Arc::new(MemBackend::default());
        other.put("f", pattern(10));
        assert_eq!(
            block_on(rig.store.dir(other, "").open("f")).unwrap().len(),
            10
        );
        rig.mem.release();
        assert_eq!(block_on(one).unwrap().len(), 1000);
        assert_eq!(block_on(two).unwrap().len(), 1000);
        assert_eq!(rig.mem.most_flying(), 1);
    }

    /// Mentioning a block again, before the format is known, does not take another of the
    /// 4,096 places. A later block is still cut into the format's blocks.
    #[test]
    fn a_block_read_again_keeps_its_one_place() {
        let data = pattern(3 << 20);
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        let src = rig.blob(&f);
        let old = src.blocks();
        let cache = &rig.store.inner().blocks;
        for k in 1..3u64 {
            let a = (k * BLOCK) as usize;
            cache.insert(
                old.id,
                k,
                Bytes::copy_from_slice(&data[a..a + BLOCK as usize]),
            );
        }
        let repeats: Vec<_> = (0..8_000u64)
            .map(|i| {
                let b = (i % 2) * BLOCK;
                b..b + 1
            })
            .collect();
        src.note_early(old, &repeats);
        src.note_early(old, &[2 * BLOCK..2 * BLOCK + 1]);
        f.advise(Advice::Profile(ProfileId::NDPI));
        let id = src.block_id();
        let got = cache
            .peek(id, 8)
            .expect("block 2 was cut into 256 KiB blocks");
        let at = (2 * BLOCK) as usize;
        assert_eq!(&got[..], &data[at..at + (256 << 10)]);
        assert!(cache.peek(id, 11).is_some(), "the end of block 2");
        assert_eq!(rig.mem.gets(), 0);
    }

    /// 4,096 distinct blocks are remembered from before the format is known, and the next one
    /// is not cut. The open has already recorded block 0, so block 4095 is the last place and
    /// block 4096 is the one past it.
    #[test]
    fn blocks_read_before_the_format_is_known_stop_at_4096() {
        let rig = Rig::new();
        rig.mem.put("f", pattern(1000));
        let mut f = rig.open("f");
        {
            Arc::get_mut(&mut f).unwrap().len = 4097 * BLOCK;
        }
        let src = rig.blob(&f);
        let old = src.blocks();
        let cache = &rig.store.inner().blocks;
        cache.insert(old.id, 4095, Bytes::from(vec![7u8; BLOCK as usize]));
        cache.insert(old.id, 4096, Bytes::from(vec![8u8; BLOCK as usize]));
        let ranges: Vec<_> = (0..=4096u64).map(|k| k * BLOCK..k * BLOCK + 1).collect();
        src.note_early(old, &ranges);
        f.advise(Advice::Profile(ProfileId::NDPI));
        let id = src.block_id();
        let kept = cache
            .peek(id, 4095u64 * 4)
            .expect("block 4095 is within the 4096");
        assert!(kept.iter().all(|&b| b == 7));
        assert!(
            cache.peek(id, 4096u64 * 4).is_none(),
            "block 4096 is the one past the cap"
        );
    }

    /// A profile the table does not know reads as a file of unknown format.
    #[test]
    fn an_unknown_profile_is_the_default() {
        let rig = Rig::new();
        rig.mem.put("f", pattern(1000));
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId(999)));
        assert_eq!(f.policy(), Policy::default());
        f.advise(Advice::Sequential);
    }

    /// A slide whose two objects were traced, opened again with requests held: the replay of
    /// its trace starts and waits; the open is then given up (an `open_async` dropped).
    fn a_replay_given_up(rig: &Rig) -> (std::sync::Weak<dyn Dir>, std::sync::Weak<Session>) {
        rig.mem.put("s/a", pattern(1000));
        rig.mem.put("s/b", pattern(1000));
        let backend = Remote::Handed(rig.mem.clone());
        let (dir, s) = rig.store.traced_dir(backend.clone(), "mem://x", "s", "s");
        block_on(dir.open("a")).unwrap();
        block_on(dir.open("b")).unwrap();
        s.finish(true);
        drop((dir, s));
        let (dir, s) = rig.store.traced_dir(backend, "mem://x", "s", "s");
        assert!(s.replayed.is_some());
        rig.mem.hold();
        {
            let mut open = pin!(dir.open("a"));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(open.as_mut().poll(&mut cx).is_pending());
        }
        (Arc::downgrade(&dir), Arc::downgrade(&s))
    }

    /// An open given up while it replays a slide trace frees its directory and its session.
    #[test]
    fn a_replay_given_up_frees_its_directory_and_session() {
        let rig = Rig::new();
        let (dir, session) = a_replay_given_up(&rig);
        rig.mem.release();
        assert!(dir.upgrade().is_none(), "the directory leaks");
        assert!(session.upgrade().is_none(), "the session leaks");
    }

    /// The store, its block cache with it, goes with its last owner after such an open.
    #[test]
    fn a_replay_given_up_frees_the_store() {
        let rig = Rig::new();
        drop(a_replay_given_up(&rig));
        let store = Arc::downgrade(rig.store.inner());
        let mem = Arc::clone(&rig.mem);
        drop(rig);
        mem.release();
        assert!(store.upgrade().is_none(), "the store leaks");
    }
}
