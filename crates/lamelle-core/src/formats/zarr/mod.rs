//! OME-Zarr 0.5 (OME-NGFF): an image in Zarr version 3 arrays, one a level, each in a directory
//! of its own. The chunks of an array are files, or parts of files that hold several (shards).
//! 8-bit RGB, its colours together or apart. The first group of a bioformats2raw layout is its
//! image. Zarr version 2 is refused. Format details: `specs/zarr.md`.
//!
//! - [`open`]: the driver;
//! - [`ome`], [`level`], [`codecs`], [`json`]: what the metadata says;
//! - [`names`]: the codecs by name, and those a caller names;
//! - [`index`] and [`files`]: where the chunks are, and the files read as one blob.

mod codecs;
mod files;
mod index;
mod json;
mod level;
mod names;
mod ome;
mod open;
#[cfg(test)]
mod tests;

pub(crate) use names::CodecNames;
pub use names::{UnknownZarrCodec, ZarrCodec};
pub(crate) use open::Zarr;
