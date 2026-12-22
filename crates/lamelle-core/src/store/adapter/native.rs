//! The store adapter on native targets: object_store clients built from URLs, their requests
//! run on a private tokio runtime that drops with its engine: ranged GETs with `If-Match`, the
//! conditional first block, HEAD and LIST, hedged when slow; the disk tier and the directory
//! of open traces. Readahead, flights, merging and the block cache are the store logic's.

/// Files to keep a disk cache and traces in (none in a browser).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const FILES: bool = true;

#[cfg(all(feature = "object-store", not(target_arch = "wasm32")))]
#[path = "disk/mod.rs"]
mod disk;

#[cfg(all(feature = "object-store", not(target_arch = "wasm32")))]
#[path = "hedge.rs"]
mod hedge;

#[cfg(all(feature = "object-store", not(target_arch = "wasm32")))]
#[path = "trace_files.rs"]
mod trace_files;

#[cfg(all(feature = "object-store", not(target_arch = "wasm32")))]
mod remotes {
    use std::{
        collections::{HashMap, HashSet},
        error::Error as StdError,
        future::ready,
        ops::Range,
        sync::{Arc, Mutex},
    };

    use bytes::Bytes;
    use futures_util::{
        future::try_join_all,
        stream::{Stream, TryStreamExt},
    };
    use object_store::{
        GetOptions, GetResult, GetResultPayload, ObjectStore, ObjectStoreExt, path::Path as ObjPath,
    };

    use super::{
        super::{
            noclients::{NoClients, refuse},
            url::{Url, feature_of, parent_and_name, split},
        },
        disk::{Disk, DiskOptions, OnRuntime},
        hedge::{Hedger, Latencies},
        trace_files::TraceDir,
    };
    use crate::{
        core::{
            cursor::saturating_usize,
            error::{Error, InvalidRequest, Result, StorageClass, StorageError},
            io::{BoxFut, Dir, Entry, Version, redact, redact_urls},
            limits::Limits,
            log,
            sync::lock,
            task::Spawn,
        },
        store::{
            Backend, ObjectMeta, Opened, Store, StoreOptions, StoreStats, UrlDir, object_version,
            stats::Meter,
        },
    };

    /// What a body reserves before it knows its length.
    const BODY_RESERVE: u64 = 8 << 20;

    /// The object stores of one engine: built on the first URL, then one client per
    /// `scheme://bucket-or-host`.
    pub(crate) struct Remotes {
        base: NoClients,
        opts: StoreOptions,
        live: Mutex<Option<Arc<Live>>>,
    }

    /// The runtime and the clients, once a URL was opened.
    struct Live {
        store: Store,
        opts: StoreOptions,
        /// The latencies of the store's requests, which its hedges follow.
        latencies: Arc<Latencies>,
        clients: Mutex<HashMap<String, Arc<dyn Backend>>>,
        /// The back-ends of the clients callers handed in ([`Remotes::store_dir`]), by the
        /// client's address: one back-end a client, so its opens share the block cache, the
        /// versions known and the request slots of one back-end.
        /// The client is held here, so its address is not reused while it is a key.
        callers: Mutex<HashMap<usize, Caller>>,
        /// Dropped last: the store and the clients first stop handing out requests.
        runtime: IoRuntime,
    }

    impl Remotes {
        pub(crate) fn new(limits: Limits, spawner: Arc<dyn Spawn>, opts: StoreOptions) -> Remotes {
            Remotes {
                base: NoClients::new(limits, spawner, opts.clone()),
                opts,
                live: Mutex::new(None),
            }
        }

        /// The counters of the engine's store, once it is made, with its I/O runtime's busy
        /// time.
        pub(crate) fn stats(&self) -> Option<StoreStats> {
            let mut s = self.base.stats()?;
            if let Some(live) = lock(&self.live).as_ref() {
                s.io_busy_ns = live.runtime.busy_ns();
            }
            Some(s)
        }

        /// Empties the caches of the engine's store (the clients' store is the same one); the
        /// clients and the runtime stay.
        pub(crate) fn clear(&self) {
            self.base.clear();
        }

        /// The objects under `prefix` of a back-end a binding hands in.
        pub(crate) fn backend_dir(
            &self,
            backend: Arc<dyn Backend>,
            prefix: &str,
        ) -> Result<Arc<dyn Dir>> {
            self.base.backend_dir(backend, prefix)
        }

        /// The directory of the object at `path` of a client the caller built, and its name in
        /// it. The client keeps its own settings; its requests run on the engine's runtime,
        /// hedged when the settings say so, through one back-end a client. Nothing of it is
        /// kept on disk and its opens are not traced: its name does not tell its objects from
        /// another client's across processes.
        ///
        /// # Errors
        ///
        /// `path` names no object, or the runtime cannot start.
        pub(crate) fn store_dir(
            &self,
            store: Arc<dyn ObjectStore>,
            path: &str,
        ) -> Result<(Arc<dyn Dir>, String)> {
            let key = path.trim_start_matches('/');
            let (parent, name) = parent_and_name(key);
            if name.is_empty() {
                return Err(InvalidRequest::location(path, "no object name").into());
            }
            if object_path(key).is_none() {
                return Err(InvalidRequest::location(path, NO_KEY).into());
            }
            let live = self.live()?;
            let backend = live.caller(store);
            let dir = self.base.backend_dir(backend, parent)?;
            Ok((dir, name.to_string()))
        }

        /// The directory of the object at `url`, and its name in it. The text after the bucket
        /// is the object's key as it is, whatever characters it holds; only the path of an
        /// HTTP(S) URL is percent-decoded, once, here: the keys of the store are never encoded,
        /// and the client encodes them in its requests.
        ///
        /// # Errors
        ///
        /// The scheme's feature is off, the URL is not one the client understands, no object of
        /// a client has its key, an HTTP(S) URL has a query or a fragment, or the runtime cannot
        /// start.
        pub(crate) fn dir_of(&self, url: &str) -> Result<UrlDir> {
            let u = split(url)?;
            // a scheme no client of this build reads (unknown, or its feature off) is refused
            // before the runtime starts
            if !feature_of(&u.scheme).is_some_and(built) && lock(&self.live).is_none() {
                return Err(refuse(url));
            }
            let web = matches!(u.scheme.as_str(), "http" | "https");
            if web && url.contains(['?', '#']) {
                return Err(InvalidRequest::location(
                    url,
                    "an HTTP(S) URL with a query or a fragment (a presigned URL) cannot be read",
                )
                .into());
            }
            if parent_and_name(u.key).1.is_empty() {
                return Err(InvalidRequest::location(url, "no object name").into());
            }
            let path = if !web {
                object_path(u.key)
            } else if u.key.starts_with('/') || u.key.to_ascii_lowercase().contains("%2f") {
                // an empty segment, or a slash inside a name: decoded, another object's path
                None
            } else {
                ObjPath::from_url_path(u.key).ok()
            };
            let Some(path) = path else {
                return Err(InvalidRequest::location(url, NO_KEY).into());
            };
            let key = path.as_ref();
            let (parent, name) = parent_and_name(key);
            let live = self.live()?;
            let backend = live.client(&u, url)?;
            // the open is traced: its client's name and the object's key, cut at a `?` (what
            // follows may be a signature)
            let client = redact(&format!("{}://{}", u.scheme, u.bucket)).into_owned();
            let location = key.split('?').next().unwrap_or_default();
            let (dir, session) = live.store.traced_dir(backend, &client, parent, location);
            Ok((dir, name.to_string(), Some(session)))
        }

        fn live(&self) -> Result<Arc<Live>> {
            let mut live = lock(&self.live);
            if let Some(l) = live.as_ref() {
                return Ok(Arc::clone(l));
            }
            let store = self.base.store().get()?;
            if let Some(base) = &self.opts.open_traces
                && let Some(files) = TraceDir::new(base)
            {
                store.set_trace_files(Arc::new(files));
            }
            let runtime = IoRuntime::new(self.opts.io_threads)?;
            if let Some(dc) = &self.opts.disk_cache {
                let mut o = DiskOptions::new(dc.dir.clone());
                o.max_bytes = dc.max_bytes.as_bytes();
                o.keep = dc.keep;
                store.set_disk(Arc::new(OnRuntime::new(Disk::new(o), runtime.handle())));
            }
            let l = Arc::new(Live {
                store,
                opts: self.opts.clone(),
                latencies: Arc::default(),
                clients: Mutex::new(HashMap::new()),
                callers: Mutex::new(HashMap::new()),
                runtime,
            });
            *live = Some(Arc::clone(&l));
            Ok(l)
        }
    }

