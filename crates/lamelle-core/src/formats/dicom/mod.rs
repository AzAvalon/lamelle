//! DICOM VL Whole Slide Microscopy: one series of Part-10 files in a directory, one file (or a
//! concatenation of files) per level. Own minimal parser: metadata up to Pixel Data at open,
//! frame index on the first read of a file (through the read's tables), each frame one range.

mod file;
mod open;
mod part10;
mod reader;
mod shared;
#[cfg(test)]
mod tests;

pub(crate) use open::{Dicom, DicomSeries, HEAD as DICOM_HEAD, is_dicom};
