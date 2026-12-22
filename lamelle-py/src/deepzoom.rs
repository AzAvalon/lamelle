//! `DeepZoom`: the tiles of a Deep Zoom viewer, with the geometry of OpenSlide's `deepzoom.py`.

use std::sync::Arc;

use lamelle::deepzoom::{self, DeepZoomOptions, LevelSelection, ResizeFilter};
use pyo3::{
    exceptions::{PyIndexError, PyValueError},
    prelude::*,
};

use crate::{
    args::Int,
    error::OrRaise,
    pixels::Pixels,
    slide::Slide,
    wait::{Born, wait},
};

/// A Deep Zoom pyramid over a slide.
#[pyclass(frozen, module = "lamelle")]
pub(crate) struct DeepZoom {
    inner: Arc<deepzoom::DeepZoom>,
    slide: Py<Slide>,
    /// Tiles of a local slide are made on the calling thread, the GIL released.
    local: bool,
    born: Born,
}

/// The native pixels a Deep Zoom tile is made of: `width` x `height` pixels of native `level`
/// at (`x`, `y`), resized to `tile_width` x `tile_height`.
#[pyclass(frozen, get_all, module = "lamelle")]
pub(crate) struct TileRegion {
    level: usize,
    x: i64,
    y: i64,
    width: u32,
    height: u32,
    tile_width: u32,
    tile_height: u32,
}

#[pymethods]
impl TileRegion {
    fn __repr__(&self) -> String {
        format!(
            "TileRegion(level={}, x={}, y={}, width={}, height={}, tile_width={}, tile_height={})",
            self.level, self.x, self.y, self.width, self.height, self.tile_width, self.tile_height
        )
    }
}

fn level_selection(name: &str, tolerance: f64) -> PyResult<LevelSelection> {
    match name {
        "finer" => Ok(LevelSelection::Finer),
        "finer_within" => Ok(LevelSelection::FinerWithin(tolerance)),
        "closest" => Ok(LevelSelection::Closest),
        _ => Err(PyValueError::new_err(format!(
            "level_selection must be \"finer\", \"finer_within\" or \"closest\", not {name:?}"
        ))),
    }
}

fn resize_filter(name: &str) -> PyResult<ResizeFilter> {
    Ok(match name {
        "nearest" => ResizeFilter::Nearest,
        "box" => ResizeFilter::Box,
        "bilinear" => ResizeFilter::Bilinear,
        "hamming" => ResizeFilter::Hamming,
        "catmull_rom" => ResizeFilter::CatmullRom,
        "mitchell" => ResizeFilter::Mitchell,
        "gaussian" => ResizeFilter::Gaussian,
        "lanczos3" => ResizeFilter::Lanczos3,
        _ => {
            return Err(PyValueError::new_err(format!(
                "unknown resize_filter {name:?}: nearest, box, bilinear, hamming, catmull_rom, \
                 mitchell, gaussian or lanczos3"
            )));
        }
    })
}

/// The level, column and row of a tile: `IndexError` when one is negative.
fn tile_address(level: Int, col: Int, row: Int) -> PyResult<(usize, u64, u64)> {
    Ok((level.index("level")?, col.index("col")?, row.index("row")?))
}

