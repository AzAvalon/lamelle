//! lamelle in the browser: whole-slide images read from the user's files or from HTTP servers
//! (public buckets, presigned S3 / R2 URLs, any server answering range requests), in WebAssembly.
//!
//! `js/lamelle.js` is the API: `createEngine({ workers, memoryMiB })` starts a few Web
//! Workers, each running this module with an `Engine` of its own (its caches, its store); the
//! page holds them as JavaScript objects, there is no default engine. `engine.open(source)`
//! opens a slide in every worker (one fetches, the others start from what it fetched), and
//! `slide.read(...)` sends each read to the worker that owns its first stored chunk, so a chunk
//! read again is in that worker's caches. Parsed state that is costly to build (a DICOM frame index)
//! is shared between the workers through the page.
//!
//! The module: `Engine` and `Slide` (`src/binding/api.rs`), read through lamelle's store over
//! the page's sources (`src/binding/source.rs`: `fetch`, `Blob.slice`), on the worker's event loop.

#![deny(unsafe_code)]

// A browser module has one thread: the engine's back-end holds JavaScript objects, which are not
// `Send`.
#[cfg(target_feature = "atomics")]
compile_error!("lamelle-wasm runs on one thread: WebAssembly threads (atomics) are not supported");

mod binding;

#[cfg(target_arch = "wasm32")]
pub use binding::{JsDeepZoom, JsEngine, JsSlide, start};
