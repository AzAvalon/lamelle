//! `Engine`: the caches, threads and settings that slides are opened on.

use std::{path::PathBuf, time::Duration};

use lamelle::{
    CodecOptions, DiskCache, J2kChoice, JpegChoice, Limits, LocalOptions, Location, OpenOptions,
    StoreOptions,
};
use pyo3::{
    exceptions::{PyTypeError, PyValueError},
    prelude::*,
    types::{PyDict, PyString},
};

use crate::{
    error::OrRaise,
    slide::Slide,
    wait::{Born, wait},
};

/// The caches, decode threads, limits and storage settings that slides are opened on. Two
/// engines share nothing: each has its own threads and budgets.
#[pyclass(frozen, module = "lamelle")]
pub(crate) struct Engine {
    pub(crate) inner: lamelle::Engine,
    pub(crate) born: Born,
    /// The settings it was built with, for `config()`.
    settings: Settings,
}

/// What `config()` reads back that the engine does not report itself.
struct Settings {
    jpeg: &'static str,
    j2k: &'static str,
    local: LocalOptions,
    store: StoreOptions,
}

/// A size in bytes: an integer, or a string such as `"512MiB"`, `"1GiB"`, `"2GB"`.
fn bytes(v: &Bound<'_, PyAny>, name: &str) -> PyResult<u64> {
    if let Ok(n) = v.extract::<u64>() {
        return Ok(n);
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

#[pymethods]
impl Engine {
    /// An engine. Each setting left out keeps its default; sizes are bytes or strings such as
    /// `"1GiB"`. JPEG and JPEG 2000 are decoded by libjpeg-turbo and OpenJPEG unless `jpeg`
    /// or `j2k` says otherwise.
    #[new]
    #[pyo3(signature = (
        *,
        tile_cache = None,
        metadata_cache = None,
        deepzoom_cache = None,
        threads = None,
        jpeg = None,
        j2k = None,
        mmap = None,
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
        disk_cache_dir = None,
        disk_cache_max = None,
        disk_cache_keep = None,
        open_traces_dir = None,
        limits = None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        py: Python<'_>,
        tile_cache: Option<Bound<'_, PyAny>>,
        metadata_cache: Option<Bound<'_, PyAny>>,
        deepzoom_cache: Option<Bound<'_, PyAny>>,
        threads: Option<usize>,
        jpeg: Option<&str>,
        j2k: Option<&str>,
        mmap: Option<bool>,
        io_threads: Option<usize>,
        max_requests: Option<usize>,
        max_requests_per_backend: Option<usize>,
        request_timeout: Option<f64>,
        retries: Option<usize>,
        retry_timeout: Option<f64>,
        block_cache: Option<Bound<'_, PyAny>>,
        max_block: Option<Bound<'_, PyAny>>,
        hedge: Option<bool>,
        readahead: Option<bool>,
        disk_cache_dir: Option<PathBuf>,
        disk_cache_max: Option<Bound<'_, PyAny>>,
        disk_cache_keep: Option<bool>,
        open_traces_dir: Option<PathBuf>,
        limits: Option<Bound<'_, PyDict>>,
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
            b = b.threads(n);
        }
        // the C decoders the wheel is built with by default: faster, and byte for
        // byte with OpenSlide; "auto" asks for the pure-Rust ones of the Rust default
        let mut codecs = CodecOptions::default()
            .jpeg(JpegChoice::Turbo)
            .j2k(J2kChoice::OpenJpeg);
        let (mut jpeg_name, mut j2k_name) = ("turbo", "openjpeg");
        if let Some(j) = jpeg {
            codecs = codecs.jpeg(match j {
                "auto" => {
                    jpeg_name = "auto";
                    JpegChoice::Auto
                }
                "rust" => {
                    jpeg_name = "rust";
                    JpegChoice::Rust
                }
                "turbo" => JpegChoice::Turbo,
                _ => {
                    return Err(PyValueError::new_err(format!(
                        "jpeg must be \"auto\", \"rust\" or \"turbo\", not {j:?}"
                    )));
                }
            });
        }
        if let Some(j) = j2k {
            codecs = codecs.j2k(match j {
                "auto" => {
                    j2k_name = "auto";
                    J2kChoice::Auto
                }
                "rust" => {
                    j2k_name = "rust";
                    J2kChoice::Rust
                }
                "openjpeg" => J2kChoice::OpenJpeg,
                _ => {
                    return Err(PyValueError::new_err(format!(
                        "j2k must be \"auto\", \"rust\" or \"openjpeg\", not {j:?}"
                    )));
                }
            });
        }
        b = b.codecs(codecs);
        let mut local = LocalOptions::default();
        if let Some(on) = mmap {
            local = local.map(on);
        }
        b = b.local(local);
        let mut store = StoreOptions::default();
        if let Some(n) = io_threads {
            store = store.io_threads(n);
        }
        if let Some(n) = max_requests {
            store = store.max_requests(n);
        }
        if let Some(n) = max_requests_per_backend {
            store = store.max_requests_per_backend(n);
        }
        if let Some(t) = request_timeout {
            store = store.request_timeout(seconds(t, "request_timeout")?);
        }
        match (retries, retry_timeout) {
            (None, None) => {}
            (Some(n), t) => {
                store = store.retries(n, seconds(t.unwrap_or(30.0), "retry_timeout")?);
            }
            (None, Some(_)) => {
                return Err(PyValueError::new_err("retry_timeout needs retries"));
            }
        }
        if let Some(v) = block_cache {
            store = store.block_cache_bytes(bytes(&v, "block_cache")?);
        }
        if let Some(v) = max_block {
            store = store.max_block_bytes(bytes(&v, "max_block")?);
        }
        if let Some(on) = hedge {
            store = store.hedge(on);
        }
        if let Some(on) = readahead {
            store = store.readahead(on);
        }
        match (disk_cache_dir, disk_cache_max, disk_cache_keep) {
            (Some(dir), max, keep) => {
                let mut dc = DiskCache::new(dir);
                if let Some(v) = max {
                    dc = dc.max_bytes(bytes(&v, "disk_cache_max")?);
                }
                if let Some(k) = keep {
                    dc = dc.keep(k);
                }
                store = store.disk_cache(Some(dc));
            }
            (None, None, None) => {}
            (None, _, _) => {
                return Err(PyValueError::new_err(
                    "disk_cache_max and disk_cache_keep need disk_cache_dir",
                ));
            }
        }
        if open_traces_dir.is_some() {
            store = store.open_traces(open_traces_dir);
        }
        b = b.store(store.clone());
        let limits = match limits {
            Some(l) => limits_of(&l)?,
            None => Limits::DEFAULT,
        };
        b = b.limits(limits);
        let inner = py.detach(|| b.build()).or_raise(py)?;
        Ok(Engine {
            inner,
            born: Born::here(),
            settings: Settings {
                jpeg: jpeg_name,
                j2k: j2k_name,
                local,
                store,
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
        let opts = mmap.map_or_else(OpenOptions::default, |on| OpenOptions::default().mmap(on));
        let engine = self.inner.clone();
        let inner =
            wait(py, async move { engine.open_with_async(loc, opts).await })?.or_raise(py)?;
        Ok(Slide::new(inner, shown, local, self.born))
    }

    /// What the caches, the decode threads and the store hold and have done, as a dict.
    fn stats<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        self.born.check(py)?;
        let s = self.inner.stats();
        let out = PyDict::new(py);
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
            out.set_item(name, d)?;
        }
        let pool = PyDict::new(py);
        pool.set_item("threads", s.pool.threads)?;
        pool.set_item("queued", s.pool.queued)?;
        pool.set_item("reads", s.pool.reads)?;
        out.set_item("pool", pool)?;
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
                out.set_item("store", d)?;
            }
            None => out.set_item("store", py.None())?,
        }
        Ok(out)
    }

    /// The settings in force, with the names `Engine()` takes: sizes in bytes, durations in
    /// seconds, the limits as a dict.
    fn config<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        self.born.check(py)?;
        let s = self.inner.stats();
        let (st, l) = (&self.settings.store, &self.inner.limits());
        let d = PyDict::new(py);
        d.set_item("tile_cache", s.tiles.budget)?;
        d.set_item("metadata_cache", s.metadata.budget)?;
        d.set_item("deepzoom_cache", s.deepzoom.budget)?;
        d.set_item("threads", s.pool.threads)?;
        d.set_item("jpeg", self.settings.jpeg)?;
        d.set_item("j2k", self.settings.j2k)?;
        d.set_item("mmap", self.settings.local.map)?;
        d.set_item("io_threads", st.io_threads)?;
        d.set_item("max_requests", st.max_requests)?;
        d.set_item("max_requests_per_backend", st.max_requests_per_backend)?;
        d.set_item("request_timeout", st.request_timeout.as_secs_f64())?;
        d.set_item("retries", st.max_retries)?;
        d.set_item("retry_timeout", st.retry_timeout.as_secs_f64())?;
        d.set_item("block_cache", st.block_cache_bytes)?;
        d.set_item("max_block", st.max_block_bytes)?;
        d.set_item("hedge", st.hedge)?;
        d.set_item("readahead", st.readahead)?;
        let dc = st.disk_cache.as_ref();
        d.set_item("disk_cache_dir", dc.map(|c| c.dir.clone()))?;
        d.set_item("disk_cache_max", dc.map(|c| c.max_bytes))?;
        d.set_item("disk_cache_keep", dc.map(|c| c.keep))?;
        d.set_item("open_traces_dir", st.open_traces.clone())?;
        let limits = PyDict::new(py);
        for (name, v) in [
            ("read_bytes", l.read_bytes),
            ("tile_bytes", l.tile_bytes),
            ("image_bytes", l.image_bytes),
            ("decode_pixels", l.decode_pixels),
            ("j2k_decoder_bytes", l.j2k_decoder_bytes),
            ("tag_bytes", l.tag_bytes),
            ("tiff_entries", l.tiff_entries),
            ("tile_table_bytes", l.tile_table_bytes),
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
        self.inner.clear();
        Ok(())
    }

    fn __repr__(&self) -> String {
        let s = self.inner.stats();
        format!(
            "Engine(tile_cache={}, threads={})",
            s.tiles.budget, s.pool.threads
        )
    }
}

/// The engine's limits: the defaults, each key of `d` (a field of the library's `Limits`, such
/// as `read_bytes`) set to its value.
fn limits_of(d: &Bound<'_, PyDict>) -> PyResult<Limits> {
    let mut l = Limits::DEFAULT;
    for (k, v) in d.iter() {
        let key: String = k.extract()?;
        let value = bytes(&v, &key)?;
        let field = match key.as_str() {
            "read_bytes" => &mut l.read_bytes,
            "tile_bytes" => &mut l.tile_bytes,
            "image_bytes" => &mut l.image_bytes,
            "decode_pixels" => &mut l.decode_pixels,
            "j2k_decoder_bytes" => &mut l.j2k_decoder_bytes,
            "tag_bytes" => &mut l.tag_bytes,
            "tiff_entries" => &mut l.tiff_entries,
            "tile_table_bytes" => &mut l.tile_table_bytes,
            "planned_tiles" => &mut l.planned_tiles,
            "plan_rounds" => &mut l.plan_rounds,
            "derive_depth" => &mut l.derive_depth,
            "open_requests" => &mut l.open_requests,
            _ => return Err(PyValueError::new_err(format!("unknown limit {key:?}"))),
        };
        *field = value;
    }
    Ok(l)
}
