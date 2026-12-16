//! Running futures: on the calling thread, or started where they need not be awaited.

mod native;
mod spawn;

#[allow(
    unused_imports,
    reason = "the interface of the module, not all of it used in every build"
)]
pub use self::{native::*, spawn::Spawn};
