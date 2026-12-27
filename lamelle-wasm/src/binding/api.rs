//! The module's exports, run in a worker of `lamelle.js`'s pool: `Engine`, an engine the page
//! holds as a JavaScript object (no default engine of the thread), and `Slide`.

use std::{rc::Rc, sync::Arc};

use bytes::Bytes;

use js_sys::{Array, Object, Promise, Reflect, Uint8Array};
use lamelle::{
    Engine, Histogram, Level, Location, ReadRequest, Slide, TileGrid, UnknownZarrCodec, ZarrCodec,
};
use tracing::level_filters::LevelFilter;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};
use tracing_web::MakeWebConsoleWriter;
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};
use wasm_bindgen_futures::future_to_promise;
use web_sys::AbortSignal;

use super::{
    cancel::cancellable,
    convert::{index, int, level, num_field, pixel_format, pixels, set, signal_of, size},
    disk::Disk,
    errors::{err, invalid},
    fetch::EventLoop,
    fetch::Requests,
    paths,
    rules::requests_of_a_worker,
    seed,
    shared::Page,
    source::{Fetched, Sources},
    sources,
};

/// MiB as bytes, for the cache budgets the page gives.
fn mib(options: &JsValue, k: &str) -> Result<Option<u64>, JsValue> {
    Ok(num_field(options, k)?.map(|m| m.saturating_mul(1 << 20)))
}

/// The codecs of Zarr chunks by the caller's names, from `zarrCodecs`.
fn zarr_codecs(options: &JsValue) -> Result<Vec<(String, ZarrCodec)>, JsValue> {
    let names = Reflect::get(options, &"zarrCodecs".into()).unwrap_or(JsValue::UNDEFINED);
    let Some(names) = names.dyn_ref::<Object>() else {
        return Ok(Vec::new());
    };
    let mut codecs = Vec::new();
    for name in Object::keys(names).iter().filter_map(|k| k.as_string()) {
        let codec = super::convert::string_field(names, &name).unwrap_or_default();
        let codec = codec
            .parse()
            .map_err(|e: UnknownZarrCodec| invalid(&format!("zarrCodecs: {codec:?} is {e}")))?;
        codecs.push((name, codec));
    }
    Ok(codecs)
}

/// lamelle's events on the console from `logLevel` (`"off"`, `"error"`, `"warn"` (the
/// default), `"info"`, `"debug"`): once per worker, the first engine's level kept.
fn logger(options: &JsValue) -> Result<(), JsValue> {
    let level = super::convert::string_field(options, "logLevel").unwrap_or_else(|| "warn".into());
    let level = match level.as_str() {
        "off" => return Ok(()),
        "error" => LevelFilter::ERROR,
        "warn" => LevelFilter::WARN,
        "info" => LevelFilter::INFO,
        "debug" => LevelFilter::DEBUG,
        l => {
            return Err(invalid(&format!(
                "logLevel {l:?}: off, error, warn, info or debug"
            )));
        }
    };
    let console = tracing_subscriber::fmt::layer()
        .with_ansi(false)
        .without_time()
        .with_writer(MakeWebConsoleWriter::new());
    // a second engine of the worker keeps the first subscriber
    let _ = tracing_subscriber::registry()
        .with(console)
        .with(level)
        .try_init();
    Ok(())
}

/// One engine: its caches, its store, its decode work, all on this worker's thread.
#[wasm_bindgen(js_name = Engine)]
pub struct JsEngine {
    engine: Engine,
    /// Ranges of URLs shared with the page's other workers.
    share: bool,
    /// The parsed tables other workers gave.
    page: Arc<Page>,
    /// Ranges of URLs kept across visits.
    disk: Option<Rc<Disk>>,
    /// How requests are sent.
    how: Requests,
    /// Bytes an open keeps for the other workers at most.
    seed_bytes: u64,
}

