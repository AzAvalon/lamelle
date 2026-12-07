//! The disk tier as the store logic sees it: a copy on local disk of the bytes fetched, per
//! object version. The store adapter implements it over files (`adapter/disk/`); a browser has
//! none. Reads ask the disk tier after the memory tier and before a request: bytes all on disk
//! are read from it, otherwise only the parts missing from disk are fetched (in parallel) and
//! written there, and bytes another request is bringing to disk are waited for, not fetched
//! again.

use std::ops::Range;

use bytes::Bytes;
use futures_util::future::{join, join_all, try_join_all};

use super::{limiter::Target, state::Inner};
use crate::core::{
    error::Result,
    io::{BoxFut, MaybeSend, MaybeSync, Version},
};

/// Bytes on disk between two gaps of a request below which they are fetched again with the
/// gaps (one request instead of two).
pub(super) const BRIDGE: u64 = 64 << 10;

/// The disk tier of a store.
pub(crate) trait DiskTier: MaybeSend + MaybeSync {
    /// The disk copy of the version `version` of `key` on the back-end named `backend`, made
    /// empty on first use. `None` while the tier is off.
    fn object(
        &self,
        backend: &str,
        key: &str,
        len: u64,
        version: &Version,
    ) -> Option<std::sync::Arc<dyn DiskObject>>;
    /// What the tier did and holds.
    fn stats(&self) -> DiskStats;
}

/// The bytes of one object version on disk.
pub(crate) trait DiskObject: MaybeSend + MaybeSync {
    /// Every byte of `r` is on disk. A busy spans lock answers `true` so a prefetch skips the
    /// chunk instead of waiting.
    fn has(&self, r: &Range<u64>) -> bool;
    /// [`DiskObject::has`] when the spans could be read. `None`: the lock was busy, which is
    /// not evidence the bytes are on disk (a fetch must not count that as a disk hit).
    fn has_if_free(&self, r: &Range<u64>) -> Option<bool> {
        Some(self.has(r))
    }
    /// The bytes of `r` without waiting for the disk: `Ok(None)` when they are not all on
    /// disk, `Err(OnDisk)` when they are but not in memory (read them with [`Self::read`]).
    fn read_nowait(&self, r: &Range<u64>) -> std::result::Result<Option<Bytes>, OnDisk>;
    /// The bytes of `r` when all are on disk, read on a thread that may block.
    fn read(&self, r: Range<u64>) -> BoxFut<'static, Option<Bytes>>;
    /// What a request for `r` must do: the parts it fetches itself, claimed until the guard is
    /// dropped, and the fetches of other requests to wait for.
    fn claim(&self, r: &Range<u64>, bridge: u64) -> Claimed;
    /// Keeps the bytes fetched at `offset`.
    fn write(&self, offset: u64, data: &Bytes);
}

/// The bytes are on disk, not in memory: a read of them may block.
#[derive(Debug)]
pub(crate) struct OnDisk;

/// The claim of a request on the bytes it fetches for the disk.
pub(crate) struct Claimed {
    /// The parts to fetch: not on disk, not being fetched by another request.
    pub gaps: Vec<Range<u64>>,
    /// Releases the requests waiting for the gaps when dropped (bytes written, or failed).
    pub guard: Option<Box<dyn MaybeSend>>,
    /// The fetches of other requests that bring the rest.
    pub waits: Vec<BoxFut<'static, ()>>,
}

/// What a disk tier did and holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DiskStats {
    /// Requests served from disk instead of the store.
    pub hits: u64,
    /// Bytes of those requests.
    pub hit_bytes: u64,
    /// Bytes on disk now.
    pub bytes: u64,
    /// Bytes fetched but not kept because the disk was behind.
    pub skipped: u64,
}

impl Inner {
    /// One ranged GET of the version `t`, once the memory tier missed it, through the disk
    /// tier when the object has a copy there: bytes all on disk are read from it; otherwise
    /// the parts missing from disk are fetched (in parallel, holes under [`BRIDGE`] bridged)
    /// and written there.
    pub(super) async fn fetch(&self, t: &Target, r: Range<u64>) -> Result<Bytes> {
        let Some(d) = &t.disk else {
            return self.limiter.get(t, r).await;
        };
        if let Some(b) = read_disk(d.as_ref(), &r).await {
            return Ok(b);
        }
        let Claimed { gaps, guard, waits } = d.claim(&r, BRIDGE);
        if waits.is_empty()
            && let [g] = gaps.as_slice()
            && *g == r
        {
            let got = self.limiter.get(t, r).await?;
            d.write(g.start, &got);
            drop(guard);
            return Ok(got);
        }
        let fetched = try_join_all(gaps.iter().map(|g| self.limiter.get(t, g.clone())));
        let (got, _) = join(fetched, join_all(waits)).await;
        for (g, b) in gaps.iter().zip(&got?) {
            d.write(g.start, b);
        }
        drop(guard);
        if let Some(b) = read_disk(d.as_ref(), &r).await {
            return Ok(b);
        }
        // dropped again before the read: from the store, whole
        self.limiter.get(t, r).await
    }

    /// The bytes of `r` put on disk for a whole-object prefetch: only the parts not on disk and
    /// not being fetched by another request are fetched, and nothing is read back from disk (a
    /// prefetch only puts bytes there). A chunk with nothing of its own left is no prefetch.
    pub(super) async fn fetch_to_disk(&self, t: &Target, r: Range<u64>) -> Result<()> {
        let Some(d) = &t.disk else {
            return Ok(());
        };
        // the waits are other requests' bytes: they write them, this prefetch does not wait
        let Claimed { gaps, guard, .. } = d.claim(&r, BRIDGE);
        if gaps.is_empty() {
            return Ok(());
        }
        self.limiter.count_prefetches(1);
        let got = try_join_all(gaps.iter().map(|g| self.limiter.get(t, g.clone()))).await?;
        for (g, b) in gaps.iter().zip(&got) {
            d.write(g.start, b);
        }
        drop(guard);
        Ok(())
    }
}

/// The bytes of `r` from disk, if all are there: read here when they are in memory, else on a
/// thread that may block (a request's thread waiting for the disk stalls every request).
pub(super) async fn read_disk(d: &dyn DiskObject, r: &Range<u64>) -> Option<Bytes> {
    match d.read_nowait(r) {
        Ok(b) => b,
        Err(OnDisk) => d.read(r.clone()).await,
    }
}
