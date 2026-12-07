//! Philips TIFF: tiled levels with padded sizes; the XML description gives each level's pixel
//! spacing, from which the true sizes follow.

mod open;
mod reader;
#[cfg(test)]
mod tests;
mod xml;

pub(crate) use open::Philips;
