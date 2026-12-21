//! KFBio KFB (`.kfb`, `.kfbf`): one file of framed records. A fixed header gives the image size,
//! the pixel size and the offsets of a tile index, one 64-byte record a tile (its level's
//! magnification, its position and size, its JPEG's bytes), and of the macro, label and
//! thumbnail JPEGs. Levels are the tiles of each magnification, on a grid when they sit on
//! one, else placed where they say; edge tiles are stored cropped; background tiles are not
//! stored. Brightfield only: fluorescence files (`KFBF`) are refused. Format details:
//! `specs/kfb.md`.
//!
//! The KFB layout and reading rules follow petunia-kfbio from petunia 0.1.2 by ymvk
//! (<https://github.com/ymvk/petunia>, doi:10.5281/zenodo.24953864), used under MIT OR
//! Apache-2.0 with the author's permission.

mod header;
mod open;
mod reader;
#[cfg(test)]
mod tests;

pub(crate) use open::Kfb;