#[wasm_bindgen(js_class = Engine)]
impl JsEngine {
    /// An engine. `options` (every field optional, sizes in MiB): `tileCacheMiB`,
    /// `metadataCacheMiB`, `blockCacheMiB`, `deepZoomCacheMiB`, `diskCacheMiB` (ranges of URLs
    /// with a strong ETag kept across visits in the browser's private storage, every worker's
    /// together; 0 or absent: off); `requestTimeoutMs` (one request's deadline, more than 0
    /// and at most 120000, default 30000), `maxRetries` (tries again of a request that met no
    /// answer, throttling or a server error, default 3, at most 10), `maxRequests` (requests in
    /// flight at once, every worker's together, default 64), `workers` (how many workers share
    /// them, default 1), `seedMiB` (what an open keeps for the other workers at most, default 0),
    /// `logLevel` (lamelle's records on
    /// the console, default "warn"), `hedge` (false: no twin of a slow request),
    /// `maxRegionMiB` (the largest read, default 1024), `maxBlockKiB` (the largest block a
    /// read fetches, 4 to 65536, rounded down to a power of two; absent or 0: each format's
    /// own, 1 MiB for most), `readaheadMiB` (the most bytes asked for ahead of a slide's reads,
    /// 0 to 256, default 8); `zarrCodecs` (the codec that decodes the Zarr chunks stored under a
    /// name of the caller's, by that name); `shareBytes`: ranges of URLs are asked of the page's other workers
    /// before they are fetched (a pool of several workers).
    #[wasm_bindgen(constructor)]
    pub fn new(options: JsValue) -> Result<JsEngine, JsValue> {
        let page = Arc::new(Page::default());
        let mut b = Engine::builder()
            .threads(1)
            .spawner(Arc::new(EventLoop))
            .shared_tables(page.clone());
        if let Some(n) = mib(&options, "tileCacheMiB")? {
            b = b.tile_cache(n);
        }
        if let Some(n) = mib(&options, "metadataCacheMiB")? {
            b = b.metadata_cache(n);
        }
        if let Some(n) = mib(&options, "deepZoomCacheMiB")? {
            b = b.deepzoom_cache(n);
        }
        let mut store = lamelle::StoreOptions::default();
        if let Some(n) = mib(&options, "blockCacheMiB")? {
            store = store.block_cache_bytes(lamelle::ByteSize::bytes(n));
        }
        if let Some(k) = num_field(&options, "maxBlockKiB")? {
            store = store.max_block_bytes(lamelle::ByteSize::bytes(k.saturating_mul(1 << 10)));
        }
        let count = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
        let total = num_field(&options, "maxRequests")?.map(count);
        let workers = num_field(&options, "workers")?.map_or(1, count);
        store = store.max_requests(requests_of_a_worker(total, workers));
        if let Some(n) = mib(&options, "readaheadMiB")? {
            store = store.readahead(lamelle::ByteSize::bytes(n));
        }
        if let Some(ms) = num_field(&options, "requestTimeoutMs")? {
            store = store.request_timeout(std::time::Duration::from_millis(ms));
        }
        if let Some(n) = num_field(&options, "maxRetries")? {
            store.max_retries = usize::try_from(n).unwrap_or(usize::MAX);
        }
        if Reflect::get(&options, &"hedge".into()).is_ok_and(|v| v.as_bool() == Some(false)) {
            store = store.hedge(false);
        }
        // the engine checks these as the store options it builds with (the core's bounds)
        let how = Requests::of(&store);
        b = b.store(store);
        if let Some(n) = mib(&options, "maxRegionMiB")? {
            let mut limits = lamelle::Limits::default();
            limits.read_bytes = lamelle::ByteSize::bytes(n);
            b = b.limits(limits);
        }
        for (name, codec) in zarr_codecs(&options)? {
            b = b.zarr_codec(name, codec);
        }
        logger(&options)?;
        let share = Reflect::get(&options, &"shareBytes".into()).is_ok_and(|v| v.is_truthy());
        let disk = Disk::new(mib(&options, "diskCacheMiB")?.unwrap_or(0)).map(Rc::new);
        Ok(JsEngine {
            engine: b.build().map_err(err)?,
            share,
            page,
            disk,
            how,
            seed_bytes: mib(&options, "seedMiB")?.unwrap_or(0),
        })
    }

