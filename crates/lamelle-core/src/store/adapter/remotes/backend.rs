//! One bucket or host behind the store's [`Backend`] trait: ranged GETs with `If-Match`, the
//! conditional first block, HEAD and LIST, each on the engine's runtime and hedged when slow.

use std::{collections::HashSet, future::ready, ops::Range, sync::Arc};

use bytes::Bytes;
use futures_util::{future::try_join_all, stream::TryStreamExt};
use object_store::{GetOptions, ObjectStore, ObjectStoreExt, path::Path as ObjPath};

#[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
use super::attempts::Attempts;
use super::{
    errors::{store_err, wrong},
    reply::{body, check_first, check_len, check_range},
};
use crate::{
    core::{
        error::{Error, Result, StorageClass, StorageError},
        io::{BoxFut, Entry, Version, redact},
        log,
    },
    store::{
        Backend, ObjectMeta, Opened,
        adapter::hedge::Hedger,
        backend::{FillBlocks, WHOLE, whole},
        object_version,
    },
};

/// One bucket or host, its requests run on the engine's runtime: a caller of any executor
/// awaits them.
pub(super) struct ObjectBackend {
    pub(super) store: Arc<dyn ObjectStore>,
    pub(super) runtime: tokio::runtime::Handle,
    /// `scheme://bucket`, for errors.
    pub(super) name: String,
    /// Most objects a listing reads, at any depth.
    pub(super) listed: usize,
    /// The hedging of its GETs, when on.
    pub(super) hedge: Option<Arc<Hedger>>,
}

impl ObjectBackend {
    /// Runs `fut` on the runtime. After the engine dropped its runtime, the request fails.
    fn run<T: Send + 'static>(
        &self,
        key: &str,
        fut: impl Future<Output = Result<T>> + Send + 'static,
    ) -> BoxFut<'static, Result<T>> {
        let task = self.runtime.spawn(fut);
        // a request dropped unanswered (its read cancelled) stops: it does not run on past
        // the request slot the store gave it back
        let abort = AbortOnDrop(task.abort_handle());
        let location = format!("{}/{key}", self.name);
        Box::pin(async move {
            let _abort = abort;
            task.await.unwrap_or_else(|e| {
                Err(Error::Storage(
                    StorageError::of(StorageClass::Other, &location)
                        .with_source(format!("the request's task ended: {e}")),
                ))
            })
        })
    }
}

/// Aborts a request's task when its future is dropped; a finished task ignores it.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Why a key is refused: [`object_path`] has none for it.
pub(super) const NO_KEY: &str = "no object has such a key: it holds an empty, `.` or `..` part between \
                      slashes, an encoded slash or a control character";

/// The path of the object whose key is `key`, byte for byte; `None` when the clients cannot
/// name such an object (an empty, `.` or `..` part, or a control character).
pub(super) fn object_path(key: &str) -> Option<ObjPath> {
    // `parse` drops a slash at either end, which would name another object
    ObjPath::parse(key).ok().filter(|p| p.as_ref() == key)
}

/// The `If-Match` / `If-None-Match` value of a version.
fn etag(v: Option<&Version>) -> Option<String> {
    match v {
        Some(Version::Object { etag, .. }) => Some(etag.to_string()),
        _ => None,
    }
}

/// One ranged GET of `range`, conditional on `if_match`, in blocks of `block` bytes: the
/// reply must be that range, that long.
async fn get_range(
    store: &dyn ObjectStore,
    path: &ObjPath,
    location: &str,
    if_match: Option<String>,
    range: Range<u64>,
    block: usize,
) -> Result<Vec<Bytes>> {
    #[cfg_attr(
        not(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http")),
        allow(unused_mut, reason = "no client of this build counts attempts")
    )]
    let mut opts = GetOptions {
        range: Some(range.clone().into()),
        if_match,
        ..Default::default()
    };
    #[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
    opts.extensions.insert(Attempts::default());
    let got = store
        .get_opts(path, opts)
        .await
        .map_err(store_err(location))?;
    check_range(location, &range, &got.range)?;
    let want = range.end - range.start;
    let blocks = body(got, want, block).await.map_err(store_err(location))?;
    check_len(location, blocks.iter().map(Bytes::len).sum(), want)?;
    Ok(blocks)
}

/// One ranged GET of the first `first` bytes, conditional on `unless` (`If-None-Match`):
/// the bytes from 0, as many as asked or as the object holds, with its size and version.
async fn open_first(
    store: Arc<dyn ObjectStore>,
    path: ObjPath,
    location: String,
    first: u64,
    unless: Option<String>,
) -> Result<Opened> {
    log::trace!("get open {} 0 {first}", redact(&location));
    #[cfg_attr(
        not(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http")),
        allow(unused_mut, reason = "no client of this build counts attempts")
    )]
    let mut opts = GetOptions {
        range: Some((0..first).into()),
        if_none_match: unless,
        ..Default::default()
    };
    #[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
    opts.extensions.insert(Attempts::default());
    let r = match store.get_opts(&path, opts).await {
        Ok(r) => r,
        Err(object_store::Error::NotModified { .. }) => return Ok(Opened::Unchanged),
        Err(e) => return Err(store_err(&location)(e)),
    };
    let meta = ObjectMeta {
        len: r.meta.size,
        version: object_version(r.meta.e_tag.as_deref(), r.meta.size),
    };
    let want = check_first(&location, &r.range, meta.len, first)?;
    let first = body(r, want, WHOLE)
        .await
        .map(whole)
        .map_err(store_err(&location))?;
    check_len(&location, first.len(), want)?;
    log::debug!("{}: object opened, {} bytes", redact(&location), meta.len);
    Ok(Opened::Fresh { meta, first })
}

