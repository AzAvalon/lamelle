//! `Engine`: the caches, threads and settings that slides are opened on.

use std::{path::PathBuf, time::Duration};

use lamelle::{
    ByteSize, DiskCache, Histogram, Limits, LocalOptions, Location, OpenOptions, StoreOptions,
    UnknownZarrCodec, ZarrCodec,
};
use pyo3::{
    exceptions::{PyTypeError, PyValueError},
    prelude::*,
    types::{PyBool, PyDict, PyMapping, PyString},
};

use crate::{
    args::Int,
    error::OrRaise,
    native::Native,
    slide::Slide,
    wait::{Born, wait},
};

/// The caches, decode threads, limits and storage settings that slides are opened on. Two
/// engines share nothing: each has its own threads and budgets.
#[pyclass(frozen, module = "lamelle")]
pub(crate) struct Engine {
    inner: Native<lamelle::Engine>,
    born: Born,
    /// The settings it was built with, for `config()`.
    settings: Settings,
}

/// What `config()` reads back that the engine does not report itself.
struct Settings {
    local: LocalOptions,
    store: StoreOptions,
    zarr_codecs: Vec<(String, ZarrCodec)>,
}

/// A size in bytes: an integer, or a string such as `"512MiB"`, `"1GiB"`, `"2GB"`. A negative
/// integer raises `ValueError`; another type, `TypeError`.
fn bytes(v: &Bound<'_, PyAny>, name: &str) -> PyResult<u64> {
    if let Ok(n) = v.extract::<Int>() {
        return n.count(name);
    }
    let s: String = v.extract().map_err(|_| {
        PyTypeError::new_err(format!(
            "{name} must be a number of bytes or a string like \"1GiB\""
        ))
    })?;
    let t = s.trim();
    let digits = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(digits);
    let unit: u64 = match unit.trim() {
        "" | "B" => 1,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        "TiB" => 1 << 40,
        "KB" | "kB" => 1_000,
        "MB" => 1_000_000,
        "GB" => 1_000_000_000,
        "TB" => 1_000_000_000_000,
        _ => {
            return Err(PyValueError::new_err(format!(
                "{name}: unknown unit in {s:?}"
            )));
        }
    };
    let num: f64 = num
        .parse()
        .map_err(|_| PyValueError::new_err(format!("{name}: no number in {s:?}")))?;
    let total = num * unit as f64;
    if !(0.0..=u64::MAX as f64).contains(&total) || total.fract() != 0.0 {
        return Err(PyValueError::new_err(format!(
            "{name}: {s:?} is not a whole number of bytes"
        )));
    }
    Ok(total as u64)
}

fn seconds(v: f64, name: &str) -> PyResult<Duration> {
    Duration::try_from_secs_f64(v)
        .map_err(|_| PyValueError::new_err(format!("{name} must be seconds, not {v}")))
}

/// Where a slide is: a `str` is a URL when it starts with `scheme://`, a path otherwise; an
/// `os.PathLike` is a path. With it, the location as text, for pickling: `None` for a path
/// that is not valid UTF-8 (written as text it would name another file).
pub(crate) fn location(v: &Bound<'_, PyAny>) -> PyResult<(Location, Option<String>)> {
    if let Ok(s) = v.cast::<PyString>() {
        let s = s.to_str()?.to_owned();
        return Ok((Location::from(s.as_str()), Some(s)));
    }
    let p: PathBuf = v
        .extract()
        .map_err(|_| PyTypeError::new_err("location must be a str or an os.PathLike"))?;
    let shown = p.to_str().map(str::to_owned);
    Ok((Location::Path(p), shown))
}

/// Local file access settings.
#[pyclass(frozen, module = "lamelle", name = "LocalOptions")]
pub(crate) struct PyLocal(LocalOptions);

#[pymethods]
impl PyLocal {
    #[new]
    #[pyo3(signature = (*, mmap = None))]
    fn new(mmap: Option<bool>) -> Self {
        let local = LocalOptions::default();
        Self(mmap.map_or(local, |on| local.mmap(on)))
    }

    fn __repr__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        PyString::new(py, "LocalOptions(mmap={!r})").call_method1("format", (self.0.mmap,))
    }
}

/// Persistent cache of bytes fetched from remote stores.
#[pyclass(frozen, module = "lamelle", name = "DiskCache")]
pub(crate) struct PyDisk(DiskCache);

