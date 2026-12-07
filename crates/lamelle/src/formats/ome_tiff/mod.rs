//! OME-TIFF, single file, 8-bit RGB (brightfield): the first ImageDescription is OME-XML listing
//! the images and the directory of each plane; an image's reduced levels are the SubIFDs of its
//! full-resolution directory (OME-TIFF 6, Bio-Formats, QuPath). The largest RGB image is the
//! slide; images named label, macro or thumbnail are associated images.

mod open;
#[cfg(test)]
mod tests;
mod xml;

pub(crate) use open::OmeTiff;