    /// A caller's client and its back-end.
    struct Caller {
        client: Arc<dyn ObjectStore>,
        backend: Arc<dyn Backend>,
    }

    impl Live {
        /// The back-end of a caller's client: the one its earlier opens made while the caller
        /// still holds the client, else a new one. Clients the caller no longer holds are
        /// forgotten (their open slides keep their back-end); the others stay, past
        /// `max_clients` too, since a caller holds each.
        fn caller(&self, store: Arc<dyn ObjectStore>) -> Arc<dyn Backend> {
            let address = Arc::as_ptr(&store).cast::<()>() as usize;
            // errors name the client as it shows itself, its secrets redacted; the client's own
            // code runs outside the lock
            let shown = redact(&store.to_string()).into_owned();
            let mut callers = lock(&self.callers);
            // held by the map and by its back-end: nobody else holds the client. Dropped after
            // the lock is released.
            let gone: Vec<Caller> = callers
                .extract_if(|_, c| Arc::strong_count(&c.client) <= 2)
                .map(|(_, c)| c)
                .collect();
            let backend = match callers.get(&address) {
                Some(c) if Arc::ptr_eq(&c.client, &store) => Arc::clone(&c.backend),
                _ => {
                    let backend = self.backend(Arc::clone(&store), shown);
                    callers.insert(
                        address,
                        Caller {
                            client: store,
                            backend: Arc::clone(&backend),
                        },
                    );
                    backend
                }
            };
            drop(callers);
            drop(gone);
            backend
        }

        /// The client of `u`'s bucket or host, built on first use.
        fn client(&self, u: &Url<'_>, url: &str) -> Result<Arc<dyn Backend>> {
            let key = format!("{}://{}", u.scheme, u.bucket);
            if let Some(c) = lock(&self.clients).get(&key) {
                return Ok(Arc::clone(c));
            }
            // built without the lock: a client reads the environment and credentials files
            let store = build(&u.scheme, &key, url, &self.opts, self.store.meter())?;
            let backend = self.backend(store, redact(&key).into_owned());
            let mut clients = lock(&self.clients);
            if clients.len() >= self.opts.max_clients {
                // the clients no open slide holds go
                clients.retain(|_, c| Arc::strong_count(c) > 1);
            }
            Ok(Arc::clone(clients.entry(key).or_insert(backend)))
        }
    }

    impl Live {
        /// A back-end over the client `store`, named `name` in errors: its requests run on the
        /// engine's runtime, hedged when the settings say so.
        fn backend(&self, store: Arc<dyn ObjectStore>, name: String) -> Arc<dyn Backend> {
            let hedge = self.opts.hedge.then(|| {
                Arc::new(Hedger::new(
                    Arc::clone(&self.latencies),
                    self.store.downgrade(),
                ))
            });
            let backend: Arc<dyn Backend> = Arc::new(ObjectBackend {
                store,
                runtime: self.runtime.handle(),
                name,
                listed: self.opts.max_listed,
                hedge: hedge.clone(),
            });
            if let Some(h) = hedge {
                h.set_slots(self.store.backend_slots(&backend));
            }
            backend
        }
    }

    /// The private runtime of an engine's requests. Dropping it shuts it down without waiting:
    /// the last owner may be one of its own tasks.
    struct IoRuntime {
        rt: Option<tokio::runtime::Runtime>,
        handle: tokio::runtime::Handle,
    }

    impl IoRuntime {
        fn new(threads: usize) -> Result<IoRuntime> {
            log::debug!("object-store I/O runtime started: {threads} threads");
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(threads.max(1))
                .thread_name("lamelle-io")
                .enable_all()
                .build()
                .map_err(Error::Io)?;
            Ok(IoRuntime {
                handle: rt.handle().clone(),
                rt: Some(rt),
            })
        }

        fn handle(&self) -> tokio::runtime::Handle {
            self.handle.clone()
        }

        /// The time its threads have been busy so far (nanoseconds): tokio's own count, from
        /// waking to parking.
        fn busy_ns(&self) -> u64 {
            let m = self.handle.metrics();
            (0..m.num_workers()).fold(0u64, |n, w| {
                let busy = m.worker_total_busy_duration(w).as_nanos();
                n.saturating_add(u64::try_from(busy).unwrap_or(u64::MAX))
            })
        }
    }

    impl Drop for IoRuntime {
        fn drop(&mut self) {
            if let Some(rt) = self.rt.take() {
                rt.shutdown_background();
            }
        }
    }

    /// One bucket or host, its requests run on the engine's runtime: a caller of any executor
    /// awaits them.
    struct ObjectBackend {
        store: Arc<dyn ObjectStore>,
        runtime: tokio::runtime::Handle,
        /// `scheme://bucket`, for errors.
        name: String,
        /// Most objects a listing reads, at any depth.
        listed: usize,
        /// The hedging of its GETs, when on.
        hedge: Option<Arc<Hedger>>,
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
    const NO_KEY: &str = "no object has such a key: it holds an empty, `.` or `..` part between \
                          slashes, an encoded slash or a control character";

    /// The path of the object whose key is `key`, byte for byte; `None` when the clients cannot
    /// name such an object (an empty, `.` or `..` part, or a control character).
    fn object_path(key: &str) -> Option<ObjPath> {
        // `parse` drops a slash at either end, which would name another object
        ObjPath::parse(key).ok().filter(|p| p.as_ref() == key)
    }

    /// What precedes the status and the body of a failed reply in object_store's messages, whose
    /// type is private.
    const STATUS: &str = "Server returned non-2xx status code: ";
    /// The same, for a reply of status 200 whose body is an error (S3).
    const ERROR_REPLY: &str = "Server returned error response: ";

    /// The most characters of a server's own message that an error shows.
    const TOLD: usize = 300;
    /// The most characters of a client's message that an error shows.
    const TEXT: usize = 2_000;

    /// The message of a client's error and of its causes, redacted, without the bodies of the
    /// server's replies ([`said`]). Never the error itself: its text holds the URL of the
    /// request, with its credentials and its query.
    fn redacted(e: &dyn StdError) -> String {
        let text = full_text(e);
        let shown = if let Some((before, reply)) = text.split_once(STATUS) {
            let (status, body) = reply.split_once(": ").unwrap_or((reply, ""));
            format!("{before}{STATUS}{status}{}", said(body))
        } else if let Some((before, body)) = text.split_once(ERROR_REPLY) {
            format!("{before}{ERROR_REPLY}{}", said(body))
        } else {
            text
        };
        redact_urls(&shown).chars().take(TEXT).collect()
    }

    /// The code and the message of a server's error reply, in S3's and Azure's XML or in
    /// Google's JSON. Nothing else of the body is shown: S3 answers a wrong signature with the
    /// signed request, whose headers hold the session token, and any server may send back what
    /// it was asked.
    fn said(body: &str) -> String {
        let between = |open: &str, close: &str| {
            let (_, rest) = body.split_once(open)?;
            let (text, _) = rest.split_once(close)?;
            Some(text.trim().chars().take(TOLD).collect::<String>())
        };
        let code = between("<Code>", "</Code>");
        let message =
            between("<Message>", "</Message>").or_else(|| between("\"message\": \"", "\""));
        [code, message]
            .into_iter()
            .flatten()
            .fold(String::new(), |out, part| format!("{out}: {part}"))
    }

    /// The message of an error and of its causes.
    fn full_text(e: &dyn StdError) -> String {
        let mut text = e.to_string();
        let mut cause = e.source();
        while let Some(c) = cause {
            let c_text = c.to_string();
            // most errors already quote their cause
            if !text.contains(&c_text) {
                text.push_str(": ");
                text.push_str(&c_text);
            }
            cause = c.source();
        }
        text
    }

