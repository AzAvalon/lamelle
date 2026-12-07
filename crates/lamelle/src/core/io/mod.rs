//! Every byte reaches the library through the two traits of this module, [`Blob`] and [`Dir`].

mod blob;
mod browser;
mod mem;
mod native;
pub(crate) mod path;
mod read_at;
mod redact;

// what a caller implements for its own sources, and what those traits name
#[allow(
    unused_imports,
    reason = "the interface of the module, not all of it used in every build"
)]
pub(crate) use self::blob::{METADATA_BLOCK_BYTES, local_file, read, read_many, within};
#[allow(
    unused_imports,
    reason = "native or browser exports the bounds; the other file is empty on this target"
)]
pub use self::{
    blob::{Access, Advice, Blob, Dir, Entry, ProfileId, Version},
    browser::*,
    mem::{MemBlob, MemDir, slide_path},
    native::*,
    read_at::{ReadAt, ReadAtBlob},
};
pub(crate) use redact::redact;
#[allow(unused_imports, reason = "for the browser binding")]
pub(crate) use redact::redact_urls;
