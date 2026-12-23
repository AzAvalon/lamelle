//! JPEG: tiles and frames, abbreviated streams with shared tables, streams of more than 8 bits,
//! restart segments decoded as one frame; by lamelle-jpeg.

mod decode;
mod header;
mod restart;
mod rust;

pub(crate) use decode::{box_downscale, decode, decode_deep, decode_grey};
#[allow(unused_imports, reason = "for the NDPI and VMS drivers")]
pub(crate) use header::{Header, markers, max_segment_bytes, parse_header, patch_size};
pub(crate) use restart::decode_block;
#[cfg(any(test, feature = "fuzzing"))]
pub(crate) use rust::decode_scaled;
