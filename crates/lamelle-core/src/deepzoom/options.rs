//! The parameters of a Deep Zoom pyramid: tile size, overlap, bounds, level selection, resize
//! filter, pixel format.

use std::hash::{Hash, Hasher};

use crate::core::pixel::PixelFormat;

/// How a Deep Zoom level picks the native level its tiles are read from.
///
/// A Deep Zoom level has a power-of-two downsample from level 0. Native levels rarely match it
/// exactly: a GT450 SVS has downsamples 1, 4.0001 and 16.0005, so its 16x Deep Zoom level is a
/// hair finer than the third native level, and a Leica SCN has 3.9999 and 15.999, a hair finer
/// than the 4x and 16x Deep Zoom levels.
///
/// Whatever the strategy, a tile on the last row or column can also be stretched by up to 1 px:
/// Deep Zoom level sizes are rounded up, native level sizes are rounded down. The upscale bounds
/// below are for the other tiles.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum LevelSelection {
    /// The coarsest native level that is not coarser than the Deep Zoom level, as OpenSlide's
    /// `get_best_level_for_downsample` and `deepzoom.py` pick it (and
    /// [`Slide::best_level`](crate::Slide::best_level)). Tiles are
    /// never upscaled, but a level coarser by a rounding error is skipped: the 16x level of a
    /// GT450 SVS reads 16 times the pixels from the 4x level.
    Finer,
    /// [`Finer`](Self::Finer), unless a coarser native level is within the given relative
    /// tolerance (`0.01` = 1 %): the coarsest level whose downsample is at most `1 + tolerance`
    /// times the Deep Zoom level's. Tiles are upscaled by at most that factor, and the pick is
    /// the same as `Finer` when no level is that close. With 1 % the 16x level of a GT450 SVS
    /// reads from the 16.0005x level.
    ///
    /// The tolerance must be finite and non-negative ([`DeepZoom::new`](super::DeepZoom::new) returns
    /// [`InvalidRequest::Settings`](crate::InvalidRequest::Settings) otherwise); `0.0` is `Finer`.
    FinerWithin(f64),
    /// The native level whose downsample is closest to the Deep Zoom level's (smallest absolute
    /// difference; the finer level on a tie).
    ///
    /// # Warning
    ///
    /// The pick is unbounded: it can be a level up to 2x coarser than the Deep Zoom level, whose
    /// tiles are then upscaled up to 2x and visibly blurred. With downsamples 1 and 2.9, the 2x
    /// level reads from 2.9 and upscales 1.45x. Prefer [`FinerWithin`](Self::FinerWithin).
    Closest,
}

impl Default for LevelSelection {
    /// `FinerWithin(0.01)`: never more than 1 % coarser than the Deep Zoom level, and a native
    /// level off by a rounding error is used rather than skipped.
    fn default() -> Self {
        LevelSelection::FinerWithin(0.01)
    }
}

impl LevelSelection {
    /// The tolerance's bits, `-0.0` as `0.0`: equality and hashing see one value per tolerance
    /// (`f64` has no `Eq`; a NaN tolerance equals itself, `new` rejects it anyway).
    fn key(self) -> (u8, u64) {
        match self {
            LevelSelection::Finer => (0, 0),
            LevelSelection::FinerWithin(t) => (1, if t == 0.0 { 0 } else { t.to_bits() }),
            LevelSelection::Closest => (2, 0),
        }
    }
}

