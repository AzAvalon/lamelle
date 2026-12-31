//! The engine: the core a read needs, the lanes its tasks run on, how local files are read,
//! and the ids of the slides it opened.

use std::{
    panic::AssertUnwindSafe,
    path::PathBuf,
    pin::pin,
    sync::{Arc, Mutex, RwLock},
};

use futures_util::future::{Either, FutureExt, select};

use crate::{
    codecs::CodecSet,
    core::{
        Core, CoreParts,
        cache::CacheStats,
        error::{Error, Result, panicked},
        exec::{Ahead, AheadBudget, PoolStats, SlideState},
        io::{Dir, MaybeSend, MemDir, Version},
        limits::Limits,
        log,
        plan::SharedTables,
        source::SlideDesc,
        task::Spawn,
        tuning::Tuning,
    },
    formats::{self, FormatOptions, LazyFiles, ZarrCodec},
    local::{LocalOptions, slide_dir},
    store::{Backend, Remotes, Session, StoreOptions, StoreStats},
};

use super::{
    ids::{Ids, KEEP_UNPINNED, pin},
    lanes::default_lanes,
    location::Location,
    oneshot::oneshot,
    options::OpenOptions,
    slide::{Level, Slide},
};

/// What an engine's caches, decode pool and store hold and have done.
#[non_exhaustive]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Outcomes of region reads and Deep Zoom tiles across all opens, including closed ones.
    pub reads: crate::ReadStats,
    /// Checked-out pixel buffer capacity in bytes, including pooled buffers in caches.
    pub pixel_bytes: usize,
    /// Lifetime maximum of `pixel_bytes`.
    pub peak_pixel_bytes: usize,
    /// Returned buffer capacity available for reuse, in bytes.
    pub idle_pixel_bytes: usize,
    /// Distinct versioned identities with at least one open handle.
    pub pinned_slide_ids: usize,
    /// Versioned identities kept for reuse after their last handle closed.
    pub retained_slide_ids: usize,
    /// Decoded stored tiles.
    pub tiles: CacheStats,
    /// Parsed tables and the table bytes kept with them.
    pub metadata: CacheStats,
    /// Composed levels (Deep Zoom). Separate from [`Stats::tiles`] so a pyramid does not
    /// evict stored tiles.
    pub deepzoom: CacheStats,
    /// Decode threads, jobs waiting, and reads in progress.
    pub pool: PoolStats,
    /// The store, once a slide of a store or a binding's back-end was opened.
    pub store: Option<StoreStats>,
}

/// Every cache, thread and setting of one set of slides. Cheap to clone: a handle to one
/// engine. Two engines share nothing; several in one process each have their own threads and
/// budgets, which together may oversubscribe the machine unless the application sizes them.
#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

struct Inner {
    core: Core,
    local: LocalOptions,
    formats: FormatOptions,
    /// The object stores, built on the first URL.
    remotes: Remotes,
    /// [`StoreOptions::readahead`], and what the scans of all the slides may hold of the block cache.
    room: u64,
    ahead: Arc<AheadBudget>,
    /// The ids of slide contents, shared with the pins of the open slides.
    ids: Arc<Mutex<Ids>>,
}

/// The settings of an engine. Each one left unset keeps its default.
#[derive(Clone)]
pub struct EngineBuilder {
    tile_cache: u64,
    metadata_cache: u64,
    deepzoom_cache: u64,
    threads: usize,
    limits: Limits,
    local: LocalOptions,
    store: StoreOptions,
    formats: FormatOptions,
    /// A binding's spawner; the engine's own lanes when `None`.
    spawner: Option<Arc<dyn Spawn>>,
    /// A binding's connection to other engines' parsed tables.
    shared: Option<Arc<dyn SharedTables>>,
    /// A benchmark's switches; the defaults when `None`, the bands following the tile cache.
    tuning: Option<Tuning>,
}

/// 4 GiB of address space at most on 32-bit targets: every cache and buffer of a process (of a
/// browser worker) shares it.
const fn native_or_32bit(native: u64, small: u64) -> u64 {
    if cfg!(target_pointer_width = "32") {
        small
    } else {
        native
    }
}

/// The decoded bytes of one band of a read, for a tile cache of `tile_cache` bytes: half of it, so
/// that an engine given little memory does not hold a large band beside a small cache. At least
/// 16 MiB, a few rows of tiles, and at most [`Tuning::band_bytes`]'s default.
fn band_bytes(tile_cache: u64) -> u64 {
    (tile_cache / 2).clamp(16 << 20, Tuning::default().band_bytes)
}

