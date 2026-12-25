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
    cursor::{saturating_usize, wide},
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
    /// Whether every byte of `r` is on disk; `None` when that cannot be told without waiting.
    fn has(&self, r: &Range<u64>) -> Option<bool>;
    /// The bytes of each of `ranges` without waiting for the disk: `Ok(None)` when they are not
    /// all on disk, `Err(OnDisk)` when they are but not in memory (read them with
    /// [`Self::read`]). One answer per range, in the order asked.
    fn read_nowait(&self, ranges: &[Range<u64>])
    -> Vec<std::result::Result<Option<Bytes>, OnDisk>>;
    /// The bytes of each of `parts`, which one request reads, without waiting for the disk:
    /// `Ok(None)` when they are not all on disk, `Err(OnDisk)` when they are but not all in memory
    /// (read them with [`Self::read_parts`]).
    fn read_parts_nowait(
        &self,
        parts: &[Range<u64>],
    ) -> std::result::Result<Option<Vec<Bytes>>, OnDisk>;
    /// The bytes of each of `parts`, which one request reads, when all are on disk, read on a
    /// thread that may block.
    fn read_parts(&self, parts: Vec<Range<u64>>) -> BoxFut<'static, Option<Vec<Bytes>>>;
    /// [`Self::read_parts`] of `r` alone.
    fn read(&self, r: Range<u64>) -> BoxFut<'static, Option<Bytes>> {
        let read = self.read_parts(vec![r]);
        Box::pin(async move { read.await?.pop() })
    }
    /// What a request for `r` must do: the parts it fetches itself, claimed until the guard is
    /// dropped, and the fetches of other requests to wait for.
    fn claim(&self, r: &Range<u64>, bridge: u64) -> Claimed;
    /// Keeps the bytes fetched at `offset`.
    fn write(&self, offset: u64, data: &Bytes);
    /// The table kept under `name` for this version of the object. It may wait for the disk, for
    /// a few pages.
    fn table(&self, _name: &str) -> Option<Bytes> {
        None
    }
    /// Keeps the bytes `table` makes as the table `name` of this version of the object, in the budget of the
    /// tier, in place of the one kept before.
    fn keep_table(&self, _name: &str, _table: &dyn Fn() -> Bytes) {}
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
    /// Requests served from disk instead of the store (a counter: it only grows).
    pub hits: u64,
    /// Bytes of those requests (a counter).
    pub hit_bytes: u64,
    /// Bytes on disk now (a gauge: it drops when objects are evicted), at most the budget give or
    /// take the objects being written.
    pub bytes: u64,
    /// Bytes fetched but not kept because the disk was behind (a counter).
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
        if let Some(b) = read_parts(d.as_ref(), &cut(&r, block)).await {
            return Ok(b);
        }
        let Claimed { gaps, guard, waits } = d.claim(&r, BRIDGE);
        if let [g] = gaps.as_slice()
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
        // several requests, some of them not sent yet: they do not go on without their readers
        let several = Target {
            lands: None,
            ..t.clone()
        };
        let t = if gaps.len() == 1 { t } else { &several };
        // the claim ends once its own bytes are here: those who wait for them do not wait for what
        // this request waits for as well
        let own = async {
            let got = try_join_all(gaps.iter().map(|g| self.limiter.get(t, g.clone()))).await;
            for (g, b) in gaps.iter().zip(got.iter().flatten()) {
                d.write(g.start, b);
            }
            drop(guard);
            got
        };
        let (got, _) = join(own, join_all(waits)).await;
        let got = got?;
        if gaps.is_empty() {
            // The other requests brought it all. In blocks of its own if it is fetched all the same:
            // a slice of a reply shared with other requests would keep all of it in memory
            return match read_parts(d.as_ref(), &cut(&r, block)).await {
                Some(b) => Ok(b),
                None => self.limiter.get_blocks(t, r, block).await,
            };
        }
        // The parts fetched here are not read back from disk. Those between them, which the other
        // requests brought, are read from there, or fetched when it does not have them: dropped
        // again before the read, or never kept (the disk is behind).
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
        let rest = match read_parts(d.as_ref(), &between).await {
            Some(b) => b,
            None => {
                try_join_all(between.iter().map(|p| async move {
                    match read_disk(d.as_ref(), p).await {
                        Some(b) => Ok(b),
                        None => self.limiter.get(t, p.clone()).await,
                    }
                }))
                .await?
            }
        };
        let mut parts: Vec<(u64, Bytes)> = gaps
            .iter()
            .chain(&between)
            .map(|p| p.start)
            .zip(got.into_iter().chain(rest))
            .collect();
        parts.sort_unstable_by_key(|(at, _)| *at);
        // room for the range and no more: a cached block keeps all of its buffer
        let mut joined = BytesMut::with_capacity(saturating_usize(r.end - r.start));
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

