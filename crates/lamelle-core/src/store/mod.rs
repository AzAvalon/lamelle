//! The store logic, without a runtime: flights, range merging, the limiter, the fetch policy,
//! the block cache, readahead and open traces. The store adapter adds the runtime, the HTTP
//! client, the disk tier, hedging and the directory of traces.

// A build without an object-store back-end (local files only, or the browser without some of
// its parts) uses only part of the logic.
#![allow(dead_code, reason = "not every build uses every item")]
// In a browser nothing is `Send` (one thread), and the traits of the core still hand out
// `Arc`: the lint only speaks there.
#![allow(
    clippy::arc_with_non_send_sync,
    reason = "blobs and directories are shared as `Arc` on every target"
)]
#![cfg_attr(
    test,
    allow(
        clippy::single_range_in_vec_init,
        reason = "the tests read batches of one range"
    )
)]

mod adapter;
mod backend;
mod blob;
mod blocks;
mod dir;
mod disk;
mod fetch;
mod flights;
mod limiter;
#[cfg(test)]
mod mem;
mod options;
mod policy;
mod readahead;
mod request;
mod state;
mod stats;
mod sync;
#[cfg(test)]
mod tests;
mod trace;
mod tuning;
mod version;

/// The counting store in memory of the adapter's tests, for the drivers' request counts.
#[cfg(all(test, feature = "object-store"))]
pub(crate) use self::adapter::faulty;
#[allow(
    unused_imports,
    reason = "the interface of the module, not all of it used in every build"
)]
pub(crate) use self::{
    adapter::Remotes,
    disk::{Claimed, DiskObject, DiskStats, DiskTier, OnDisk},
    state::Store,
    trace::{Session, TraceFiles, UrlDir},
    version::object_version,
};
pub use self::{
    backend::{Backend, ObjectMeta, Opened},
    options::{DiskCache, StoreOptions},
    stats::StoreStats,
};
