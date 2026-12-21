//! Aperio SVS: tiled TIFF levels, `|`-separated description, strip label/macro/thumbnail.

mod open;
mod reader;
#[cfg(test)]
mod tests;

pub(crate) use open::Aperio;