#[pymethods]
impl PyDisk {
    #[new]
    #[pyo3(signature = (*, directory, max_size = None, keep = None, whole_object_size = None))]
    fn new(
        directory: PathBuf,
        max_size: Option<Bound<'_, PyAny>>,
        keep: Option<bool>,
        whole_object_size: Option<Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let mut cache = DiskCache::new(directory);
        if let Some(size) = max_size {
            cache = cache.max_bytes(ByteSize::bytes(bytes(&size, "max_size")?));
        }
        if let Some(keep) = keep {
            cache = cache.keep(keep);
        }
        if let Some(size) = whole_object_size {
            let size = ByteSize::bytes(bytes(&size, "whole_object_size")?);
            cache = cache.whole_object_bytes(size);
        }
        Ok(Self(cache))
    }

    fn __repr__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        disk_cache_repr(py, &self.0)
    }
}

/// `cache` as the call that makes it, each value as Python shows it.
fn disk_cache_repr<'py>(py: Python<'py>, cache: &DiskCache) -> PyResult<Bound<'py, PyAny>> {
    PyString::new(
        py,
        "DiskCache(directory={!r}, max_size={!r}, keep={!r}, whole_object_size={!r})",
    )
    .call_method1(
        "format",
        (
            cache.dir.as_os_str(),
            cache.max_bytes.as_bytes(),
            cache.keep,
            cache.whole_object_bytes.as_bytes(),
        ),
    )
}

/// Remote storage settings. Timeouts are seconds; sizes are bytes or strings like "1GiB".
#[pyclass(frozen, module = "lamelle", name = "StoreOptions")]
pub(crate) struct PyStore(StoreOptions);

#[pymethods]
impl PyStore {
    #[new]
    #[pyo3(signature = (*,
        io_threads = None,
        max_requests = None,
        max_requests_per_backend = None,
        request_timeout = None,
        retries = None,
        retry_timeout = None,
        block_cache = None,
        max_block = None,
        hedge = None,
        readahead = None,
        disk_cache = None, open_traces_dir = None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        io_threads: Option<Int>,
        max_requests: Option<Int>,
        max_requests_per_backend: Option<Int>,
        request_timeout: Option<f64>,
        retries: Option<Int>,
        retry_timeout: Option<f64>,
        block_cache: Option<Bound<'_, PyAny>>,
        max_block: Option<Bound<'_, PyAny>>,
        hedge: Option<bool>,
        readahead: Option<Bound<'_, PyAny>>,
        disk_cache: Option<&PyDisk>,
        open_traces_dir: Option<PathBuf>,
    ) -> PyResult<Self> {
        let mut store = StoreOptions::default();
        if let Some(n) = io_threads {
            store = store.io_threads(n.count("io_threads")?);
        }
        if let Some(n) = max_requests {
            store = store.max_requests(n.count("max_requests")?);
        }
        if let Some(n) = max_requests_per_backend {
            store = store.max_requests_per_backend(n.count("max_requests_per_backend")?);
        }
        if let Some(t) = request_timeout {
            store = store.request_timeout(seconds(t, "request_timeout")?);
        }
        if retries.is_none() && retry_timeout.is_some() {
            return Err(PyValueError::new_err("retry_timeout needs retries"));
        }
        if let Some(n) = retries {
            store.max_retries = n.count("retries")?;
        }
        if let Some(t) = retry_timeout {
            store.retry_timeout = seconds(t, "retry_timeout")?;
        }
        if let Some(v) = block_cache {
            store = store.block_cache_bytes(ByteSize::bytes(bytes(&v, "block_cache")?));
        }
        if let Some(v) = max_block {
            store = store.max_block_bytes(ByteSize::bytes(bytes(&v, "max_block")?));
        }
        if let Some(on) = hedge {
            store = store.hedge(on);
        }
        if let Some(v) = readahead {
            if v.is_instance_of::<PyBool>() {
                return Err(PyTypeError::new_err(
                    "readahead is a number of bytes or a string like \"8MiB\" (the default): \
                     use 0 instead of False, and leave it out instead of True",
                ));
            }
            store = store.readahead(ByteSize::bytes(bytes(&v, "readahead")?));
        }
        if let Some(cache) = disk_cache {
            store = store.disk_cache(Some(cache.0.clone()));
        }
        if open_traces_dir.is_some() {
            store = store.open_traces(open_traces_dir);
        }
        Ok(Self(store))
    }

    fn __repr__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let s = &self.0;
        let disk_cache = match &s.disk_cache {
            Some(cache) => disk_cache_repr(py, cache)?,
            None => PyString::new(py, "None").into_any(),
        };
        PyString::new(
            py,
            "StoreOptions(io_threads={!r}, max_requests={!r}, max_requests_per_backend={!r}, \
             request_timeout={!r}, retries={!r}, retry_timeout={!r}, block_cache={!r}, \
             max_block={!r}, hedge={!r}, readahead={!r}, disk_cache={}, open_traces_dir={!r})",
        )
        .call_method1(
            "format",
            (
                s.io_threads,
                s.max_requests,
                s.max_requests_per_backend,
                s.request_timeout.as_secs_f64(),
                s.max_retries,
                s.retry_window().as_secs_f64(),
                s.block_cache_bytes.as_bytes(),
                s.max_block_bytes.as_bytes(),
                s.hedge,
                s.readahead.as_bytes(),
                disk_cache,
                s.open_traces.as_ref().map(|dir| dir.as_os_str()),
            ),
        )
    }
}

