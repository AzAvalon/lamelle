//! The disk tier of the store adapter: sparse local files of the objects read, their bytes
//! written as they are fetched, so that bytes fetched once are read from local disk after.
//!
//! * `tier/`: [`Disk`], one per store: the directory, its lock, the objects, the budget.
//! * `mirror/`: [`Mirror`], one object's file, its spans, and the fetches in progress.
//! * `spans.rs`: the byte spans of an object that are on disk.
//! * `writer.rs`: the thread that writes fetched bytes behind the reads.
//! * `record/`: the persistent record of the spans (`keep`), from one snapshot.
//! * `store.rs`: the disk tier as the store logic sees it.
//! * `files.rs`: the private directory, file names and how files are opened.
//! * `tables.rs`: parsed tables kept beside the objects they were built from.
//! * `pread.rs`: reads that do not wait for the disk (FFI).

mod files;
mod mirror;
mod pread;
mod record;
mod spans;
mod store;
mod tables;
mod tier;
mod writer;

#[allow(
    unused_imports,
    reason = "the interface of the disk tier, for the fetch path of the store adapter"
)]
pub(in crate::store::adapter) use self::files::{open_local, private_dir};
#[allow(
    unused_imports,
    reason = "the interface of the disk tier, for the fetch path of the store adapter"
)]
pub(crate) use self::{
    mirror::{Claim, Fetched, Mirror},
    store::OnRuntime,
    tier::{Disk, DiskOptions, max_unwritten},
};
