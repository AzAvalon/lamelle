use crate::{
    PixelFormat,
    deepzoom::{LevelSelection, ResizeFilter},
};

/// How a [`DeepZoom`](crate::DeepZoom) pyramid is cut and drawn. The tile size is required.
///
/// ```
/// let options = lamelle::DeepZoomOptions::builder().tile_size(254).overlap(1).build();
/// assert_eq!(options.tile_size(), 254);
/// ```
/// ```compile_fail
/// lamelle::DeepZoomOptions::builder().overlap(1).build();
/// ```
/// ```compile_fail
/// let _: lamelle::DeepZoomOptions = Default::default();
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[must_use]
pub struct DeepZoomOptions(pub(crate) lamelle_core::deepzoom::DeepZoomOptions);

#[bon::bon]
impl DeepZoomOptions {
    /// Configure a pyramid. `DeepZoom::new` validates the settings against the slide.
    #[builder(derive(Clone, Debug), state_mod(vis = "pub"))]
    pub fn new(
        /// Width and height in pixels before overlap; required, at least 1.
        tile_size: u32,
        /// Pixels shared at each inner edge of a tile (default 0).
        #[builder(default)]
        overlap: u32,
        /// Cover only the slide's non-empty bounds, as OpenSlide's `limit_bounds` (default
        /// `false`).
        #[builder(default)]
        limit_bounds: bool,
        /// How a Deep Zoom level picks the native level it is resized from (default
        /// [`LevelSelection::default`]).
        #[builder(default)]
        level_selection: LevelSelection,
        /// Resampling filter (default [`ResizeFilter::default`]).
        #[builder(default)]
        resize_filter: ResizeFilter,
        /// Pixel format of the tiles (default [`PixelFormat::Rgb8`]).
        #[builder(default = PixelFormat::Rgb8)]
        pixel_format: PixelFormat,
        /// Let codecs decode at a reduced resolution when a tile is downscaled (default
        /// `false`).
        #[builder(default)]
        reduced_decode: bool,
        /// Make the levels coarser than the slide's smallest one block by block, each from the
        /// next finer level, instead of from one read of a stored level (default `false`). Turn
        /// it on for slides without small levels: without it, their overview tiles and
        /// thumbnails read a large region of the slide at once, and fail past
        /// [`Limits::read_bytes`](crate::config::Limits::read_bytes). The pixels of those levels
        /// differ slightly from those made without it.
        #[builder(default)]
        composed_levels: bool,
    ) -> Self {
        Self(
            lamelle_core::deepzoom::DeepZoomOptions::default()
                .with_tile_size(tile_size)
                .with_overlap(overlap)
                .with_limit_bounds(limit_bounds)
                .with_level_selection(level_selection)
                .with_resize_filter(resize_filter)
                .with_pixel_format(pixel_format)
                .with_reduced_decode(reduced_decode)
                .with_composed_levels(composed_levels),
        )
    }

    /// Width and height in pixels before overlap.
    #[must_use]
    pub fn tile_size(self) -> u32 {
        self.0.tile_size
    }

    /// Pixels shared at each inner edge.
    #[must_use]
    pub fn overlap(self) -> u32 {
        self.0.overlap
    }

    /// Whether the pyramid covers only non-empty slide bounds.
    #[must_use]
    pub fn limit_bounds(self) -> bool {
        self.0.limit_bounds
    }

    /// Native level selection strategy.
    #[must_use]
    pub fn level_selection(self) -> LevelSelection {
        self.0.level_selection
    }

    /// Resampling filter.
    #[must_use]
    pub fn resize_filter(self) -> ResizeFilter {
        self.0.resize_filter
    }

    /// Tile pixel format.
    #[must_use]
    pub fn pixel_format(self) -> PixelFormat {
        self.0.pixel_format
    }

    /// Whether codecs may decode at reduced resolution.
    #[must_use]
    pub fn reduced_decode(self) -> bool {
        self.0.reduced_decode
    }

    /// Whether overview levels may be built from finer levels.
    #[must_use]
    pub fn composed_levels(self) -> bool {
        self.0.composed_levels
    }
}
