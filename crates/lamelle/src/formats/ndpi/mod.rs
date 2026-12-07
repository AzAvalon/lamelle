//! Hamamatsu NDPI: each level is one JPEG strip. With restart markers, a level is cut into
//! blocks of restart segments, each block decoded by one JPEG call (renumbered markers). Like
//! OpenSlide, extra levels at 1/2, 1/4 and 1/8 come from DCT-scaled decodes.

mod open;
mod reader;
mod strip;
#[cfg(test)]
mod tests;

pub(crate) use open::Ndpi;
