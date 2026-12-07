//! Olympus cellSens VSI: a `.vsi` TIFF (thumbnail, macro, label, and a tree of Olympus tags with
//! each image's true size and pixel size) next to a directory `_<name>_/` holding one ETS file per
//! image (`stack*/frame_*.ets`): a tile table and JPEG 2000, JPEG or raw tiles, levels halving.
//!
//! The slide is the largest ETS file of a stack numbered 10000 or more; level sizes are the
//! image's boundary from the `.vsi`, halved and rounded up per level; downsamples are powers of
//! two; tiles the table lacks show the ETS background colour. Brightfield (8-bit RGB) only.
//!
//! A tile's codec is told by its first bytes (`Codec::Sniff`). Format details: `specs/vsi.md`.
//!
//! TODO: 16-bit and fluorescence images (pixel type 4, several channels or planes; see the open
//! items of `specs/vsi.md`); refused with `Unsupported` for now. No sample to validate them yet.

mod ets;
mod open;
mod reader;
mod tags;
#[cfg(test)]
mod tests;

pub(crate) use open::Vsi;
