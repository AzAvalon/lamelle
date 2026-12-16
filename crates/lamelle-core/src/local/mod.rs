//! Local files: one descriptor per file, positional reads, and a read-only map of the file.
//! Native targets only: a browser has no files to open.

mod browser;
mod native;
mod options;
pub use options::LocalOptions;

#[allow(
    unused_imports,
    reason = "native or browser exports the local files; the other file is empty on this target"
)]
pub(crate) use self::{browser::*, native::*};