    /// Keeps the parsed table `key` another worker built (the page's `shared-put`).
    pub fn share(&self, key: String, bytes: &Uint8Array) {
        self.page.put(key, Bytes::from(bytes.to_vec()));
    }

    /// Opens the slide of `source` (`{ url }`, `{ manifest, path }`, `{ files, path }` or
    /// `{ blob, name }`). `options`: `{ signal, seed, keepSeed }`: `seed`, what another worker's
    /// open of the same slide fetched, answers this open's requests; with `keepSeed`, what this
    /// open fetches is kept for [`JsSlide::seed`]. A promise of the slide.
    pub fn open(&self, source: JsValue, options: JsValue) -> Promise {
        let engine = self.engine.clone();
        let share = self.share;
        let disk = self.disk.clone();
        let how = self.how.clone();
        let seed_bytes = self.seed_bytes;
        future_to_promise(async move {
            let signal = signal_of(&options);
            let (files, path, folder) = sources::of(&source)?;
            let path = match path {
                Some(p) => p,
                None => paths::slide_path(files.iter().map(|(p, _)| p.as_str()))
                    .ok_or_else(super::errors::no_slide)?,
            };
            #[allow(
                clippy::arc_with_non_send_sync,
                reason = "a browser engine runs on one thread"
            )]
            let src = Arc::new(Sources::new(files, folder, share, disk, how));
            let planted = Reflect::get(&options, &"seed".into()).unwrap_or(JsValue::UNDEFINED);
            if planted.is_object() {
                src.plant(seed::from_js(&planted)?);
            }
            let keep = Reflect::get(&options, &"keepSeed".into()).is_ok_and(|v| v.is_truthy());
            if keep {
                src.record(seed_bytes);
            }
            let dir = engine.backend_dir(src.clone(), "").map_err(err)?;
            let opened = cancellable(signal.as_ref(), async {
                engine
                    .open_async(Location::Dir(dir, path))
                    .await
                    .map_err(err)
            })
            .await;
            let fetched = src.recorded();
            src.unplant();
            Ok(JsValue::from(JsSlide {
                slide: opened?,
                seed: keep.then_some(fetched),
            }))
        })
    }

    /// Worker-local snapshot. The page merges histogram buckets before estimating quantiles.
    pub fn stats(&self) -> Object {
        let s = self.engine.stats();
        let o = Object::new();
        let reads = Object::new();
        for (f, n) in [
            ("reads", s.reads.latency.count()),
            ("pixels", s.reads.pixels),
            ("failed", s.reads.failed),
            ("cancelled", s.reads.cancelled),
        ] {
            set(&reads, f, &(n as f64).into());
        }
        set(&reads, "latency", &histogram(&s.reads.latency, true));
        set(&o, "reads", &reads);
        let pool = Object::new();
        set(&pool, "threads", &(s.pool.threads as f64).into());
        set(&pool, "queued", &(s.pool.queued as f64).into());
        set(&pool, "reads", &(s.pool.reads as f64).into());
        set(&pool, "callerJobs", &(s.pool.caller_jobs as f64).into());
        set(&pool, "callerMs", &(s.pool.caller_ns as f64 / 1e6).into());
        set(&pool, "decode", &histogram(&s.pool.decode, true));
        set(&pool, "wait", &histogram(&s.pool.wait, true));
        set(&o, "pool", &pool);
        let pixels = Object::new();
        set(&pixels, "bytes", &(s.pixel_bytes as f64).into());
        set(&pixels, "peakBytes", &(s.peak_pixel_bytes as f64).into());
        set(&pixels, "idleBytes", &(s.idle_pixel_bytes as f64).into());
        set(&o, "pixels", &pixels);
        set(&o, "pinnedSlideIds", &(s.pinned_slide_ids as f64).into());
        set(
            &o,
            "retainedSlideIds",
            &(s.retained_slide_ids as f64).into(),
        );
        for (k, c) in [
            ("tiles", s.tiles),
            ("metadata", s.metadata),
            ("deepzoom", s.deepzoom),
        ] {
            let v = Object::new();
            for (f, n) in [
                ("bytes", c.bytes),
                ("budget", c.budget),
                ("entries", c.entries),
                ("hits", c.hits),
                ("misses", c.misses),
                ("uncachedRegions", c.uncached_regions),
            ] {
                set(&v, f, &(n as f64).into());
            }
            set(&o, k, &v);
        }
        if let Some(st) = s.store {
            let v = Object::new();
            for (f, n) in [
                ("requests", st.requests),
                ("bytesRequested", st.bytes_requested),
                ("merged", st.merged),
                ("blockCacheBytes", st.block_cache_bytes),
                ("blockCacheBudget", st.block_cache_budget),
                ("blocks", st.blocks),
                ("hedges", st.hedges),
                ("prefetches", st.prefetches),
                ("inFlight", st.in_flight),
                ("peakInFlight", st.peak_in_flight),
                ("inFlightBytes", st.in_flight_bytes),
                ("peakInFlightBytes", st.peak_in_flight_bytes),
                ("waiting", st.waiting),
                ("bytesAsked", st.bytes_asked),
                ("bytesRefetched", st.bytes_refetched),
                ("prefetchedBytes", st.prefetched_bytes),
                ("prefetchUsedBytes", st.prefetch_used_bytes),
                ("prefetchUnusedBytes", st.prefetch_unused_bytes),
                ("hedgesWon", st.hedges_won),
                ("failed", st.failed),
                ("cancelled", st.cancelled),
            ] {
                set(&v, f, &(n as f64).into());
            }
            set(&v, "service", &histogram(&st.service, true));
            set(&v, "slotWait", &histogram(&st.slot_wait, true));
            set(&v, "sizes", &histogram(&st.sizes, false));
            set(&o, "store", &v);
        } else {
            set(&o, "store", &JsValue::NULL);
        }
        if let Some(h) = &self.how.hedge {
            let v = Object::new();
            set(&v, "hedges", &(h.hedged() as f64).into());
            set(&o, "requests", &v);
        } else {
            set(&o, "requests", &JsValue::NULL);
        }
        if let Some(d) = &self.disk {
            let (hits, bytes, writes) = d.counts();
            let v = Object::new();
            for (f, n) in [("hits", hits), ("bytes", bytes), ("writes", writes)] {
                set(&v, f, &(n as f64).into());
            }
            set(&o, "disk", &v);
        } else {
            set(&o, "disk", &JsValue::NULL);
        }
        o
    }

    /// Empties the engine's caches.
    pub fn clear(&self) {
        self.engine.clear();
    }
}

