//! `Slide`: an open slide. Every read releases the GIL. A read of a local file runs on the
//! calling thread to its end; a read of a slide in object storage waits interruptibly (Ctrl-C).

use std::{
    collections::BTreeMap,
    sync::{PoisonError, RwLock},
};

use lamelle::{Container, PixelFormat, ReadRequest, Vendor};
use numpy::{PyArrayDyn, PyArrayMethods, PyReadwriteArrayDyn, PyUntypedArrayMethods};
use pyo3::{
    exceptions::PyValueError,
    prelude::*,
    types::{PyBytes, PyTuple},
};

use crate::{
    error::OrRaise,
    pixels::{ArraySink, Pixels, pixel_format, shape},
    wait::{Born, wait},
};

/// One resolution of the pyramid.
#[pyclass(frozen, get_all, module = "lamelle")]
pub(crate) struct Level {
    width: u64,
    height: u64,
    /// Level-0 pixels per pixel of this level.
    downsample: f64,
    tile_width: u32,
    tile_height: u32,
}

#[pymethods]
impl Level {
    /// `(height, width)`, as NumPy orders an image.
    #[getter]
    fn shape(&self) -> (u64, u64) {
        (self.height, self.width)
    }

    fn __repr__(&self) -> String {
        format!(
            "Level(width={}, height={}, downsample={}, tile_width={}, tile_height={})",
            self.width, self.height, self.downsample, self.tile_width, self.tile_height
        )
    }
}

/// What the slide is: container, vendor, resolution.
#[pyclass(frozen, get_all, module = "lamelle")]
pub(crate) struct Info {
    /// `"TIFF"`, `"DICOM"`, `"MIRAX"`, `"VSI"`, `"CZI"`, `"iSyntax"`, `"VMS"` or `"KFB"`.
    container: String,
    /// `"aperio"`, `"hamamatsu"`, ... or `None`.
    vendor: Option<String>,
    /// The reader's name, as OpenSlide's `openslide.vendor`: `"aperio"`, `"generic-tiff"`...
    flavor: &'static str,
    /// Microns per level-0 pixel `(x, y)`, when the file says.
    mpp: Option<(f64, f64)>,
    objective_power: Option<f64>,
    /// The scanned area `(x, y, width, height)` in level-0 pixels, when the file says.
    bounds: Option<(i64, i64, u64, u64)>,
    /// The colour of areas without data, `(r, g, b)`.
    background: (u8, u8, u8),
}

#[pymethods]
impl Info {
    fn __repr__(&self) -> String {
        format!(
            "Info(container={:?}, vendor={:?}, flavor={:?}, mpp={:?}, objective_power={:?})",
            self.container, self.vendor, self.flavor, self.mpp, self.objective_power
        )
    }
}

fn vendor_name(v: Vendor) -> String {
    match v {
        Vendor::ThreeDHistech => "3dhistech".into(),
        other => format!("{other:?}").to_lowercase(),
    }
}

fn container_name(c: Container) -> String {
    c.to_string()
}

/// A window's size: `(width, height)` or one number for a square.
fn size_of(v: &Bound<'_, PyAny>) -> PyResult<(u32, u32)> {
    // a tuple first: the usual form, and a failed extraction costs an exception object
    if v.is_instance_of::<PyTuple>()
        && let Ok(wh) = v.extract::<(u32, u32)>()
    {
        return Ok(wh);
    }
    v.extract::<u32>()
        .map(|n| (n, n))
        .map_err(|_| PyValueError::new_err("size must be (width, height) or one number"))
}

/// A read of `level` at (`x`, `y`): in the level's pixels (`coords="level"`), or with the
/// origin in level-0 pixels as OpenSlide takes it (`coords="level0"`).
fn request(
    level: usize,
    (x, y): (i64, i64),
    (w, h): (u32, u32),
    coords: &str,
    format: PixelFormat,
) -> PyResult<ReadRequest> {
    let r = match coords {
        "level" => ReadRequest::level(level, x, y, w, h),
        "level0" => ReadRequest::level0(level, x, y, w, h),
        _ => {
            return Err(PyValueError::new_err(format!(
                "coords must be \"level\" or \"level0\", not {coords:?}"
            )));
        }
    };
    Ok(r.format(format))
}

/// The C-contiguous bytes of `out`, after checking its shape is `want`.
fn out_bytes<'a>(
    out: &'a mut PyReadwriteArrayDyn<'_, u8>,
    want: &[usize],
) -> PyResult<&'a mut [u8]> {
    if out.shape() != want {
        return Err(PyValueError::new_err(format!(
            "out has shape {:?}, the read needs {want:?}",
            out.shape()
        )));
    }
    out.as_slice_mut()
        .map_err(|_| PyValueError::new_err("out must be C-contiguous"))
}

