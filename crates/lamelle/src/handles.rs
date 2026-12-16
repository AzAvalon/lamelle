// Included by both facades: identical non-I/O operations, distinct handle types.
use std::collections::BTreeMap;

use crate::{
    AssociatedInfo, Bytes, Image, ImageInfo, Level, Limits, LocalOptions, Location, Metadata,
    OpenOptions, ReadRequest, Region, Result, Sink, Stats, StoreOptions, TileGrid,
};

#[cfg(feature = "deepzoom")]
use crate::deepzoom::{DeepZoomOptions, TileRegion};

/// A cheap handle to shared workers, storage clients, caches and memory limits.
/// On native platforms `default()` shares the process engine; use [`Self::builder`]
/// for independent resources.
#[derive(Clone)]
pub struct Engine(lamelle_core::Engine);

/// Configuration for a new independent engine.
#[derive(Clone, Default)]
#[must_use]
pub struct EngineBuilder(lamelle_core::EngineBuilder);

impl EngineBuilder {
    /// Decode threads. Zero selects the engine default.
    pub fn threads(self, n: usize) -> Self {
        Self(self.0.threads(n))
    }

    /// Capacity in bytes for decoded tiles.
    pub fn tile_cache(self, bytes: u64) -> Self {
        Self(self.0.tile_cache(bytes))
    }

    /// Capacity in bytes for parsed tables and their source bytes.
    pub fn metadata_cache(self, bytes: u64) -> Self {
        Self(self.0.metadata_cache(bytes))
    }

    /// Capacity in bytes for composed Deep Zoom blocks.
    pub fn deepzoom_cache(self, bytes: u64) -> Self {
        Self(self.0.deepzoom_cache(bytes))
    }

    /// Set resource limits for opening and reading slides.
    pub fn limits(self, limits: Limits) -> Self {
        Self(self.0.limits(limits))
    }

    /// Configure local file access.
    pub fn local(self, options: LocalOptions) -> Self {
        Self(self.0.local(options))
    }

    /// Configure object storage clients and byte caching.
    pub fn store(self, options: StoreOptions) -> Self {
        Self(self.0.store(options))
    }

    /// Validate settings and start the engine's workers.
    pub fn build(self) -> Result<Engine> {
        self.0.build().map(Engine)
    }
}

impl Engine {
    /// Start configuring an independent engine.
    pub fn builder() -> EngineBuilder {
        EngineBuilder(lamelle_core::Engine::builder())
    }

    /// A handle to the default engine, shared with native blocking callers.
    pub fn global() -> Self {
        Self(lamelle_core::Engine::global().clone())
    }

    /// Install the default before first use, returning the handle if already set.
    pub fn set_global(engine: Self) -> std::result::Result<(), Self> {
        lamelle_core::Engine::set_global(engine.0).map_err(Self)
    }

    /// Resource limits configured for this engine.
    pub fn limits(&self) -> Limits {
        self.0.limits()
    }

    /// Snapshot of shared resource usage and work.
    pub fn stats(&self) -> Stats {
        self.0.stats()
    }

    /// Clear caches and release idle buffers.
    pub fn clear(&self) {
        self.0.clear();
    }
}

/// An open slide. Clones share indexes and engine resources.
#[derive(Clone)]
pub struct Slide(lamelle_core::Slide);

impl Slide {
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

impl Default for Engine {
    fn default() -> Self {
        Self::global()
    }
}

#[cfg(feature = "deepzoom")]
/// A pyramid backed by the slide's existing engine.
#[derive(Clone)]
pub struct DeepZoom(lamelle_core::deepzoom::DeepZoom);

#[cfg(feature = "deepzoom")]
impl DeepZoom {
    /// Validate options and derive the pyramid geometry.
    pub fn new(slide: &Slide, options: DeepZoomOptions) -> Result<Self> {
        lamelle_core::deepzoom::DeepZoom::new(&slide.0, options).map(Self)
    }

    /// A handle to the underlying slide.
    pub fn slide(&self) -> Slide {
        Slide(self.0.slide().clone())
    }

    /// Settings used for this pyramid.
    pub fn options(&self) -> &DeepZoomOptions {
        self.0.options()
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
