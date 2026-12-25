//! One bucket or host behind the store's [`Backend`] trait: ranged GETs with `If-Match`, the
//! conditional first block, HEAD and LIST, each on the engine's runtime and hedged when slow.

use std::{collections::HashSet, future::ready, ops::Range, sync::Arc, time::Duration};

use bytes::{Bytes, BytesMut};
use futures_util::{future::try_join_all, stream::TryStreamExt};
use object_store::{
    GetOptions, GetResult, ListResult, ObjectStore, ObjectStoreExt,
    list::{PaginatedListOptions, PaginatedListStore},
    path::Path as ObjPath,
};

#[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
use super::attempts::Attempts;
use super::{
    errors::{store_err, wrong},
    reply::{body, check_first, check_len, check_range, check_tag, fill},
};
use crate::{
    core::{
        cursor::saturating_usize,
        error::{Error, Result, StorageClass, StorageError},
        io::{BoxFut, Entry, Version, redact},
        log,
    },
    store::{
        Backend, ObjectMeta, Opened,
        adapter::{
            hedge::Hedger,
            parts::{FreeSlots, OnTheWay, parts},
        },
        backend::{FillBlocks, WHOLE, whole},
        flights::Lands,
        object_version,
    },
};

/// The time a request has to end once its readers are gone: those of a stalled store would else keep
/// the request slots from the reads that follow. 4 MiB take a tenth of it on a near store.
pub(in crate::store::adapter) const LATE: Duration = Duration::from_secs(1);

/// One bucket or host, its requests run on the engine's runtime: a caller of any executor
/// awaits them.
pub(super) struct ObjectBackend {
    pub(super) store: Arc<dyn ObjectStore>,
    /// How its service lists one level at a time, when it can.
    pub(super) pages: Option<Arc<dyn PaginatedListStore>>,
    pub(super) runtime: tokio::runtime::Handle,
    /// `scheme://bucket`, for errors.
    pub(super) name: String,
    /// Most objects a listing reads: at any depth, unless it reads one level.
    pub(super) listed: usize,
    /// The hedging of its GETs, when on.
    pub(super) hedge: Option<Arc<Hedger>>,
    /// The request slots its long GETs are cut into parts on.
    pub(super) slots: Arc<FreeSlots>,
    /// The bytes the requests of its store wait for.
    pub(super) on_the_way: Arc<OnTheWay>,
    /// The time its requests have to end once their readers are gone: [`LATE`], or a test's.
    pub(super) late: Duration,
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

    /// [`Backend::list`] of a service that lists one level at a time: a directory is one entry of
    /// its reply, however many objects it holds.
    fn list_level(
        &self,
        pages: Arc<dyn PaginatedListStore>,
        prefix: &str,
        max: usize,
    ) -> BoxFut<'static, Result<Vec<Entry>>> {
        let location = format!("{}/{prefix}", self.name);
        let listed = self.listed;
        let below = match prefix {
            "" => String::new(),
            prefix => format!("{prefix}/"),
        };
        self.run(prefix, async move {
            let mut out: Vec<Entry> = Vec::new();
            let mut entries: HashSet<(String, bool)> = HashSet::new();
            let mut seen = 0usize;
            let mut page_token = None;
            loop {
                let options = PaginatedListOptions {
                    delimiter: Some("/".into()),
                    page_token,
                    ..PaginatedListOptions::default()
                };
                let under = (!below.is_empty()).then_some(below.as_str());
                let page = pages
                    .list_paginated(under, options)
                    .await
                    .map_err(store_err(&location))?;
                let ListResult {
                    common_prefixes,
                    objects,
                    ..
                } = page.result;
                // an empty page counts: a server may send them without end
                seen += (common_prefixes.len() + objects.len()).max(1);
                let dirs = common_prefixes.iter().map(|dir| (dir, None));
                let files = objects.iter().map(|o| (&o.location, Some(o.size)));
                // a service that ignores the delimiter gives every object under the directory
                let found = dirs
                    .chain(files)
                    .filter_map(|(at, len)| entry(&below, at.as_ref(), len));
                out.extend(found.filter(|e| entries.insert((e.path.clone(), e.is_dir))));
                // more entries than a listing reads, asked for: the listing fell short, even when
                // the last page gave `max` of them
                if seen > listed && (max > listed || out.len() < max) {
                    return Err(too_long(&location, listed));
                }
                if out.len() >= max {
                    break;
                }
                page_token = page.page_token;
                if page_token.is_none() {
                    break;
                }
            }
            out.sort_by(|a, b| a.path.cmp(&b.path));
            out.truncate(max);
            Ok(out)
        })
    }
}

/// The entry right under the directory `below` (a slash at its end, or empty) that `key` is or lies
/// in: `len` is the length of an object, `None` for a directory. `None` for a key that is not under
/// it, as the object some tools write in place of the directory itself.
fn entry(below: &str, key: &str, len: Option<u64>) -> Option<Entry> {
    let name = key.strip_prefix(below).filter(|name| !name.is_empty())?;
    let (first, len) = match name.split_once('/') {
        Some((dir, _)) => (dir, None),
        None => (name, len),
    };
    Some(Entry {
        path: format!("{below}{first}"),
        len: len.unwrap_or(0),
        is_dir: len.is_none(),
    })
}

