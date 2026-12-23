//! The associated images of a slide (label, macro, thumbnail) that one stored image holds, and
//! the rules they share: a damaged one is listed and never fails the open, a storage that fails
//! does, and an image of no pixels is refused before a decoder sees it.

#[cfg(test)]
pub(crate) mod frame_0;
mod image;
mod jpeg;
mod made;
mod sized;

pub(crate) use image::{broken, failed, listed};
pub(crate) use jpeg::{jpeg_image, jpeg_size, no_scan};
pub(crate) use made::{Made, made_image};
pub(crate) use sized::{WholeFormat, sized_on_read};
