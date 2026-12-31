//! `Slide`: an open slide. Every read releases the GIL. A read of a local file runs on the
//! calling thread to its end; a read of a slide in object storage waits interruptibly (Ctrl-C).

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    sync::{Arc, PoisonError, RwLock, RwLockReadGuard, TryLockError},
};

use lamelle::{
    Container, ReadRequest, Vendor,
    deepzoom::{self, DeepZoomOptions},
};
use numpy::{PyArrayDyn, PyArrayMethods, PyUntypedArray, PyUntypedArrayMethods};
use pyo3::{
    exceptions::{PyIndexError, PyOverflowError, PyTypeError, PyValueError},
    prelude::*,
    types::{PyBytes, PyDict, PyInt, PyString, PyTuple},
};

use crate::{
    args::Int,
    error::OrRaise,
    native::Native,
    pixels::{ArraySink, Pixels, is_16_bit, pixel_format as parse_format, shape},
    stream::{ReadStream, order_of},
    wait::{Born, wait},
};

/// One resolution of the pyramid.
#[pyclass(frozen, eq, get_all, module = "lamelle")]
#[derive(Clone, PartialEq)]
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

    fn __hash__(&self, py: Python<'_>) -> PyResult<isize> {
        // Python's hash of the values: equal floats have the same one
        let values = (
            self.width,
            self.height,
            self.downsample,
            self.tile_width,
            self.tile_height,
        );
        values.into_pyobject(py)?.hash()
    }

    fn __repr__(&self) -> String {
        format!(
            "Level(width={}, height={}, downsample={}, tile_width={}, tile_height={})",
            self.width, self.height, self.downsample, self.tile_width, self.tile_height
        )
    }
}

/// What the slide is: container, vendor, resolution.
#[pyclass(frozen, eq, get_all, module = "lamelle")]
#[derive(PartialEq)]
pub(crate) struct Info {
    /// `"TIFF"`, `"DICOM"`, `"MIRAX"`, `"VSI"`, `"CZI"`, `"iSyntax"`, `"VMS"`, `"KFB"`
    /// or `"Zarr"`.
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
    fn __hash__(&self, py: Python<'_>) -> PyResult<isize> {
        let values = (
            &self.container,
            &self.vendor,
            self.flavor,
            self.mpp,
            self.objective_power,
            self.bounds,
            self.background,
        );
        values.into_pyobject(py)?.hash()
    }

    fn __repr__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        // each value as Python shows it: `None`, `'aperio'`, `(0.25, 0.25)`
        PyString::new(
            py,
            "Info(container={!r}, vendor={!r}, flavor={!r}, mpp={!r}, objective_power={!r})",
        )
        .call_method1(
            "format",
            (
                &self.container,
                &self.vendor,
                self.flavor,
                self.mpp,
                self.objective_power,
            ),
        )
    }
}

fn vendor_name(v: Vendor) -> String {
    v.name().into()
}

fn container_name(c: Container) -> String {
    c.to_string()
}

/// The two items of a sequence of length 2 that is not a `str` or `bytes`.
fn pair_items<'py>(v: &Bound<'py, PyAny>) -> Option<(Bound<'py, PyAny>, Bound<'py, PyAny>)> {
    if v.is_instance_of::<PyString>() || v.is_instance_of::<PyBytes>() || v.len().ok()? != 2 {
        return None;
    }
    Some((v.get_item(0).ok()?, v.get_item(1).ok()?))
}

/// A window's origin, named `name` in the error: two integers from any sequence of length 2 (a
/// tuple, a list, a NumPy row; NumPy integer scalars included). Another type or shape (a `str`
/// or `bytes` too) raises `TypeError`; a coordinate past `i64`, `ValueError`.
pub(crate) fn point_of(v: &Bound<'_, PyAny>, name: &str) -> PyResult<(i64, i64)> {
    // a tuple first: the usual form
    if v.is_instance_of::<PyTuple>()
        && let Ok(pair) = v.extract::<(i64, i64)>()
    {
        return Ok(pair);
    }
    let shape = || PyTypeError::new_err(format!("{name} must be a pair of ints (x, y)"));
    let coordinate = |v: &Bound<'_, PyAny>| {
        v.extract::<i64>().map_err(|e| {
            if e.is_instance_of::<PyOverflowError>(v.py()) {
                PyValueError::new_err(format!("{name}: the coordinate {v} is out of range"))
            } else {
                shape()
            }
        })
    };
    let (x, y) = pair_items(v).ok_or_else(shape)?;
    Ok((coordinate(&x)?, coordinate(&y)?))
}

