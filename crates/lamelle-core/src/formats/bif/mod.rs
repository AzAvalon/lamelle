//! Roche/Ventana BIF: tiled TIFF levels whose level-0 tiles overlap. Each scanned area sits at
//! its stage position, and each of its columns and rows of tiles where the joints measured with the
//! one before put it (the mean advance where they are missing), not on the lattice of the mean
//! advance that OpenSlide uses (`stitching`); level sizes come from the far edges of the placed
//! tiles. Tiles are placed at the nearest whole pixel and copied, not resampled.

mod open;
mod reader;
#[cfg(all(test, unix))]
mod seams;
mod stitching;
#[cfg(test)]
mod tests;

pub(crate) use open::Bif;
