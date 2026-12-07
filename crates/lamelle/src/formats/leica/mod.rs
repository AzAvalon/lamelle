//! Leica SCN: a BigTIFF whose first ImageDescription is an XML collection of images. Each image
//! is a pyramid of TIFF directories placed in the collection by its view (nanometres); the macro
//! image covers the whole collection. Main (brightfield) images are areas of shared levels that
//! span the whole collection, nothing is painted between them (as OpenSlide).

mod open;
mod reader;
#[cfg(test)]
mod tests;

pub(crate) use open::Leica;
