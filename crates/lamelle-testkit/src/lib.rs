//! Test kit of lamelle: slides written byte by byte, damaged on purpose where a test needs it,
//! and the helpers the tests share.
//!
//! * [`tiff`]: TIFF files entry by entry, classic or BigTIFF, either byte order, NDPI's dialect.
//! * [`slides`]: whole slides (tiled and stripped TIFF, 16-bit TIFF, CZI, NGR and VMU), the
//!   pixel pattern they hold, temporary directories, and where the real slides are.
//! * [`dicom`]: DICOM WSI instances, uncompressed or RLE Lossless.
//! * [`kfb`]: KFBio KFB files.
//! * [`zarr`]: OME-Zarr images.
//! * [`damage`]: tiles damaged on purpose, and an exact check of a window's pixels.
//! * [`restart`]: grey baseline JPEGs with restart markers (NDPI strips, VMS grids).
//! * [`bundle`]: several files of a slide packed in one input, as the fuzz target reads them.
//! * [`faults`]: the faults a test injects into reads, and the slides of the slide bucket.
//! * [`corpus`]: the synthetic slides of the golden corpus.
//! * [`deepzoom17`]: the 17 Deep Zoom option sets and the slides of the Deep Zoom differential.
//! * [`golden`]: the golden corpus format, its requests, recording and comparison.
//! * [`manifest`]: the real slides of `bench/slides.toml`.
//! * [`probe`]: the all-paths probe of the real test data.

#![deny(unsafe_code)]

pub mod bundle;
pub mod corpus;
pub mod damage;
pub mod deepzoom17;
pub mod dicom;
pub mod faults;
pub mod golden;
pub mod kfb;
pub mod manifest;
pub mod probe;
pub mod restart;
pub mod slides;
pub mod tiff;
pub mod zarr;