/// The error of a listing of more objects than one may read.
fn too_long(location: &str, listed: usize) -> Error {
    wrong(location, format!("a listing of more than {listed} objects"))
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

/// The object the ranged GETs of one request read, and the version they require.
struct Asked {
    store: Arc<dyn ObjectStore>,
    path: ObjPath,
    /// The place, for errors.
    location: String,
    if_match: Option<String>,
    /// Says when its readers are gone.
    lands: Option<Lands>,
}

impl Asked {
    /// The answer to one ranged GET of `range`: of that range and of the version required, its body
    /// not read yet.
    async fn answer(&self, range: &Range<u64>) -> Result<GetResult> {
        #[cfg_attr(
            not(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http")),
            allow(unused_mut, reason = "no client of this build counts attempts")
        )]
        let mut opts = GetOptions {
            range: Some(range.clone().into()),
            if_match: self.if_match.clone(),
            ..Default::default()
        };
        #[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
        opts.extensions.insert(Attempts::of(self.lands.as_ref()));
        let got = self
            .store
            .get_opts(&self.path, opts)
            .await
            .map_err(store_err(&self.location))?;
        let tag = got.meta.e_tag.as_deref();
        check_tag(&self.location, self.if_match.as_deref(), tag)?;
        check_range(&self.location, range, &got.range)?;
        Ok(got)
    }

    /// The bytes of `range` from one GET, in blocks of `block` bytes: the reply must be that
    /// range, that long.
    async fn get(&self, range: Range<u64>, block: usize) -> Result<Vec<Bytes>> {
        let want = range.end - range.start;
        let got = self.answer(&range).await?;
        let blocks = body(got, want, block)
            .await
            .map_err(store_err(&self.location))?;
        check_len(&self.location, blocks.iter().map(Bytes::len).sum(), want)?;
        Ok(blocks)
    }

    /// The bytes of `range` from one GET, added to `room`, which has the capacity for them.
    async fn get_into(&self, range: Range<u64>, room: BytesMut) -> Result<BytesMut> {
        let want = range.end - range.start;
        let got = self.answer(&range).await?;
        let filled = fill(got.into_stream(), want, room)
            .await
            .map_err(store_err(&self.location))?;
        check_len(&self.location, filled.len(), want)?;
        Ok(filled)
    }

    /// The bytes of `parts`, consecutive ranges, from one GET each, all at once, in one buffer:
    /// each is received at its place in it.
    async fn get_joined(&self, parts: Vec<Range<u64>>) -> Result<Bytes> {
        let len = |r: &Range<u64>| saturating_usize(r.end - r.start);
        let mut room = BytesMut::with_capacity(parts.iter().map(len).sum());
        let gets: Vec<_> = parts
            .into_iter()
            .map(|r| {
                let after = room.split_off(len(&r));
                self.get_into(r, std::mem::replace(&mut room, after))
            })
            .collect();
        let mut whole = BytesMut::new();
        for part in try_join_all(gets).await? {
            // neighbours in one buffer: joined, not copied
            whole.unsplit(part);
        }
        Ok(whole.freeze())
    }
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
                Some(h) => h.run(first, None, once).await,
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
                self.get_blocks(key, version, r.clone(), WHOLE, None)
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
        if let Some(pages) = &self.pages {
            return self.list_level(Arc::clone(pages), prefix, max);
        }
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
                    return Err(too_long(&location, listed));
                }
                let Some(entry) = entry(&below, o.location.as_ref(), Some(o.size)) else {
                    continue;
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
        lands: Option<&'a Lands>,
    ) -> BoxFut<'a, Result<Vec<Bytes>>> {
        let location = format!("{}/{key}", self.name);
        let Some(path) = object_path(key) else {
            return Box::pin(ready(Err(Error::not_found(&location))));
        };
        let asked = Asked {
            store: Arc::clone(&self.store),
            path,
            location,
            if_match: etag(version),
            lands: lands.cloned(),
        };
        let hedge = self.hedge.clone();
        let (slots, on_the_way) = (Arc::clone(&self.slots), Arc::clone(&self.on_the_way));
        self.run(key, async move {
            let len = range.end - range.start;
            log::trace!(
                "get range {} {} {len}",
                redact(&asked.location),
                range.start
            );
            let get = |r: Range<u64>| {
                let (asked, hedge) = (&asked, hedge.as_deref());
                async move {
                    match hedge {
                        Some(h) => {
                            h.run(r.end - r.start, asked.lands.as_ref(), || {
                                asked.get(r.clone(), block)
                            })
                            .await
                        }
                        None => asked.get(r, block).await,
                    }
                }
            };
            let cut = parts(&range, block, &on_the_way, &slots);
            let _counted = on_the_way.add(len);
            match cut {
                None => get(range).await,
                // one buffer: a hedge could not fill the place of the request it doubles
                Some((parts, _slots)) if block == WHOLE => {
                    asked.get_joined(parts).await.map(|b| vec![b])
                }
                Some((parts, _slots)) => {
                    Ok(try_join_all(parts.into_iter().map(get)).await?.concat())
                }
            }
        })
    }

    fn late(&self) -> BoxFut<'static, ()> {
        // the timer is made there: this may be called outside of the runtime
        let late = self.late;
        let sleep = self
            .runtime
            .spawn(async move { tokio::time::sleep(late).await });
        let abort = AbortOnDrop(sleep.abort_handle());
        Box::pin(async move {
            let _abort = abort;
            // the runtime gone: nothing more to wait for
            let _ = sleep.await;
        })
    }
}
