//! The public surface: the engine, the slide, read requests and where a slide is.
//!
//! Local files read blocking and async, a store, a browser.

// In a browser nothing is `Send` (one thread), and the traits of the core still hand out
// `Arc`: the lint only speaks there.
#![allow(
    clippy::arc_with_non_send_sync,
    reason = "slides, blobs and directories are shared as `Arc` on every target"
)]

mod blocking;
mod engine;
mod global;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod golden;
mod ids;
mod lanes;
mod location;
mod oneshot;
mod options;
mod request;
mod slide;
mod stream;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
mod tiles;

pub use self::{
    engine::{Engine, EngineBuilder, Stats},
    location::Location,
    options::OpenOptions,
    request::{Image, ReadRequest},
    slide::{AssociatedInfo, ImageInfo, Level, Slide},
    stream::{ReadStream, StreamOptions, UnorderedReadStream},
    tiles::TileGrid,
};
