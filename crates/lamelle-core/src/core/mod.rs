//! Types, errors, limits, blobs and directories, the cursor, the planner, the executor, the
//! chunk cache, the canvas and the core that owns them.

// The core is the vocabulary of the modules that later packages write: until they use it, most
// of it is used by its own tests only.
#![allow(dead_code, reason = "not every build uses every item")]

pub mod ability;
pub mod ahead;
/// Slide setups for the benches. `Blob` is crate-private, so an external bench cannot build one.
// built for the benches only (feature `testing`), never in the library, never in the browser
#[cfg(all(feature = "testing", not(target_arch = "wasm32")))]
pub mod bench;
pub mod buf;
pub mod cache;
pub mod chunk;
pub mod cursor;
pub mod error;
pub mod exec;
pub mod geom;
pub mod io;
pub mod limits;
pub(crate) mod log;
mod owner;
pub mod pixel;
pub mod plan;
pub mod simd;
pub mod size;
pub mod source;
pub(crate) mod sync;
pub mod task;
pub mod telemetry;
#[cfg(test)]
pub(crate) mod test_rng;
pub mod tuning;

#[allow(unused_imports, reason = "the facade, not every build uses all of it")]
pub use owner::{Core, CoreParts, CoreStats};