impl Default for EngineBuilder {
    fn default() -> EngineBuilder {
        EngineBuilder {
            tile_cache: native_or_32bit(256 << 20, 128 << 20),
            metadata_cache: native_or_32bit(64 << 20, 32 << 20),
            deepzoom_cache: native_or_32bit(64 << 20, 32 << 20),
            // one per core
            threads: 0,
            limits: Limits::default(),
            local: LocalOptions::default(),
            store: StoreOptions::default(),
            formats: FormatOptions::default(),
            spawner: None,
            shared: None,
            tuning: None,
        }
    }
}

impl std::fmt::Debug for EngineBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineBuilder")
            .field("tile_cache", &self.tile_cache)
            .field("metadata_cache", &self.metadata_cache)
            .field("deepzoom_cache", &self.deepzoom_cache)
            .field("threads", &self.threads)
            .field("limits", &self.limits)
            .field("local", &self.local)
            .field("store", &self.store)
            .field("formats", &self.formats)
            .field("spawner", &self.spawner.is_some())
            .field("shared", &self.shared.is_some())
            .field("tuning", &self.tuning)
            .finish()
    }
}

impl EngineBuilder {
    /// Bytes of decoded tiles kept. It also sets how much a large read decodes at once: half of it,
    /// between 16 and 128 MiB.
    #[must_use]
    pub fn tile_cache(mut self, bytes: u64) -> EngineBuilder {
        self.tile_cache = bytes;
        self
    }

    /// Bytes of parsed tables and table bytes kept.
    #[must_use]
    pub fn metadata_cache(mut self, bytes: u64) -> EngineBuilder {
        self.metadata_cache = bytes;
        self
    }

    /// Bytes of Deep Zoom blocks kept: the composed levels of `deepzoom` pyramids, apart from
    /// decoded tiles so they never evict them (default 64 MiB, 32 MiB on 32-bit targets). 0
    /// keeps none: each block is made again when a read needs it.
    #[must_use]
    pub fn deepzoom_cache(mut self, bytes: u64) -> EngineBuilder {
        self.deepzoom_cache = bytes;
        self
    }

    /// Decode threads; 0 is one per core. Local slides read async use as many local-I/O
    /// threads.
    #[must_use]
    pub fn threads(mut self, n: usize) -> EngineBuilder {
        self.threads = n;
        self
    }

    /// The settings of one engine among `engines` that share this machine, in as many processes:
    /// its caches and decode threads divided between them. An eighth of each cache at least: a
    /// tile cache that does not hold a few rows of tiles decodes them again and again. For the
    /// Python binding's data loader workers; not for applications.
    #[doc(hidden)]
    #[must_use]
    pub fn one_of(mut self, engines: usize) -> EngineBuilder {
        let part = u64::try_from(engines.clamp(1, 8)).unwrap_or(8);
        self.tile_cache /= part;
        self.metadata_cache /= part;
        self.deepzoom_cache /= part;
        self.threads = (self.thread_count() / engines.max(1)).max(1);
        self
    }

    /// The decode threads asked for, or one per core.
    fn thread_count(&self) -> usize {
        if self.threads == 0 {
            std::thread::available_parallelism().map_or(1, std::num::NonZero::get)
        } else {
            self.threads
        }
    }

    /// The limits every slide of the engine is opened and read under.
    #[must_use]
    pub fn limits(mut self, limits: Limits) -> EngineBuilder {
        self.limits = limits;
        self
    }

    /// How local files are read.
    #[must_use]
    pub fn local(mut self, local: LocalOptions) -> EngineBuilder {
        self.local = local;
        self
    }

    /// How slides in object stores are read: requests, caches of object bytes, readahead.
    #[must_use]
    pub fn store(mut self, store: StoreOptions) -> EngineBuilder {
        self.store = store;
        self
    }

    /// Reads the chunks of Zarr arrays whose codec is called `name` as `codec`. Some writers store
    /// ordinary images or bytes under a name of their own: without this, a slide with a codec
    /// lamelle does not know is refused, and the error names the codec. Call it once for each
    /// name. A name that lamelle knows, or that the specification of Zarr has, keeps its meaning:
    /// `build` refuses it. Of the codec's configuration, only the settings of JPEG that Zarr's `jpeg`
    /// or imagecodecs define are read, such as `encoded_color_space`: they say what the samples of an
    /// image are. A setting lamelle does not know is ignored.
    #[must_use]
    pub fn zarr_codec(mut self, name: impl Into<String>, codec: ZarrCodec) -> EngineBuilder {
        self.formats.zarr_codecs.add(name.into(), codec);
        self
    }

