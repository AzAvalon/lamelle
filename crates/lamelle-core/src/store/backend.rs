//! What sends the requests of the store: one bucket or host.

use std::ops::Range;

use bytes::Bytes;

use crate::core::{
    error::Result,
    io::{BoxFut, Entry, MaybeSend, MaybeSync, Version},
};

/// What a store says of an object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectMeta {
    /// Its length in bytes.
    pub len: u64,
    /// Its version, when the store names one that tells its bytes apart (a strong entity
    /// tag). `None`: every open is a new version, and nothing of it is kept across opens.
    pub version: Option<Version>,
}

/// The answer to [`Backend::open`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Opened {
    /// The object, and its first bytes: as many as asked, or all of a shorter object.
    Fresh {
        /// What the store says of it.
        meta: ObjectMeta,
        /// Its first bytes.
        first: Bytes,
    },
    /// The object is still the version the caller named: a reply without a body.
    Unchanged,
}

/// Sends requests to one bucket or host. The store's adapter implements it over
/// `object_store`, the browser binding over `fetch`. An engine may hold several.
///
/// Every request has a deadline inside: its future always completes. The store logic has
/// merged ranges and taken a request slot before it calls: a back-end sends what it is asked,
/// one request per range.
///
/// A back-end checks that a reply covers the range it asked for (the `Content-Range` of a
/// ranged GET; byte 0 for the first block of `open`), and fails the request otherwise: the
/// store logic sees bytes only, and checks their length, not where they came from.
pub trait Backend: MaybeSend + MaybeSync + 'static {
    /// The size and version of `key`, from a HEAD request.
    fn head<'a>(&'a self, key: &'a str) -> BoxFut<'a, Result<ObjectMeta>>;

    /// The first `first` bytes of `key` with its size and version, in one ranged GET. With
    /// `unless`, the request is conditional (`If-None-Match`): [`Opened::Unchanged`] when the
    /// object is still that version.
    fn open<'a>(
        &'a self,
        key: &'a str,
        first: u64,
        unless: Option<&'a Version>,
    ) -> BoxFut<'a, Result<Opened>>;

    /// The bytes of each of `ranges` of `key`, in the order asked. With `version`, every GET
    /// requires it (`If-Match`): an object replaced since fails with
    /// [`StorageClass::Changed`](crate::core::error::StorageClass::Changed) instead of mixing
    /// the bytes of two versions.
    fn get_ranges<'a>(
        &'a self,
        key: &'a str,
        version: Option<&'a Version>,
        ranges: &'a [Range<u64>],
    ) -> BoxFut<'a, Result<Vec<Bytes>>>;

    /// What is directly under `prefix` ("" for the top): objects with their size, and one
    /// entry for each directory. It stops after `max` entries; paths are whole keys.
    fn list<'a>(&'a self, prefix: &'a str, max: usize) -> BoxFut<'a, Result<Vec<Entry>>>;

    /// The name of `key` the same in every engine that reads it (a binding's URL as given,
    /// without its fragment): parsed tables of the object are shared between engines under it.
    /// `None` (the default): they are not.
    fn place(&self, _key: &str) -> Option<String> {
        None
    }
}
