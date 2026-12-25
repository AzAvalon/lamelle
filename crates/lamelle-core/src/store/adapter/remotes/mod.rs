//! The object stores of an engine: object_store clients built from URLs or handed in by the
//! caller, their requests run on a private runtime that drops with the engine, with the disk
//! tier and the directory of open traces. Readahead, flights, merging and the block cache are
//! the store logic's.

#[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
mod attempts;
mod backend;
mod clients;
mod errors;
#[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
mod random;
mod reply;
mod runtime;
#[cfg(test)]
mod tests;

#[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

#[cfg(test)]
use object_store::list::PaginatedListStore;
use object_store::{ObjectStore, path::Path as ObjPath};

pub(super) use self::backend::LATE;
use self::{
    backend::{NO_KEY, ObjectBackend, object_path},
    clients::{Client, build, built},
    runtime::IoRuntime,
};
use super::{
    disk::{Disk, DiskOptions, OnRuntime, max_unwritten},
    hedge::{Hedger, Latencies},
    noclients::{NoClients, refuse},
    parts::{FreeSlots, OnTheWay},
    trace_files::TraceDir,
    url::{Url, feature_of, parent_and_name, split},
};
use crate::{
    core::{
        error::{InvalidRequest, Result},
        io::{Dir, redact},
        limits::Limits,
        sync::lock,
        task::Spawn,
    },
    store::{Backend, Store, StoreOptions, StoreStats, UrlDir, backend::Remote},
};

/// The object stores of one engine: built on the first URL, then one client per
/// `scheme://bucket-or-host`.
pub(crate) struct Remotes {
    base: NoClients,
    opts: StoreOptions,
    live: Mutex<Option<Arc<Live>>>,
}

/// A caller's client and its back-end.
struct Caller {
    client: Arc<dyn ObjectStore>,
    backend: Arc<ObjectBackend>,
}

/// The runtime and the clients, once a URL was opened.
struct Live {
    store: Store,
    opts: StoreOptions,
    /// The latencies of the store's requests, which its hedges follow.
    latencies: Arc<Latencies>,
    /// The bytes its requests asked for and still wait for.
    on_the_way: Arc<OnTheWay>,
    clients: Mutex<HashMap<String, Arc<ObjectBackend>>>,
    /// The back-ends of the clients callers handed in ([`Remotes::store_dir`]), by the
    /// client's address: one back-end a client, so its opens share the block cache, the
    /// versions known and the request slots of one back-end.
    /// The client is held here, so its address is not reused while it is a key.
    callers: Mutex<HashMap<usize, Caller>>,
    /// Whether a client already started the random generator of the TLS library.
    #[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
    generator_started: AtomicBool,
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
        let backend = Remote::Client(live.caller(store));
        let dir = live.store.remote_dir(backend, parent);
        Ok((dir, name.to_string()))
    }

    /// The directory of the object at `url`, and its name in it. The text after the bucket
    /// is the object's key as it is, whatever characters it holds; only the path of an
    /// HTTP(S) URL is percent-decoded, once, here: the keys of the store are never encoded,
    /// and the client encodes them in its requests. One `/` at the end is left out: the address of
    /// a directory is often written with it.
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
        let key = u.key.strip_suffix('/').unwrap_or(u.key);
        if parent_and_name(key).1.is_empty() {
            return Err(InvalidRequest::location(url, "no object name").into());
        }
        let path = if !web {
            object_path(key)
        } else if key.starts_with('/') || key.to_ascii_lowercase().contains("%2f") {
            // an empty segment, or a slash inside a name: decoded, another object's path
            None
        } else {
            ObjPath::from_url_path(key).ok()
        };
        let Some(path) = path else {
            return Err(InvalidRequest::location(url, NO_KEY).into());
        };
        let key = path.as_ref();
        let (parent, name) = parent_and_name(key);
        let live = self.live()?;
        let backend = Remote::Client(live.client(&u, url)?);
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
        let store = self.base.store()?;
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
            o.max_unwritten = max_unwritten(self.opts.block_cache_bytes.as_bytes());
            store.set_disk(Arc::new(OnRuntime::new(Disk::new(o), runtime.handle())));
        }
        let l = Arc::new(Live {
            store,
            opts: self.opts.clone(),
            latencies: Arc::default(),
            on_the_way: Arc::default(),
            clients: Mutex::new(HashMap::new()),
            callers: Mutex::new(HashMap::new()),
            #[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
            generator_started: AtomicBool::new(false),
            runtime,
        });
        *live = Some(Arc::clone(&l));
        Ok(l)
    }
}