#[pymethods]
impl Engine {
    /// An engine. Each setting left out keeps its default; sizes are bytes or strings such as
    /// `"1GiB"`.
    #[new]
    #[pyo3(signature = (
        *,
        tile_cache = None,
        metadata_cache = None,
        deepzoom_cache = None,
        threads = None,
        local = None, store = None,
        limits = None,
        zarr_codecs = None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        py: Python<'_>,
        tile_cache: Option<Bound<'_, PyAny>>,
        metadata_cache: Option<Bound<'_, PyAny>>,
        deepzoom_cache: Option<Bound<'_, PyAny>>,
        threads: Option<Int>,
        local: Option<&PyLocal>,
        store: Option<&PyStore>,
        limits: Option<Bound<'_, PyMapping>>,
        zarr_codecs: Option<Bound<'_, PyMapping>>,
    ) -> PyResult<Engine> {
        crate::logs::refresh(py);
        let mut b = lamelle::Engine::builder();
        if let Some(v) = tile_cache {
            b = b.tile_cache(bytes(&v, "tile_cache")?);
        }
        if let Some(v) = metadata_cache {
            b = b.metadata_cache(bytes(&v, "metadata_cache")?);
        }
        if let Some(v) = deepzoom_cache {
            b = b.deepzoom_cache(bytes(&v, "deepzoom_cache")?);
        }
        if let Some(n) = threads {
            b = b.threads(n.count("threads")?);
        }
        let local = local.map(|v| v.0).unwrap_or_default();
        let store = store.map(|v| v.0.clone()).unwrap_or_default();
        b = b.local(local);
        b = b.store(store.clone());
        let limits = match limits {
            Some(l) => limits_of(&l)?,
            None => Limits::DEFAULT,
        };
        b = b.limits(limits);
        let zarr_codecs = match zarr_codecs {
            Some(names) => zarr_codecs_of(&names)?,
            None => Vec::new(),
        };
        for (name, codec) in &zarr_codecs {
            b = b.zarr_codec(name.as_str(), *codec);
        }
        let inner = py.detach(|| b.build()).or_raise(py)?;
        let born = Born::here();
        Ok(Engine {
            inner: Native::new(inner, born),
            born,
            settings: Settings {
                local,
                store,
                zarr_codecs,
            },
        })
    }

    /// The engine of one of `engines` processes that read side by side: the default settings, its
    /// caches and threads divided between them (`lamelle.torch`).
    #[staticmethod]
    fn _one_of(py: Python<'_>, engines: usize) -> PyResult<Engine> {
        crate::logs::refresh(py);
        let local = LocalOptions::default();
        let store = StoreOptions::default().one_of(engines);
        let b = lamelle::Engine::builder()
            .one_of(engines)
            .store(store.clone());
        let inner = py.detach(|| b.build()).or_raise(py)?;
        let born = Born::here();
        Ok(Engine {
            inner: Native::new(inner, born),
            born,
            settings: Settings {
                local,
                store,
                zarr_codecs: Vec::new(),
            },
        })
    }

    /// Opens a slide: a path, or an `s3://`, `gs://`, `az://`, `abfs(s)://` or `http(s)://`
    /// URL. `mmap` overrides the engine's choice for a local slide.
    #[pyo3(signature = (location, *, mmap = None))]
    fn open(
        &self,
        py: Python<'_>,
        location: &Bound<'_, PyAny>,
        mmap: Option<bool>,
    ) -> PyResult<Slide> {
        self.born.check_threads(py)?;
        crate::logs::refresh(py);
        let (loc, shown) = self::location(location)?;
        let local = matches!(loc, Location::Path(_));
        let opts = mmap.map_or_else(OpenOptions::default, |on| {
            OpenOptions::default().with_mmap(on)
        });
        let engine = lamelle::Engine::clone(&self.inner);
        let inner =
            wait(py, async move { engine.open_with_async(loc, opts).await })?.or_raise(py)?;
        Ok(Slide::new(inner, shown, local, mmap, self.born))
    }

    /// Detached snapshot of reads, caches, decode jobs and storage across all opens.
    /// Durations are in seconds, sizes in bytes. Concurrent updates may span fields.
    fn stats<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        self.born.check(py)?;
        let s = py.detach(|| self.inner.stats());
        let out = PyDict::new(py);
        out.set_item("pixel_bytes", s.pixel_bytes)?;
        out.set_item("peak_pixel_bytes", s.peak_pixel_bytes)?;
        out.set_item("idle_pixel_bytes", s.idle_pixel_bytes)?;
        out.set_item("pinned_slide_ids", s.pinned_slide_ids)?;
        out.set_item("retained_slide_ids", s.retained_slide_ids)?;
        for (name, c) in [
            ("tiles", s.tiles),
            ("metadata", s.metadata),
            ("deepzoom", s.deepzoom),
        ] {
            let d = PyDict::new(py);
            d.set_item("bytes", c.bytes)?;
            d.set_item("budget", c.budget)?;
            d.set_item("entries", c.entries)?;
            d.set_item("hits", c.hits)?;
            d.set_item("misses", c.misses)?;
            d.set_item("uncached_regions", c.uncached_regions)?;
            out.set_item(name, d)?;
        }
        let pool = PyDict::new(py);
        pool.set_item("threads", s.pool.threads)?;
        pool.set_item("queued", s.pool.queued)?;
        pool.set_item("reads", s.pool.reads)?;
        pool.set_item("decode", histogram(py, &s.pool.decode, Unit::Seconds)?)?;
        pool.set_item("busy_seconds", ns_as_seconds(s.pool.decode.sum()))?;
        pool.set_item("caller_jobs", s.pool.caller_jobs)?;
        pool.set_item("caller_seconds", ns_as_seconds(s.pool.caller_ns))?;
        pool.set_item("wait", histogram(py, &s.pool.wait, Unit::Seconds)?)?;
        out.set_item("pool", pool)?;
        let reads = PyDict::new(py);
        reads.set_item("reads", s.reads.latency.count())?;
        reads.set_item("pixels", s.reads.pixels)?;
        reads.set_item("failed", s.reads.failed)?;
        reads.set_item("cancelled", s.reads.cancelled)?;
        reads.set_item("latency", histogram(py, &s.reads.latency, Unit::Seconds)?)?;
        out.set_item("reads", reads)?;
        match s.store {
            Some(st) => {
                let d = PyDict::new(py);
                d.set_item("requests", st.requests)?;
                d.set_item("bytes_requested", st.bytes_requested)?;
                d.set_item("merged", st.merged)?;
                d.set_item("block_cache_bytes", st.block_cache_bytes)?;
                d.set_item("block_cache_budget", st.block_cache_budget)?;
                d.set_item("blocks", st.blocks)?;
                d.set_item("hedges", st.hedges)?;
                d.set_item("disk_hits", st.disk_hits)?;
                d.set_item("disk_hit_bytes", st.disk_hit_bytes)?;
                d.set_item("disk_bytes", st.disk_bytes)?;
                d.set_item("disk_skipped_bytes", st.disk_skipped_bytes)?;
                d.set_item("prefetches", st.prefetches)?;
                d.set_item("in_flight", st.in_flight)?;
                d.set_item("peak_in_flight", st.peak_in_flight)?;
                d.set_item("in_flight_bytes", st.in_flight_bytes)?;
                d.set_item("peak_in_flight_bytes", st.peak_in_flight_bytes)?;
                d.set_item("io_busy_seconds", ns_as_seconds(st.io_busy_ns))?;
                d.set_item("waiting", st.waiting)?;
                d.set_item("service", histogram(py, &st.service, Unit::Seconds)?)?;
                d.set_item("slot_wait", histogram(py, &st.slot_wait, Unit::Seconds)?)?;
                d.set_item("sizes", histogram(py, &st.sizes, Unit::Bytes)?)?;
                d.set_item("bytes_asked", st.bytes_asked)?;
                d.set_item("bytes_refetched", st.bytes_refetched)?;
                d.set_item("prefetched_bytes", st.prefetched_bytes)?;
                d.set_item("prefetch_used_bytes", st.prefetch_used_bytes)?;
                d.set_item("prefetch_unused_bytes", st.prefetch_unused_bytes)?;
                d.set_item("hedges_won", st.hedges_won)?;
                d.set_item("failed", st.failed)?;
                d.set_item("cancelled", st.cancelled)?;
                d.set_item("retries", st.retries)?;
                d.set_item("throttled", st.throttled)?;
                d.set_item("server_errors", st.server_errors)?;
                d.set_item("transport_errors", st.transport_errors)?;
                out.set_item("store", d)?;
            }
            None => out.set_item("store", py.None())?,
        }
        Ok(out)
    }

    /// The settings in force, as a flat read-out: sizes in bytes, durations in seconds, the
    /// limits as a dict. Not keyword arguments of `Engine()`: the storage settings it reads out
    /// are given to `Engine()` grouped in `LocalOptions`, `StoreOptions` and `DiskCache`.
    fn config<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        self.born.check(py)?;
        let s = py.detach(|| self.inner.stats());
        let (st, l) = (&self.settings.store, &self.inner.limits());
        let d = PyDict::new(py);
        d.set_item("tile_cache", s.tiles.budget)?;
        d.set_item("metadata_cache", s.metadata.budget)?;
        d.set_item("deepzoom_cache", s.deepzoom.budget)?;
        d.set_item("threads", s.pool.threads)?;
        d.set_item("mmap", self.settings.local.mmap)?;
        d.set_item("io_threads", st.io_threads)?;
        d.set_item("max_requests", st.max_requests)?;
        d.set_item("max_requests_per_backend", st.max_requests_per_backend)?;
        d.set_item("request_timeout", st.request_timeout.as_secs_f64())?;
        d.set_item("retries", st.max_retries)?;
        d.set_item("retry_timeout", st.retry_window().as_secs_f64())?;
        d.set_item("block_cache", st.block_cache_bytes.as_bytes())?;
        d.set_item("max_block", st.max_block_bytes.as_bytes())?;
        d.set_item("hedge", st.hedge)?;
        d.set_item("readahead", st.readahead.as_bytes())?;
        let dc = st.disk_cache.as_ref();
        d.set_item("disk_cache_dir", dc.map(|c| c.dir.clone()))?;
        d.set_item("disk_cache_max", dc.map(|c| c.max_bytes.as_bytes()))?;
        d.set_item("disk_cache_keep", dc.map(|c| c.keep))?;
        let whole = dc.map(|c| c.whole_object_bytes.as_bytes());
        d.set_item("disk_cache_whole_object", whole)?;
        d.set_item("open_traces_dir", st.open_traces.clone())?;
        let zarr_codecs = PyDict::new(py);
        for (name, codec) in &self.settings.zarr_codecs {
            zarr_codecs.set_item(name, codec.name())?;
        }
        d.set_item("zarr_codecs", zarr_codecs)?;
        let limits = PyDict::new(py);
        for (name, v) in [
            ("read_bytes", l.read_bytes.as_bytes()),
            ("tile_bytes", l.tile_bytes.as_bytes()),
            ("image_bytes", l.image_bytes.as_bytes()),
            ("decode_pixels", l.decode_pixels),
            ("j2k_decoder_bytes", l.j2k_decoder_bytes.as_bytes()),
            ("j2k_tiles", l.j2k_tiles),
            ("tag_bytes", l.tag_bytes.as_bytes()),
            ("tiff_entries", l.tiff_entries),
            ("tile_table_bytes", l.tile_table_bytes.as_bytes()),
            ("planned_tiles", l.planned_tiles),
            ("plan_rounds", l.plan_rounds),
            ("derive_depth", l.derive_depth),
            ("open_requests", l.open_requests),
        ] {
            limits.set_item(name, v)?;
        }
        d.set_item("limits", limits)?;
        Ok(d)
    }

    /// Empties every cache of this engine; its threads and open slides stay.
    fn clear(&self, py: Python<'_>) -> PyResult<()> {
        self.born.check(py)?;
        py.detach(|| self.inner.clear());
        Ok(())
    }

    fn __repr__(&self, py: Python<'_>) -> String {
        let s = py.detach(|| self.inner.stats());
        format!(
            "Engine(tile_cache={}, threads={})",
            s.tiles.budget, s.pool.threads
        )
    }
}

