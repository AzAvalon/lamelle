//! Generic TIFF: every tiled directory is a level, largest first; a TIFF without tiles reads
//! its largest stripped image and that image's reduced copies.

mod driver;
#[cfg(test)]
mod tests;

pub(super) use driver::GenericTiff;
