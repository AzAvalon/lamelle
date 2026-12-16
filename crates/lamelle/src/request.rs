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
    #[builder]
    pub fn new(
        #[builder(setters(vis = ""))] origin: (i64, i64, bool),
        /// Width and height in selected-level pixels, regardless of origin units.
        #[builder(with = |width: u32, height: u32| (width, height))]
        size: (u32, u32),
        /// Pyramid level, starting at 0 for full resolution.
        level: usize,
        #[builder(default = PixelFormat::Rgb8)] pixel_format: PixelFormat,
        /// Image index (0 for the main image).
        #[builder(default)]
        image: usize,
        /// Request decoding at 1/2^shift resolution where supported.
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
    /// Top-left pixel in the selected level.
    pub fn location(
        self,
        x: i64,
        y: i64,
    ) -> ReadRequestBuilder<read_request_builder::SetOrigin<S>> {
        self.origin((x, y, false))
    }

    /// Full-resolution origin. Divide by the level downsample and truncate toward zero.
    pub fn location_level0(
        self,
        x: i64,
        y: i64,
    ) -> ReadRequestBuilder<read_request_builder::SetOrigin<S>> {
        self.origin((x, y, true))
    }
}
