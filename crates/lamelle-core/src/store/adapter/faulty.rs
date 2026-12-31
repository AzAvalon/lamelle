//! For the tests of the store adapter: an object store in memory whose ranged GETs fail as armed,
//! and an engine whose URLs `mem://<name>/...` read it. Written out by hand: `object_store`'s trait is
//! `async_trait`, which this crate does not depend on.

use std::{
    collections::VecDeque,
    fmt,
    ops::Range,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use futures_util::{StreamExt, stream::BoxStream};
use object_store::{
    CopyOptions, GetOptions, GetResult, GetResultPayload, ListResult, MultipartUpload, ObjectMeta,
    ObjectStore, PutMultipartOptions, PutOptions, PutPayload, PutResult, Result, memory::InMemory,
    path::Path,
};

use super::remotes::LATE;
use crate::{api::Engine, core::size::ByteSize, store::StoreOptions};

/// What a faulty ranged GET does instead of answering its range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    /// An error (a 500 after the retries).
    Fail,
    /// The range announced, `n` bytes fewer in the body (a connection cut mid-body).
    Short(usize),
    /// The range announced, `n` bytes more in the body.
    Long(usize),
    /// The bytes `n` further in the object, and the range they are from (a server or proxy
    /// answering another range than the one asked, and saying so).
    Shift(u64),
    /// No answer until [`Faulty::release`].
    Hang,
    /// The answer after this long.
    Slow(Duration),
}

/// An object store in memory whose next ranged GETs fail as armed. HEADs and whole-object GETs
/// answer normally.
pub(crate) struct Faulty {
    inner: InMemory,
    /// Faults of the next ranged GETs, in order.
    armed: Mutex<VecDeque<Fault>>,
    /// The fault of every ranged GET while set (after the armed ones).
    sticky: Mutex<Option<Fault>>,
    /// Ranged GETs asked for, HEADs, GETs hanging now.
    gets: AtomicU64,
    /// GETs of any kind but HEAD: ranged or whole.
    all_gets: AtomicU64,
    heads: AtomicU64,
    lists: AtomicU64,
    hanging: AtomicU64,
    /// GETs conditional on a version (`If-None-Match`), and those answered "not modified".
    conditional: AtomicU64,
    not_modified: AtomicU64,
    released: AtomicBool,
    /// The ETag the store gives every object instead of its own (`Some(None)`: none).
    etag: Mutex<Option<Option<String>>>,
    /// The ranges asked for, in order.
    ranges: Mutex<Vec<Range<u64>>>,
    /// The end of the path whose every request is refused, and the HTTP status that says so.
    refused: Mutex<Option<(String, u16)>>,
    /// Faults go to ranged GETs of at least this many bytes only.
    min_len: AtomicU64,
    /// A GET of the same range as one that took a fault fails (a hedge, a retry).
    fail_repeats: AtomicBool,
    faulted: Mutex<Vec<Range<u64>>>,
    /// Listings come in reverse key order.
    reversed: AtomicBool,
    /// GETs (ranged or whole) being answered now, and the most at once so far.
    flying: AtomicU64,
    most_flying: AtomicU64,
}

/// A GET being answered: counted in [`Faulty::flying`] until it ends or is given up.
struct Flying<'a>(&'a Faulty);

impl Drop for Flying<'_> {
    fn drop(&mut self) {
        self.0.flying.fetch_sub(1, Ordering::SeqCst);
    }
}

impl fmt::Debug for Faulty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Faulty")
    }
}

impl fmt::Display for Faulty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Faulty")
    }
}

impl Faulty {
    pub(crate) fn new() -> Arc<Faulty> {
        Arc::new(Faulty {
            inner: InMemory::new(),
            armed: Mutex::new(VecDeque::new()),
            sticky: Mutex::new(None),
            gets: AtomicU64::new(0),
            all_gets: AtomicU64::new(0),
            heads: AtomicU64::new(0),
            lists: AtomicU64::new(0),
            hanging: AtomicU64::new(0),
            conditional: AtomicU64::new(0),
            not_modified: AtomicU64::new(0),
            released: AtomicBool::new(false),
            etag: Mutex::new(None),
            ranges: Mutex::new(Vec::new()),
            refused: Mutex::new(None),
            min_len: AtomicU64::new(0),
            fail_repeats: AtomicBool::new(false),
            faulted: Mutex::new(Vec::new()),
            reversed: AtomicBool::new(false),
            flying: AtomicU64::new(0),
            most_flying: AtomicU64::new(0),
        })
    }

