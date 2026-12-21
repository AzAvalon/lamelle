//! Zeiss CZI (ZISRAW): a container of segments. A directory lists the subblocks, each an image
//! of one plane at a level-0 position and a scale; the pyramid levels are the subblocks of each
//! scale, the scenes (separate tissue areas) sit side by side in one coordinate space; metadata
//! XML; attachments hold the label, the slide preview and the thumbnail (JPEG or embedded CZI).
//!
//! As OpenSlide: levels down to the coarsest scale every scene has, level sizes from the
//! metadata's image size, `zeiss.*` properties from the same parts of the XML. Where camera
//! tiles overlap, the highest mosaic index shows, as ZEISS draws them (OpenSlide shows the
//! lowest). Pyramid subblocks start at any level-0 pixel: they are placed at the nearest level
//! pixel (OpenSlide resamples them). Brightfield BGR24 and BGR48, uncompressed, Zstandard or
//! JPEG XR. Format details: `specs/czi.md`.

mod container;
mod open;
mod pixels;
mod reader;
#[cfg(test)]
mod tests;
mod xml;

pub(crate) use open::Czi;
