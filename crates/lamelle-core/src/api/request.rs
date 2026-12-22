//! What a read asks for, and the pixels it returns.

use crate::core::{
    error::{InvalidRequest, Result},
    pixel::{PixelFormat, rgb8_to},
};

/// One read: a window of a level, in that level's pixels, and the pixel format wanted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadRequest {
    pub(super) level: usize,
    pub(super) x: i64,
    pub(super) y: i64,
    pub(super) w: u32,
    pub(super) h: u32,
    pub(super) format: PixelFormat,
    pub(super) image: usize,
    pub(super) reduce: u8,
    /// `x` and `y` are in level-0 pixels.
    pub(super) level0: bool,
}

impl ReadRequest {
    /// The pixel format; `Rgb8` by default.
    #[must_use]
    pub fn with_format(mut self, format: PixelFormat) -> ReadRequest {
        self.format = format;
        self
    }

    /// The image of the slide; 0, the main image, by default.
    #[must_use]
    pub fn with_image(mut self, image: usize) -> ReadRequest {
        self.image = image;
        self
    }

    /// Decoded at 1/2^`shift` of the level's resolution: opt-in, as the pixels differ from a full
    /// decode scaled down. A level whose tiles are not JPEG or JPEG 2000, or whose tile sides are
    /// not multiples of 2^`shift`, and a `shift` past 3, are refused
    /// ([`InvalidRequest::Reduce`]).
    #[must_use]
    pub fn with_reduce(mut self, shift: u8) -> ReadRequest {
        self.reduce = shift;
        self
    }

    /// A `w` x `h` window of `level` whose top-left is (`x`, `y`) in that level's pixels.
    #[must_use]
    pub fn at_level(level: usize, x: i64, y: i64, w: u32, h: u32) -> ReadRequest {
        ReadRequest {
            level,
            x,
            y,
            w,
            h,
            format: PixelFormat::Rgb8,
            image: 0,
            reduce: 0,
            level0: false,
        }
    }

    /// A `w` x `h` window of `level` whose top-left is (`x0`, `y0`) in level-0 pixels, as
    /// `openslide_read_region` takes it; the size stays in the level's pixels. The origin is
    /// divided by the level's downsample (times `2^reduce`) and rounded down, for negative
    /// origins too, so the window starts on a whole pixel of the level and holds its stored
    /// pixels. OpenSlide (but for its Leica reader) keeps the fraction and resamples at that
    /// position instead: when `x0` or `y0` is not a multiple of the downsample, its window
    /// starts a fraction of a level pixel later and the pixels differ. Rounding down gives the
    /// whole pixel that holds that position. Origins that are multiples of the downsample give
    /// the same pixels.
    #[must_use]
    pub fn at_level0(level: usize, x0: i64, y0: i64, w: u32, h: u32) -> ReadRequest {
        ReadRequest {
            level0: true,
            ..ReadRequest::at_level(level, x0, y0, w, h)
        }
    }

    /// The pyramid level read, 0 for full resolution.
    #[must_use]
    pub fn level(self) -> usize {
        self.level
    }

    /// Width and height of the window, in the pixels it is read in.
    #[must_use]
    pub fn size(self) -> (u32, u32) {
        (self.w, self.h)
    }

    /// The origin in the level's pixels, as given to [`at_level`](Self::at_level); `None`
    /// when it is in level-0 pixels.
    #[must_use]
    pub fn location(self) -> Option<(i64, i64)> {
        (!self.level0).then_some((self.x, self.y))
    }

    /// The origin in level-0 pixels, as given to [`at_level0`](Self::at_level0); `None` when
    /// it is in the level's pixels.
    #[must_use]
    pub fn location_level0(self) -> Option<(i64, i64)> {
        self.level0.then_some((self.x, self.y))
    }

    /// The pixel format of the image returned.
    #[must_use]
    pub fn pixel_format(self) -> PixelFormat {
        self.format
    }

    /// The image of the slide read; 0 for the main image.
    #[must_use]
    pub fn image(self) -> usize {
        self.image
    }

    /// The reduction: the level is read at 1/2^`reduce` of its resolution.
    #[must_use]
    pub fn reduce(self) -> u8 {
        self.reduce
    }
}

/// Pixels of a read, rows packed top to bottom.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Image {
    width: u32,
    height: u32,
    format: PixelFormat,
    data: Vec<u8>,
}

impl Image {
    pub(crate) fn new(width: u32, height: u32, format: PixelFormat, data: Vec<u8>) -> Image {
        Image {
            width,
            height,
            format,
            data,
        }
    }

    /// Its pixels, width × height, for the read counters.
    pub(crate) fn pixels(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    /// Pixels per row.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Number of rows.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// How each pixel is stored.
    #[must_use]
    pub fn format(&self) -> PixelFormat {
        self.format
    }

    /// The pixels: `width * height * format().bytes_per_pixel()` bytes, rows packed top to bottom.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    /// The samples of a 16-bit image, in the machine's byte order. `None` for an 8-bit image.
    /// The samples are copied: the image stores bytes, and reading them as `u16` without
    /// `unsafe` cannot borrow them.
    ///
    /// ```no_run
    /// # fn f(image: lamelle_core::Image) {
    /// if let Some(samples) = image.as_u16() {
    ///     let brightest = samples.iter().max();
    /// }
    /// # }
    /// ```
    #[must_use]
    pub fn as_u16(&self) -> Option<Vec<u16>> {
        if !matches!(self.format, PixelFormat::Gray16 | PixelFormat::Rgb16) {
            return None;
        }
        let (pairs, _) = self.data.as_chunks::<2>();
        Some(pairs.iter().map(|&b| u16::from_ne_bytes(b)).collect())
    }

    /// The pixels of [`as_bytes`](Self::as_bytes), without a copy.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.data
    }

    /// The same pixels in `format`: RGB to RGBA or BGRA is opaque (alpha 255), RGBA to RGB
    /// drops the alpha. No copy when the image is in `format` already.
    ///
    /// # Errors
    ///
    /// Any other pair of formats: [`InvalidRequest::Format`].
    pub fn into_format(self, format: PixelFormat) -> Result<Image> {
        let data = match (self.format, format) {
            (a, b) if a == b => self.data,
            (PixelFormat::Rgb8, PixelFormat::Rgba8 | PixelFormat::Bgra8) => {
                let px = self.data.len() / 3;
                let n = px
                    .checked_mul(format.bytes_per_pixel())
                    .ok_or(InvalidRequest::Format { format })?;
                let mut out = vec![0; n];
                if !rgb8_to(format, &self.data, &mut out) {
                    return Err(InvalidRequest::Format { format }.into());
                }
                out
            }
            (PixelFormat::Rgba8, PixelFormat::Rgb8) => self
                .data
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|&[r, g, b, _]| [r, g, b])
                .collect(),
            _ => return Err(InvalidRequest::Format { format }.into()),
        };
        Ok(Image {
            format,
            data,
            ..self
        })
    }

    /// A packed image, for tests of [`Image::as_u16`].
    #[cfg(test)]
    pub(crate) fn packed(width: u32, height: u32, format: PixelFormat, data: Vec<u8>) -> Image {
        Image {
            width,
            height,
            format,
            data,
        }
    }
}