    /// Where the engine runs the futures nobody awaits: a browser binding's event loop. Not for
    /// applications: by default the engine has threads of its own.
    #[doc(hidden)]
    #[must_use]
    pub fn spawner(mut self, spawner: Arc<dyn Spawn>) -> EngineBuilder {
        self.spawner = Some(spawner);
        self
    }

    /// The switches benchmarks change between runs. Unstable and exempt from
    /// semver: not for applications.
    #[doc(hidden)]
    #[must_use]
    pub fn tuning(mut self, tuning: Tuning) -> EngineBuilder {
        self.tuning = Some(tuning);
        self
    }

    /// Where the engine asks for parsed tables other engines built, and gives those it builds:
    /// a browser binding's page, between its workers. Not for applications.
    #[doc(hidden)]
    #[must_use]
    pub fn shared_tables(mut self, shared: Arc<dyn SharedTables>) -> EngineBuilder {
        self.shared = Some(shared);
        self
    }

    /// The engine.
    ///
    /// # Errors
    ///
    /// The limits are 0 or past their ceilings, the store settings cannot run, a name given with
    /// `zarr_codec` is empty or already has a meaning, or the engine's threads cannot start.
    pub fn build(self) -> Result<Engine> {
        log::debug!("engine settings: {self:?}");
        self.store.check()?;
        self.formats.zarr_codecs.check()?;
        let threads = self.thread_count();
        let spawner: Arc<dyn Spawn> = match self.spawner {
            Some(s) => s,
            None => default_lanes(threads)?,
        };
        // work ahead of the reads leaves them a request slot: with one, there is none for it
        let slots = match self.store.max_requests_per_backend {
            0 => self.store.max_requests,
            own => own.min(self.store.max_requests),
        };
        let room = match self.store.readahead.as_bytes() {
            _ if slots < 2 => 0,
            bytes => bytes,
        };
        let ahead = AheadBudget::new(
            self.store.block_cache_bytes.as_bytes() / 4,
            self.store.readahead.as_bytes(),
            slots,
        );
        let remotes = Remotes::new(self.limits, Arc::clone(&spawner), self.store);
        let core = Core::new_shared(
            CoreParts {
                limits: self.limits,
                chunk_cache: self.tile_cache,
                metadata_cache: self.metadata_cache,
                derived_cache: self.deepzoom_cache,
                threads,
                decoders: Arc::new(CodecSet::new()),
                spawner,
                tuning: self.tuning.unwrap_or_else(|| Tuning {
                    band_bytes: band_bytes(self.tile_cache),
                    ..Tuning::default()
                }),
            },
            self.shared,
        )?;
        Ok(Engine {
            inner: Arc::new(Inner {
                core,
                local: self.local,
                formats: self.formats,
                remotes,
                room,
                ahead,
                ids: Arc::new(Mutex::new(Ids::new(KEEP_UNPINNED))),
            }),
        })
    }
}

impl Engine {
    /// The settings of a new engine, all at their defaults.
    #[must_use]
    pub fn builder() -> EngineBuilder {
        EngineBuilder::default()
    }

    /// Opens the slide at `loc` without blocking the caller's executor: it is
    /// opened on the engine's own threads.
    ///
    /// # Errors
    ///
    /// The slide cannot be found or read, no driver knows it, or it is damaged.
    pub async fn open_async(&self, loc: impl Into<Location>) -> Result<Slide> {
        self.open_with_async(loc, OpenOptions::default()).await
    }

    /// [`Engine::open_async`] with options of its own.
    ///
    /// # Errors
    ///
    /// As [`Engine::open_async`], and limits of the options that are 0.
    pub async fn open_with_async(
        &self,
        loc: impl Into<Location>,
        opts: OpenOptions,
    ) -> Result<Slide> {
        let loc = loc.into();
        let engine = self.clone();
        self.run(async move { engine.open_here(loc, opts).await })
            .await
    }