/// Nanoseconds as seconds.
#[allow(
    clippy::cast_precision_loss,
    reason = "durations of a process's life, as seconds"
)]
pub(crate) fn ns_as_seconds(ns: u64) -> f64 {
    ns as f64 * 1e-9
}

/// What the values of a histogram are.
#[derive(Clone, Copy)]
enum Unit {
    /// Nanoseconds, given as seconds.
    Seconds,
    Bytes,
}

/// Sparse buckets and estimated percentiles, with the observed maximum.
fn histogram<'py>(py: Python<'py>, h: &Histogram, unit: Unit) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    d.set_item("count", h.count())?;
    let buckets: Vec<(u64, u64)> = h
        .counts()
        .iter()
        .enumerate()
        .filter(|(_, c)| **c > 0)
        .map(|(i, c)| (Histogram::bounds(i).0, *c))
        .collect();
    let values = [
        ("sum", h.sum()),
        ("mean", h.mean()),
        ("p50", h.quantile(0.5)),
        ("p90", h.quantile(0.9)),
        ("p95", h.quantile(0.95)),
        ("p99", h.quantile(0.99)),
        ("max", h.max()),
    ];
    match unit {
        Unit::Seconds => {
            for (k, v) in values {
                d.set_item(k, ns_as_seconds(v))?;
            }
            let b: Vec<(f64, u64)> = buckets
                .into_iter()
                .map(|(l, c)| (ns_as_seconds(l), c))
                .collect();
            d.set_item("buckets", b)?;
        }
        Unit::Bytes => {
            for (k, v) in values {
                d.set_item(k, v)?;
            }
            d.set_item("buckets", buckets)?;
        }
    }
    Ok(d)
}