/// A window's size: a pair `(width, height)` (any sequence of two ints) or one int for a
/// square. Another type or shape raises `TypeError`; a side negative or past `u32`,
/// `ValueError`.
pub(crate) fn size_of(v: &Bound<'_, PyAny>) -> PyResult<(u32, u32)> {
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

/// The window of `read`, `has_data` and `ReadRequest`: exactly one of the two origins.
pub(crate) fn request(
    level: Int,
    (w, h): (u32, u32),
    location: Option<&Bound<'_, PyAny>>,
    location_level0: Option<&Bound<'_, PyAny>>,
    image: Int,
    reduce: Int,
) -> PyResult<ReadRequest> {
    let (level, image) = (level.index("level")?, image.index("image")?);
    let reduce = reduce.count("reduce")?;
    let request = match (location, location_level0) {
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
    };
    Ok(request.with_image(image).with_reduce(reduce))
}

/// An image plane and its native sampling layout.
#[pyclass(frozen, eq, get_all, module = "lamelle")]
#[derive(PartialEq)]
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

#[pymethods]
impl ImageInfo {
    fn __hash__(&self, py: Python<'_>) -> PyResult<isize> {
        // without the levels: planes that differ by their levels only are rare
        let values = (
            self.scene,
            self.z,
            self.channel,
            self.time,
            self.channels,
            self.bytes_per_sample,
        );
        values.into_pyobject(py)?.hash()
    }

    fn __repr__(&self) -> String {
        let levels: Vec<String> = self.levels.iter().map(Level::__repr__).collect();
        format!(
            "ImageInfo(scene={}, z={}, channel={}, time={}, channels={}, bytes_per_sample={}, levels=[{}])",
            self.scene,
            self.z,
            self.channel,
            self.time,
            self.channels,
            self.bytes_per_sample,
            levels.join(", ")
        )
    }
}

/// Stored chunk geometry for one level.
#[pyclass(frozen, eq, hash, get_all, module = "lamelle")]
#[derive(PartialEq, Hash)]
pub(crate) struct TileGrid {
    cols: u64,
    rows: u64,
    tile_width: u32,
    tile_height: u32,
}

#[pymethods]
impl TileGrid {
    fn __repr__(&self) -> String {
        format!(
            "TileGrid(cols={}, rows={}, tile_width={}, tile_height={})",
            self.cols, self.rows, self.tile_width, self.tile_height
        )
    }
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

/// Runs `fill` on the bytes of `out`, a writeable C-contiguous array of samples `T` and of
/// shape `want`.
fn with_out<T: numpy::Element + bytemuck::Pod>(
    out: &Bound<'_, PyAny>,
    want: &[usize],
    fill: impl FnOnce(&mut [u8]) -> PyResult<()>,
) -> PyResult<()> {
    let array = out_array::<T>(out)?;
    if !array.is_c_contiguous() {
        return Err(PyValueError::new_err("out must be C-contiguous"));
    }
    let mut rw = array
        .try_readwrite()
        .map_err(|e| PyValueError::new_err(e.to_string()))?;
    if rw.shape() != want {
        return Err(PyValueError::new_err(format!(
            "out has shape {:?}, the read needs {want:?}",
            rw.shape()
        )));
    }
    let samples = rw
        .as_slice_mut()
        .map_err(|_| PyValueError::new_err("out must be C-contiguous"))?;
    fill(bytemuck::cast_slice_mut(samples))
}

/// `out` as an array of samples `T`, with an error naming what is wrong otherwise.
fn out_array<'a, 'py, T: numpy::Element>(
    out: &'a Bound<'py, PyAny>,
) -> PyResult<&'a Bound<'py, PyArrayDyn<T>>> {
    if let Ok(array) = out.cast::<PyArrayDyn<T>>() {
        return Ok(array);
    }
    let Ok(array) = out.cast::<PyUntypedArray>() else {
        return Err(PyTypeError::new_err(format!(
            "out must be a numpy.ndarray, got {}",
            out.get_type().name()?
        )));
    };
    Err(PyValueError::new_err(format!(
        "out must be a {} array, got {}",
        numpy::dtype::<T>(out.py()),
        array.dtype()
    )))
}

/// What an open slide holds, and `close()` releases: the library's slide and the pyramids over it,
/// which hold the slide's files too.
struct Open {
    slide: lamelle::Slide,
    /// By the key of the Python `DeepZoom` that reads each.
    pyramids: HashMap<u64, Arc<deepzoom::DeepZoom>>,
    /// The key of the next pyramid.
    next_pyramid: u64,
}

fn closed() -> PyErr {
    PyValueError::new_err("the slide is closed")
}

/// An open slide: a cheap handle on the library's slide, shared by every thread. Reads release
/// the GIL, so threads read in parallel. `close()` (or leaving a `with` block) releases it.
#[pyclass(frozen, module = "lamelle")]
pub(crate) struct Slide {
    /// `None` once closed. The lock is held for a moment only, never while Python code runs (it
    /// could free a pyramid, which takes the lock) nor while waiting for the GIL.
    inner: RwLock<Option<Native<Open>>>,
    /// The path or URL it was opened from: a pickled slide is opened again from there.
    location: Option<String>,
    /// A local file: its reads run on the calling thread, the GIL released (the engine's
    /// blocking path, no hand-off), and end without waiting on storage.
    local: bool,
    /// The `mmap` it was opened with, for pickling.
    mmap: Option<bool>,
    born: Born,
}

impl Slide {
    pub(crate) fn new(
        inner: lamelle::Slide,
        location: Option<String>,
        local: bool,
        mmap: Option<bool>,
        born: Born,
    ) -> Slide {
        let open = Open {
            slide: inner,
            pyramids: HashMap::new(),
            next_pyramid: 0,
        };
        Slide {
            inner: RwLock::new(Some(Native::new(open, born))),
            location,
            local,
            mmap,
            born,
        }
    }

    /// Whether the reads run on the calling thread (see `local`).
    pub(crate) fn is_local(&self) -> bool {
        self.local
    }

    /// An error when this is not the process that opened the slide.
    pub(crate) fn check(&self, py: Python<'_>) -> PyResult<()> {
        if self.local {
            self.born.check(py)
        } else {
            self.born.check_threads(py)
        }
    }

    /// The lock, to read. In a child made by a fork it is not waited for: a thread of the parent
    /// may have held it, and `None` is returned then.
    fn read_lock(&self) -> Option<RwLockReadGuard<'_, Option<Native<Open>>>> {
        match self.inner.try_read() {
            Ok(open) => Some(open),
            Err(TryLockError::Poisoned(open)) => Some(open.into_inner()),
            // asked here only: it is a system call, and every read takes the lock
            Err(TryLockError::WouldBlock) if self.born.is_here() => {
                Some(self.inner.read().unwrap_or_else(PoisonError::into_inner))
            }
            Err(TryLockError::WouldBlock) => None,
        }
    }

    /// `f` of what the open slide holds, under its lock: `f` calls no Python code.
    fn with<T>(&self, f: impl FnOnce(&Open) -> T) -> PyResult<T> {
        let open = self.read_lock().ok_or_else(closed)?;
        open.as_deref().map(f).ok_or_else(closed)
    }

    /// `f` of the library's slide, for what it has in memory, when it is open and in the process
    /// that opened it. `f` calls no Python code.
    fn metadata<T>(&self, py: Python<'_>, f: impl FnOnce(&lamelle::Slide) -> T) -> PyResult<T> {
        self.check(py)?;
        self.with(|open| f(&open.slide))
    }

    /// The library's slide, when it is open and in the process that opened it. It may be the last
    /// handle when it is dropped (another thread closed the slide): the caller moves it into the
    /// call it makes with the GIL released.
    fn get(&self, py: Python<'_>) -> PyResult<lamelle::Slide> {
        self.metadata(py, lamelle::Slide::clone)
    }

    /// Makes a pyramid over the slide, and keeps it until the slide is closed or the key given
    /// back ([`Slide::remove_pyramid`]).
    pub(crate) fn add_pyramid(&self, py: Python<'_>, options: DeepZoomOptions) -> PyResult<u64> {
        let slide = self.get(py)?;
        py.detach(move || {
            let pyramid = deepzoom::DeepZoom::new(&slide, options)?;
            let mut open = self.inner.write().unwrap_or_else(PoisonError::into_inner);
            // closed meanwhile: no key
            Ok(open.as_deref_mut().map(|open| {
                let key = open.next_pyramid;
                open.next_pyramid += 1;
                open.pyramids.insert(key, Arc::new(pyramid));
                key
            }))
        })
        .or_raise(py)?
        .ok_or_else(closed)
    }

    /// `f` of the pyramid of `key`, under the slide's lock: `f` calls no Python code.
    pub(crate) fn pyramid<T>(
        &self,
        key: u64,
        f: impl FnOnce(&Arc<deepzoom::DeepZoom>) -> T,
    ) -> PyResult<T> {
        self.with(|open| open.pyramids.get(&key).map(f))?
            .ok_or_else(closed)
    }

    /// Takes the pyramid of `key` from the slide; `None` once the slide is closed, and in a child
    /// made by a fork, where the slide keeps it: a thread of the parent may have held the lock.
    pub(crate) fn remove_pyramid(&self, key: u64) -> Option<Native<Arc<deepzoom::DeepZoom>>> {
        if !self.born.is_here() {
            return None;
        }
        let mut open = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        let pyramid = open.as_deref_mut()?.pyramids.remove(&key)?;
        Some(Native::new(pyramid, self.born))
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
        self.read_lock().is_some_and(|open| open.is_none())
    }

    #[getter]
    fn info(&self, py: Python<'_>) -> PyResult<Info> {
        self.metadata(py, |s| {
            let m = s.info();
            Info {
                container: container_name(m.container),
                vendor: m.vendor.map(vendor_name),
                flavor: m.flavor,
                mpp: m.mpp,
                objective_power: m.objective_power,
                bounds: m.bounds.map(|b| (b.x, b.y, b.width, b.height)),
                background: (m.background[0], m.background[1], m.background[2]),
            }
        })
    }

    /// The levels, finest first.
    #[getter]
    fn levels(&self, py: Python<'_>) -> PyResult<Vec<Level>> {
        self.metadata(py, |s| levels_of(s.levels()))
    }

    /// Image planes in read index order.
    #[getter]
    fn images(&self, py: Python<'_>) -> PyResult<Vec<ImageInfo>> {
        let info = |i: &lamelle::ImageInfo| ImageInfo {
            scene: i.plane.scene,
            z: i.plane.z,
            channel: i.plane.channel,
            time: i.plane.time,
            channels: i.sample.channels,
            bytes_per_sample: i.sample.sample.bytes(),
            levels: levels_of(&i.levels),
        };
        self.metadata(py, |s| s.images().iter().map(info).collect())
    }

    /// The stored tile grid of `level` of `image`; `None` when that level is not stored as a
    /// grid. `IndexError` for a level or an image the slide does not have.
    #[pyo3(signature = (level, *, image = Int::ZERO))]
    fn tiles(&self, py: Python<'_>, level: Int, image: Int) -> PyResult<Option<TileGrid>> {
        let (level, image): (usize, usize) = (level.index("level")?, image.index("image")?);
        self.metadata(py, |s| {
            let images = s.images();
            let Some(plane) = images.get(image) else {
                return Err(format!(
                    "image {image} out of range: the slide has {} images",
                    images.len()
                ));
            };
            if level >= plane.levels.len() {
                return Err(format!(
                    "level {level} out of range: the image has {} levels",
                    plane.levels.len()
                ));
            }
            Ok(s.image_tiles(image, level).map(|g| TileGrid {
                cols: g.cols(),
                rows: g.rows(),
                tile_width: g.tile_width(),
                tile_height: g.tile_height(),
            }))
        })?
        .map_err(PyIndexError::new_err)
    }

    /// Whether a window meets data: the window `read` would read with the same arguments.
    #[pyo3(signature = (*, level, size, location = None, location_level0 = None, image = Int::ZERO, reduce = Int::ZERO))]
    #[allow(clippy::too_many_arguments)]
    fn has_data(
        &self,
        py: Python<'_>,
        level: Int,
        size: &Bound<'_, PyAny>,
        location: Option<&Bound<'_, PyAny>>,
        location_level0: Option<&Bound<'_, PyAny>>,
        image: Int,
        reduce: Int,
    ) -> PyResult<bool> {
        self.born.check_threads(py)?;
        let req = request(
            level,
            size_of(size)?,
            location,
            location_level0,
            image,
            reduce,
        )?;
        let s = self.get(py)?;
        wait(py, async move { s.has_data_of_async(req).await })?.or_raise(py)
    }

    /// Level-0 `(width, height)`.
    #[getter]
    fn dimensions(&self, py: Python<'_>) -> PyResult<(u64, u64)> {
        self.metadata(py, |s| {
            s.levels().first().map_or((0, 0), |l| (l.width, l.height))
        })
    }

    /// The properties, with OpenSlide-compatible names; a new dict at each access.
    #[getter]
    fn properties(&self, py: Python<'_>) -> PyResult<BTreeMap<String, String>> {
        self.metadata(py, |s| s.properties().clone())
    }

    /// Names of the associated images (`label`, `macro`, `thumbnail`...).
    #[getter]
    fn associated(&self, py: Python<'_>) -> PyResult<Vec<String>> {
        self.metadata(py, |s| {
            s.associated().iter().map(|a| a.name.clone()).collect()
        })
    }

    /// `(width, height)` of each associated image by its name, `(0, 0)` when the open did not
    /// learn it; a new dict at each access.
    #[getter]
    fn associated_sizes<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let sizes: Vec<(String, (u32, u32))> = self.metadata(py, |s| {
            s.associated()
                .iter()
                .map(|a| (a.name.clone(), (a.width, a.height)))
                .collect()
        })?;
        PyDict::from_sequence(&sizes.into_pyobject(py)?)
    }

    /// The level to read for `downsample`, as OpenSlide picks it. `ValueError` for a NaN.
    fn best_level(&self, py: Python<'_>, downsample: f64) -> PyResult<usize> {
        if downsample.is_nan() {
            return Err(PyValueError::new_err(
                "downsample must be a number, not nan",
            ));
        }
        self.metadata(py, |s| s.best_level(downsample))
    }

    /// Read a window. Specify exactly one of location (level pixels) or location_level0
    /// (full-resolution pixels). Size is always in selected-level pixels, halved `reduce` times.
    #[pyo3(signature = (*, level, size, location = None, location_level0 = None, pixel_format = "rgb", image = Int::ZERO, reduce = Int::ZERO, out = None))]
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
        reduce: Int,
        out: Option<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let (format, size) = (parse_format(pixel_format)?, size_of(size)?);
        let req =
            request(level, size, location, location_level0, image, reduce)?.with_format(format);
        let Some(out) = out else {
            let s = self.get(py)?;
            let image = if self.local {
                py.detach(move || s.read(req))
            } else {
                wait(py, async move { s.read_async(req).await })?
            };
            return Ok(Pixels(image.or_raise(py)?).into_pyobject(py)?.into_any());
        };
        let want = shape(format, size)?;
        let fill = |data: &mut [u8]| {
            let mut sink = ArraySink::new(format, size, data)?;
            let s = self.get(py)?;
            if self.local {
                py.detach(move || s.read_into(req, &mut sink))
            } else {
                wait(py, async move { s.read_into_async(req, &mut sink).await })?
            }
            .or_raise(py)
        };
        if is_16_bit(format) {
            with_out::<u16>(&out, &want, fill)?;
        } else {
            with_out::<u8>(&out, &want, fill)?;
        }
        Ok(out)
    }

    /// Reads every window of `requests` and gives the images one by one (see `ReadStream`). Nothing
    /// is read before the first image is asked for.
    #[pyo3(signature = (requests, order = "unordered"))]
    fn read_stream(
        &self,
        py: Python<'_>,
        requests: &Bound<'_, PyAny>,
        order: &str,
    ) -> PyResult<ReadStream> {
        let order = order_of(order)?;
        self.born.check_threads(py)?;
        ReadStream::new(self.get(py)?, requests, order, self.born)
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
        let (max_width, max_height) = (
            max_width.count("max_width")?,
            max_height.count("max_height")?,
        );
        let s = self.get(py)?;
        let image = if self.local {
            py.detach(move || s.thumbnail(max_width, max_height))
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

    /// The areas of `level` of `image` that hold data, each `(x, y, width, height)` in its
    /// pixels.
    #[pyo3(signature = (level, *, image = Int::ZERO))]
    fn data_regions(
        &self,
        py: Python<'_>,
        level: Int,
        image: Int,
    ) -> PyResult<Vec<(i64, i64, u64, u64)>> {
        self.born.check_threads(py)?;
        let (level, image) = (level.index("level")?, image.index("image")?);
        let s = self.get(py)?;
        let regions = wait(
            py,
            async move { s.image_data_regions_async(image, level).await },
        )?
        .or_raise(py)?;
        Ok(regions
            .iter()
            .map(|r| (r.x, r.y, r.width, r.height))
            .collect())
    }

    /// The reads of this slide (region reads and Deep Zoom tiles) as a dict: `reads` (those
    /// that returned pixels), `read_seconds` (their time, from each call to its result),
    /// `pixels`, `failed` and `cancelled`. Counters only grow.
    fn stats<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        let s = self.metadata(py, lamelle::Slide::stats)?;
        let d = PyDict::new(py);
        d.set_item("reads", s.reads)?;
        d.set_item("read_seconds", crate::engine::ns_as_seconds(s.read_ns))?;
        d.set_item("pixels", s.pixels)?;
        d.set_item("failed", s.failed)?;
        d.set_item("cancelled", s.cancelled)?;
        Ok(d)
    }

    /// Releases the slide and its Deep Zoom pyramids: its files close once no read holds them.
    /// Using it, or a pyramid over it, after this raises `ValueError`.
    fn close(&self) {
        let old = if self.born.is_here() {
            self.inner
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
        } else {
            // not waited for: a thread of the parent may have held the lock at the fork
            self.inner.try_write().ok().and_then(|mut open| open.take())
        };
        // the lock is free again: the drop may wait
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
    ) {
        self.close();
    }

    /// Pickled as its location: the process that unpickles it opens the slide again with
    /// `lamelle.open`, with the `mmap` it was opened with, on that process's default engine (an
    /// engine of the caller's own is not pickled). `ValueError` for a closed slide.
    fn __reduce__<'py>(
        &self,
        py: Python<'py>,
    ) -> PyResult<(Bound<'py, PyAny>, Bound<'py, PyTuple>)> {
        if self.closed() {
            return Err(closed());
        }
        let Some(loc) = &self.location else {
            return Err(PyValueError::new_err(
                "only a slide opened from a UTF-8 path or a URL can be pickled",
            ));
        };
        let mut open = py.import("lamelle")?.getattr("open")?;
        if let Some(mmap) = self.mmap {
            let options = PyDict::new(py);
            options.set_item("mmap", mmap)?;
            open = py
                .import("functools")?
                .call_method("partial", (open,), Some(&options))?;
        }
        Ok((open, PyTuple::new(py, [loc.as_str()])?))
    }

    fn __repr__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let shown = self.with(|open| {
            let levels = open.slide.levels();
            let dimensions = levels.first().map_or((0, 0), |l| (l.width, l.height));
            (open.slide.info().flavor, dimensions, levels.len())
        });
        // without the credentials and the query of a URL: a `repr` ends in logs
        let location = self.location.as_deref().map(|l| {
            if self.local {
                Cow::Borrowed(l)
            } else {
                lamelle::redact(l)
            }
        });
        // each value as Python shows it: `'slide.svs'`, `None`
        match shown {
            Err(_) => PyString::new(py, "Slide({!r}, closed)").call_method1("format", (location,)),
            Ok((flavor, dimensions, levels)) => {
                PyString::new(py, "Slide({!r}, flavor={!r}, dimensions={!r}, levels={!r})")
                    .call_method1("format", (location, flavor, dimensions, levels))
            }
        }
    }
}
