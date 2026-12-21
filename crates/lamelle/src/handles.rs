// Included by both facades: identical non-I/O operations, distinct handle types.
use std::{collections::BTreeMap, path::Path};

use crate::{
    Bytes, Engine, Image, ReadRequest, Region, Result,
    metadata::{AssociatedInfo, ImageInfo, Level, Metadata, TileGrid},
    output::Sink,
};

#[cfg(feature = "deepzoom")]
use crate::{DeepZoomOptions, deepzoom::TileRegion};

/// An open slide. Clones share indexes and engine resources.
#[derive(Clone)]
pub struct Slide(pub(crate) lamelle_core::Slide);

impl std::fmt::Debug for Slide {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Slide")
            .field("vendor", &self.0.info().vendor)
            .field("levels", &self.0.levels().len())
            .finish_non_exhaustive()
    }
}

impl Slide {
    /// Detached totals for this open and its clones. Opening the same path again starts at zero.
    pub fn stats(&self) -> crate::stats::SlideStats {
        self.0.stats()
    }

    /// A handle to this slide's engine.
    pub fn engine(&self) -> Engine {
        Engine(self.0.engine().clone())
    }

    /// Slide metadata.
    pub fn info(&self) -> &Metadata {
        self.0.info()
    }

    /// OpenSlide-compatible properties.
    pub fn properties(&self) -> &BTreeMap<String, String> {
        self.0.properties()
    }

    /// The slide's images and their levels.
    pub fn images(&self) -> &[ImageInfo] {
        self.0.images()
    }

    /// Main image levels, finest first.
    pub fn levels(&self) -> &[Level] {
        self.0.levels()
    }

    /// Select a stored level for the requested downsample.
    pub fn best_level(&self, downsample: f64) -> usize {
        self.0.best_level(downsample)
    }

    /// Tile grid, if available.
    pub fn tiles(&self, level: usize) -> Option<TileGrid> {
        self.0.tiles(level)
    }

    /// Associated images such as the label and macro.
    pub fn associated(&self) -> &[AssociatedInfo] {
        self.0.associated()
    }
}

#[cfg(feature = "deepzoom")]
/// A pyramid backed by the slide's existing engine.
#[derive(Clone, Debug)]
pub struct DeepZoom(lamelle_core::deepzoom::DeepZoom);

#[cfg(feature = "deepzoom")]
impl DeepZoom {
    /// Validate options and derive the pyramid geometry.
    pub fn new(slide: &Slide, options: DeepZoomOptions) -> Result<Self> {
        lamelle_core::deepzoom::DeepZoom::new(&slide.0, options.0).map(Self)
    }

    /// A handle to the underlying slide.
    pub fn slide(&self) -> Slide {
        Slide(self.0.slide().clone())
    }

    /// Settings used for this pyramid.
    pub fn options(&self) -> DeepZoomOptions {
        DeepZoomOptions(*self.0.options())
    }

    /// Number of levels, coarsest first.
    pub fn level_count(&self) -> usize {
        self.0.level_count()
    }

    /// Width and height of every level in pixels.
    pub fn level_dimensions(&self) -> &[(u64, u64)] {
        self.0.level_dimensions()
    }

    /// Columns and rows of every level.
    pub fn level_tiles(&self) -> &[(u64, u64)] {
        self.0.level_tiles()
    }

    /// Total tiles in the pyramid.
    pub fn tile_count(&self) -> u64 {
        self.0.tile_count()
    }

    /// Source geometry of a tile.
    pub fn tile_region(&self, level: usize, col: u64, row: u64) -> Result<TileRegion> {
        self.0.tile_region(level, col, row)
    }

    /// Whether this level is assembled from finer levels.
    pub fn composed(&self, level: usize) -> bool {
        self.0.composed(level)
    }
}
