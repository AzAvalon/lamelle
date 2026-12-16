//! ARGOS AVS: a tiled BigTIFF whose first directory holds the `Argos.Scan.Metadata` XML in tag
//! 65000. Z-stacks are pyramids one after another; the middle plane is the slide, as in OpenSlide.

mod open;
#[cfg(test)]
mod tests;
mod xml;

pub(crate) use open::Argos;
