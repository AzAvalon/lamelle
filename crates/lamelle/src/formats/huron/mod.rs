//! Huron TissueScope TIFF: an SVS-like tiled pyramid (`Make` starting with `Huron`), the second
//! directory a stripped thumbnail, then label and macro images; `key = value` description lines.

mod open;
#[cfg(test)]
mod tests;

pub(crate) use open::Huron;
