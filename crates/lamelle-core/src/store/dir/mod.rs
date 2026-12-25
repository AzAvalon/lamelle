//! A directory in a store: how its objects are opened and listed.

#[cfg(test)]
mod tests;

use std::sync::{Arc, Mutex, OnceLock, atomic::AtomicU64};

use bytes::Bytes;
use futures_util::future::{FutureExt, Shared, try_join_all};

use super::{
    backend::{ObjectMeta, Opened, Remote},
    blob::{Alive, RemoteBlob},
    blocks::{block_key, block_size},
    disk::read_disk,
    limiter::Target,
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
        Blob, BoxFut, Dir, Entry, Version,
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

    /// Opens every object of the session's slide trace at once, the first time it is called, for
    /// the slide's own file `path`; later calls wait for the same replay. Failures are left to the
    /// parse, which asks again; but a timeout of `path` ends the replay and is the error of its
    /// open: a store that does not answer is not waited for twice.
    async fn replayed(&self, path: &str) {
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
            let own = path.to_string();
            let fut: BoxFut<'static, ()> = Box::pin(async move {
                let opens = steps.iter().map(|p| {
                    let (dir, own) = (&dir, &own);
                    async move {
                        match dir.open_remote(p).await {
                            Err(e) if p == own && e.timed_out() => Err(e),
                            opened => Ok(opened.ok()),
                        }
                    }
                });
                match try_join_all(opens).await {
                    Ok(opened) => {
                        let mut pre = lock(&session.preopened);
                        for (p, b) in steps.iter().zip(opened) {
                            if let Some(b) = b {
                                pre.insert(p.clone(), b);
                            }
                        }
                    }
                    Err(e) => *lock(&session.unanswered) = Some(e),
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
            let held = d.has(&(0..block.min(k.len))) == Some(true);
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
                reserved: None,
                lands: None,
            },
            len: meta.len,
            id,
            profile: OnceLock::new(),
            early: Mutex::new(vec![0]),
            ra: Readahead::default(),
            waits: AtomicU64::new(0),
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
            blob.start(blob.prefetch(&ranges));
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
    /// directory. An HTTP server that lists nothing may be one that has no listings, whose answer is
    /// that nothing is there: a refusal.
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
        if listed.is_empty() && self.name.as_ref().is_some_and(|n| n.starts_with("http")) {
            return Err(Error::Storage(
                StorageError::of(StorageClass::Client, &key)
                    .with_source("the server lists nothing"),
            ));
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
                self.replayed(path).await;
                s.step(path);
                let unanswered = lock(&s.unanswered).take();
                if let Some(e) = unanswered {
                    return Err(e);
                }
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