impl PartialEq for LevelSelection {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for LevelSelection {}

impl Hash for LevelSelection {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

/// Filter resizing the regions read to their Deep Zoom tile size.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ResizeFilter {
    /// Nearest pixel: fastest, aliased.
    Nearest,
    /// Box (area average): fast, blocky.
    Box,
    /// Linear interpolation: smooth, a little soft.
    Bilinear,
    /// Bilinear speed, bicubic-like downscaling.
    Hamming,
    /// Catmull-Rom bicubic.
    CatmullRom,
    /// Mitchell-Netravali bicubic.
    Mitchell,
    /// Gaussian, standard deviation 0.5.
    Gaussian,
    /// Truncated sinc over 3 lobes: the sharpest (OpenSlide's `deepzoom.py` uses PIL's
    /// Lanczos too).
    #[default]
    Lanczos3,
}

/// Parameters of a Deep Zoom pyramid, see [`DeepZoom::new`](super::DeepZoom::new). Start from
/// [`DeepZoomOptions::default`] and override with the `with_*` setters.
///
/// The defaults: 254 px tiles, no overlap (`deepzoom.py` has 1 px), the full image (not
/// `limit_bounds`), [`LevelSelection::FinerWithin(0.01)`](LevelSelection::FinerWithin)
/// (`deepzoom.py` picks like [`LevelSelection::Finer`]), [`ResizeFilter::Lanczos3`], RGB, tiles
/// decoded at full resolution, every level read from a native level (no composed levels).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct DeepZoomOptions {
    /// Width and height of a tile, overlap excluded (default 254: 256 with a 1 px overlap on
    /// both sides). At least 1.
    pub tile_size: u32,
    /// Pixels each tile shares with its neighbours, on every inner edge (default 0). At most
    /// `tile_size`.
    pub overlap: u32,
    /// Cover only the slide's non-empty rectangle (`openslide.bounds-*` properties, the whole
    /// slide when it has none) instead of the full image (default false).
    pub limit_bounds: bool,
    /// How each Deep Zoom level picks the native level it reads from (default
    /// `FinerWithin(0.01)`).
    pub level_selection: LevelSelection,
    /// Filter resizing reads to their tile size (default Lanczos3).
    pub resize_filter: ResizeFilter,
    /// Pixel layout of the tiles (default [`PixelFormat::Rgb8`]: RGB over the background
    /// colour; [`PixelFormat::Rgba8`]: alpha 0 where the slide has no data).
    pub pixel_format: PixelFormat,
    /// Decode tiles at 1/2, 1/4 or 1/8 of their resolution where a Deep Zoom tile is read from
    /// a native level at least twice as fine (default false): JPEG tiles by DCT scaling,
    /// JPEG 2000 tiles without their finest wavelet levels, then resized with
    /// [`resize_filter`](Self::resize_filter) from there. Several times less decoding for the
    /// levels between native ones (slides whose levels are 4 times apart: Aperio, Leica,
    /// DICOM), pixels close to the default's but not identical (the decoder's average of each
    /// 2 x 2 to 8 x 8 block instead of the filter's). Formats and levels that cannot decode
    /// reduced (other codecs, tile sides not multiples of 8, MIRAX, NDPI, iSyntax...) are read
    /// as without it.
    pub reduced_decode: bool,
    /// Make the overview levels from the next finer level instead of reading a native level
    /// (default false; [`DeepZoom::composed`](super::DeepZoom::composed) says which levels):
    /// the levels above the coarsest native one but the first, and those more than 8 native
    /// pixels per pixel from theirs. Their tiles are cut from 256 px blocks, each made from the
    /// 2 x 2 blocks of the next finer level and kept in a cache of their own
    /// ([`EngineBuilder::deepzoom_cache`](crate::EngineBuilder::deepzoom_cache)), so every read stays within a block of the first level
    /// that is not composed, whatever the slide's size: a slide without small levels is not
    /// read whole for its top tiles or its [`thumbnail`](super::DeepZoom::thumbnail). Pixels
    /// are those of a resize in steps of 2 instead of one: 37 dB PSNR or more from the direct
    /// read on the test slides (32 dB or more on the last row and column). Without it, every
    /// tile is read as by `deepzoom.py`, its native region read whole, up to
    /// `Limits::read_bytes` ([`Error::LimitExceeded`](crate::Error::LimitExceeded)
    /// past it).
    pub composed_levels: bool,
}

impl Default for DeepZoomOptions {
    fn default() -> Self {
        DeepZoomOptions {
            tile_size: 254,
            overlap: 0,
            limit_bounds: false,
            level_selection: LevelSelection::default(),
            resize_filter: ResizeFilter::default(),
            pixel_format: PixelFormat::Rgb8,
            reduced_decode: false,
            composed_levels: false,
        }
    }
}

impl DeepZoomOptions {
    /// Sets [`tile_size`](Self::tile_size).
    #[must_use]
    pub fn with_tile_size(mut self, tile_size: u32) -> Self {
        self.tile_size = tile_size;
        self
    }

    /// Sets [`overlap`](Self::overlap).
    #[must_use]
    pub fn with_overlap(mut self, overlap: u32) -> Self {
        self.overlap = overlap;
        self
    }

    /// Sets [`limit_bounds`](Self::limit_bounds).
    #[must_use]
    pub fn with_limit_bounds(mut self, limit_bounds: bool) -> Self {
        self.limit_bounds = limit_bounds;
        self
    }