impl Backend for ObjectBackend {
    fn head<'a>(&'a self, key: &'a str) -> BoxFut<'a, Result<ObjectMeta>> {
        let location = format!("{}/{key}", self.name);
        let Some(path) = object_path(key) else {
            return Box::pin(ready(Err(Error::not_found(&location))));
        };
        let store = Arc::clone(&self.store);
        self.run(key, async move {
            let m = store.head(&path).await.map_err(store_err(&location))?;
            Ok(ObjectMeta {
                len: m.size,
                version: object_version(m.e_tag.as_deref(), m.size),
            })
        })
    }

    fn open<'a>(
        &'a self,
        key: &'a str,
        first: u64,
        unless: Option<&'a Version>,
    ) -> BoxFut<'a, Result<Opened>> {
        let location = format!("{}/{key}", self.name);
        let Some(path) = object_path(key) else {
            return Box::pin(ready(Err(Error::not_found(&location))));
        };
        let store = Arc::clone(&self.store);
        let unless = etag(unless);
        let hedge = self.hedge.clone();
        self.run(key, async move {
            let once = || {
                open_first(
                    Arc::clone(&store),
                    path.clone(),
                    location.clone(),
                    first,
                    unless.clone(),
                )
            };
            match hedge {
                Some(h) => h.run(first, once).await,
                None => once().await,
            }
        })
    }

    fn get_ranges<'a>(
        &'a self,
        key: &'a str,
        version: Option<&'a Version>,
        ranges: &'a [Range<u64>],
    ) -> BoxFut<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            // one request a range, all in flight together
            try_join_all(ranges.iter().map(|r| async move {
                self.get_blocks(key, version, r.clone(), WHOLE)
                    .await
                    .map(whole)
            }))
            .await
        })
    }

    fn list<'a>(&'a self, prefix: &'a str, max: usize) -> BoxFut<'a, Result<Vec<Entry>>> {
        let store = Arc::clone(&self.store);
        let location = format!("{}/{prefix}", self.name);
        let listed = self.listed;
        let (at, below) = if prefix.is_empty() {
            (None, String::new())
        } else {
            let Some(at) = object_path(prefix) else {
                // no object lies under a prefix no key can have
                return Box::pin(ready(Ok(Vec::new())));
            };
            (Some(at), format!("{prefix}/"))
        };
        self.run(prefix, async move {
            // streamed, and stopped once it holds `max` entries, or past
            // `listed` objects at any depth : a listing never
            // pages through a bucket, and a subdirectory of many objects is one entry. No
            // order is assumed: `ObjectStore::list` promises none (a WebDAV server answers
            // in its own)
            let mut objects = store.list(at.as_ref());
            let mut out: Vec<Entry> = Vec::new();
            // the entries of `out`: the objects of one subdirectory are one entry
            let mut entries: HashSet<(String, bool)> = HashSet::new();
            let mut seen = 0usize;
            while let Some(o) = objects.try_next().await.map_err(store_err(&location))? {
                seen += 1;
                if seen > listed {
                    return Err(wrong(
                        &location,
                        format!("a listing of more than {listed} objects"),
                    ));
                }
                let key = o.location.to_string();
                let Some(rest) = key.strip_prefix(&below) else {
                    continue;
                };
                let entry = match rest.split_once('/') {
                    Some((dir, _)) => Entry {
                        path: format!("{below}{dir}"),
                        len: 0,
                        is_dir: true,
                    },
                    None => Entry {
                        path: key.clone(),
                        len: o.size,
                        is_dir: false,
                    },
                };
                if entries.insert((entry.path.clone(), entry.is_dir)) {
                    out.push(entry);
                    // `max` entries are an answer: a caller that must know whether there
                    // are more asks for one more (`is_dir` asks for one, and stops at the
                    // first object below)
                    if out.len() >= max {
                        break;
                    }
                }
            }
            out.sort_by(|a, b| a.path.cmp(&b.path));
            out.truncate(max);
            Ok(out)
        })
    }
}

impl FillBlocks for ObjectBackend {
    fn get_blocks<'a>(
        &'a self,
        key: &'a str,
        version: Option<&'a Version>,
        range: Range<u64>,
        block: usize,
    ) -> BoxFut<'a, Result<Vec<Bytes>>> {
        let location = format!("{}/{key}", self.name);
        let Some(path) = object_path(key) else {
            return Box::pin(ready(Err(Error::not_found(&location))));
        };
        let store = Arc::clone(&self.store);
        let if_match = etag(version);
        let hedge = self.hedge.clone();
        self.run(key, async move {
            let len = range.end - range.start;
            log::trace!("get range {} {} {len}", redact(&location), range.start);
            let once = || {
                get_range(
                    store.as_ref(),
                    &path,
                    &location,
                    if_match.clone(),
                    range.clone(),
                    block,
                )
            };
            match hedge {
                Some(h) => h.run(len, once).await,
                None => once().await,
            }
        })
    }
}
