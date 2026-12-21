use crate::{
    PixelFormat,
    deepzoom::{LevelSelection, ResizeFilter},
};

/// Deep Zoom rendering settings. Tile size excludes overlap and is always explicit.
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
    #[builder]
    pub fn new(
        /// Width and height in pixels before overlap.
        tile_size: u32,
        #[builder(default)] overlap: u32,
        #[builder(default)] limit_bounds: bool,
        #[builder(default)] level_selection: LevelSelection,
        #[builder(default)] resize_filter: ResizeFilter,
        #[builder(default = PixelFormat::Rgb8)] pixel_format: PixelFormat,
        #[builder(default)] reduced_decode: bool,
        #[builder(default)] composed_levels: bool,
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
    pub fn tile_size(self) -> u32 {
        self.0.tile_size
    }

    /// Pixels shared at each inner edge.
    pub fn overlap(self) -> u32 {
        self.0.overlap
    }

    /// Whether the pyramid covers only non-empty slide bounds.
    pub fn limit_bounds(self) -> bool {
        self.0.limit_bounds
    }

    /// Native level selection strategy.
    pub fn level_selection(self) -> LevelSelection {
        self.0.level_selection
    }

    /// Resampling filter.
    pub fn resize_filter(self) -> ResizeFilter {
        self.0.resize_filter
    }

    /// Tile pixel format.
    pub fn pixel_format(self) -> PixelFormat {
        self.0.pixel_format
    }

    /// Whether codecs may decode at reduced resolution.
    pub fn reduced_decode(self) -> bool {
        self.0.reduced_decode
    }

    /// Whether overview levels may be built from finer levels.
    pub fn composed_levels(self) -> bool {
        self.0.composed_levels
    }
}