/// The codecs of `zarr_codecs`, by the name they stand for.
fn zarr_codecs_of(d: &Bound<'_, PyMapping>) -> PyResult<Vec<(String, ZarrCodec)>> {
    let mut names = Vec::new();
    for item in d.items()? {
        let (name, codec): (String, String) = item.extract()?;
        let codec = codec.parse().map_err(|e: UnknownZarrCodec| {
            PyValueError::new_err(format!("zarr_codecs: {codec:?} is {e}"))
        })?;
        names.push((name, codec));
    }
    Ok(names)
}

/// The engine's limits: the defaults, each key of `d` (a field of the library's `Limits`, such
/// as `read_bytes`) set to its value.
fn limits_of(d: &Bound<'_, PyMapping>) -> PyResult<Limits> {
    let mut l = Limits::DEFAULT;
    for item in d.items()? {
        let (key, v): (String, Bound<'_, PyAny>) = item.extract()?;
        let value = bytes(&v, &key)?;
        match key.as_str() {
            "read_bytes" => l.read_bytes = ByteSize::bytes(value),
            "tile_bytes" => l.tile_bytes = ByteSize::bytes(value),
            "image_bytes" => l.image_bytes = ByteSize::bytes(value),
            "decode_pixels" => l.decode_pixels = value,
            "j2k_decoder_bytes" => l.j2k_decoder_bytes = ByteSize::bytes(value),
            "j2k_tiles" => l.j2k_tiles = value,
            "tag_bytes" => l.tag_bytes = ByteSize::bytes(value),
            "tiff_entries" => l.tiff_entries = value,
            "tile_table_bytes" => l.tile_table_bytes = ByteSize::bytes(value),
            "planned_tiles" => l.planned_tiles = value,
            "plan_rounds" => l.plan_rounds = value,
            "derive_depth" => l.derive_depth = value,
            "open_requests" => l.open_requests = value,
            _ => return Err(PyValueError::new_err(format!("unknown limit {key:?}"))),
        }
    }
    Ok(l)
}
