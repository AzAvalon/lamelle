//! `Slide`: an open slide. Every read releases the GIL. A read of a local file runs on the
//! calling thread to its end; a read of a slide in object storage waits interruptibly (Ctrl-C).

use std::{
    collections::BTreeMap,
    sync::{PoisonError, RwLock},
};

use lamelle::{Container, InvalidRequest, ReadRequest, Vendor};
use numpy::{
    PyArrayDyn, PyArrayMethods, PyReadwriteArrayDyn, PyUntypedArray, PyUntypedArrayMethods,
};
use pyo3::{
    exceptions::{PyTypeError, PyValueError},
    prelude::*,
    types::{PyBytes, PyDict, PyInt, PyString, PyTuple},
};

use crate::{
    args::Int,
    error::{OrRaise, to_py_err},
    pixels::{ArraySink, Pixels, pixel_format as parse_format, shape},
    wait::{Born, wait},
};

/// One resolution of the pyramid.
#[pyclass(frozen, get_all, module = "lamelle")]
#[derive(Clone)]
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

/// Two integers from any sequence of length 2: a tuple, a list, a NumPy row (NumPy integer
/// scalars included); `None` for anything else (a `str` or `bytes` too).
fn int_pair(v: &Bound<'_, PyAny>) -> Option<(i64, i64)> {
    // a tuple first: the usual form, and a failed extraction costs an exception object
    if v.is_instance_of::<PyTuple>()
        && let Ok(pair) = v.extract::<(i64, i64)>()
    {
        return Some(pair);
    }
    let (a, b) = pair_items(v)?;
    Some((a.extract::<i64>().ok()?, b.extract::<i64>().ok()?))
}

/// The two items of a sequence of length 2 that is not a `str` or `bytes`.
fn pair_items<'py>(v: &Bound<'py, PyAny>) -> Option<(Bound<'py, PyAny>, Bound<'py, PyAny>)> {
    if v.is_instance_of::<PyString>() || v.is_instance_of::<PyBytes>() || v.len().ok()? != 2 {
        return None;
    }
    Some((v.get_item(0).ok()?, v.get_item(1).ok()?))
}

/// A window's origin, named `name` in the error.
fn point_of(v: &Bound<'_, PyAny>, name: &str) -> PyResult<(i64, i64)> {
    int_pair(v).ok_or_else(|| PyTypeError::new_err(format!("{name} must be a pair of ints (x, y)")))
}

/// A window's size: a pair `(width, height)` (any sequence of two ints) or one int for a
/// square. Another type or shape raises `TypeError`; a side negative or past `u32`,
/// `ValueError`.
fn size_of(v: &Bound<'_, PyAny>) -> PyResult<(u32, u32)> {
    let shape = || PyTypeError::new_err("size must be an int or a pair of ints (width, height)");
    let side = |v: &Bound<'_, PyAny>| v.extract::<Int>().map_err(|_| shape())?.count("size");
    // one int (NumPy integer scalars included) before a sequence
    if v.is_instance_of::<PyInt>() || !v.is_instance_of::<PyTuple>() && v.len().is_err() {
        let n = side(v)?;
        return Ok((n, n));
    }
    let (w, h) = pair_items(v).ok_or_else(shape)?;
    Ok((side(&w)?, side(&h)?))
}

/// An image plane and its native sampling layout.
#[pyclass(frozen, get_all, module = "lamelle")]
pub(crate) struct ImageInfo {
    scene: u16,
    z: u16,
    channel: u16,
    time: u16,
    channels: u8,
    /// Bytes per stored sample: 1, or 2 for a depth of 9 to 16 bits.
    bytes_per_sample: usize,
    levels: Vec<Level>,
}

/// Stored chunk geometry for one level.
#[pyclass(frozen, get_all, module = "lamelle")]
pub(crate) struct TileGrid {
    cols: u64,
    rows: u64,
    tile_width: u32,
    tile_height: u32,
}

