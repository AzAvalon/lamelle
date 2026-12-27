use crate::PixelFormat;

/// What to read: a window of one level, and the pixel format wanted. The level, the size and
/// exactly one origin are required: a request without them does not compile. It does not depend
/// on a slide, which checks it when it reads.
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
        /// Pixel format of the image returned (default [`PixelFormat::Rgb8`]). Every format
        /// lamelle reads today gives RGB, which converts to [`PixelFormat::Rgba8`] and
        /// [`PixelFormat::Bgra8`]; a read in a grey or 16-bit format returns an error.
        #[builder(default = PixelFormat::Rgb8)]
        pixel_format: PixelFormat,
        /// Index in [`Slide::images`](crate::Slide::images) (default 0, the main image).
        #[builder(default)]
        image: usize,
        /// Read the level at 1/2^`reduce` of its resolution (default 0), by decoding its tiles
        /// smaller: faster, but not the pixels of a coarser level. The origin and the size are
        /// then in those reduced pixels: a `location_level0` origin is divided by the downsample
        /// times `2^reduce`.
        ///
        /// Only some levels can: their tiles are JPEG or JPEG 2000, `reduce` is at most 3, and
        /// the sides of a tile are multiples of `2^reduce`. NDPI, VMS and VSI levels cannot, nor
        /// those whose tiles are placed one by one (MIRAX, CZI, Trestle, stitched BIF). Any
        /// other read fails with
        /// [`InvalidRequest::Reduce`](crate::error::InvalidRequest::Reduce): read the level
        /// without `reduce` then, and resize the image.
        #[builder(default)]
        reduce: u8,
    ) -> Self {
        let (x, y, level0) = origin;
        let (w, h) = size;
        let request = if level0 {
            lamelle_core::ReadRequest::at_level0(level, x, y, w, h)
        } else {
            lamelle_core::ReadRequest::at_level(level, x, y, w, h)
        };
        Self(
            request
                .with_format(pixel_format)
                .with_image(image)
                .with_reduce(reduce),
        )
    }

    /// Pyramid level, 0 for full resolution.
    #[must_use]
    pub fn level(self) -> usize {
        self.0.level()
    }

    /// Width and height of the window, in the pixels it is read in.
    #[must_use]
    pub fn size(self) -> (u32, u32) {
        self.0.size()
    }

    /// The origin given with `location`, in the pixels the window is read in; `None` when the
    /// request was built with `location_level0`.
    #[must_use]
    pub fn location(self) -> Option<(i64, i64)> {
        self.0.location()
    }

    /// The origin given with `location_level0`, in level-0 pixels; `None` when the request was
    /// built with `location`.
    #[must_use]
    pub fn location_level0(self) -> Option<(i64, i64)> {
        self.0.location_level0()
    }

    /// Pixel format of the image returned.
    #[must_use]
    pub fn pixel_format(self) -> PixelFormat {
        self.0.pixel_format()
    }

    /// Index of the image, 0 for the main one.
    #[must_use]
    pub fn image(self) -> usize {
        self.0.image()
    }

    /// The level is read at 1/2^`reduce` of its resolution.
    #[must_use]
    pub fn reduce(self) -> u8 {
        self.0.reduce()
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
    /// downsample times `2^reduce` and rounded down to a whole pixel, negative origins too.
    /// OpenSlide keeps the fraction and resamples at that position instead: rounding down gives
    /// the whole pixel that holds it.
    pub fn location_level0(
        self,
        x: i64,
        y: i64,
    ) -> ReadRequestBuilder<read_request_builder::SetOrigin<S>> {
        self.origin((x, y, true))
    }
}