    /// Runs `fut`, which opens a slide or reads its tables, as a task of the engine. It claims
    /// tables and ranges that other calls wait for: driven by the caller, one that keeps the
    /// future without polling it would block them all. On a local-I/O lane, for a slide on a
    /// store too: parsing takes its time, and the lane of the futures that only await drives the
    /// reads of every slide. The task ends when the future returned is dropped.
    pub(super) async fn run<T: MaybeSend + 'static>(
        &self,
        fut: impl Future<Output = Result<T>> + MaybeSend + 'static,
    ) -> Result<T> {
        let (tx, rx) = oneshot();
        self.core().spawn_on(
            true,
            Box::pin(async move {
                let got = {
                    let fut = pin!(AssertUnwindSafe(fut).catch_unwind());
                    match select(fut, pin!(tx.receiver_gone())).await {
                        Either::Left((got, _)) => got.unwrap_or_else(|p| Err(panicked(p))),
                        Either::Right(_) => return,
                    }
                };
                tx.send(got);
            }),
        );
        rx.await.ok_or(Error::Cancelled)?
    }

    /// The objects under `prefix` of a binding's `backend` (a browser's `fetch`), read through
    /// this engine's store: open a slide there with [`Location::Dir`]. Not for applications.
    ///
    /// # Errors
    ///
    /// The store cannot be made with this engine's limits.
    #[doc(hidden)]
    pub fn backend_dir(&self, backend: Arc<dyn Backend>, prefix: &str) -> Result<Arc<dyn Dir>> {
        self.inner.remotes.backend_dir(backend, prefix)
    }

    /// The limits the engine's slides are read under, for a binding that reports its
    /// settings (Python's `Engine.config()`). Not for applications.
    #[doc(hidden)]
    #[must_use]
    pub fn limits(&self) -> Limits {
        *self.core().limits()
    }

    /// What the engine's caches, decode pool and store hold and have done.
    ///
    /// ```no_run
    /// let engine = lamelle_core::Engine::builder().build().unwrap();
    /// let stats = engine.stats();
    /// let _ = (stats.tiles, stats.metadata, stats.deepzoom, stats.pool, stats.store);
    /// ```
    #[must_use]
    pub fn stats(&self) -> Stats {
        let core = self.core().stats();
        let bufs = self.core().bufs();
        let (pixel_bytes, peak_pixel_bytes) = bufs.live_and_peak();
        let (pinned_slide_ids, retained_slide_ids) =
            crate::core::sync::lock(&self.inner.ids).counts();
        Stats {
            pixel_bytes,
            peak_pixel_bytes,
            idle_pixel_bytes: bufs.held(),
            pinned_slide_ids,
            retained_slide_ids,
            reads: crate::core::telemetry::engine_reads(self.core().reads()),
            tiles: core.chunks,
            metadata: core.metadata,
            deepzoom: core.derived,
            pool: core.pool,
            store: self.inner.remotes.stats(),
        }
    }

    /// Empties every cache of this engine: decoded tiles, tile tables and the object bytes of
    /// its store. Its threads, its store's clients and the slides open on it stay; a slide read
    /// after this reads from storage again.
    pub fn clear(&self) {
        self.core().clear();
        self.inner.remotes.clear();
    }

    /// Opens on this task: blocking reads of local files run here.
    pub(super) async fn open_here(&self, loc: Location, opts: OpenOptions) -> Result<Slide> {
        // the location is formatted only for a logger that takes the record
        let shown = log::debug_on().then(|| loc.shown());
        let opened = self.open_unlogged(loc, opts).await;
        match (&opened, shown) {
            (Ok(s), Some(shown)) => log::debug!(
                "{shown}: slide opened, {}, {} levels",
                s.info().flavor,
                s.levels().len()
            ),
            (Err(e), Some(shown)) => log::debug!("{shown}: slide not opened: {e}"),
            (_, None) => {}
        }
        opened
    }

    /// [`Engine::open_here`], not logged.
    async fn open_unlogged(&self, loc: Location, opts: OpenOptions) -> Result<Slide> {
        let limits = self.limits_of(&opts)?;
        let place = self.place(loc, &opts)?;
        let opened = formats::open_in(
            formats::drivers(),
            place.dir.as_ref(),
            lazy_companions(&place),
            &place.path,
            &limits,
            &self.inner.formats,
        )
        .await;
        // the store keeps what this open read, for the next opens of the slide
        if let Some(trace) = &place.trace {
            trace.finish(opened.is_ok());
        }
        let desc = opened.map_err(|e| unknown_as_opened(e, &place))?;
        self.named(place, desc, &opts, limits)
    }

    /// The limits of a slide opened with `opts`: the engine's, tightened.
    fn limits_of(&self, opts: &OpenOptions) -> Result<Limits> {
        match &opts.limits {
            None => Ok(*self.core().limits()),
            Some(l) => {
                let tightened = self.core().limits().tightened(l);
                tightened.check()?;
                Ok(tightened)
            }
        }
    }

    /// [`Engine::open_here`] with the drivers `list`, for the tests of the identity and the
    /// fuzz targets of one driver.
    #[cfg(any(all(test, unix), feature = "fuzzing"))]
    pub(crate) async fn open_by(
        &self,
        loc: Location,
        list: &[&dyn formats::Driver],
    ) -> Result<Slide> {
        let opts = OpenOptions::default();
        let place = self.place(loc, &opts)?;
        let opened = formats::open_in(
            list,
            place.dir.as_ref(),
            lazy_companions(&place),
            &place.path,
            self.core().limits(),
            &self.inner.formats,
        )
        .await;
        if let Some(trace) = &place.trace {
            trace.finish(opened.is_ok());
        }
        let desc = opened.map_err(|e| unknown_as_opened(e, &place))?;
        self.named(place, desc, &opts, *self.core().limits())
    }

    /// The slide of `desc`, its identity naming `place`, read under `limits`.
    fn named(
        &self,
        place: Place,
        mut desc: SlideDesc,
        opts: &OpenOptions,
        limits: Limits,
    ) -> Result<Slide> {
        let shared = place.location.is_some();
        desc.identity.location = match place.location {
            Some(Named::Local(path)) => local_place(&desc.identity.versions, path),
            Some(Named::Url(url)) => url,
            None => String::new(),
        };
        let own = opts.limits.map(|_| limits);
        // a slide under limits of its own reads none of the chunks cached under the engine's,
        // nor they its own: drivers plan and cache by them
        desc.identity.limits = own
            .filter(|l| l != self.core().limits())
            .map(|l| l.values());
        self.adopt(desc, place.blocking_io, place.ahead, shared, own)
    }

    /// The directory of the slide, its path in it, and whether its reads block their thread.
    fn place(&self, loc: Location, opts: &OpenOptions) -> Result<Place> {
        match loc {
            Location::Path(p) => {
                let local = LocalOptions {
                    mmap: opts.mmap.unwrap_or(self.inner.local.mmap),
                };
                let (dir, name) = slide_dir(&p, local)?;
                Ok(Place {
                    dir,
                    path: name,
                    blocking_io: true,
                    ahead: Ahead::local(self.core(), &self.inner.ahead),
                    location: Some(Named::Local(p)),
                    trace: None,
                })
            }
            Location::Url(url) => {
                let (dir, name, trace) = self.inner.remotes.dir_of(&url)?;
                Ok(Place {
                    dir,
                    path: name,
                    blocking_io: false,
                    ahead: self.ahead_in_store(),
                    location: Some(Named::Url(url)),
                    trace,
                })
            }
            // a caller's store, directory or blob names no place: its address is reused once it is
            // dropped, so each open of one is a slide of its own
            Location::Store(dir, path) => Ok(Place {
                dir,
                path,
                blocking_io: false,
                ahead: self.ahead_in_store(),
                location: None,
                trace: None,
            }),
            Location::Dir(dir, path) => Ok(Place {
                dir,
                path,
                blocking_io: false,
                ahead: Ahead::default(),
                location: None,
                trace: None,
            }),
            Location::Blob(blob) => {
                // a directory holding only the blob: companions are not found
                let mut dir = MemDir::new();
                dir.insert("blob", blob)?;
                Ok(Place {
                    dir: Arc::new(dir),
                    path: "blob".into(),
                    blocking_io: false,
                    ahead: Ahead::default(),
                    location: None,
                    trace: None,
                })
            }
        }
    }

    /// The requests in flight to one back-end at most.
    pub(super) fn request_slots(&self) -> usize {
        self.inner.ahead.slots()
    }

    /// What is prepared for the scans of a slide in a store.
    fn ahead_in_store(&self) -> Ahead {
        match self.inner.room {
            0 => Ahead::default(),
            room => Ahead::in_store(self.core(), room, &self.inner.ahead),
        }
    }

    /// The slide of `desc`, its identity given an id, pinned while the
    /// slide lives; `shared`: the identity names a place that other opens may share. A slide
    /// that names no place (a caller's blob or directory) or has a file of no version (a store
    /// object without a strong tag) cannot be told from another content: it gets an id of its
    /// own, shared with no other open.
    pub(super) fn adopt(
        &self,
        desc: SlideDesc,
        blocking_io: bool,
        ahead: Ahead,
        shared: bool,
        limits: Option<Limits>,
    ) -> Result<Slide> {
        // the open checked that there is an image and its levels
        let levels = desc.images.first().map_or_else(Vec::new, |image| {
            image
                .levels
                .iter()
                .map(|l| Level {
                    width: l.extent.w,
                    height: l.extent.h,
                    downsample: l.downsample,
                    tile_width: l.tile_hint.w,
                    tile_height: l.tile_hint.h,
                })
                .collect()
        });
        let (id, pinned) = pin(&self.inner.ids, &desc.identity, shared)?;
        let state = Arc::new(SlideState {
            limits: limits.map(Arc::new),
            desc: Arc::new(desc),
            id,
            blocking_io,
            extra: RwLock::default(),
            ahead,
        });
        Ok(Slide::new(self.clone(), state, levels, pinned))
    }

    /// The registry of slide ids, for the tests of its release.
    #[cfg(test)]
    pub(super) fn ids(&self) -> &Arc<Mutex<Ids>> {
        &self.inner.ids
    }

    pub(crate) fn core(&self) -> &Core {
        &self.inner.core
    }

    /// Opens `path` of `dir` as a local slide (its reads may block their thread, its lazy files
    /// are opened at once), for the tests of the local-I/O lane with a directory of their own.
    #[cfg(test)]
    pub(crate) async fn open_as_local(&self, dir: Arc<dyn Dir>, path: &str) -> Result<Slide> {
        let lazy = LazyFiles::NowOrOnRead(Arc::clone(&dir));
        let desc = formats::open_in(
            formats::drivers(),
            dir.as_ref(),
            lazy,
            path,
            self.core().limits(),
            &self.inner.formats,
        )
        .await?;
        self.adopt(desc, true, Ahead::default(), false, None)
    }

    /// The engine's object stores: [`Engine::store_location`] adds a caller's client to them, and
    /// the tests put a store in memory behind a URL.
    #[cfg_attr(
        not(feature = "object-store"),
        allow(dead_code, reason = "open_store and its tests only")
    )]
    pub(crate) fn remotes(&self) -> &Remotes {
        &self.inner.remotes
    }
}