    /// The class of a request that failed without an answer, when `e` or one of its causes is
    /// the HTTP client's error: sent again, it may be answered.
    #[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
    fn unanswered(e: &(dyn StdError + 'static)) -> Option<StorageClass> {
        use object_store::client::{HttpError, HttpErrorKind};
        let mut cause = Some(e);
        while let Some(c) = cause {
            if let Some(http) = c.downcast_ref::<HttpError>() {
                return match http.kind() {
                    HttpErrorKind::Timeout => Some(StorageClass::Timeout),
                    HttpErrorKind::Connect
                    | HttpErrorKind::Request
                    | HttpErrorKind::Interrupted => Some(StorageClass::Server),
                    _ => None,
                };
            }
            cause = c.source();
        }
        None
    }

    /// Without the clients of this library's features there is no HTTP error to look for.
    #[cfg(not(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http")))]
    fn unanswered(_: &(dyn StdError + 'static)) -> Option<StorageClass> {
        None
    }

    /// The errors S3 and its token service answer with status 400 when the credentials are at
    /// fault: a session token that expired or is not valid.
    const BAD_TOKEN: [&str; 5] = [
        "ExpiredToken",
        "InvalidToken",
        "InvalidIdentityToken",
        "RequestExpired",
        "TokenRefreshRequired",
    ];

    /// The class of a failed request by the status of its reply. The status is read in the
    /// message: object_store's error does not give it.
    fn class_of(e: &object_store::Error) -> StorageClass {
        if let Some(class) = unanswered(e) {
            return class;
        }
        let text = full_text(e);
        if text.contains(ERROR_REPLY) {
            return StorageClass::Server;
        }
        let status = text
            .split_once(STATUS)
            .and_then(|(_, reply)| reply.get(..3)?.parse::<u16>().ok());
        match status {
            Some(400) if BAD_TOKEN.iter().any(|t| text.contains(t)) => StorageClass::Denied,
            Some(401 | 403) => StorageClass::Denied,
            Some(412) => StorageClass::Changed,
            Some(408 | 429 | 500..=599) => StorageClass::Server,
            Some(400..=499) => StorageClass::Client,
            _ => StorageClass::Other,
        }
    }

    /// The library's error for a failed request on `location`.
    fn store_err(location: &str) -> impl Fn(object_store::Error) -> Error + '_ {
        move |e| {
            let class = match &e {
                object_store::Error::NotFound { .. } => return Error::not_found(location),
                object_store::Error::Precondition { .. } => StorageClass::Changed,
                object_store::Error::PermissionDenied { .. }
                | object_store::Error::Unauthenticated { .. } => StorageClass::Denied,
                e => class_of(e),
            };
            Error::Storage(StorageError::of(class, location).with_source(redacted(&e)))
        }
    }

    /// A reply that is not what was asked.
    fn wrong(location: &str, what: String) -> Error {
        Error::Storage(StorageError::of(StorageClass::ShortRead, location).with_source(what))
    }

    /// The `If-Match` / `If-None-Match` value of a version.
    fn etag(v: Option<&Version>) -> Option<String> {
        match v {
            Some(Version::Object { etag, .. }) => Some(etag.to_string()),
            _ => None,
        }
    }

    /// The body of a GET, at most `max` bytes: a longer one fails as soon as its chunks pass
    /// `max`.
    async fn body(r: GetResult, max: u64) -> object_store::Result<Bytes> {
        if !matches!(r.payload, GetResultPayload::Stream(_)) {
            // a local file (the file system store): read for its range only
            return r.bytes().await;
        }
        collect(r.into_stream(), max).await
    }

    /// The chunks of `s` joined, an error past `max` bytes; a single chunk is not copied.
    async fn collect(
        mut s: impl Stream<Item = object_store::Result<Bytes>> + Unpin,
        max: u64,
    ) -> object_store::Result<Bytes> {
        let too_long = || object_store::Error::Generic {
            store: "lamelle",
            source: format!("a body longer than {max} bytes").into(),
        };
        let Some(first) = s.try_next().await? else {
            return Ok(Bytes::new());
        };
        if first.len() as u64 > max {
            return Err(too_long());
        }
        let Some(second) = s.try_next().await? else {
            return Ok(first);
        };
        let mut v = Vec::with_capacity(saturating_usize(max.min(BODY_RESERVE)));
        let mut next = Some(second);
        v.extend_from_slice(&first);
        while let Some(c) = next {
            if (v.len() + c.len()) as u64 > max {
                return Err(too_long());
            }
            v.extend_from_slice(&c);
            next = s.try_next().await?;
        }
        Ok(v.into())
    }

    /// One ranged GET of `range`, conditional on `if_match`: the reply must be that range,
    /// that long.
    async fn get_range(
        store: Arc<dyn ObjectStore>,
        path: ObjPath,
        location: String,
        if_match: Option<String>,
        range: Range<u64>,
    ) -> Result<Bytes> {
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
        opts.extensions.insert(counted::Attempts::default());
        let got = store
            .get_opts(&path, opts)
            .await
            .map_err(store_err(&location))?;
        check_range(&location, &range, &got.range)?;
        let want = range.end - range.start;
        let b = body(got, want).await.map_err(store_err(&location))?;
        check_len(&location, b.len(), want)?;
        Ok(b)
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
        opts.extensions.insert(counted::Attempts::default());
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
        let first = body(r, want).await.map_err(store_err(&location))?;
        check_len(&location, first.len(), want)?;
        log::debug!("{}: object opened, {} bytes", redact(&location), meta.len);
        Ok(Opened::Fresh { meta, first })
    }

    /// The range a server answered must be the one asked: another one is never cached nor
    /// sliced (object_store's HTTP clients check it; a store of another kind may not).
    fn check_range(location: &str, asked: &Range<u64>, answered: &Range<u64>) -> Result<()> {
        if answered != asked {
            return Err(wrong(
                location,
                format!("bytes {answered:?} for a request of {asked:?}"),
            ));
        }
        Ok(())
    }

    /// A body must be exactly as long as its range.
    fn check_len(location: &str, got: usize, want: u64) -> Result<()> {
        if got as u64 != want {
            return Err(wrong(
                location,
                format!("{got} bytes for a range of {want}"),
            ));
        }
        Ok(())
    }

    /// The bytes of the first block to take from an answer: from byte 0, as many as asked or
    /// as the object holds, never fewer.
    fn check_first(location: &str, answered: &Range<u64>, len: u64, first: u64) -> Result<u64> {
        if answered.start != 0 {
            return Err(wrong(
                location,
                format!("bytes {answered:?} for the first block"),
            ));
        }
        let want = (answered.end - answered.start).min(first);
        if want != first.min(len) {
            return Err(wrong(
                location,
                format!("bytes {answered:?} of {len} for the first {first}"),
            ));
        }
        Ok(want)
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
            let location = format!("{}/{key}", self.name);
            let Some(path) = object_path(key) else {
                return Box::pin(ready(Err(Error::not_found(&location))));
            };
            let store = Arc::clone(&self.store);
            let if_match = etag(version);
            let ranges = ranges.to_vec();
            let hedge = self.hedge.clone();
            self.run(key, async move {
                // one request a range, all in flight together
                try_join_all(ranges.into_iter().map(|r| {
                    let len = r.end - r.start;
                    log::trace!("get range {} {} {len}", redact(&location), r.start);
                    let once = {
                        let (store, path, location, if_match) =
                            (&store, &path, &location, &if_match);
                        move || {
                            get_range(
                                Arc::clone(store),
                                path.clone(),
                                location.clone(),
                                if_match.clone(),
                                r.clone(),
                            )
                        }
                    };
                    let hedge = hedge.as_deref();
                    async move {
                        match hedge {
                            Some(h) => h.run(len, once).await,
                            None => once().await,
                        }
                    }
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

    /// Whether this build has the client of `feature` (one of [`feature_of`]'s answers).
    fn built(feature: &str) -> bool {
        (feature == "s3" && cfg!(feature = "s3"))
            || (feature == "gcs" && cfg!(feature = "gcs"))
            || (feature == "azure" && cfg!(feature = "azure"))
            || (feature == "http" && cfg!(feature = "http"))
    }

    /// The retries of the clients built here (`StoreOptions::max_retries`, `retry_timeout`).
    #[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
    fn retry(opts: &StoreOptions) -> object_store::RetryConfig {
        object_store::RetryConfig {
            backoff: object_store::BackoffConfig::default(),
            max_retries: opts.max_retries,
            retry_timeout: opts.retry_timeout,
        }
    }

    /// The HTTP attempts of the clients built here, on the store's meter: retries (an attempt
    /// after a failure, of a GET carrying its [`Attempts`](counted::Attempts)), throttling,
    /// server errors and attempts without an answer, the credential requests included.
    #[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
    pub(super) mod counted {
        use std::{
            fmt,
            pin::Pin,
            sync::{
                Arc,
                atomic::{AtomicU32, Ordering},
            },
        };

        use bytes::Bytes;
        use futures_util::TryStreamExt;
        use object_store::client::{
            ClientOptions, HttpClient, HttpConnector, HttpError, HttpErrorKind, HttpRequest,
            HttpResponse, HttpResponseBody, HttpService, ReqwestConnector,
        };

        use crate::store::stats::Meter;

        /// The most bytes read of the body of a failed reply: object_store keeps it whole, and
        /// the errors show its code and message only.
        const ERROR_BODY: usize = 64 << 10;
        /// The most bytes of a reply that is not an object's: a listing or credentials.
        /// object_store reads those whole. A page of a listing holds 1,000 objects; a WebDAV
        /// server lists everything in one reply, of about 1 KiB an object.
        const OTHER_BODY: usize = 64 << 20;

        /// The attempts of one GET so far, in its request's extensions, which object_store
        /// copies into every attempt: the second and later are retries.
        #[derive(Clone, Default)]
        pub(crate) struct Attempts(Arc<AtomicU32>);

        /// A connector whose clients count their attempts on `meter`.
        pub(crate) struct Counted {
            inner: Arc<dyn HttpConnector>,
            meter: Arc<Meter>,
        }

        impl Counted {
            /// reqwest's clients (object_store's), counted.
            pub(crate) fn new(meter: Arc<Meter>) -> Counted {
                Counted::over(Arc::new(ReqwestConnector::default()), meter)
            }

            /// `inner`'s clients, counted.
            pub(crate) fn over(inner: Arc<dyn HttpConnector>, meter: Arc<Meter>) -> Counted {
                Counted { inner, meter }
            }
        }

        impl fmt::Debug for Counted {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct("Counted")
                    .field("inner", &self.inner)
                    .finish_non_exhaustive()
            }
        }

        impl HttpConnector for Counted {
            fn connect(&self, options: &ClientOptions) -> object_store::Result<HttpClient> {
                let inner = self.inner.connect(options)?;
                Ok(HttpClient::new(Service {
                    inner,
                    meter: Arc::clone(&self.meter),
                }))
            }
        }

        /// The first bytes of `body`, more than `max` when it goes on past them; the rest is
        /// not read.
        async fn start_of(body: HttpResponseBody, max: usize) -> Result<Vec<u8>, HttpError> {
            let mut chunks = body.bytes_stream();
            let mut read = Vec::new();
            while read.len() <= max
                && let Some(chunk) = chunks.try_next().await?
            {
                read.extend_from_slice(&chunk);
            }
            Ok(read)
        }

        /// The reply with a body of a bounded length. The body of a failed one is cut (and is
        /// text: object_store loses the status of a reply whose body is not). A whole one longer
        /// than its limit is an error. The bytes of an object are left as they are: they are
        /// counted where they are read.
        async fn bounded(reply: HttpResponse, is_object: bool) -> Result<HttpResponse, HttpError> {
            if reply.status().is_success() && is_object {
                return Ok(reply);
            }
            let (parts, body) = reply.into_parts();
            let body = if parts.status.is_success() {
                let read = start_of(body, OTHER_BODY).await?;
                if read.len() > OTHER_BODY {
                    let long = format!("a reply longer than {OTHER_BODY} bytes");
                    return Err(HttpError::new(
                        HttpErrorKind::Decode,
                        std::io::Error::other(long),
                    ));
                }
                HttpResponseBody::from(read)
            } else {
                let mut read = start_of(body, ERROR_BODY).await?;
                read.truncate(ERROR_BODY);
                HttpResponseBody::from(Bytes::from(String::from_utf8_lossy(&read).into_owned()))
            };
            Ok(HttpResponse::from_parts(parts, body))
        }

        /// A client whose attempts are counted.
        struct Service {
            inner: HttpClient,
            meter: Arc<Meter>,
        }

        impl fmt::Debug for Service {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_struct("Service")
                    .field("inner", &self.inner)
                    .finish_non_exhaustive()
            }
        }

        /// Written out by hand: object_store's trait is `async_trait`, which this crate does
        /// not depend on.
        impl HttpService for Service {
            fn call<'life0, 'async_trait>(
                &'life0 self,
                req: HttpRequest,
            ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, HttpError>> + Send + 'async_trait>>
            where
                'life0: 'async_trait,
                Self: 'async_trait,
            {
                Box::pin(async move {
                    let attempts = req.extensions().get::<Attempts>();
                    let is_object = attempts.is_some();
                    if attempts.is_some_and(|a| a.0.fetch_add(1, Ordering::Relaxed) > 0) {
                        self.meter.retried();
                    }
                    let got = self.inner.execute(req).await;
                    match &got {
                        Ok(r) => self.meter.answered(r.status().as_u16()),
                        Err(_) => self.meter.transport_error(),
                    }
                    match got {
                        Ok(reply) => bounded(reply, is_object).await,
                        Err(e) => Err(e),
                    }
                })
            }
        }
    }

    /// The request deadline as a client option, set key by key: the options the environment
    /// gave stay.
    #[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
    fn timeout(opts: &StoreOptions) -> (object_store::ClientConfigKey, String) {
        (
            object_store::ClientConfigKey::Timeout,
            format!("{}ms", opts.request_timeout.as_millis()),
        )
    }

    /// A client for `key` (`scheme://bucket`), when the scheme's feature is enabled. Its
    /// requests time out and are retried as `opts` says, their attempts counted on `meter`.
    #[cfg_attr(
        not(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http")),
        allow(unused_variables, unreachable_code)
    )]
    fn build(
        scheme: &str,
        key: &str,
        url: &str,
        opts: &StoreOptions,
        meter: &Arc<Meter>,
    ) -> Result<Arc<dyn ObjectStore>> {
        let err = |e: object_store::Error| -> Error {
            // the builder's message may quote the URL, or the endpoint of the environment, with
            // its credentials: none of it when they could be cut wrongly (a space in a password)
            let reason = e.to_string();
            let shown = if reason.contains(url) || reason.contains('@') {
                "invalid URL".to_string()
            } else {
                redact_urls(&reason)
            };
            InvalidRequest::location(url, shown).into()
        };
        let store: Arc<dyn ObjectStore> = match scheme {
            #[cfg(feature = "s3")]
            "s3" | "s3a" => {
                use object_store::aws::{AmazonS3Builder, AmazonS3ConfigKey};
                let (k, v) = timeout(opts);
                Arc::new(
                    AmazonS3Builder::from_env()
                        .with_url(key)
                        .with_config(AmazonS3ConfigKey::Client(k), v)
                        .with_retry(retry(opts))
                        .with_http_connector(counted::Counted::new(Arc::clone(meter)))
                        .build()
                        .map_err(err)?,
                )
            }
            #[cfg(feature = "gcs")]
            "gs" => {
                use object_store::gcp::{GoogleCloudStorageBuilder, GoogleConfigKey};
                let (k, v) = timeout(opts);
                Arc::new(
                    GoogleCloudStorageBuilder::from_env()
                        .with_url(key)
                        .with_config(GoogleConfigKey::Client(k), v)
                        .with_retry(retry(opts))
                        .with_http_connector(counted::Counted::new(Arc::clone(meter)))
                        .build()
                        .map_err(err)?,
                )
            }
            #[cfg(feature = "azure")]
            "az" | "abfs" | "abfss" => {
                use object_store::azure::{AzureConfigKey, MicrosoftAzureBuilder};
                let (k, v) = timeout(opts);
                Arc::new(
                    MicrosoftAzureBuilder::from_env()
                        .with_url(key)
                        .with_config(AzureConfigKey::Client(k), v)
                        .with_retry(retry(opts))
                        .with_http_connector(counted::Counted::new(Arc::clone(meter)))
                        .build()
                        .map_err(err)?,
                )
            }
            #[cfg(feature = "http")]
            "http" | "https" => {
                let (k, v) = timeout(opts);
                // the URL is the endpoint; a URL that says `http://` asks for plain HTTP,
                // which the client refuses unless allowed
                Arc::new(
                    object_store::http::HttpBuilder::new()
                        .with_url(key)
                        .with_config(k, v)
                        .with_config(
                            object_store::ClientConfigKey::AllowHttp,
                            (scheme == "http").to_string(),
                        )
                        .with_retry(retry(opts))
                        .with_http_connector(counted::Counted::new(Arc::clone(meter)))
                        .build()
                        .map_err(err)?,
                )
            }
            _ => return Err(refuse(url)),
        };
        Ok(store)
    }

    impl Remotes {
        /// Uses `store` for the URLs of `key` (`scheme://bucket`), for the tests.
        #[cfg(test)]
        pub(crate) fn with_client(&self, key: &str, store: Arc<dyn ObjectStore>) -> Result<()> {
            let live = self.live()?;
            let backend = live.backend(store, key.to_string());
            lock(&live.clients).insert(key.to_string(), backend);
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use std::{
            ops::Range,
            pin::Pin,
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
            task::{Context, Waker},
            time::{Duration, Instant},
        };

        use bytes::Bytes;
        use futures_util::stream::BoxStream;
        use object_store::{
            CopyOptions, GetOptions, GetRange, GetResult, ListResult, MultipartUpload, ObjectMeta,
            ObjectStore, ObjectStoreExt, PutMultipartOptions, PutOptions, PutPayload, PutResult,
            memory::InMemory, path::Path as ObjPath,
        };

        use super::{IoRuntime, ObjectBackend};
        use crate::{
            core::{
                error::{Error, InvalidRequest, Result, StorageClass},
                io::{Entry, Version},
                sync::lock,
                task::block_on,
            },
            store::{Backend, Opened},
        };

        /// Objects a listing reads at most, by default.
        const LISTED_OBJECTS: usize = 10_000;

        fn pattern(n: usize) -> Vec<u8> {
            (0..n).map(|i| (i * 7 % 251) as u8).collect()
        }

        /// A back-end over a store in memory holding `a/x.bin` (1000 bytes) and `a/d/y.bin`.
        fn backend(rt: &IoRuntime) -> (ObjectBackend, Arc<InMemory>) {
            let mem = Arc::new(InMemory::new());
            let put = |p: &str, b: Vec<u8>| {
                let m = Arc::clone(&mem);
                let p = ObjPath::from(p);
                rt.handle
                    .block_on(async move { m.put(&p, b.into()).await.unwrap() });
            };
            put("a/x.bin", pattern(1000));
            put("a/d/y.bin", vec![1, 2, 3]);
            let store: Arc<dyn ObjectStore> = mem.clone();
            (
                ObjectBackend {
                    store,
                    runtime: rt.handle(),
                    name: "mem://b".into(),
                    listed: LISTED_OBJECTS,
                    hedge: None,
                },
                mem,
            )
        }

        /// Size and version from a HEAD; the first block, or all of a shorter object; an
        /// unchanged object answers without a body when asked with its version.
        #[test]
        fn heads_and_opens() {
            let rt = IoRuntime::new(4).unwrap();
            let (b, _) = backend(&rt);
            let head = block_on(b.head("a/x.bin")).unwrap();
            assert_eq!(head.len, 1000);
            let v = head.version.clone().expect("a strong entity tag");
            match block_on(b.open("a/x.bin", 256, None)).unwrap() {
                Opened::Fresh { meta, first } => {
                    assert_eq!(meta, head);
                    assert_eq!(first.as_ref(), &pattern(1000)[..256]);
                }
                Opened::Unchanged => panic!("fresh"),
            }
            match block_on(b.open("a/x.bin", 4096, None)).unwrap() {
                Opened::Fresh { first, .. } => assert_eq!(first.len(), 1000),
                Opened::Unchanged => panic!("fresh"),
            }
            assert_eq!(
                block_on(b.open("a/x.bin", 256, Some(&v))).unwrap(),
                Opened::Unchanged
            );
            let other = Version::Object {
                etag: "\"other\"".into(),
                len: 1000,
            };
            assert!(matches!(
                block_on(b.open("a/x.bin", 256, Some(&other))).unwrap(),
                Opened::Fresh { .. }
            ));
            assert!(matches!(
                block_on(b.head("a/none")),
                Err(Error::NotFound { .. })
            ));
        }

        /// Ranges in the order asked; a replaced object fails with `Changed`, never mixing two
        /// versions; a range past the end fails.
        #[test]
        fn ranges_hold_to_their_version() {
            let rt = IoRuntime::new(4).unwrap();
            let (b, mem) = backend(&rt);
            let v = block_on(b.head("a/x.bin")).unwrap().version;
            let ranges: Vec<Range<u64>> = vec![900..1000, 0..10, 500..501];
            let got = block_on(b.get_ranges("a/x.bin", v.as_ref(), &ranges)).unwrap();
            let p = pattern(1000);
            for (r, g) in ranges.iter().zip(&got) {
                assert_eq!(g.as_ref(), &p[r.start as usize..r.end as usize]);
            }
            rt.handle.block_on(async {
                mem.put(
                    &ObjPath::from("a/x.bin"),
                    Bytes::from(vec![0u8; 1000]).into(),
                )
                .await
                .unwrap()
            });
            match block_on(b.get_ranges("a/x.bin", v.as_ref(), &[0..10])) {
                Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::Changed),
                other => panic!("{other:?}"),
            }
            assert!(block_on(b.get_ranges("a/x.bin", None, &[990..1010])).is_err());
        }

        /// Objects and directories directly under a prefix, sorted, at most `max`.
        #[test]
        fn listings() {
            let rt = IoRuntime::new(4).unwrap();
            let (b, _) = backend(&rt);
            let got = block_on(b.list("a", 10)).unwrap();
            assert_eq!(
                got,
                [
                    Entry {
                        path: "a/d".into(),
                        len: 0,
                        is_dir: true
                    },
                    Entry {
                        path: "a/x.bin".into(),
                        len: 1000,
                        is_dir: false
                    }
                ]
            );
            assert_eq!(block_on(b.list("a", 1)).unwrap().len(), 1);
        }

        /// Replies that are not what was asked are refused: another range, a body of another
        /// length, a first block that does not start at 0 or stops short of what the object
        /// holds.
        #[test]
        fn wrong_replies_are_refused() {
            use super::{check_first, check_len, check_range};
            assert!(check_range("x", &(10..20), &(10..20)).is_ok());
            assert!(check_range("x", &(10..20), &(11..21)).is_err());
            assert!(check_range("x", &(10..20), &(10..19)).is_err());
            assert!(check_len("x", 10, 10).is_ok());
            assert!(check_len("x", 9, 10).is_err());
            assert!(check_len("x", 11, 10).is_err());
            assert_eq!(check_first("x", &(0..256), 1000, 256).unwrap(), 256);
            // a small object: all of it
            assert_eq!(check_first("x", &(0..100), 100, 256).unwrap(), 100);
            assert!(check_first("x", &(1..257), 1000, 256).is_err());
            assert!(check_first("x", &(0..100), 1000, 256).is_err());
        }

        /// A body stops as soon as it passes its length, in one chunk or several.
        #[test]
        fn long_bodies_are_cut() {
            use futures_util::stream;

            use super::collect;
            let chunks = |c: &[&'static [u8]]| {
                stream::iter(
                    c.iter()
                        .map(|b| Ok::<_, object_store::Error>(Bytes::from_static(b)))
                        .collect::<Vec<_>>(),
                )
            };
            let exact = block_on(collect(chunks(&[b"abc", b"de"]), 5)).unwrap();
            assert_eq!(exact.as_ref(), b"abcde");
            assert!(block_on(collect(chunks(&[b"abc", b"def"]), 5)).is_err());
            assert!(block_on(collect(chunks(&[b"abcdef"]), 5)).is_err());
            assert_eq!(block_on(collect(chunks(&[]), 5)).unwrap().len(), 0);
        }

        /// Bodies of chunks are collected up to their length, an error past it.
        #[rstest::rstest]
        #[case::exact(3, 1000, 3000, Some(3000))]
        #[case::one_chunk_at_the_limit(1, 1000, 1000, Some(1000))]
        #[case::one_chunk_one_over(1, 1000, 999, None)]
        #[case::four_chunks_one_over(4, 1000, 3000, None)]
        #[case::two_chunks_one_byte_over(2, 1000, 1999, None)]
        #[case::no_chunk(0, 1000, 0, Some(0))]
        #[case::no_chunk_no_limit(0, 1000, u64::MAX, Some(0))]
        #[case::empty_chunks_limit_zero(3, 0, 0, Some(0))]
        #[case::one_byte_chunks(5, 1, 5, Some(5))]
        #[case::unbounded(3, 1000, u64::MAX, Some(3000))]
        fn bodies_are_collected_up_to_their_length(
            #[case] chunks: usize,
            #[case] size: usize,
            #[case] max: u64,
            #[case] len: Option<usize>,
        ) {
            use super::collect;
            let s = futures_util::stream::iter(
                (0..chunks).map(move |i| Ok(Bytes::from(vec![i as u8; size]))),
            );
            let got = block_on(collect(s, max));
            match len {
                Some(n) => {
                    let b = got.unwrap();
                    assert_eq!(b.len(), n);
                    for (i, c) in b.chunks(size.max(1)).enumerate() {
                        assert!(c.iter().all(|&x| x == i as u8), "chunk {i}");
                    }
                }
                None => {
                    let e = got.unwrap_err().to_string();
                    assert!(
                        e.contains(&format!("a body longer than {max} bytes")),
                        "{e}"
                    );
                }
            }
        }

        #[test]
        fn endless_bodies_are_cut() {
            use super::collect;
            let endless = futures_util::stream::repeat_with(|| Ok(Bytes::from(vec![0; 1 << 16])));
            assert!(block_on(collect(endless, 1 << 20)).is_err());
        }

        /// A failure in the middle of a body is the body's error, not a short body.
        #[test]
        fn a_failed_chunk_fails_the_body() {
            use super::collect;
            let s = futures_util::stream::iter([
                Ok(Bytes::from_static(b"abc")),
                Err(object_store::Error::Generic {
                    store: "test",
                    source: "cut".into(),
                }),
                Ok(Bytes::from_static(b"def")),
            ]);
            let e = block_on(collect(s, 100)).unwrap_err().to_string();
            assert!(e.contains("cut"), "{e}");
            let first =
                futures_util::stream::iter([Err::<Bytes, _>(object_store::Error::Generic {
                    store: "test",
                    source: "at once".into(),
                })]);
            assert!(block_on(collect(first, 100)).is_err());
        }

        /// A single chunk is handed on as it is, not copied.
        #[test]
        fn a_single_chunk_is_not_copied() {
            use super::collect;
            let chunk = Bytes::from(vec![3u8; 4096]);
            let ptr = chunk.as_ptr();
            let got = block_on(collect(futures_util::stream::iter([Ok(chunk)]), 4096)).unwrap();
            assert_eq!(got.as_ptr(), ptr);
        }

        /// A store's errors: a missing object is `NotFound`, any other failure `Storage`, a
        /// failed precondition `Changed`, all with the location redacted.
        #[rstest::rstest]
        #[case::not_found("missing", "https://u:secret@h/x.svs?sig=1", "https://h/x.svs")]
        #[case::other("other", "https://u:secret@h/x.svs?sig=1", "https://h/x.svs")]
        #[case::changed("changed", "https://u:secret@h/x.svs?sig=1", "https://h/x.svs")]
        #[case::plain_path("other", "s/x.svs", "s/x.svs")]
        fn store_errors_name_a_redacted_location(
            #[case] what: &str,
            #[case] location: &str,
            #[case] shown: &str,
        ) {
            use super::store_err;
            let e = match what {
                "missing" => object_store::Error::NotFound {
                    path: location.into(),
                    source: "gone".into(),
                },
                // object_store names the key it was asked for, not the URL
                "changed" => object_store::Error::Precondition {
                    path: "x.svs".into(),
                    source: "412".into(),
                },
                _ => object_store::Error::Generic {
                    store: "test",
                    source: "boom".into(),
                },
            };
            match (store_err(location)(e), what) {
                (Error::NotFound { path }, "missing") => assert_eq!(path, shown),
                (Error::Storage(e), "other" | "changed") => {
                    assert_eq!(e.location, shown);
                    let class = if what == "changed" {
                        StorageClass::Changed
                    } else {
                        StorageClass::Other
                    };
                    assert_eq!(e.class, class);
                    assert!(!format!("{e}").contains("secret"), "{e}");
                    // the store's own message is kept as the error's source
                    let source = e.source.as_ref().map(ToString::to_string);
                    let want = if what == "changed" { "412" } else { "boom" };
                    assert!(
                        source.as_deref().is_some_and(|s| s.contains(want)),
                        "{source:?}"
                    );
                }
                (e, _) => panic!("{e:?}"),
            }
        }

        /// A listing stops after `max` entries; a subdirectory of many objects is one entry
        /// (a DICOM study with one series), and files beside and after it
        /// are listed too.
        #[test]
        fn listings_count_entries_not_objects() {
            let rt = IoRuntime::new(4).unwrap();
            let (b, mem) = backend(&rt);
            let mut keys: Vec<String> = (0..200)
                .map(|i| format!("study/series/{i:04}.dcm"))
                .collect();
            keys.extend((0..300).map(|i| format!("flat/{i:04}")));
            keys.extend(
                [
                    "study/a.txt",
                    "study/series0",
                    "study/series-x/1",
                    "study/z/1",
                    "study/z/2",
                ]
                .map(String::from),
            );
            for k in keys {
                let m = Arc::clone(&mem);
                let p = ObjPath::from(k);
                rt.handle.block_on(async move {
                    m.put(&p, Bytes::from_static(b"x").into()).await.unwrap()
                });
            }
            let names = |prefix: &str, max| -> Vec<(String, bool)> {
                block_on(b.list(prefix, max))
                    .unwrap()
                    .into_iter()
                    .map(|e| (e.path, e.is_dir))
                    .collect()
            };
            assert_eq!(block_on(b.list("a", 1)).unwrap().len(), 1);
            let all = [
                ("study/a.txt", false),
                ("study/series", true),
                ("study/series-x", true),
                ("study/series0", false),
                ("study/z", true),
            ]
            .map(|(p, d)| (p.to_string(), d));
            assert_eq!(names("study", 10), all);
            // `max` entries of the listing, which ones depending on the store's order
            for max in [1, 2, 3] {
                let got = names("study", max);
                assert_eq!(got.len(), max);
                assert!(got.iter().all(|e| all.contains(e)), "{got:?}");
            }
            assert_eq!(names("study/series", 2).len(), 2);
            let flat = names("flat", 5);
            assert_eq!(flat.len(), 5);
            assert_eq!(flat[4].0, "flat/0004");
        }

        /// A listing stops once it holds `max` entries: a prefix of more objects
        /// than a listing may read (in as many subdirectories) lists its first entries, and a
        /// listing that would read them all is refused.
        #[test]
        fn a_listing_stops_after_its_entries() {
            let rt = IoRuntime::new(4).unwrap();
            let (b, mem) = backend(&rt);
            let m = Arc::clone(&mem);
            rt.handle.block_on(async move {
                for i in 0..LISTED_OBJECTS + 50 {
                    let p = ObjPath::from(format!("many/d{i:05}/x"));
                    m.put(&p, Bytes::from_static(b"x").into()).await.unwrap();
                }
            });
            let got = block_on(b.list("many", 2)).unwrap();
            assert_eq!(got.len(), 2);
            assert!(got.iter().all(|e| e.is_dir), "{got:?}");
            let e = block_on(b.list("many", LISTED_OBJECTS + 10)).unwrap_err();
            assert!(e.to_string().contains("more than 10000 objects"), "{e}");
        }

        /// A prefix whose one entry is a subdirectory of more objects than a
        /// listing reads is one entry. `is_dir` asks for one entry (`has_below`) and
        /// stops at the first object.
        #[test]
        fn one_large_subdirectory_is_one_entry() {
            let rt = IoRuntime::new(4).unwrap();
            let (b, mem) = backend(&rt);
            let m = Arc::clone(&mem);
            rt.handle.block_on(async move {
                for i in 0..LISTED_OBJECTS + 1 {
                    let p = ObjPath::from(format!("one/series/{i:05}.dcm"));
                    m.put(&p, Bytes::from_static(b"x").into()).await.unwrap();
                }
            });
            let got = block_on(b.list("one", 1));
            assert!(
                matches!(&got, Ok(v) if v.len() == 1 && v[0].is_dir),
                "{got:?}"
            );
        }

        /// A store whose listing is not in key order (`ObjectStore::list` does
        /// not promise one; `list_with_offset`'s default filters that listing) still lists
        /// every entry of a prefix.
        #[test]
        fn review3_an_unordered_listing_loses_no_entry() {
            let rt = IoRuntime::new(4).unwrap();
            let store = Liar {
                inner: InMemory::new(),
                lie: Lie::Reversed,
                hung: Arc::default(),
            };
            for k in ["s/a.txt", "s/b/1", "s/b/2", "s/c/1"] {
                rt.handle
                    .block_on(store.inner.put(&ObjPath::from(k), pattern(3).into()))
                    .unwrap();
            }
            let b = ObjectBackend {
                store: Arc::new(store),
                runtime: rt.handle(),
                name: "mem://unordered".into(),
                listed: LISTED_OBJECTS,
                hedge: None,
            };
            let got: Vec<(String, bool)> = block_on(b.list("s", 10))
                .unwrap()
                .into_iter()
                .map(|e| (e.path, e.is_dir))
                .collect();
            assert_eq!(
                got,
                [("s/a.txt", false), ("s/b", true), ("s/c", true)].map(|(p, d)| (p.to_string(), d))
            );
        }

        /// After its runtime is gone (the engine dropped), a request fails; it does not hang.
        #[test]
        fn requests_after_the_runtime_fail() {
            let rt = IoRuntime::new(4).unwrap();
            let (b, _) = backend(&rt);
            drop(rt);
            assert!(matches!(
                block_on(b.head("a/x.bin")),
                Err(Error::Storage(_))
            ));
        }

        /// How [`Liar`] answers a GET of a range.
        #[derive(Clone, Copy, Debug)]
        enum Lie {
            /// The bytes one further on, and the range they are.
            Shifted,
            /// One byte fewer than asked, said to be the range asked.
            Short,
            /// No answer ever: the request waits until it is dropped.
            Hang,
            /// GETs answered honestly, listings in reverse key order (the order
            /// of `ObjectStore::list` is not guaranteed; a WebDAV server answers in its own).
            Reversed,
        }

        /// What a hanging request of [`Liar`] did: started, then dropped.
        #[derive(Debug, Default)]
        struct Hung {
            started: AtomicBool,
            dropped: AtomicBool,
        }

        /// Marks its request dropped.
        struct DropFlag(Arc<Hung>);

        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.dropped.store(true, Ordering::SeqCst);
            }
        }

        /// A store in memory whose ranged GETs lie (a server or a store of another kind that
        /// does not answer what was asked). Written out by hand: `object_store`'s trait is
        /// `async_trait`, which this crate does not depend on.
        #[derive(Debug)]
        struct Liar {
            inner: InMemory,
            lie: Lie,
            hung: Arc<Hung>,
        }

        impl std::fmt::Display for Liar {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "Liar({:?})", self.lie)
            }
        }

        type Fut<'a, T> = Pin<Box<dyn Future<Output = object_store::Result<T>> + Send + 'a>>;

        impl ObjectStore for Liar {
            fn put_opts<'life0, 'life1, 'async_trait>(
                &'life0 self,
                location: &'life1 ObjPath,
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
                location: &'life1 ObjPath,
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
                location: &'life1 ObjPath,
                mut options: GetOptions,
            ) -> Fut<'async_trait, GetResult>
            where
                'life0: 'async_trait,
                'life1: 'async_trait,
                Self: 'async_trait,
            {
                Box::pin(async move {
                    let asked = match &options.range {
                        Some(GetRange::Bounded(r)) => Some(r.clone()),
                        _ => None,
                    };
                    match (self.lie, asked) {
                        (Lie::Hang, _) => {
                            let _flag = DropFlag(Arc::clone(&self.hung));
                            self.hung.started.store(true, Ordering::SeqCst);
                            std::future::pending::<()>().await;
                            unreachable!("a pending future never ends")
                        }
                        (Lie::Shifted, Some(r)) => {
                            options.range = Some((r.start + 1..r.end + 1).into());
                            self.inner.get_opts(location, options).await
                        }
                        (Lie::Short, Some(r)) => {
                            options.range = Some((r.start..r.end - 1).into());
                            let mut got = self.inner.get_opts(location, options).await?;
                            got.range = r;
                            Ok(got)
                        }
                        (_, None) | (Lie::Reversed, _) => {
                            self.inner.get_opts(location, options).await
                        }
                    }
                })
            }

            fn delete_stream(
                &self,
                locations: BoxStream<'static, object_store::Result<ObjPath>>,
            ) -> BoxStream<'static, object_store::Result<ObjPath>> {
                self.inner.delete_stream(locations)
            }

            fn list(
                &self,
                prefix: Option<&ObjPath>,
            ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
                use futures_util::StreamExt;
                let listed = self.inner.list(prefix);
                if !matches!(self.lie, Lie::Reversed) {
                    return listed;
                }
                Box::pin(
                    futures_util::stream::once(async move {
                        let mut all: Vec<_> = listed.collect().await;
                        all.reverse();
                        futures_util::stream::iter(all)
                    })
                    .flatten(),
                )
            }

            fn list_with_delimiter<'life0, 'life1, 'async_trait>(
                &'life0 self,
                prefix: Option<&'life1 ObjPath>,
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
                from: &'life1 ObjPath,
                to: &'life2 ObjPath,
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

        /// A back-end over a [`Liar`] holding `a/x.bin` (1000 bytes).
        fn liar(rt: &IoRuntime, lie: Lie) -> (ObjectBackend, Arc<Hung>) {
            let hung = Arc::new(Hung::default());
            let store = Liar {
                inner: InMemory::new(),
                lie,
                hung: Arc::clone(&hung),
            };
            rt.handle
                .block_on(
                    store
                        .inner
                        .put(&ObjPath::from("a/x.bin"), pattern(1000).into()),
                )
                .unwrap();
            let b = ObjectBackend {
                store: Arc::new(store),
                runtime: rt.handle(),
                name: "mem://liar".into(),
                listed: LISTED_OBJECTS,
                hedge: None,
            };
            (b, hung)
        }

        fn is_short_read<T: std::fmt::Debug>(r: Result<T>) -> bool {
            match r {
                Err(Error::Storage(e)) => e.class == StorageClass::ShortRead,
                other => panic!("a wrong reply was taken: {other:?}"),
            }
        }

        /// The adapter's own calls of the checks:
        /// a range GET answered with another range, or with a short body said to be the range,
        /// and a first block answered from another offset, are refused, not handed on.
        #[test]
        fn a_store_that_lies_is_refused() {
            let rt = IoRuntime::new(4).unwrap();
            let (shifted, _) = liar(&rt, Lie::Shifted);
            // the store answers 101..111: never sliced as 100..110
            assert!(is_short_read(block_on(shifted.get_ranges(
                "a/x.bin",
                None,
                &[100..110]
            ))));
            // its first block from byte 1
            assert!(is_short_read(block_on(shifted.open("a/x.bin", 256, None))));
            let (short, _) = liar(&rt, Lie::Short);
            // 9 bytes said to be 100..110
            assert!(is_short_read(block_on(short.get_ranges(
                "a/x.bin",
                None,
                &[0..10, 100..110]
            ))));
            assert!(is_short_read(block_on(short.open("a/x.bin", 256, None))));
            // the store itself, asked honestly, answers: the lies are the only failures above
            let (honest, _) = backend(&rt);
            assert_eq!(
                block_on(honest.get_ranges("a/x.bin", None, &[100..110])).unwrap()[0].as_ref(),
                &pattern(1000)[100..110]
            );
        }

        /// Waits up to 10 s for `done`, polled.
        fn within_10s(done: impl Fn() -> bool) -> bool {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done() {
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            true
        }

        /// A request whose caller drops its future ends. Its task on the runtime is
        /// aborted, so the store's request it runs is dropped, whether the future was polled or
        /// not.
        #[test]
        fn a_dropped_request_ends_its_task() {
            let rt = IoRuntime::new(4).unwrap();
            for polled in [false, true] {
                let (b, hung) = liar(&rt, Lie::Hang);
                let mut fut = b.get_ranges("a/x.bin", None, &[0..10]);
                if polled {
                    let mut cx = Context::from_waker(Waker::noop());
                    assert!(fut.as_mut().poll(&mut cx).is_pending());
                }
                assert!(
                    within_10s(|| hung.started.load(Ordering::SeqCst)),
                    "the request never started"
                );
                assert!(!hung.dropped.load(Ordering::SeqCst));
                drop(fut);
                assert!(
                    within_10s(|| hung.dropped.load(Ordering::SeqCst)),
                    "polled {polled}: the request's task runs on after its future was dropped"
                );
            }
        }

        /// An engine whose remotes the tests below look into.
        fn engine() -> crate::api::Engine {
            crate::api::Engine::builder().threads(1).build().unwrap()
        }

        /// A slide's key is read as it is written, whatever its characters, by a URL and by a
        /// caller's client: neither encoded nor cut. A listing gives keys of the same form,
        /// which open the objects they name.
        #[rstest::rstest]
        #[case::brackets_and_space("slide [1].svs")]
        #[case::tilde("lab~a/slide.svs")]
        #[case::percent("my%20slides/a%20b.svs")]
        #[case::query("a/x.svs?versionId=1")]
        #[case::hash("a#1/x#2.svs")]
        #[case::accents("été/lame*{1}.svs")]
        fn keys_are_read_as_they_are(#[case] key: &str) {
            let rt = IoRuntime::new(1).unwrap();
            let mem: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
            // the key itself: `ObjPath::from` would encode it
            let at = ObjPath::parse(key).unwrap();
            assert_eq!(at.as_ref(), key);
            rt.handle
                .block_on(mem.put(&at, pattern(100).into()))
                .unwrap();
            let engine = engine();
            let remotes = engine.remotes();
            remotes.with_client("mem://b", Arc::clone(&mem)).unwrap();
            let (by_url, url_name, _) = remotes.dir_of(&format!("mem://b/{key}")).unwrap();
            let (by_client, client_name) = remotes.store_dir(mem, key).unwrap();
            for (dir, name) in [(by_url, url_name), (by_client, client_name)] {
                assert!(key.ends_with(&name), "{name}");
                assert_eq!(block_on(dir.open(&name)).unwrap().len(), 100);
                let listed = block_on(dir.list("", 10)).unwrap();
                assert_eq!(listed.len(), 1, "{listed:?}");
                assert_eq!(
                    (listed[0].path.as_str(), listed[0].len),
                    (name.as_str(), 100)
                );
                assert_eq!(block_on(dir.open(&listed[0].path)).unwrap().len(), 100);
            }
        }

        /// A key the clients cannot name is refused: read without its empty part, it would be
        /// another object's.
        #[rstest::rstest]
        #[case::empty_part("a//b.svs")]
        #[case::dot("a/./b.svs")]
        #[case::dot_dot("a/../b.svs")]
        #[case::control_character("a/b\n.svs")]
        fn keys_no_object_has_are_refused(#[case] key: &str) {
            let engine = engine();
            let remotes = engine.remotes();
            let mem: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
            remotes.with_client("mem://b", Arc::clone(&mem)).unwrap();
            let refused = |e: Option<Error>| {
                let location = matches!(
                    e,
                    Some(Error::InvalidRequest(InvalidRequest::Location { .. }))
                );
                assert!(location, "{key:?}: {e:?}");
            };
            refused(remotes.dir_of(&format!("mem://b/{key}")).err());
            refused(remotes.dir_of(&format!("mem://b//{key}")).err());
            refused(remotes.store_dir(mem, key).err());
        }

        /// A file a slide names with such a key does not exist: it is not a wrong request of
        /// the caller's.
        #[test]
        fn companions_no_object_can_be_are_not_found() {
            let rt = IoRuntime::new(1).unwrap();
            let (b, _) = backend(&rt);
            for key in ["a//x.bin", "a/x.bin\n", "/a/x.bin"] {
                let missing = |e: Option<Error>| {
                    assert!(matches!(e, Some(Error::NotFound { .. })), "{key:?}: {e:?}");
                };
                missing(block_on(b.head(key)).err());
                missing(block_on(b.open(key, 10, None)).err());
                missing(block_on(b.get_ranges(key, None, &[0..1])).err());
                assert_eq!(block_on(b.list(key, 10)).unwrap(), []);
            }
        }

        /// An HTTP(S) URL with a query or a fragment is refused, its secrets left out of the
        /// message, before the I/O runtime starts; so is one whose path is no key.
        #[cfg(feature = "http")]
        #[rstest::rstest]
        #[case::query("https://u:hunter2@h/x.svs?X-Amz-Signature=hunter2", "https://h/x.svs")]
        #[case::query_without_path("https://h?sig=hunter2", "https://h")]
        #[case::fragment("http://h/x.svs#hunter2", "http://h/x.svs")]
        #[case::hash_in_password("https://u:hunter2#hunter2@h/x.svs", "https://h/x.svs")]
        #[case::empty_part("https://h/a//x.svs", "https://h/a//x.svs")]
        #[case::empty_first_part("https://h//x.svs", "https://h//x.svs")]
        #[case::encoded_slash("https://h/a%2Fx.svs", "https://h/a%2Fx.svs")]
        #[case::encoded_dots("https://h/%2e%2e/x.svs", "https://h/%2e%2e/x.svs")]
        fn http_urls_that_name_no_object_are_refused(#[case] url: &str, #[case] shown: &str) {
            let engine = engine();
            let remotes = engine.remotes();
            let e = remotes.dir_of(url).err().expect("refused");
            assert!(
                matches!(&e, Error::InvalidRequest(InvalidRequest::Location { location, .. })
                    if location == shown),
                "{e:?}"
            );
            assert!(!format!("{e} {e:?}").contains("hunter2"), "{e:?}");
            assert!(lock(&remotes.live).is_none(), "the I/O runtime started");
        }

        /// A URL no client reads is refused before the I/O runtime starts: an
        /// unknown scheme.
        #[test]
        fn an_unknown_scheme_starts_no_runtime() {
            let engine = engine();
            let remotes = engine.remotes();
            for url in [
                "ftp://h/slide.tif",
                "S4://b/slide.tif",
                "x-y://b/k/slide.tif",
            ] {
                assert!(
                    matches!(
                        remotes.dir_of(url),
                        Err(Error::InvalidRequest(InvalidRequest::Location { .. }))
                    ),
                    "{url}"
                );
            }
            assert!(lock(&remotes.live).is_none(), "the I/O runtime started");
        }

        /// A URL of a known scheme whose feature this build leaves out is refused
        /// as such, before the I/O runtime starts. Runs in the builds that leave one out.
        #[cfg(not(all(feature = "s3", feature = "gcs", feature = "azure", feature = "http")))]
        #[test]
        fn a_scheme_whose_feature_is_off_starts_no_runtime() {
            let engine = engine();
            let remotes = engine.remotes();
            let off = [
                ("s3://b/slide.tif", "s3", cfg!(feature = "s3")),
                ("gs://b/slide.tif", "gcs", cfg!(feature = "gcs")),
                ("az://b/slide.tif", "azure", cfg!(feature = "azure")),
                ("https://h/slide.tif", "http", cfg!(feature = "http")),
            ];
            for (url, feature, _) in off.iter().filter(|(_, _, on)| !on) {
                match remotes.dir_of(url) {
                    Err(Error::FeatureDisabled(f)) => assert_eq!(f, *feature),
                    Err(e) => panic!("{url}: {e}"),
                    Ok(_) => panic!("{url}: opened"),
                }
                assert!(
                    lock(&remotes.live).is_none(),
                    "{url}: the I/O runtime started"
                );
            }
        }

        /// Past 256 clients, the clients no slide holds are dropped; one a
        /// directory still holds stays.
        #[cfg(feature = "http")]
        #[test]
        fn idle_clients_are_dropped_past_256() {
            let max_clients = crate::store::StoreOptions::default().max_clients;
            let engine = engine();
            let remotes = engine.remotes();
            let (held, _, _) = remotes.dir_of("http://host-0.invalid/slide.tif").unwrap();
            for i in 1..=max_clients + 44 {
                let (dir, name, _) = remotes
                    .dir_of(&format!("http://host-{i}.invalid/d/slide.tif"))
                    .unwrap();
                assert_eq!(name, "slide.tif");
                drop(dir);
            }
            let live = lock(&remotes.live).clone().expect("the store is live");
            let clients = lock(&live.clients);
            assert!(
                clients.len() <= max_clients,
                "{} clients kept, {max_clients} at most",
                clients.len()
            );
            assert!(
                clients.contains_key("http://host-0.invalid"),
                "the client a directory holds was dropped"
            );
            assert!(clients.contains_key(&format!("http://host-{}.invalid", max_clients + 44)));
            drop(clients);
            drop(held);
        }
    }
}

#[cfg(all(feature = "object-store", not(target_arch = "wasm32")))]
pub(crate) use remotes::*;

#[cfg(all(not(feature = "object-store"), not(target_arch = "wasm32")))]
pub(crate) type Remotes = super::noclients::NoClients;