/// Raw buckets and exact sample maximum; durations in milliseconds, sizes in bytes.
#[allow(
    clippy::cast_precision_loss,
    reason = "counts and sums as JavaScript numbers"
)]
fn histogram(h: &Histogram, ms: bool) -> Object {
    let o = Object::new();
    set(&o, "count", &(h.count() as f64).into());
    if ms {
        set(&o, "sumMs", &(h.sum() as f64 / 1e6).into());
        set(&o, "maxMs", &(h.max() as f64 / 1e6).into());
    } else {
        set(&o, "sum", &(h.sum() as f64).into());
        set(&o, "max", &(h.max() as f64).into());
    }
    let buckets = Array::new();
    for &c in h.counts() {
        buckets.push(&(c as f64).into());
    }
    set(&o, "buckets", &buckets);
    o
}

/// `[{ width, height, downsample, tileWidth, tileHeight }, ...]`, finest first.
fn levels_of(levels: &[Level]) -> Array {
    let out = Array::new();
    for l in levels {
        let v = Object::new();
        set(&v, "width", &(l.width as f64).into());
        set(&v, "height", &(l.height as f64).into());
        set(&v, "downsample", &l.downsample.into());
        set(&v, "tileWidth", &l.tile_width.into());
        set(&v, "tileHeight", &l.tile_height.into());
        out.push(&v);
    }
    out
}