    /// Sets [`level_selection`](Self::level_selection).
    #[must_use]
    pub fn with_level_selection(mut self, level_selection: LevelSelection) -> Self {
        self.level_selection = level_selection;
        self
    }

    /// Sets [`resize_filter`](Self::resize_filter).
    #[must_use]
    pub fn with_resize_filter(mut self, resize_filter: ResizeFilter) -> Self {
        self.resize_filter = resize_filter;
        self
    }

    /// Sets [`pixel_format`](Self::pixel_format).
    #[must_use]
    pub fn with_pixel_format(mut self, pixel_format: PixelFormat) -> Self {
        self.pixel_format = pixel_format;
        self
    }

    /// Sets [`reduced_decode`](Self::reduced_decode).
    #[must_use]
    pub fn with_reduced_decode(mut self, reduced_decode: bool) -> Self {
        self.reduced_decode = reduced_decode;
        self
    }

    /// Sets [`composed_levels`](Self::composed_levels).
    #[must_use]
    pub fn with_composed_levels(mut self, composed_levels: bool) -> Self {
        self.composed_levels = composed_levels;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_selection_equality_is_bitwise_with_one_zero() {
        use std::collections::HashSet;
        assert_eq!(
            LevelSelection::FinerWithin(0.0),
            LevelSelection::FinerWithin(-0.0)
        );
        assert_ne!(
            LevelSelection::FinerWithin(0.01),
            LevelSelection::FinerWithin(f64::from_bits(0.01f64.to_bits() + 1))
        );
        assert_ne!(LevelSelection::Finer, LevelSelection::FinerWithin(0.0));
        let set: HashSet<_> = [
            LevelSelection::FinerWithin(0.0),
            LevelSelection::FinerWithin(-0.0),
            LevelSelection::Closest,
        ]
        .into_iter()
        .collect();
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn defaults() {
        let o = DeepZoomOptions::default();
        assert_eq!(o.tile_size, 254);
        assert_eq!(o.overlap, 0);
        assert!(!o.limit_bounds);
        assert_eq!(o.level_selection, LevelSelection::FinerWithin(0.01));
        assert_eq!(o.resize_filter, ResizeFilter::Lanczos3);
        assert_eq!(o.pixel_format, PixelFormat::Rgb8);
        assert!(!o.reduced_decode);
        assert!(!o.composed_levels);
        assert!(o.with_composed_levels(true).composed_levels);
    }

    /// Every builder sets its field and only it.
    #[test]
    fn builders_set_their_field() {
        let d = DeepZoomOptions::default();
        let o = d
            .with_tile_size(512)
            .with_overlap(3)
            .with_limit_bounds(true)
            .with_level_selection(LevelSelection::Closest)
            .with_resize_filter(ResizeFilter::Nearest)
            .with_pixel_format(PixelFormat::Rgba8)
            .with_reduced_decode(true)
            .with_composed_levels(true);
        assert_eq!(
            (o.tile_size, o.overlap, o.limit_bounds, o.level_selection),
            (512, 3, true, LevelSelection::Closest)
        );
        assert_eq!(
            (
                o.resize_filter,
                o.pixel_format,
                o.reduced_decode,
                o.composed_levels
            ),
            (ResizeFilter::Nearest, PixelFormat::Rgba8, true, true)
        );
        assert_eq!(
            d.with_resize_filter(ResizeFilter::Box).resize_filter,
            ResizeFilter::Box
        );
        assert_eq!(
            d.with_resize_filter(ResizeFilter::Box)
                .with_resize_filter(ResizeFilter::Lanczos3),
            d
        );
    }

    /// Equal selections hash equal: `Finer`, `Closest`, and tolerances by their bits.
    #[test]
    fn selections_hash_with_their_equality() {
        use std::collections::hash_map::DefaultHasher;
        let h = |s: LevelSelection| {
            let mut h = DefaultHasher::new();
            s.hash(&mut h);
            h.finish()
        };
        assert_eq!(
            h(LevelSelection::FinerWithin(0.0)),
            h(LevelSelection::FinerWithin(-0.0))
        );
        assert_ne!(h(LevelSelection::Finer), h(LevelSelection::Closest));
        assert_eq!(
            LevelSelection::FinerWithin(f64::NAN),
            LevelSelection::FinerWithin(f64::NAN),
            "the same bits"
        );
        assert_eq!(LevelSelection::default(), LevelSelection::FinerWithin(0.01));
    }
}