impl Remotes {
    /// Uses `store` for the URLs of `key` (`scheme://bucket`), for the tests.
    #[cfg(test)]
    pub(crate) fn with_client(&self, key: &str, store: Arc<dyn ObjectStore>) -> Result<()> {
        self.with(key, Client::from(store), LATE)
    }

    /// [`with_client`](Self::with_client), whose requests have `late` to end once their readers are
    /// gone.
    #[cfg(test)]
    pub(crate) fn with_late_client(
        &self,
        key: &str,
        store: Arc<dyn ObjectStore>,
        late: Duration,
    ) -> Result<()> {
        self.with(key, Client::from(store), late)
    }

    /// [`Remotes::with_client`], of a client whose service lists one level at a time.
    #[cfg(test)]
    pub(crate) fn with_paged_client<S>(&self, key: &str, store: S) -> Result<()>
    where
        S: ObjectStore + PaginatedListStore,
    {
        self.with(key, Client::paged(store), LATE)
    }

    #[cfg(test)]
    fn with(&self, key: &str, client: Client, late: Duration) -> Result<()> {
        let live = self.live()?;
        let backend = live.backend(client, key.to_string(), late);
        lock(&live.clients).insert(key.to_string(), backend);
        Ok(())
    }
}

impl Live {
    /// The back-end of a caller's client: the one its earlier opens made while the caller
    /// still holds the client, else a new one. Clients the caller no longer holds are
    /// forgotten (their open slides keep their back-end); the others stay, past
    /// `max_clients` too, since a caller holds each.
    fn caller(&self, store: Arc<dyn ObjectStore>) -> Arc<ObjectBackend> {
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
                let backend = self.backend(Client::from(Arc::clone(&store)), shown, LATE);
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
    fn client(&self, u: &Url<'_>, url: &str) -> Result<Arc<ObjectBackend>> {
        let key = format!("{}://{}", u.scheme, u.bucket);
        if let Some(c) = lock(&self.clients).get(&key) {
            return Ok(Arc::clone(c));
        }
        // on a thread of the runtime, while this one builds the client and the first request asks
        // for its credentials and its address
        #[cfg(any(feature = "s3", feature = "gcs", feature = "azure", feature = "http"))]
        if random::uses_tls(&u.scheme) && !self.generator_started.swap(true, Ordering::Relaxed) {
            self.runtime
                .handle()
                .spawn(async { random::gather_entropy() });
        }
        // built without the lock: a client reads the environment and credentials files
        let client = build(&u.scheme, &key, url, &self.opts, self.store.meter())?;
        let backend = self.backend(client, redact(&key).into_owned(), LATE);
        let mut clients = lock(&self.clients);
        if clients.len() >= self.opts.max_clients {
            // the clients no open slide holds go
            clients.retain(|_, c| Arc::strong_count(c) > 1);
        }
        Ok(Arc::clone(clients.entry(key).or_insert(backend)))
    }
}

impl Live {
    /// A back-end over `client`, named `name` in errors: its requests run on the
    /// engine's runtime, hedged when the settings say so, and have `late` to end once their readers
    /// are gone.
    fn backend(&self, client: Client, name: String, late: Duration) -> Arc<ObjectBackend> {
        let slots = Arc::new(FreeSlots::new(self.store.downgrade()));
        let hedge = self
            .opts
            .hedge
            .then(|| Arc::new(Hedger::new(Arc::clone(&self.latencies), Arc::clone(&slots))));
        let backend = Arc::new(ObjectBackend {
            store: client.store,
            pages: client.pages,
            runtime: self.runtime.handle(),
            name,
            listed: self.opts.max_listed,
            hedge,
            slots: Arc::clone(&slots),
            on_the_way: Arc::clone(&self.on_the_way),
            late,
        });
        slots.set_own(self.store.backend_slots(&Remote::Client(backend.clone())));
        backend
    }
}
