//! One [`Backend`] per library, so that benchmarks and tests drive them the same way.

#[cfg(feature = "fastslide")]
pub mod fastslide;
pub mod lamelle_slide;
mod library;
mod open;
pub mod openslide;

pub use library::{Backend, Library};
pub use open::{clear_caches, open, open_among};