/// `{ cols, rows, tileWidth, tileHeight }` of a stored tile grid.
fn grid(g: &TileGrid) -> JsValue {
    let v = Object::new();
    set(&v, "cols", &(g.cols() as f64).into());
    set(&v, "rows", &(g.rows() as f64).into());
    set(&v, "tileWidth", &g.tile_width().into());
    set(&v, "tileHeight", &g.tile_height().into());
    v.into()
}

/// The request of a read of `width` x `height` pixels of `level` of `image` from (`x`, `y`), in
/// `coords`, at `reduce`.
#[allow(clippy::too_many_arguments, reason = "the page's call, checked here")]
fn request(
    lvl: f64,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    coords: Option<String>,
    reduce: Option<u8>,
    image: Option<f64>,
) -> Result<ReadRequest, JsValue> {
    let (l, x, y) = (level(lvl)?, int(x, "x")?, int(y, "y")?);
    let (w, h) = (size(width, "width")?, size(height, "height")?);
    let req = if level0(coords)? {
        ReadRequest::at_level0(l, x, y, w, h)
    } else {
        ReadRequest::at_level(l, x, y, w, h)
    };
    Ok(req
        .with_reduce(reduce.unwrap_or(0))
        .with_image(image_index(image)?))
}

/// `v` as an image number: 0 when absent.
fn image_index(v: Option<f64>) -> Result<usize, JsValue> {
    // one past what memory can count is past the last image too
    Ok(usize::try_from(index(v.unwrap_or(0.0), "image")?).unwrap_or(usize::MAX))
}

/// An open slide.
#[wasm_bindgen(js_name = Slide)]
pub struct JsSlide {
    slide: Slide,
    seed: Option<Fetched>,
}

/// Whether `coords` takes `x` and `y` in level-0 pixels: `"level"` (default) or `"level0"`.
fn level0(coords: Option<String>) -> Result<bool, JsValue> {
    match coords.as_deref() {
        None | Some("level") => Ok(false),
        Some("level0") => Ok(true),
        Some(c) => Err(invalid(&format!("coords {c:?}: \"level\" or \"level0\""))),
    }
}

impl JsSlide {
    /// The slide, for the Deep Zoom pyramids made of it.
    pub(super) fn inner(&self) -> &Slide {
        &self.slide
    }
}

#[wasm_bindgen(js_class = Slide)]
impl JsSlide {
    /// Read outcomes for this worker's replica of the open slide.
    pub fn stats(&self) -> Object {
        let s = self.slide.stats();
        let o = Object::new();
        set(&o, "reads", &(s.reads as f64).into());
        set(&o, "readMs", &(s.read_ns as f64 / 1e6).into());
        set(&o, "pixels", &(s.pixels as f64).into());
        set(&o, "failed", &(s.failed as f64).into());
        set(&o, "cancelled", &(s.cancelled as f64).into());
        o
    }

