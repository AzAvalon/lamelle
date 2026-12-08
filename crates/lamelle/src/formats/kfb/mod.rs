//! KFBio KFB (`.kfb`, `.kfbf`): one file of framed records. A fixed header gives the image size,
//! the pixel size and the offsets of a tile index, one 64-byte record a tile (its level's
//! magnification, its position and size, its JPEG's bytes), and of the macro, label and
//! thumbnail JPEGs. Levels are the tiles of each magnification on a regular grid; edge tiles are
//! stored cropped; background tiles are not stored. Brightfield only: fluorescence files
//! (`KFBF`) are refused. Format details: `specs/kfb.md`.

mod header;
mod open;
mod reader;
#[cfg(test)]
mod tests;

pub(crate) use open::Kfb;