/// An open slide: a cheap handle on the library's slide, shared by every thread. Reads release
/// the GIL, so threads read in parallel. `close()` (or leaving a `with` block) releases it.
#[pyclass(frozen, module = "lamelle")]
pub(crate) struct Slide {
    inner: RwLock<Option<lamelle::Slide>>,
    /// The path or URL it was opened from: a pickled slide is opened again from there.
    location: Option<String>,
    /// A local file: its reads run on the calling thread, the GIL released (the engine's
    /// blocking path, no hand-off), and end without waiting on storage.
    local: bool,
    born: Born,
}

impl Slide {
    pub(crate) fn new(
        inner: lamelle::Slide,
        location: Option<String>,
        local: bool,
        born: Born,
    ) -> Slide {
        Slide {
            inner: RwLock::new(Some(inner)),
            location,
            local,
            born,
        }
    }

    /// The library's slide and the process it was opened in, for a Deep Zoom pyramid over it.
    pub(crate) fn open_inner(&self, py: Python<'_>) -> PyResult<(lamelle::Slide, bool, Born)> {
        Ok((self.get(py)?, self.local, self.born))
    }

    /// The library's slide, when it is open and in the process that opened it.
    fn get(&self, py: Python<'_>) -> PyResult<lamelle::Slide> {
        if self.local {
            self.born.check(py)?;
        } else {
            self.born.check_threads(py)?;
        }
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| PyValueError::new_err("the slide is closed"))
    }
}

#[pymethods]
impl Slide {
    /// Where the slide was opened from; `None` when it was not opened from a path or URL.
    #[getter]
    fn location(&self) -> Option<&str> {
        self.location.as_deref()
    }

    /// Whether `close()` was called.
    #[getter]
    fn closed(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
    }

    #[getter]
    fn info(&self, py: Python<'_>) -> PyResult<Info> {
        let s = self.get(py)?;
        let m = s.info();
        Ok(Info {
            container: container_name(m.container),
            vendor: m.vendor.map(vendor_name),
            flavor: m.flavor,
            mpp: m.mpp,
            objective_power: m.objective_power,
            bounds: m.bounds.map(|b| (b.x, b.y, b.width, b.height)),
            background: (m.background[0], m.background[1], m.background[2]),
        })
    }

    /// The levels, finest first.
    #[getter]
    fn levels(&self, py: Python<'_>) -> PyResult<Vec<Level>> {
        Ok(self
            .get(py)?
            .levels()
            .iter()
            .map(|l| Level {
                width: l.width,
                height: l.height,
                downsample: l.downsample,
                tile_width: l.tile_width,
                tile_height: l.tile_height,
            })
            .collect())
    }

    /// Level-0 `(width, height)`.
    #[getter]
    fn dimensions(&self, py: Python<'_>) -> PyResult<(u64, u64)> {
        let s = self.get(py)?;
        Ok(s.levels().first().map_or((0, 0), |l| (l.width, l.height)))
    }

    /// The properties, with OpenSlide-compatible names; a new dict at each access.
    #[getter]
    fn properties(&self, py: Python<'_>) -> PyResult<BTreeMap<String, String>> {
        Ok(self.get(py)?.properties().clone())
    }

    /// Names of the associated images (`label`, `macro`, `thumbnail`...).
    #[getter]
    fn associated(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        Ok(self
            .get(py)?
            .associated()
            .iter()
            .map(|a| a.name.clone())
            .collect())
    }

    /// The level to read for `downsample`, as OpenSlide picks it.
    fn best_level(&self, py: Python<'_>, downsample: f64) -> PyResult<usize> {
        Ok(self.get(py)?.best_level(downsample))
    }