    /// Stores `bytes` at `name`.
    pub(crate) fn put(&self, name: &str, bytes: Vec<u8>) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(
            self.inner
                .put_opts(&Path::from(name), bytes.into(), PutOptions::default()),
        )
        .unwrap();
    }

    /// The next `n` ranged GETs fail with `fault`.
    pub(crate) fn arm(&self, fault: Fault, n: usize) {
        self.armed
            .lock()
            .unwrap()
            .extend(std::iter::repeat_n(fault, n));
    }

    /// Every ranged GET fails with `fault` (`None`: none) once the armed ones are done.
    pub(crate) fn sticky(&self, fault: Option<Fault>) {
        *self.sticky.lock().unwrap() = fault;
    }

    /// Faults go to ranged GETs of at least `n` bytes only.
    pub(crate) fn faults_from(&self, n: u64) {
        self.min_len.store(n, Ordering::SeqCst);
    }

    /// A GET of the same range as one that took a fault fails.
    pub(crate) fn fail_repeats(&self, on: bool) {
        self.fail_repeats.store(on, Ordering::SeqCst);
    }

    /// Every request of the object whose path ends with `path` is refused with the HTTP `status`
    /// (`None`: no more).
    pub(crate) fn refuse(&self, refused: Option<(&str, u16)>) {
        *self.refused.lock().unwrap() = refused.map(|(path, status)| (path.to_string(), status));
    }

    /// No more faults.
    pub(crate) fn disarm(&self) {
        self.armed.lock().unwrap().clear();
        self.sticky(None);
    }

    /// Lets the hanging GETs answer (and the next `Hang` ones at once).
    pub(crate) fn release(&self) {
        self.released.store(true, Ordering::SeqCst);
    }

    /// Listings come in reverse key order from now on: `ObjectStore::list` promises none, and a
    /// WebDAV server answers in its own.
    pub(crate) fn list_reversed(&self) {
        self.reversed.store(true, Ordering::SeqCst);
    }

    /// Every object's ETag is `etag` (`None`: objects without one).
    pub(crate) fn set_etag(&self, etag: Option<&str>) {
        *self.etag.lock().unwrap() = Some(etag.map(String::from));
    }

    /// GETs of any kind but HEAD.
    pub(crate) fn all_gets(&self) -> u64 {
        self.all_gets.load(Ordering::SeqCst)
    }

    pub(crate) fn gets(&self) -> u64 {
        self.gets.load(Ordering::SeqCst)
    }

    /// Listings asked for.
    pub(crate) fn lists(&self) -> u64 {
        self.lists.load(Ordering::SeqCst)
    }

    pub(crate) fn heads(&self) -> u64 {
        self.heads.load(Ordering::SeqCst)
    }

    pub(crate) fn hanging(&self) -> u64 {
        self.hanging.load(Ordering::SeqCst)
    }

    pub(crate) fn conditional(&self) -> u64 {
        self.conditional.load(Ordering::SeqCst)
    }

    pub(crate) fn not_modified(&self) -> u64 {
        self.not_modified.load(Ordering::SeqCst)
    }

    /// The GETs (ranged or whole) being answered now.
    pub(crate) fn flying(&self) -> u64 {
        self.flying.load(Ordering::SeqCst)
    }

    /// The most GETs (ranged or whole) answered at once so far.
    pub(crate) fn most_flying(&self) -> u64 {
        self.most_flying.load(Ordering::SeqCst)
    }

    pub(crate) fn ranges(&self) -> Vec<Range<u64>> {
        self.ranges.lock().unwrap().clone()
    }

    fn next_fault(&self, r: &Range<u64>) -> Option<Fault> {
        if self.fail_repeats.load(Ordering::SeqCst) && self.faulted.lock().unwrap().contains(r) {
            return Some(Fault::Fail);
        }
        if r.end - r.start < self.min_len.load(Ordering::SeqCst) {
            return None;
        }
        let armed = self.armed.lock().unwrap().pop_front();
        let f = armed.or(*self.sticky.lock().unwrap());
        if f.is_some() {
            self.faulted.lock().unwrap().push(r.clone());
        }
        f
    }

    fn meta(&self, mut meta: ObjectMeta) -> ObjectMeta {
        if let Some(etag) = &*self.etag.lock().unwrap() {
            meta.e_tag.clone_from(etag);
        }
        meta
    }

    fn check_refused(&self, l: &Path) -> Result<()> {
        match &*self.refused.lock().unwrap() {
            Some((path, status)) if l.as_ref().ends_with(path) => {
                let source =
                    format!("Server returned non-2xx status code: {status} refused: ").into();
                Err(match status {
                    403 => object_store::Error::PermissionDenied {
                        path: l.to_string(),
                        source,
                    },
                    _ => object_store::Error::Generic {
                        store: "Faulty",
                        source,
                    },
                })
            }
            _ => Ok(()),
        }
    }

    async fn get(&self, l: &Path, mut o: GetOptions) -> Result<GetResult> {
        self.check_refused(l)?;
        let own_etag = self.etag.lock().unwrap().is_some();
        if own_etag {
            // the ETag given is not the inner store's: its conditions cannot be checked
            o.if_match = None;
            o.if_none_match = None;
        }
        if o.head {
            self.heads.fetch_add(1, Ordering::SeqCst);
            let mut r = self.inner.get_opts(l, o).await?;
            r.meta = self.meta(r.meta);
            return Ok(r);
        }
        self.all_gets.fetch_add(1, Ordering::SeqCst);
        let now = self.flying.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_flying.fetch_max(now, Ordering::SeqCst);
        let _flying = Flying(self);
        if o.if_none_match.is_some() {
            self.conditional.fetch_add(1, Ordering::SeqCst);
        }
        if o.range.is_none() {
            let mut r = self.inner.get_opts(l, o).await?;
            r.meta = self.meta(r.meta);
            return Ok(r);
        }
        self.gets.fetch_add(1, Ordering::SeqCst);
        let mut got = match self.inner.get_opts(l, o.clone()).await {
            Err(e @ object_store::Error::NotModified { .. }) => {
                self.not_modified.fetch_add(1, Ordering::SeqCst);
                return Err(e);
            }
            r => r?,
        };
        let fault = self.next_fault(&got.range);
        got.meta = self.meta(got.meta);
        self.ranges.lock().unwrap().push(got.range.clone());
        let range = got.range.clone();
        match fault {
            None => Ok(got),
            Some(Fault::Fail) => Err(object_store::Error::Generic {
                store: "Faulty",
                source: "injected failure".into(),
            }),
            Some(Fault::Short(n)) => {
                let b = got_bytes(&mut got).await?;
                let keep = b.len().saturating_sub(n);
                Ok(answer(got, range, b.slice(..keep)))
            }
            Some(Fault::Long(n)) => {
                let b = got_bytes(&mut got).await?;
                let mut v = b.to_vec();
                v.extend(std::iter::repeat_n(0xA5, n));
                Ok(answer(got, range, v.into()))
            }
            Some(Fault::Shift(k)) => {
                // as long as the range asked: further on, or before it at the object's end
                let shifted = if range.end + k <= got.meta.size {
                    range.start + k..range.end + k
                } else {
                    range.start.saturating_sub(k)..range.end.saturating_sub(k)
                };
                let mut o2 = o;
                o2.range = Some(shifted.into());
                let mut other = self.inner.get_opts(l, o2).await?;
                let r = other.range.clone();
                let b = got_bytes(&mut other).await?;
                Ok(answer(got, r, b))
            }
            Some(Fault::Hang) => {
                self.hanging.fetch_add(1, Ordering::SeqCst);
                while !self.released.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                self.hanging.fetch_sub(1, Ordering::SeqCst);
                Ok(got)
            }
            Some(Fault::Slow(d)) => {
                tokio::time::sleep(d).await;
                Ok(got)
            }
        }
    }
}

