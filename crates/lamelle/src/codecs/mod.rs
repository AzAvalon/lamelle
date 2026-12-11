//! The decoders: JPEG, JPEG 2000, JPEG XR, the TIFF sample codecs, PNG, BMP, DICOM RLE and
//! uncompressed samples. [`CodecSet`] picks a back-end for each codec once and decodes the
//! chunks of every slide of its engine.

// The executor and the drivers are this module's users, with its tests and the fuzz entry
// points.
#![allow(dead_code, reason = "not every build uses every item")]

mod bmp;
mod check;
mod env;
mod fields;
#[cfg(feature = "fuzzing")]
pub(crate) mod fuzz;
mod j2k;
mod jpeg;
mod jpegxr;
mod png;
mod raw;
mod rle;
mod samples;
mod set;
mod sniff;
#[cfg(test)]
mod streams;
mod ycbcr;
mod zstandard;

pub(crate) use jpeg::parse_header as jpeg_header;
// DICOM's tests write lossless and 12-bit JPEG frames with libjpeg-turbo
#[cfg(all(test, feature = "turbojpeg"))]
pub(crate) use jpeg::testing::encode as jpeg_encode;
// NDPI and VMS find their restart segments with these
pub(crate) use check::check_size;
pub(crate) use jpeg::{Header as JpegHeader, markers as jpeg_markers, max_segment_bytes};
pub(crate) use samples::SAMPLE_COMPRESSIONS;
pub(crate) use set::CodecSet;
pub use set::{CodecOptions, J2kChoice, JpegChoice};