/// Where a slide is: its directory, its path there, whether its reads block their thread, and
/// the whole place as its identity names it.
struct Place {
    dir: Arc<dyn Dir>,
    path: String,
    blocking_io: bool,
    ahead: Ahead,
    /// What names the place for the slide's identity; `None`: nothing does.
    location: Option<Named>,
    /// The store's trace of this open, ended once the open is over.
    trace: Option<Arc<Session>>,
}

/// How a slide's open opens the files its drivers open on first read
/// ([`formats::OpenCtx::open_lazy`]): local files at once (an open is no request there, and
/// their versions name the slide), again by their first read when that open failed for a
/// passing reason; elsewhere by their first read.
fn lazy_companions(place: &Place) -> LazyFiles {
    let dir = Arc::clone(&place.dir);
    if place.blocking_io {
        LazyFiles::NowOrOnRead(dir)
    } else {
        LazyFiles::OnRead(dir)
    }
}

/// A file of no known format is named as it was opened, not by its name in its directory.
fn unknown_as_opened(e: Error, place: &Place) -> Error {
    match (e, &place.location) {
        (Error::UnknownFormat { .. }, Some(Named::Url(url))) => Error::unknown_format(url),
        (Error::UnknownFormat { .. }, Some(Named::Local(path))) => {
            Error::unknown_format(&path.display().to_string())
        }
        (e, _) => e,
    }
}

/// What names the place of a slide.
enum Named {
    /// A local path: the place is named after the open, from the files it opened
    /// ([`local_place`]).
    Local(PathBuf),
    Url(String),
}

/// The place of a local slide, for its identity: the device and inode of the first file the
/// open read, which every path to that file shares and no other file has, so two paths of one
/// file are one slide and two files of one name in two directories are two. The open already
/// knows them (the file's version), where the canonical path cost a `readlink` per component of
/// the path. A file system that gives no inode (`0`), or a slide with no version of its first
/// file, is named by its canonical path.
pub(super) fn local_place(versions: &[Option<Version>], path: PathBuf) -> String {
    match versions.first() {
        Some(Some(Version::Local { dev, ino, .. })) if *ino != 0 => format!("file-id:{dev}:{ino}"),
        _ => {
            let full = std::fs::canonicalize(&path)
                .or_else(|_| std::path::absolute(&path))
                .unwrap_or(path);
            format!("file://{}", full.display())
        }
    }
}