    /// What the open learnt: `{ container, vendor, flavor, mpp, objectivePower, bounds,
    /// background, levels, properties, associated }`.
    pub fn info(&self) -> Object {
        let s = &self.slide;
        let m = s.info();
        let o = Object::new();
        set(&o, "container", &m.container.to_string().into());
        set(
            &o,
            "vendor",
            &m.vendor.map_or(JsValue::NULL, |v| v.name().into()),
        );
        set(&o, "flavor", &m.flavor.into());
        set(
            &o,
            "mpp",
            &m.mpp.map_or(JsValue::NULL, |(x, y)| {
                Array::of2(&x.into(), &y.into()).into()
            }),
        );
        set(
            &o,
            "objectivePower",
            &m.objective_power.map_or(JsValue::NULL, JsValue::from),
        );
        set(
            &o,
            "bounds",
            &m.bounds.map_or(JsValue::NULL, |b| {
                let a = Array::new();
                for v in [b.x as f64, b.y as f64, b.width as f64, b.height as f64] {
                    a.push(&v.into());
                }
                a.into()
            }),
        );
        let bg = Array::new();
        for c in m.background {
            bg.push(&c.into());
        }
        set(&o, "background", &bg);
        set(&o, "levels", &levels_of(s.levels()));
        let props = Object::new();
        for (k, v) in s.properties() {
            set(&props, k, &v.into());
        }
        set(&o, "properties", &props);
        let assoc = Array::new();
        for a in s.associated() {
            let v = Object::new();
            set(&v, "name", &a.name.as_str().into());
            set(&v, "width", &a.width.into());
            set(&v, "height", &a.height.into());
            assoc.push(&v);
        }
        set(&o, "associated", &assoc);
        let images = Array::new();
        for i in s.images() {
            let v = Object::new();
            set(&v, "scene", &i.plane.scene.into());
            set(&v, "z", &i.plane.z.into());
            set(&v, "channel", &i.plane.channel.into());
            set(&v, "time", &i.plane.time.into());
            set(&v, "channels", &i.sample.channels.into());
            let bytes = i.sample.sample.bytes() as f64;
            set(&v, "bytesPerSample", &bytes.into());
            set(&v, "levels", &levels_of(&i.levels));
            images.push(&v);
        }
        set(&o, "images", &images);
        o
    }

    /// A promise of `width` x `height` pixels of `level` of `image` (0: the main one) from
    /// (`x`, `y`): `{ width, height, data }` in `format` (`"rgba"` by default, alpha 0 where
    /// the slide has no data; `"rgb"`, `"bgra"`, `"gray"`, or the native 16-bit `"gray16"` and
    /// `"rgb16"` of a slide stored so, `data` then a `Uint16Array`). `coords`: `"level"`
    /// (default, `x` and `y` in the level's pixels) or `"level0"` (in level-0 pixels, as
    /// OpenSlide's `read_region`; the size stays in the level's pixels). `signal` cancels the
    /// read.
    #[allow(clippy::too_many_arguments, reason = "the page's call, checked here")]
    pub fn read(
        &self,
        lvl: f64,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        format: Option<String>,
        coords: Option<String>,
        reduce: Option<u8>,
        image: Option<f64>,
        signal: Option<AbortSignal>,
    ) -> Promise {
        let slide = self.slide.clone();
        future_to_promise(async move {
            let req = request(lvl, x, y, width, height, coords, reduce, image)?
                .with_format(pixel_format(format)?);
            let img = cancellable(signal.as_ref(), async {
                slide.read_async(req).await.map_err(err)
            })
            .await?;
            Ok(pixels(&img).into())
        })
    }

    /// A promise of whether the window of the read with these arguments meets a region holding
    /// data. `signal` cancels it.
    #[wasm_bindgen(js_name = hasData)]
    #[allow(clippy::too_many_arguments, reason = "the page's call, checked here")]
    pub fn has_data(
        &self,
        lvl: f64,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        coords: Option<String>,
        reduce: Option<u8>,
        image: Option<f64>,
        signal: Option<AbortSignal>,
    ) -> Promise {
        let slide = self.slide.clone();
        future_to_promise(async move {
            let req = request(lvl, x, y, width, height, coords, reduce, image)?;
            let has = cancellable(signal.as_ref(), async {
                slide.has_data_of_async(req).await.map_err(err)
            })
            .await?;
            Ok(has.into())
        })
    }