fn levels_of(levels: &[lamelle::Level]) -> Vec<Level> {
    levels
        .iter()
        .map(|l| Level {
            width: l.width,
            height: l.height,
            downsample: l.downsample,
            tile_width: l.tile_width,
            tile_height: l.tile_height,
        })
        .collect()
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

/// `out` as a `uint8` array, with an error naming what is wrong otherwise.
fn out_array<'a, 'py>(out: &'a Bound<'py, PyAny>) -> PyResult<&'a Bound<'py, PyArrayDyn<u8>>> {
    if let Ok(array) = out.cast::<PyArrayDyn<u8>>() {
        return Ok(array);
    }
    let Ok(array) = out.cast::<PyUntypedArray>() else {
        return Err(PyTypeError::new_err(format!(
            "out must be a numpy.ndarray, got {}",
            out.get_type().name()?
        )));
    };
    Err(PyValueError::new_err(format!(
        "out must be a uint8 array, got {}",
        array.dtype()
    )))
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
        Ok(levels_of(self.get(py)?.levels()))
    }

    /// Image planes in read index order.
    #[getter]
    fn images(&self, py: Python<'_>) -> PyResult<Vec<ImageInfo>> {
        Ok(self
            .get(py)?
            .images()
            .iter()
            .map(|i| ImageInfo {
                scene: i.plane.scene,
                z: i.plane.z,
                channel: i.plane.channel,
                time: i.plane.time,
                channels: i.sample.channels,
                bytes_per_sample: i.sample.sample.bytes(),
                levels: levels_of(&i.levels),
            })
            .collect())
    }

    /// The stored tile grid of `level` of the main image; `None` when that level is not
    /// stored as a grid. `IndexError` for a level the slide does not have.
    fn tiles(&self, py: Python<'_>, level: Int) -> PyResult<Option<TileGrid>> {
        let s = self.get(py)?;
        let level: usize = level.index("level")?;
        let levels = s.levels().len();
        if level >= levels {
            let err = lamelle::Error::InvalidRequest(InvalidRequest::Level { level, levels });
            return Err(to_py_err(py, err));
        }
        Ok(s.tiles(level).map(|g| TileGrid {
            cols: g.cols(),
            rows: g.rows(),
            tile_width: g.tile_width(),
            tile_height: g.tile_height(),
        }))
    }

    /// Does this window intersect data? Coordinates are in the selected level.
    #[pyo3(signature = (*, level, location, size))]
    fn has_data(
        &self,
        py: Python<'_>,
        level: Int,
        location: &Bound<'_, PyAny>,
        size: &Bound<'_, PyAny>,
    ) -> PyResult<bool> {
        self.born.check_threads(py)?;
        let level = level.index("level")?;
        let ((x, y), (w, h)) = (point_of(location, "location")?, size_of(size)?);
        let s = self.get(py)?;
        wait(py, async move {
            s.has_data_async(level, x, y, w.into(), h.into()).await
        })?
        .or_raise(py)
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

    /// Read a window. Specify exactly one of location (level pixels) or location_level0
    /// (full-resolution pixels). Size is always in selected-level pixels.
    #[pyo3(signature = (*, level, size, location = None, location_level0 = None, pixel_format = "rgb", image = Int::ZERO, out = None))]
    #[allow(clippy::too_many_arguments)]
    fn read<'py>(
        &self,
        py: Python<'py>,
        level: Int,
        size: &Bound<'py, PyAny>,
        location: Option<&Bound<'py, PyAny>>,
        location_level0: Option<&Bound<'py, PyAny>>,
        pixel_format: &str,
        image: Int,
        out: Option<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let (level, image) = (level.index("level")?, image.index("image")?);
        let (format, size) = (parse_format(pixel_format)?, size_of(size)?);
        let (w, h) = size;
        let req = match (location, location_level0) {
            (Some(at), None) => {
                let (x, y) = point_of(at, "location")?;
                ReadRequest::at_level(level, x, y, w, h)
            }
            (None, Some(at)) => {
                let (x, y) = point_of(at, "location_level0")?;
                ReadRequest::at_level0(level, x, y, w, h)
            }
            _ => {
                return Err(PyTypeError::new_err(
                    "specify exactly one of location or location_level0",
                ));
            }
        }
        .with_format(format)
        .with_image(image);
        let s = self.get(py)?;
        let Some(out) = out else {
            let image = if self.local {
                py.detach(|| s.read(req))
            } else {
                wait(py, async move { s.read_async(req).await })?
            };
            return Ok(Pixels(image.or_raise(py)?).into_pyobject(py)?.into_any());
        };
        {
            let array = out_array(&out)?;
            if !array.is_c_contiguous() {
                return Err(PyValueError::new_err("out must be C-contiguous"));
            }
            let mut rw = array
                .try_readwrite()
                .map_err(|e| PyValueError::new_err(e.to_string()))?;
            let data = out_bytes(&mut rw, &shape(format, size)?)?;
            let mut sink = ArraySink::new(format, size, data)?;
            if self.local {
                py.detach(|| s.read_into(req, &mut sink))
            } else {
                wait(py, async { s.read_into_async(req, &mut sink).await })?
            }
            .or_raise(py)?;
        }
        Ok(out)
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
        max_width: Int,
        max_height: Int,
    ) -> PyResult<Bound<'py, PyAny>> {
        let s = self.get(py)?;
        let (max_width, max_height) = (
            max_width.count("max_width")?,
            max_height.count("max_height")?,
        );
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
    fn data_regions(&self, py: Python<'_>, level: Int) -> PyResult<Vec<(i64, i64, u64, u64)>> {
        self.born.check_threads(py)?;
        let s = self.get(py)?;
        let level = level.index("level")?;
        let regions = wait(py, async move { s.data_regions_async(level).await })?.or_raise(py)?;
        Ok(regions
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect())
    }

    /// The reads of this slide (region reads and Deep Zoom tiles) as a dict: `reads` (those
    /// that returned pixels), `read_seconds` (their time, from each call to its result),
    /// `pixels`, `failed` and `cancelled`. Counters only grow.
    fn stats<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let s = self.get(py)?.stats();
        let d = PyDict::new(py);
        d.set_item("reads", s.reads)?;
        d.set_item("read_seconds", crate::engine::ns_as_seconds(s.read_ns))?;
        d.set_item("pixels", s.pixels)?;
        d.set_item("failed", s.failed)?;
        d.set_item("cancelled", s.cancelled)?;
        Ok(d)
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
