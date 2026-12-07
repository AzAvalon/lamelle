//! JPEG 2000: codestreams and JP2 files, by OpenJPEG or dicom-toolkit-jpeg2000.

mod codestream;
mod layout;
#[cfg(feature = "openjpeg")]
mod openjpeg;
mod rust;

pub(crate) use codestream::{codestream_mct, decode, decode_reduced, size};
