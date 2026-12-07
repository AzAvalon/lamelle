//! Shared code of the `lamelle-bench` suite and the pixel-parity tests (`tests/parity.rs`): the slide
//! manifest, one [`Backend`] per library, and the DeepZoom scans the benchmarks read.
//!
//! Every library is set up the same way ([`setup`]): one 1 GiB tile cache, and an internal thread
//! pool (where the library has one) of exactly as many threads as the benchmark reads with.

pub mod backend;
pub mod manifest;
pub mod same_image;
pub mod scan;
mod setup;

pub use backend::{Backend, Library, open, open_among};
pub use manifest::{Slide, slides};
pub use scan::{
    DzTile, LevelInfo, Region, Scan, dz_downsample, dz_region, level_for, plan, scan_tiles,
};
pub use setup::{
    CACHE_BYTES, cache_bytes, clear_lamelle_engine, current_lamelle_engine, lamelle_engine, setup,
    setup_full, side_engine,
};