    /// A window of `level`: `size` is `(width, height)`; the result is a `(height, width,
    /// channels)` `uint8` array. With `out`, the pixels go into that array (C-contiguous, the
    /// same shape), which is returned. `coords="level0"` takes `x` and `y` in level-0 pixels,
    /// as OpenSlide does, truncated to a whole level pixel (OpenSlide resamples at a
    /// fractional position). `format`: `"rgb"`, `"rgba"`, `"bgra"` or `"gray"`.
    #[pyo3(signature = (level, x, y, size, *, out = None, coords = "level", format = "rgb"))]
    #[allow(clippy::too_many_arguments)]
    fn read<'py>(
        &self,
        py: Python<'py>,
        level: usize,
        x: i64,
        y: i64,
        size: &Bound<'py, PyAny>,
        out: Option<Bound<'py, PyArrayDyn<u8>>>,
        coords: &str,
        format: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let s = self.get(py)?;
        let (format, size) = (pixel_format(format)?, size_of(size)?);
        let req = request(level, (x, y), size, coords, format)?;
        let Some(out) = out else {
            let image = if self.local {
                py.detach(|| s.read(req))
            } else {
                wait(py, async move { s.read_async(req).await })?
            };
            return Ok(Pixels(image.or_raise(py)?).into_pyobject(py)?.into_any());
        };
        {
            let mut rw = out.readwrite();
            let data = out_bytes(&mut rw, &shape(format, size)?)?;
            let mut sink = ArraySink::new(format, size, data)?;
            if self.local {
                py.detach(|| s.read_into(req, &mut sink))
            } else {
                wait(py, async { s.read_into_async(req, &mut sink).await })?
            }
            .or_raise(py)?;
        }
        Ok(out.into_any())
    }

    /// An associated image (see `associated`), RGB.
    fn read_associated<'py>(&self, py: Python<'py>, name: String) -> PyResult<Bound<'py, PyAny>> {
        self.born.check_threads(py)?;
        let s = self.get(py)?;
        let image = wait(py, async move { s.read_associated_async(&name).await })?.or_raise(py)?;
        Ok(Pixels(image).into_pyobject(py)?.into_any())
    }

    /// The slide fitting in `max_width` x `max_height`, aspect ratio kept, RGB: the coarsest
    /// native level large enough, read whole and resized once
    /// (`DeepZoom(s, composed_levels=True).thumbnail` for bounded memory whatever the slide).
    fn thumbnail<'py>(
        &self,
        py: Python<'py>,
        max_width: u32,
        max_height: u32,
    ) -> PyResult<Bound<'py, PyAny>> {
        let s = self.get(py)?;
        let image = if self.local {
            py.detach(|| s.thumbnail(max_width, max_height))
        } else {
            wait(
                py,
                async move { s.thumbnail_async(max_width, max_height).await },
            )?
        }
        .or_raise(py)?;
        Ok(Pixels(image).into_pyobject(py)?.into_any())
    }

    /// The ICC colour profile, read from the file only when asked.
    fn icc_profile<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyBytes>>> {
        self.born.check_threads(py)?;
        let s = self.get(py)?;
        let icc = wait(py, async move { s.icc_profile_async().await })?.or_raise(py)?;
        Ok(icc.map(|b| PyBytes::new(py, &b)))
    }

    /// The areas of `level` that hold data, each `(x, y, width, height)` in its pixels.
    fn data_regions(&self, py: Python<'_>, level: usize) -> PyResult<Vec<(i64, i64, u64, u64)>> {
        self.born.check_threads(py)?;
        let s = self.get(py)?;
        let regions = wait(py, async move { s.data_regions_async(level).await })?.or_raise(py)?;
        Ok(regions
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect())
    }

    /// Releases the slide: its files close once no read holds them. Using it after this
    /// raises `ValueError`.
    fn close(&self) {
        let old = self
            .inner
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(old);
    }

    fn __enter__(slf: Py<Self>) -> Py<Self> {
        slf
    }

    fn __exit__(
        &self,
        _exc_type: Option<Bound<'_, PyAny>>,
        _exc: Option<Bound<'_, PyAny>>,
        _tb: Option<Bound<'_, PyAny>>,
    ) -> bool {
        self.close();
        false
    }

    /// Pickled as its location: the process that unpickles it opens the slide again with
    /// `lamelle.open`, on that process's default engine (an engine of the caller's own is not
    /// pickled).
    fn __reduce__<'py>(
        &self,
        py: Python<'py>,
    ) -> PyResult<(Bound<'py, PyAny>, Bound<'py, PyTuple>)> {
        let Some(loc) = &self.location else {
            return Err(PyValueError::new_err(
                "only a slide opened from a UTF-8 path or a URL can be pickled",
            ));
        };
        let open = py.import("lamelle")?.getattr("open")?;
        Ok((open, PyTuple::new(py, [loc.as_str()])?))
    }

    fn __repr__(&self) -> String {
        let guard = self.inner.read().unwrap_or_else(PoisonError::into_inner);
        match guard.as_ref() {
            None => format!("Slide({:?}, closed)", self.location),
            Some(s) => {
                let (w, h) = s.levels().first().map_or((0, 0), |l| (l.width, l.height));
                format!(
                    "Slide({:?}, flavor={:?}, dimensions=({w}, {h}), levels={})",
                    self.location,
                    s.info().flavor,
                    s.levels().len()
                )
            }
        }
    }
}
