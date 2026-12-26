//! What sends the requests of the store: one bucket or host.

use std::{
    ops::Range,
    sync::{Arc, Weak},
};

use bytes::Bytes;

use super::{flights::Lands, request::exact};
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

/// A back-end that receives a body in parts, straight into the buffers the store keeps: the
/// clients of the store's adapter.
pub(crate) trait FillBlocks: Backend {
    /// The bytes of `range` of `key` in blocks of `block` bytes (at least 1; the last one may be
    /// shorter), each a buffer of its own. One GET, checked and conditional as those of
    /// [`Backend::get_ranges`]. Once `lands` says that its readers are gone, it is not sent
    /// again: neither after a failure nor because it is slow.
    fn get_blocks<'a>(
        &'a self,
        key: &'a str,
        version: Option<&'a Version>,
        range: Range<u64>,
        block: usize,
        lands: Option<&'a Lands>,
    ) -> BoxFut<'a, Result<Vec<Bytes>>>;

    /// Ready when a request whose readers left now has had the time to end.
    fn late(&self) -> BoxFut<'static, ()>;
}

/// A back-end as the store sends requests to it.
#[derive(Clone)]
pub(crate) enum Remote {
    /// A client of the store's adapter.
    Client(Arc<dyn FillBlocks>),
    /// A back-end a binding handed in.
    Handed(Arc<dyn Backend>),
}

impl Remote {
    pub(super) fn backend(&self) -> &dyn Backend {
        match self {
            Remote::Client(b) => b.as_ref(),
            Remote::Handed(b) => b.as_ref(),
        }
    }

    /// Its address: what tells the back-ends of one store apart.
    pub(super) fn address(&self) -> usize {
        std::ptr::from_ref(self.backend()).cast::<()>() as usize
    }

    /// What keeps its address its own without keeping it alive.
    pub(super) fn downgrade(&self) -> Weak<dyn Backend> {
        match self {
            Remote::Client(b) => {
                let b: Arc<dyn Backend> = b.clone();
                Arc::downgrade(&b)
            }
            Remote::Handed(b) => Arc::downgrade(b),
        }
    }

    /// One GET of `range` of `key` in blocks of `block` bytes (at least 1; the last one may be
    /// shorter), each a buffer of its own. A reply that is not all of the range is an error.
    /// `lands` is told that the request is sent.
    pub(super) async fn get_blocks(
        &self,
        key: &str,
        version: Option<&Version>,
        range: Range<u64>,
        block: usize,
        lands: Option<&Lands>,
    ) -> Result<Vec<Bytes>> {
        match self {
            Remote::Client(b) => {
                if let Some(lands) = lands {
                    lands.sent(b, range.end - range.start);
                }
                b.get_blocks(key, version, range, block, lands).await
            }
            // one handed in (a browser's) keeps its connection when a request is dropped
            Remote::Handed(b) => {
                let ranges = [range];
                let reply = b.get_ranges(key, version, &ranges).await?;
                Ok(in_blocks(&exact(reply, &ranges[0], key)?, block))
            }
        }
    }
}

/// The size of a block no reply is longer than: a reply in such blocks is one buffer.
pub(super) const WHOLE: usize = usize::MAX;

/// `bytes` in blocks of `block` bytes, the last one may be shorter: itself when it is one
/// block, copies otherwise, so that a block kept does not keep the others.
pub(super) fn in_blocks(bytes: &Bytes, block: usize) -> Vec<Bytes> {
    if bytes.len() <= block {
        return vec![bytes.clone()];
    }
    bytes.chunks(block).map(Bytes::copy_from_slice).collect()
}

/// The bytes of a reply asked in blocks of [`WHOLE`]: its one block, none for an empty reply.
pub(super) fn whole(mut blocks: Vec<Bytes>) -> Bytes {
    blocks.pop().unwrap_or_default()
}