/// `r` in blocks of `block` bytes, the last one may be shorter.
fn cut(r: &Range<u64>, block: usize) -> Vec<Range<u64>> {
    let step = wide(block);
    (0..(r.end - r.start).div_ceil(step))
        .map(|k| r.start + k * step)
        .map(|a| a..a.saturating_add(step).min(r.end))
        .collect()
}

/// The bytes of `r` from disk, if all are there: read here when they are in memory, else on a
/// thread that may block (a request's thread waiting for the disk stalls every request).
pub(super) async fn read_disk(d: &dyn DiskObject, r: &Range<u64>) -> Option<Bytes> {
    read_parts(d, std::slice::from_ref(r)).await?.pop()
}

/// [`read_disk`] of each of `parts`, which one request reads: `None` when they are not all there.
async fn read_parts(d: &dyn DiskObject, parts: &[Range<u64>]) -> Option<Vec<Bytes>> {
    match d.read_parts_nowait(parts) {
        Ok(b) => b,
        Err(OnDisk) => d.read_parts(parts.to_vec()).await,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::pending,
        pin::pin,
        sync::{Arc, Mutex, Weak},
        task::{Context, Waker},
    };

    use rstest::rstest;

    use super::*;
    use crate::{
        core::{limits::Limits, sync::lock, task::block_on},
        store::{
            StoreOptions,
            mem::{Inline, MemDisk, Rig, pattern},
        },
    };

    /// A disk copy that holds `held` and keeps nothing more. A request fetches `gaps`, and other
    /// requests were to bring the rest: they never do when it is `stuck`.
    #[derive(Default)]
    struct Lossy {
        data: Bytes,
        held: Vec<Range<u64>>,
        gaps: Vec<Range<u64>>,
        stuck: bool,
        /// The last claim, while it is held.
        claim: Mutex<Weak<()>>,
    }

    impl DiskObject for Lossy {
        fn has(&self, r: &Range<u64>) -> Option<bool> {
            Some(
                self.held
                    .iter()
                    .any(|h| h.start <= r.start && r.end <= h.end),
            )
        }

        fn read_nowait(
            &self,
            ranges: &[Range<u64>],
        ) -> Vec<std::result::Result<Option<Bytes>, OnDisk>> {
            let held = |r: &Range<u64>| self.data.slice(r.start as usize..r.end as usize);
            ranges
                .iter()
                .map(|r| Ok((self.has(r) == Some(true)).then(|| held(r))))
                .collect()
        }

        fn read_parts_nowait(
            &self,
            parts: &[Range<u64>],
        ) -> std::result::Result<Option<Vec<Bytes>>, OnDisk> {
            self.read_nowait(parts).into_iter().collect()
        }

        fn read_parts(&self, parts: Vec<Range<u64>>) -> BoxFut<'static, Option<Vec<Bytes>>> {
            let read = self.read_parts_nowait(&parts).ok().flatten();
            Box::pin(async move { read })
        }

        fn claim(&self, _: &Range<u64>, _: u64) -> Claimed {
            let claim = Arc::new(());
            *lock(&self.claim) = Arc::downgrade(&claim);
            let waits: Vec<BoxFut<'static, ()>> = if self.stuck {
                vec![Box::pin(pending())]
            } else {
                Vec::new()
            };
            Claimed {
                gaps: self.gaps.clone(),
                guard: Some(Box::new(claim)),
                waits,
            }
        }

        fn write(&self, _: u64, _: &Bytes) {}
    }

    /// Bytes that other requests were to bring to disk, and that it does not have, are fetched in
    /// buffers of their own, also when one GET serves two requests: a cached block, or bytes that the
    /// disk is to write, keep no more than themselves.
    #[rstest]
    fn bytes_the_disk_lost_keep_no_shared_reply(#[values(1_000, WHOLE)] block: usize) {
        let data = pattern(10_000);
        let opts = StoreOptions::default().max_requests(1);
        let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
        rig.mem.put("f", data.clone());
        let t = rig.open("f").target.clone();
        let store = rig.store.inner();
        rig.mem.hold();
        let mut cx = Context::from_waker(Waker::noop());
        // it holds the one request slot: the next two wait, and share a GET
        let mut first = pin!(store.limiter.get(&t, 0..10));
        assert!(first.as_mut().poll(&mut cx).is_pending());
        let mut lost = t.clone();
        lost.disk = Some(Arc::new(Lossy {
            data: data.clone().into(),
            ..Lossy::default()
        }));
        let mut a = Box::pin(store.fetch_blocks(&lost, 1_000..1_500, block));
        let mut b = Box::pin(store.fetch_blocks(&lost, 2_000..2_700, block));
        assert!(a.as_mut().poll(&mut cx).is_pending());
        assert!(b.as_mut().poll(&mut cx).is_pending());
        rig.mem.release();
        block_on(first).unwrap();
        let (a, b) = block_on(join(a, b));
        assert_eq!(rig.mem.gets(), 2, "one GET for both");
        for (mut got, want) in [
            (a.unwrap(), &data[1_000..1_500]),
            (b.unwrap(), &data[2_000..2_700]),
        ] {
            assert_eq!(got, [want]);
            let block = got.remove(0).try_into_mut().expect("one owner");
            assert_eq!(block.capacity(), want.len());
        }
    }

    /// Of the parts that other requests were to bring to disk, only those it does not have are
    /// fetched.
    #[test]
    fn only_the_parts_the_disk_lost_are_fetched_again() {
        let data = pattern(1_000);
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let mut t = rig.open("f").target.clone();
        t.disk = Some(Arc::new(Lossy {
            data: data.clone().into(),
            held: vec![100..200],
            gaps: vec![0..100, 200..300, 400..500],
            ..Lossy::default()
        }));
        let got = block_on(rig.store.inner().fetch_blocks(&t, 0..500, 200)).unwrap();
        assert_eq!(got, data[..500].chunks(200).collect::<Vec<_>>());
        let mut asked: Vec<_> = rig.mem.asked().into_iter().map(|(_, r)| r).collect();
        asked.sort_unstable_by_key(|r| r.start);
        assert_eq!(asked, [0..100, 200..300, 300..400, 400..500]);
    }

    /// A request gives up its claim once it has fetched its own bytes, whatever it still waits for:
    /// those who wait for these bytes go on.
    #[test]
    fn a_claim_ends_with_its_own_bytes() {
        let data = pattern(1_000);
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let mut t = rig.open("f").target.clone();
        let disk = Arc::new(Lossy {
            data: data.into(),
            gaps: vec![0..100],
            stuck: true,
            ..Lossy::default()
        });
        t.disk = Some(disk.clone());
        rig.mem.hold();
        let mut read = pin!(rig.store.inner().fetch(&t, 0..200));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(read.as_mut().poll(&mut cx).is_pending());
        let is_claimed = || lock(&disk.claim).strong_count() > 0;
        assert!(is_claimed());
        rig.mem.release();
        assert!(read.as_mut().poll(&mut cx).is_pending());
        assert_eq!(rig.mem.gets(), 1);
        assert!(!is_claimed(), "its bytes are here");
    }

    /// The bytes a request fetched are not fetched again when the disk did not keep them.
    #[test]
    fn bytes_the_disk_does_not_keep_are_fetched_once() {
        let data = pattern(1_000);
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let f = rig.open("f");
        let mut t = f.target.clone();
        let disk = MemDisk::default();
        let copy = disk.object("b", "f", 1_000, t.version.as_ref().unwrap());
        copy.as_ref()
            .unwrap()
            .write(100, &data[100..200].to_vec().into());
        disk.fall_behind(true);
        t.disk = copy;
        let got = block_on(rig.store.inner().fetch(&t, 50..400)).unwrap();
        assert_eq!(&got[..], &data[50..400]);
        assert_eq!((rig.mem.gets(), rig.mem.bytes()), (2, 50 + 200));
    }

    /// The bytes a request fetched are not read back from the disk, only those between them. The
    /// buffer they are joined in has no room to spare: the block cache counts its bytes only.
    #[test]
    fn bytes_fetched_are_not_read_back() {
        let data = pattern(1_000);
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let mut t = rig.open("f").target.clone();
        let disk = MemDisk::default();
        disk.be_cold(true);
        t.disk = disk.object("b", "f", 1_000, t.version.as_ref().unwrap());
        t.disk
            .as_ref()
            .unwrap()
            .write(100, &data[100..200].to_vec().into());
        let got = block_on(rig.store.inner().fetch(&t, 0..401)).unwrap();
        assert_eq!(&got[..], &data[..401]);
        assert_eq!(disk.read(), std::slice::from_ref(&(100..200)));
        let got = got.try_into_mut().expect("one owner");
        assert_eq!(got.capacity(), 401);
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

    /// Blocks on disk are read from there, the last one shorter, each into its own buffer, whether
    /// the system has their bytes in memory or not.
    #[test]
    fn blocks_are_read_from_disk() {
        let data = pattern(1_000);
        let rig = Rig::new();
        rig.mem.put("f", data.clone());
        let mut t = rig.open("f").target.clone();
        let disk = MemDisk::default();
        t.disk = disk.object("b", "f", 1_000, t.version.as_ref().unwrap());
        t.disk.as_ref().unwrap().write(0, &data.clone().into());
        for (cold, reads) in [
            (false, vec![]),
            (true, vec![150..550, 550..950, 950..1_000]),
        ] {
            disk.be_cold(cold);
            let got = block_on(rig.store.inner().fetch_blocks(&t, 150..1_000, 400)).unwrap();
            assert_eq!(got, data[150..].chunks(400).collect::<Vec<_>>());
            assert_eq!((rig.mem.gets(), disk.read()), (0, reads));
        }
    }
}