/// `r` as its bytes, the range and meta of `got` kept.
fn answer(got: GetResult, range: Range<u64>, data: Bytes) -> GetResult {
    GetResult {
        payload: GetResultPayload::Stream(
            futures_util::stream::once(async move { Ok(data) }).boxed(),
        ),
        range,
        ..got
    }
}

/// The body of `got`, taken out of it.
async fn got_bytes(got: &mut GetResult) -> Result<Bytes> {
    let payload = std::mem::replace(
        &mut got.payload,
        GetResultPayload::Stream(futures_util::stream::empty().boxed()),
    );
    let r = GetResult {
        payload,
        meta: got.meta.clone(),
        range: got.range.clone(),
        attributes: Default::default(),
        extensions: Default::default(),
    };
    r.bytes().await
}

type Fut<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

impl ObjectStore for Faulty {
    fn put_opts<'life0, 'life1, 'async_trait>(
        &'life0 self,
        location: &'life1 Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> Fut<'async_trait, PutResult>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        self.inner.put_opts(location, payload, opts)
    }

    fn put_multipart_opts<'life0, 'life1, 'async_trait>(
        &'life0 self,
        location: &'life1 Path,
        opts: PutMultipartOptions,
    ) -> Fut<'async_trait, Box<dyn MultipartUpload>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        self.inner.put_multipart_opts(location, opts)
    }

    fn get_opts<'life0, 'life1, 'async_trait>(
        &'life0 self,
        location: &'life1 Path,
        options: GetOptions,
    ) -> Fut<'async_trait, GetResult>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(self.get(location, options))
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, Result<Path>>,
    ) -> BoxStream<'static, Result<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.lists.fetch_add(1, Ordering::SeqCst);
        if let Some(Err(e)) = prefix.map(|prefix| self.check_refused(prefix)) {
            return futures_util::stream::once(async { Err(e) }).boxed();
        }
        let listed = self.inner.list(prefix);
        if !self.reversed.load(Ordering::SeqCst) {
            return listed;
        }
        futures_util::stream::once(async move {
            let mut all: Vec<_> = listed.collect().await;
            all.reverse();
            futures_util::stream::iter(all)
        })
        .flatten()
        .boxed()
    }

    fn list_with_delimiter<'life0, 'life1, 'async_trait>(
        &'life0 self,
        prefix: Option<&'life1 Path>,
    ) -> Fut<'async_trait, ListResult>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        self.inner.list_with_delimiter(prefix)
    }

    fn copy_opts<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        from: &'life1 Path,
        to: &'life2 Path,
        options: CopyOptions,
    ) -> Fut<'async_trait, ()>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        self.inner.copy_opts(from, to, options)
    }
}

