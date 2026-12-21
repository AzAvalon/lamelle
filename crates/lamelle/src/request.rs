use crate::PixelFormat;

/// A copyable pixel request. Specify a level, a size and exactly one origin.
/// Building a request does not allocate or access a slide.
///
/// ```
/// use lamelle::ReadRequest;
/// let request = ReadRequest::builder().level(0).location(0, 0).size(224, 224).build();
/// ```
///
/// ```compile_fail
/// lamelle::ReadRequest::builder().level(0).size(8, 8).build();
/// ```
/// ```compile_fail
/// lamelle::ReadRequest::builder().location(0, 0).size(8, 8).build();
/// ```
/// ```compile_fail
/// lamelle::ReadRequest::builder().level(0).location(0, 0).build();
/// ```
/// ```compile_fail
/// lamelle::ReadRequest::builder().level(0).level(1).location(0, 0).size(8, 8).build();
/// ```
/// ```compile_fail
/// lamelle::ReadRequest::builder().level(0).location(0, 0).location_level0(0, 0).size(8, 8).build();
/// ```
/// ```compile_fail
/// lamelle::ReadRequest::builder().level(0).location_level0(0, 0).location(0, 0).size(8, 8).build();
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub struct ReadRequest(pub(crate) lamelle_core::ReadRequest);

#[bon::bon]
impl ReadRequest {
    /// Describe a window. The slide validates its level, image and limits at read time.
    #[builder(derive(Clone, Debug), state_mod(vis = "pub"))]
    pub fn new(
        #[builder(setters(vis = ""))] origin: (i64, i64, bool),
        /// Width and height of the window in the pixels it is read in: the selected level's,
        /// halved `reduce` times; never level-0 pixels, whatever the origin.
        #[builder(with = |width: u32, height: u32| (width, height))]
        size: (u32, u32),
        /// Pyramid level, starting at 0 for full resolution.
        level: usize,
        /// Pixel format of the image returned (default [`PixelFormat::Rgb8`]).
        #[builder(default = PixelFormat::Rgb8)]
        pixel_format: PixelFormat,
        /// Image index (0 for the main image).
        #[builder(default)]
        image: usize,
        /// Read the level at 1/2^`reduce` of its resolution, decoded smaller where the codec
        /// can (default 0). The origin and the size are then in those reduced pixels: a
        /// `location_level0` origin is divided by the downsample times `2^reduce`.
        #[builder(default)]
        reduce: u8,
    ) -> Self {
        let (x, y, level0) = origin;
        let (w, h) = size;
        let request = if level0 {
            lamelle_core::ReadRequest::level0(level, x, y, w, h)
        } else {
            lamelle_core::ReadRequest::level(level, x, y, w, h)
        };
        Self(request.format(pixel_format).image(image).reduce(reduce))
    }
}

impl<S: read_request_builder::State> ReadRequestBuilder<S>
where
    S::Origin: read_request_builder::IsUnset,
{
    /// Top-left pixel in the pixels the window is read in (the selected level's, halved
    /// `reduce` times). Negative or past the level: those pixels are background.
    pub fn location(
        self,
        x: i64,
        y: i64,
    ) -> ReadRequestBuilder<read_request_builder::SetOrigin<S>> {
        self.origin((x, y, false))
    }

    /// Top-left pixel in level-0 (full-resolution) pixels. It is divided by the level's
    /// downsample times `2^reduce` and truncated toward zero to a whole pixel, unlike OpenSlide,
    /// which resamples at the fractional position.
    pub fn location_level0(
        self,
        x: i64,
        y: i64,
    ) -> ReadRequestBuilder<read_request_builder::SetOrigin<S>> {
        self.origin((x, y, true))
    }
}
