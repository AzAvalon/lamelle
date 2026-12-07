//! Opening a slide of the manifest with a library, and emptying the libraries' caches.

use crate::{
    manifest::Slide,
    setup::{cache_bytes, clear_lamelle_engine},
};

use super::{
    lamelle_slide::LamelleSlide,
    library::{Backend, Library},
    openslide::OpenSlide,
};

/// Opens the local copy of `slide` with `library`; `None` when the slide is absent or the library
/// does not read its format.
pub fn open(library: Library, slide: &Slide) -> Option<Box<dyn Backend>> {
    open_among(library, slide, 1)
}

/// [`open`], for one of `open_slides` slides open at once: OpenSlide's tile cache belongs to the
/// slide (openslide-rs does not share one between slides), so each slide gets an equal part of
/// the process budget ([`cache_bytes`]) and the process total stays the same as the other
/// libraries' shared cache.
pub fn open_among(library: Library, slide: &Slide, open_slides: usize) -> Option<Box<dyn Backend>> {
    match library {
        Library::Lamelle => Some(Box::new(LamelleSlide::open(slide.local()?)?)),
        Library::OpenSlide if slide.openslide => Some(Box::new(OpenSlide::open(
            &slide.local_file()?,
            cache_bytes() / open_slides.max(1),
        )?)),
        // the formats it reads are its own to say: `None` when it cannot open the file
        #[cfg(feature = "fastslide")]
        Library::FastSlide => Some(Box::new(super::fastslide::FastSlide::open(
            &slide.local_file()?,
        )?)),
        _ => None,
    }
}

/// Empties lamelle's engine's caches (when it has one): its tiles are cached under slide ids
/// that last as long as the engine, so a slide reopened on it would find the previous pass's
/// tiles; and fastslide's global tile cache. OpenSlide's cache belongs to the slide, a new
/// slide has an empty one.
pub fn clear_caches() {
    clear_lamelle_engine();
    #[cfg(feature = "fastslide")]
    super::fastslide::clear_cache();
}
