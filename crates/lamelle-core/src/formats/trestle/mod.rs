//! Trestle (MedScan) TIFF: one tiled directory per level whose tiles overlap their neighbours by
//! the per-level amounts of `OverlapsXY` in the description, and a `.Full` JPEG beside the file
//! (the macro image). As in OpenSlide, the tile below or to the right shows where tiles overlap.

mod open;
mod reader;
#[cfg(test)]
mod tests;

pub(crate) use open::Trestle;
