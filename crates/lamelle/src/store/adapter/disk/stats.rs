//! What the disk tier did.

/// Activity of one disk tier since it was made, all objects together (all zero when it is off).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DiskStats {
    /// Requests served from the disk tier instead of the store (a counter: it only grows).
    pub(crate) hits: u64,
    /// Bytes of those requests (a counter).
    pub(crate) hit_bytes: u64,
    /// Bytes kept on disk now (a gauge: it drops when objects are evicted), at most
    /// `DiskOptions::max_bytes` give or take the objects being written.
    pub(crate) bytes_on_disk: u64,
    /// Bytes fetched but not kept because the disk was behind (a counter).
    pub(crate) skipped_bytes: u64,
}