/// An engine with the store settings `opts` (hedges off unless asked: the tests count
/// requests), whose URLs `mem://<bucket>/...` read `store`.
pub(crate) fn engine_over(bucket: &str, store: Arc<Faulty>, opts: StoreOptions) -> Engine {
    engine_over_late(bucket, store, opts, LATE)
}

/// [`engine_over`], whose requests have `late` to end once their readers are gone.
pub(crate) fn engine_over_late(
    bucket: &str,
    store: Arc<Faulty>,
    opts: StoreOptions,
    late: Duration,
) -> Engine {
    let engine = Engine::builder().threads(2).store(opts).build().unwrap();
    engine
        .remotes()
        .with_late_client(&format!("mem://{bucket}"), store, late)
        .unwrap();
    engine
}

/// [`engine_over`] without the whole-object prefetch of the disk tier: its reads fetch only the
/// bytes they ask for.
pub(crate) fn engine_over_unprefetched(
    bucket: &str,
    store: Arc<Faulty>,
    mut opts: StoreOptions,
) -> Engine {
    if let Some(disk) = &mut opts.disk_cache {
        disk.whole_object_bytes = ByteSize::ZERO;
    }
    engine_over(bucket, store, opts)
}

/// The settings of a test that counts requests: no hedges.
pub(crate) fn counted() -> StoreOptions {
    StoreOptions::default().hedge(false)
}
