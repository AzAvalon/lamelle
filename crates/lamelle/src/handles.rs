// Included by both facades: identical non-I/O operations, distinct handle types.
use std::collections::BTreeMap;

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
    /// What was read through this slide and its clones. Opening the same path again starts from
    /// zero.
    #[must_use]
    pub fn stats(&self) -> crate::stats::SlideStats {
        self.0.stats()
    }

    /// The engine this slide was opened on.
    #[must_use]
    pub fn engine(&self) -> Engine {
        Engine(self.0.engine().clone())
    }

    /// What the slide is: its format, vendor, resolution and background.
    #[must_use]
    pub fn info(&self) -> &Metadata {
        self.0.info()
    }

    /// Every property of the slide, under OpenSlide's names: `openslide.mpp-x`,
    /// `aperio.AppMag`...
    #[must_use]
    pub fn properties(&self) -> &BTreeMap<String, String> {
        self.0.properties()
    }

    /// The images of the slide and their levels. The first is the main image, the one
    /// [`Slide::levels`] describes. Every format gives one image today.
    #[must_use]
    pub fn images(&self) -> &[ImageInfo] {
        self.0.images()
    }

    /// The levels of the main image, finest first.
    #[must_use]
    pub fn levels(&self) -> &[Level] {
        self.0.levels()
    }

    /// The level to read for `downsample`, as OpenSlide picks it: the coarsest level that is not
    /// coarser than `downsample`, or level 0 when they all are.
    #[must_use]
    pub fn best_level(&self, downsample: f64) -> usize {
        self.0.best_level(downsample)
    }

    /// How `level` of the main image is stored. `None` when it is not stored as a regular grid
    /// of tiles, or when the slide has no such level.
    #[must_use]
    pub fn tiles(&self, level: usize) -> Option<TileGrid> {
        self.0.tiles(level)
    }

    /// [`Slide::tiles`] of image `image` of [`Slide::images`]. `None` also when the slide has no
    /// such image.
    #[must_use]
    pub fn image_tiles(&self, image: usize, level: usize) -> Option<TileGrid> {
        self.0.image_tiles(image, level)
    }

    /// The images beside the pyramid, such as the label and the macro. `read_associated` reads
    /// one by its name.
    #[must_use]
    pub fn associated(&self) -> &[AssociatedInfo] {
        self.0.associated()
    }
}

/// The tiles a Deep Zoom viewer asks for, made from a slide's levels. The geometry is that of
/// OpenSlide's `deepzoom.py`: level 0 is 1 x 1 pixel and the last level is the full resolution.
/// Cheap to clone: it shares the slide and its engine.
#[cfg(feature = "deepzoom")]
#[derive(Clone, Debug)]
pub struct DeepZoom(lamelle_core::deepzoom::DeepZoom);

#[cfg(feature = "deepzoom")]
impl DeepZoom {
    /// The pyramid of `slide` with `options`. Reads no pixels.
    ///
    /// # Errors
    ///
    /// The options are invalid (a tile size of 0, an overlap larger than the tile, a pixel
    /// format other than RGB or RGBA...) or the slide has no pixels.
    pub fn new(slide: &Slide, options: DeepZoomOptions) -> Result<Self> {
        lamelle_core::deepzoom::DeepZoom::new(&slide.0, options.0).map(Self)
    }

    /// The slide the tiles are read from.
    #[must_use]
    pub fn slide(&self) -> Slide {
        Slide(self.0.slide().clone())
    }

    /// The options the pyramid was made with.
    pub fn options(&self) -> DeepZoomOptions {
        DeepZoomOptions(*self.0.options())
    }

    /// How many levels the pyramid has.
    #[must_use]
    pub fn level_count(&self) -> usize {
        self.0.level_count()
    }

    /// Width and height of each level in pixels, 1 x 1 first.
    #[must_use]
    pub fn level_dimensions(&self) -> &[(u64, u64)] {
        self.0.level_dimensions()
    }

    /// Columns and rows of tiles of each level, 1 x 1 first.
    #[must_use]
    pub fn level_tiles(&self) -> &[(u64, u64)] {
        self.0.level_tiles()
    }

    /// How many tiles the levels have together.
    #[must_use]
    pub fn tile_count(&self) -> u64 {
        self.0.tile_count()
    }

    /// What tile (`col`, `row`) of `level` is made of: the region of a slide level it reads and
    /// the size it is resized to.
    ///
    /// # Errors
    ///
    /// The pyramid has no such level or tile.
    pub fn tile_region(&self, level: usize, col: u64, row: u64) -> Result<TileRegion> {
        self.0.tile_region(level, col, row)
    }

    /// Whether `level` is made from the next finer one instead of read from the slide
    /// ([`DeepZoomOptions::composed_levels`]). `false` for a level the pyramid does not have.
    #[must_use]
    pub fn composed(&self, level: usize) -> bool {
        self.0.composed(level)
    }
}
