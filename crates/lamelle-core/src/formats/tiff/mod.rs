//! TIFF container: the lazy directory parser (TIFF, BigTIFF and the NDPI dialect) and the tiled
//! image most TIFF-based formats are made of.

mod image;
mod parser;
mod slide;
#[cfg(test)]
#[allow(dead_code, reason = "the builders of the TIFF readers' tests")]
pub(crate) mod testutil;

#[allow(
    unused_imports,
    reason = "not every TIFF driver reads with each of these"
)]
pub(crate) use image::TiffImage;
#[allow(
    unused_imports,
    reason = "not every TIFF driver reads with each of these"
)]
pub(crate) use parser::{BytesAt, Endian, Entry, Ifd, IntArray, Tiff, fits, tag};
pub(crate) use slide::{name_by_subfile, tiff_image, tiff_levels};