    /// A promise of the associated image `name` (`info().associated`) in `format`, as
    /// [`JsSlide::read`] (RGB images: `"rgba"` and `"bgra"` are opaque).
    #[wasm_bindgen(js_name = readAssociated)]
    pub fn read_associated(
        &self,
        name: String,
        format: Option<String>,
        signal: Option<AbortSignal>,
    ) -> Promise {
        let slide = self.slide.clone();
        future_to_promise(async move {
            let format = pixel_format(format)?;
            let img = cancellable(signal.as_ref(), async {
                slide.read_associated_async(&name).await.map_err(err)
            })
            .await?;
            Ok(pixels(&img.into_format(format).map_err(err)?).into())
        })
    }

    /// A promise of the regions of `level` of `image` (0: the main one) that hold data:
    /// `[[x, y, width, height], ...]`. `signal` cancels it.
    #[wasm_bindgen(js_name = dataRegions)]
    pub fn data_regions(
        &self,
        lvl: f64,
        image: Option<f64>,
        signal: Option<AbortSignal>,
    ) -> Promise {
        let slide = self.slide.clone();
        future_to_promise(async move {
            let (lvl, image) = (level(lvl)?, image_index(image)?);
            let r = cancellable(signal.as_ref(), async {
                slide
                    .image_data_regions_async(image, lvl)
                    .await
                    .map_err(err)
            })
            .await?;
            let out = Array::new();
            for r in r {
                let a = Array::new();
                for v in [r.x as f64, r.y as f64, r.width as f64, r.height as f64] {
                    a.push(&v.into());
                }
                out.push(&a);
            }
            Ok(out.into())
        })
    }

    /// A promise of the ICC profile's bytes, `null` without one. `signal` cancels it.
    pub fn icc(&self, signal: Option<AbortSignal>) -> Promise {
        let slide = self.slide.clone();
        future_to_promise(async move {
            let icc = cancellable(signal.as_ref(), async {
                slide.icc_profile_async().await.map_err(err)
            })
            .await?;
            Ok(match icc {
                Some(b) => Uint8Array::from(b.as_ref()).into(),
                None => JsValue::NULL,
            })
        })
    }

    /// A promise of the whole slide within `max_width` x `max_height`, its aspect ratio kept,
    /// resized from the coarsest level large enough: `{ width, height, data }` in `format`, as
    /// [`JsSlide::read`] (opaque). `signal` cancels it.
    pub fn thumbnail(
        &self,
        max_width: f64,
        max_height: f64,
        format: Option<String>,
        signal: Option<AbortSignal>,
    ) -> Promise {
        let slide = self.slide.clone();
        future_to_promise(async move {
            let (w, h) = (size(max_width, "maxWidth")?, size(max_height, "maxHeight")?);
            let format = pixel_format(format)?;
            let img = cancellable(signal.as_ref(), async {
                slide.thumbnail_async(w, h).await.map_err(err)
            })
            .await?;
            Ok(pixels(&img.into_format(format).map_err(err)?).into())
        })
    }

    /// The stored tile grid of every level of every image, `[image][level]`:
    /// `{ cols, rows, tileWidth, tileHeight }`, `null` for a level not stored as a grid. The
    /// page answers `tiles` from it, and the pool sends the reads of one chunk (for NDPI and
    /// VMS, one block) to one worker, so the chunk is fetched and decoded once.
    pub fn grids(&self) -> Array {
        let out = Array::new();
        for (i, image) in self.slide.images().iter().enumerate() {
            let levels = Array::new();
            for l in 0..image.levels.len() {
                let g = self.slide.image_tiles(i, l);
                levels.push(&g.map_or(JsValue::NULL, |g| grid(&g)));
            }
            out.push(&levels);
        }
        out
    }

    /// What this slide's open fetched, once (`keepSeed`): `{ metas, pieces }`, for the other
    /// workers' opens. `null` after the first call or without `keepSeed`.
    pub fn seed(&mut self) -> JsValue {
        self.seed.take().map_or(JsValue::NULL, |s| seed::to_js(&s))
    }
}