#[pymethods]
impl DeepZoom {
    #[new]
    #[pyo3(signature = (
        slide,
        *,
        tile_size,
        overlap = Int::ZERO,
        limit_bounds = false,
        level_selection = "finer_within",
        tolerance = 0.01,
        resize_filter = "lanczos3",
        pixel_format = "rgb",
        reduced_decode = false,
        composed_levels = false,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        py: Python<'_>,
        slide: Py<Slide>,
        tile_size: Int,
        overlap: Int,
        limit_bounds: bool,
        level_selection: &str,
        tolerance: f64,
        resize_filter: &str,
        pixel_format: &str,
        reduced_decode: bool,
        composed_levels: bool,
    ) -> PyResult<DeepZoom> {
        let options = DeepZoomOptions::default()
            .with_tile_size(tile_size.count("tile_size")?)
            .with_overlap(overlap.count("overlap")?)
            .with_limit_bounds(limit_bounds)
            .with_level_selection(self::level_selection(level_selection, tolerance)?)
            .with_resize_filter(self::resize_filter(resize_filter)?)
            .with_pixel_format(crate::pixels::pixel_format(pixel_format)?)
            .with_reduced_decode(reduced_decode)
            .with_composed_levels(composed_levels);
        let (inner, local, born) = slide.get().open_inner(py)?;
        let inner = deepzoom::DeepZoom::new(&inner, options).or_raise(py)?;
        Ok(DeepZoom {
            inner: Arc::new(inner),
            slide,
            local,
            born,
        })
    }

    /// The slide the pyramid reads.
    #[getter]
    fn slide(&self, py: Python<'_>) -> Py<Slide> {
        self.slide.clone_ref(py)
    }

    #[getter]
    fn level_count(&self) -> usize {
        self.inner.level_count()
    }

    /// Width and height of each Deep Zoom level, 1x1 first.
    #[getter]
    fn level_dimensions(&self) -> Vec<(u64, u64)> {
        self.inner.level_dimensions().to_vec()
    }

    /// Columns and rows of tiles of each level.
    #[getter]
    fn level_tiles(&self) -> Vec<(u64, u64)> {
        self.inner.level_tiles().to_vec()
    }

    #[getter]
    fn tile_count(&self) -> u64 {
        self.inner.tile_count()
    }

    /// Tile (`col`, `row`) of Deep Zoom `level`, resized from the native level it reads.
    fn tile(&self, py: Python<'_>, level: Int, col: Int, row: Int) -> PyResult<Pixels> {
        let (level, col, row) = tile_address(level, col, row)?;
        if self.local {
            self.born.check(py)?;
        } else {
            self.born.check_threads(py)?;
        }
        let dz = Arc::clone(&self.inner);
        if self.local {
            py.detach(|| dz.tile(level, col, row))
        } else {
            wait(py, async move { dz.tile_async(level, col, row).await })?
        }
        .map(Pixels)
        .or_raise(py)
    }

    /// Whether `level` is made from the next finer level (overview levels, with
    /// `composed_levels` only), not read.
    fn composed(&self, level: Int) -> PyResult<bool> {
        let level: usize = level.index("level")?;
        if level >= self.inner.level_count() {
            return Err(PyIndexError::new_err(format!(
                "level {level} is out of range: the pyramid has {} levels",
                self.inner.level_count()
            )));
        }
        Ok(self.inner.composed(level))
    }

    /// The pyramid fitting in `max_width` x `max_height`, aspect ratio kept, in the pyramid's
    /// pixel format; with `composed_levels`, in bounded memory whatever the slide.
    fn thumbnail(&self, py: Python<'_>, max_width: Int, max_height: Int) -> PyResult<Pixels> {
        let (max_width, max_height): (u32, u32) = (
            max_width.count("max_width")?,
            max_height.count("max_height")?,
        );
        if self.local {
            self.born.check(py)?;
        } else {
            self.born.check_threads(py)?;
        }
        let dz = Arc::clone(&self.inner);
        if self.local {
            py.detach(|| dz.thumbnail(max_width, max_height))
        } else {
            wait(py, async move {
                dz.thumbnail_async(max_width, max_height).await
            })?
        }
        .map(Pixels)
        .or_raise(py)
    }

    /// The native region tile (`col`, `row`) of `level` reads.
    fn tile_region(&self, py: Python<'_>, level: Int, col: Int, row: Int) -> PyResult<TileRegion> {
        let (level, col, row) = tile_address(level, col, row)?;
        let r = self.inner.tile_region(level, col, row).or_raise(py)?;
        Ok(TileRegion {
            level: r.level,
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
            tile_width: r.tile_width,
            tile_height: r.tile_height,
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "DeepZoom(level_count={}, tile_count={})",
            self.inner.level_count(),
            self.inner.tile_count()
        )
    }
}
