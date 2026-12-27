//! The decoders: JPEG, JPEG 2000, JPEG XR, the TIFF sample codecs, PNG, BMP, WebP, DICOM RLE,
//! the byte codecs of Zarr and uncompressed samples, all in Rust. [`CodecSet`] decodes the chunks of
//! every slide of its engine.

// The executor and the drivers are this module's users, with its tests and the fuzz entry
// points.
#![allow(dead_code, reason = "not every build uses every item")]

mod bmp;
mod check;
pub(crate) mod crc32c;
mod env;
mod expand;
mod fields;
#[cfg(feature = "fuzzing")]
pub(crate) mod fuzz;
mod j2k;
mod jpeg;
mod jpegxr;
mod packed;
mod png;
#[cfg(test)]
mod properties;
mod raw;
mod rle;
mod samples;
mod set;
mod sniff;
#[cfg(test)]
mod streams;
mod webp;
mod ycbcr;
mod zstandard;

pub(crate) use jpeg::parse_header as jpeg_header;
// NDPI and VMS find their restart segments with these
pub(crate) use check::check_size;
pub(crate) use jpeg::{Header as JpegHeader, markers as jpeg_markers, max_segment_bytes};
pub(crate) use samples::SAMPLE_COMPRESSIONS;
pub(crate) use set::CodecSet;
