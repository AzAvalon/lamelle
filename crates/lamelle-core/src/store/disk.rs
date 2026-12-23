//! The disk tier as the store logic sees it: a copy on local disk of the bytes fetched, per
//! object version. The store adapter implements it over files (`adapter/disk/`); a browser has
//! none. Reads ask the disk tier after the memory tier and before a request: bytes all on disk
//! are read from it, otherwise only the parts missing from disk are fetched (in parallel) and
//! written there, and bytes another request is bringing to disk are waited for, not fetched
//! again.

use std::ops::Range;

use bytes::{Bytes, BytesMut};
use futures_util::future::{join, join_all, try_join_all};

use super::{
    backend::{WHOLE, in_blocks, whole},
    limiter::Target,
    state::Inner,
};
use crate::core::{
    cursor::wide,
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
    /// The bytes of each of `ranges` without waiting for the disk: `Ok(None)` when they are not
    /// all on disk, `Err(OnDisk)` when they are but not in memory (read them with
    /// [`Self::read`]). One answer per range, in the order asked.
    fn read_nowait(&self, ranges: &[Range<u64>])
    -> Vec<std::result::Result<Option<Bytes>, OnDisk>>;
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
        self.fetch_blocks(t, r, WHOLE).await.map(whole)
    }

    /// [`Inner::fetch`] in blocks of `block` bytes (the last one may be shorter), each a buffer
    /// of its own. The body of a request for all of `r` fills them as it arrives, and they are
    /// what the disk tier writes.
    pub(super) async fn fetch_blocks(
        &self,
        t: &Target,
        r: Range<u64>,
        block: usize,
    ) -> Result<Vec<Bytes>> {
        let Some(d) = &t.disk else {
            return self.limiter.get_blocks(t, r, block).await;
        };
        if let Some(b) = read_disk(d.as_ref(), &r).await {
            return Ok(in_blocks(&b, block));
        }
        let Claimed { gaps, guard, waits } = d.claim(&r, BRIDGE);
        if waits.is_empty()
            && let [g] = gaps.as_slice()
            && *g == r
        {
            let got = self.limiter.get_blocks(t, r, block).await?;
            let mut at = g.start;
            for b in &got {
                d.write(at, b);
                at += wide(b.len());
            }
            drop(guard);
            return Ok(got);
        }
        let fetched = try_join_all(gaps.iter().map(|g| self.limiter.get(t, g.clone())));
        let (got, _) = join(fetched, join_all(waits)).await;
        let got = got?;
        for (g, b) in gaps.iter().zip(&got) {
            d.write(g.start, b);
        }
        drop(guard);
        if let Some(b) = read_disk(d.as_ref(), &r).await {
            return Ok(in_blocks(&b, block));
        }
        if gaps.is_empty() {
            // the other requests brought it all, and the disk does not have it
            return self.limiter.get_blocks(t, r, block).await;
        }
        // Not all on disk: dropped again before the read, or never kept (the disk is behind).
        // The parts fetched here are not fetched again, only those between them that the disk
        // does not have.
        let mut between = Vec::new();
        let mut from = r.start;
        for g in &gaps {
            if from < g.start {
                between.push(from..g.start);
            }
            from = g.end;
        }
        if from < r.end {
            between.push(from..r.end);
        }
        let rest = try_join_all(between.iter().map(|p| async move {
            match read_disk(d.as_ref(), p).await {
                Some(b) => Ok(b),
                None => self.limiter.get(t, p.clone()).await,
            }
        }))
        .await?;
        let mut parts: Vec<(u64, Bytes)> = gaps
            .iter()
            .chain(&between)
            .map(|p| p.start)
            .zip(got.into_iter().chain(rest))
            .collect();
        parts.sort_unstable_by_key(|(at, _)| *at);
        let mut joined = BytesMut::new();
        for (_, b) in &parts {
            joined.extend_from_slice(b);
        }
        Ok(in_blocks(&joined.freeze(), block))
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
    match d.read_nowait(std::slice::from_ref(r)).pop()? {
        Ok(b) => b,
        Err(OnDisk) => d.read(r.clone()).await,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::{
        core::task::block_on,
        store::mem::{MemDisk, Rig, pattern},
    };

    /// A disk that holds the bytes 100..200 of an object and keeps nothing more.
    struct Behind(Bytes);

    const HELD: Range<u64> = 100..200;

    impl DiskObject for Behind {
        fn has(&self, r: &Range<u64>) -> bool {
            HELD.start <= r.start && r.end <= HELD.end
        }

        fn read_nowait(
            &self,
            ranges: &[Range<u64>],
        ) -> Vec<std::result::Result<Option<Bytes>, OnDisk>> {
            let held = |r: &Range<u64>| self.0.slice(r.start as usize..r.end as usize);
            ranges
                .iter()
                .map(|r| Ok(self.has(r).then(|| held(r))))
                .collect()
        }

        fn read(&self, r: Range<u64>) -> BoxFut<'static, Option<Bytes>> {
            let read = self.read_nowait(&[r]).remove(0).unwrap();
            Box::pin(async move { read })
        }

        fn claim(&self, r: &Range<u64>, _: u64) -> Claimed {
            Claimed {
                gaps: vec![r.start..HELD.start, HELD.end..r.end],
                guard: None,
                waits: Vec::new(),
            }
        }

        fn write(&self, _: u64, _: &Bytes) {}
    }

    /// The bytes a request fetched are not fetched again when the disk did not keep them.
    #[test]
    fn bytes_the_disk_does_not_keep_are_fetched_once() {
        let data = pattern(1_000);
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        let mut t = f.target.clone();
        t.disk = Some(Arc::new(Behind(data.clone().into())));
        let got = block_on(rig.store.inner().fetch(&t, 50..400)).unwrap();
        assert_eq!(&got[..], &data[50..400]);
        assert_eq!((rig.mem.gets(), rig.mem.bytes()), (2, 50 + 200));
    }

    /// A request in blocks writes each block at its place on disk, whether it is sent for all
    /// of its range or for the parts the disk misses, and the bytes read back are the object's.
    #[test]
    fn blocks_are_written_at_their_places() {
        let data = pattern(1_000);
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        let mut t = f.target.clone();
        let copy = MemDisk::default().object("b", "f", 1_000, t.version.as_ref().unwrap());
        t.disk = copy.clone();
        let store = rig.store.inner();
        for (asked, gets) in [(300..650, 1), (300..650, 1), (200..1_000, 3), (0..1_000, 4)] {
            let got = block_on(store.fetch_blocks(&t, asked.clone(), 100)).unwrap();
            let want = &data[asked.start as usize..asked.end as usize];
            assert_eq!(got, want.chunks(100).collect::<Vec<_>>(), "{asked:?}");
            assert_eq!(rig.mem.gets(), gets, "{asked:?}");
        }
        let kept = copy.unwrap().read_nowait(&[0..1_000]).remove(0).unwrap();
        assert_eq!(&kept.unwrap()[..], &data[..]);
    }
}
