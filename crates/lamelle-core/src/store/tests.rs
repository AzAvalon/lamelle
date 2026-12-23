//! The store against a model of it: the whole object in memory. Whatever is cached, evicted, on its
//! way, given up, failed or replaced, a read gives the bytes of the version that was opened, or an
//! error that something explains.

use std::{
    ops::Range,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
};

use bytes::Bytes;
use rstest::rstest;

use super::{
    StoreOptions,
    blob::RemoteBlob,
    mem::{MemDisk, Parked, Rig, pattern},
    tuning::without_whole_prefetch,
};
use crate::core::{
    cursor::{saturating_usize, wide},
    error::{Error, Result, StorageClass},
    io::{Access, Advice, Blob, ProfileId},
    limits::Limits,
    size::ByteSize,
    test_rng::Rng,
};

/// The length of the object: its last block is short.
const LEN: u64 = (3 << 20) + 1234;
const SLOTS: usize = 4;

/// A future polled only when it was woken since the last time, as an executor does: one that waits
/// for something nobody tells it of never ends.
struct Task<T> {
    fut: Pin<Box<dyn Future<Output = T>>>,
    woken: Arc<Woken>,
}

struct Woken(AtomicBool);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl<T> Task<T> {
    fn new(fut: Pin<Box<dyn Future<Output = T>>>) -> Task<T> {
        let woken = Arc::new(Woken(AtomicBool::new(true)));
        Task { fut, woken }
    }

    /// Polls it if it was woken: whether it was, and its value once it ends.
    fn run(&mut self) -> (bool, Option<T>) {
        if !self.woken.0.swap(false, Ordering::SeqCst) {
            return (false, None);
        }
        let waker = Waker::from(self.woken.clone());
        match self.fut.as_mut().poll(&mut Context::from_waker(&waker)) {
            Poll::Pending => (true, None),
            Poll::Ready(got) => (true, Some(got)),
        }
    }
}

/// A read on its way, and what it may answer.
struct Read {
    answer: Task<Result<Vec<Bytes>>>,
    ranges: Vec<Range<u64>>,
    /// The object when the file was opened.
    data: Arc<Vec<u8>>,
    /// A request was told to fail while it was on its way.
    may_fail: bool,
    /// The object was replaced since the file was opened.
    may_change: bool,
    /// It may be given up.
    spare: bool,
}

impl Read {
    fn check(&self, got: Result<Vec<Bytes>>) {
        match got {
            Ok(got) => {
                assert_eq!(got.len(), self.ranges.len());
                for (b, r) in got.iter().zip(&self.ranges) {
                    assert!(b[..] == *part(&self.data, r), "wrong bytes for {r:?}");
                }
            }
            Err(Error::NotAdmitted) => assert!(self.spare, "a read was given up"),
            Err(Error::Storage(e)) => assert!(
                self.may_fail && e.class == StorageClass::Server
                    || self.may_change && e.class == StorageClass::Changed,
                "{:?} for no reason",
                e.class
            ),
            Err(e) => panic!("{e:?}"),
        }
    }
}

fn part<'a>(data: &'a [u8], r: &Range<u64>) -> &'a [u8] {
    &data[saturating_usize(r.start)..saturating_usize(r.end)]
}

/// The object's bytes at its version `n`.
fn version(n: usize) -> Arc<Vec<u8>> {
    let mut all = pattern(saturating_usize(LEN) + n);
    all.drain(..n);
    Arc::new(all)
}

/// Ranges as readers ask for them: mostly small and near each other, some long, some empty.
fn ranges(rng: &mut Rng) -> Vec<Range<u64>> {
    let near = rng.below(LEN);
    (0..=rng.below(4))
        .map(|_| {
            let start = match rng.below(3) {
                0 => rng.below(LEN),
                _ => (near + rng.below(100_000)).min(LEN),
            };
            let most = rng.pick(&[1, 500, 40_000, 40_000, 300_000, 2 << 20]);
            start..(start + rng.below(most)).min(LEN)
        })
        .collect()
}

/// Runs every read and every task of the store until all are done, and checks the reads. A task may
/// hold what a read waits for, as it does on any executor. When none was woken, those left wait for
/// something nobody will do.
fn finish(rig: &Rig, parked: &Parked, reads: &mut Vec<Read>) {
    rig.mem.release();
    let mut tasks: Vec<Task<()>> = Vec::new();
    loop {
        tasks.extend(parked.take().into_iter().map(|t| Task::new(t)));
        let mut any = false;
        reads.retain_mut(|r| {
            let (woken, ended) = run(r);
            any |= woken;
            !ended
        });
        tasks.retain_mut(|t| {
            let (woken, ended) = t.run();
            any |= woken;
            ended.is_none()
        });
        if reads.is_empty() && tasks.is_empty() {
            return;
        }
        assert!(any, "nobody woke the {} reads left", reads.len());
    }
}

/// Polls `read` if it was woken: whether it was, and whether it ended, checked then.
fn run(read: &mut Read) -> (bool, bool) {
    let (woken, got) = read.answer.run();
    let ended = got.is_some();
    if let Some(got) = got {
        read.check(got);
    }
    (woken, ended)
}

fn open(rig: &Rig, profile: ProfileId) -> Arc<RemoteBlob> {
    let f = rig.open("f");
    f.advise(Advice::Profile(profile));
    f
}

#[rstest]
fn reads_give_the_bytes_of_the_version_opened(
    #[values(
        ProfileId::DEFAULT,
        ProfileId::NDPI,
        ProfileId::MRXS,
        ProfileId::APERIO
    )]
    profile: ProfileId,
    #[values(false, true)] with_disk: bool,
    #[values(1, 2, 3)] seed: u64,
) {
    let mut rng = Rng::new(seed);
    let opts = StoreOptions::default()
        .max_requests(SLOTS)
        .max_block_bytes(ByteSize::kib(64))
        .block_cache_bytes(ByteSize::kib(1024));
    let parked = Arc::new(Parked::default());
    let rig = without_whole_prefetch(|| Rig::with(opts, Limits::default(), parked.clone()));
    let disk = Arc::new(MemDisk::default());
    if with_disk {
        rig.store.set_disk(disk.clone());
    }
    let mut versions = 0;
    let mut data = version(versions);
    rig.mem.put("f", data.to_vec());
    let mut f = open(&rig, profile);
    let (mut failing, mut replaced) = (false, false);
    let mut reads: Vec<Read> = Vec::new();
    for _ in 0..600 {
        match rng.below(24) {
            0..10 => {
                let (spare, why) = (
                    rng.below(3) == 0,
                    rng.pick(&[Access::Tiles, Access::Tiles, Access::Metadata, Access::Scan]),
                );
                let ranges = ranges(&mut rng);
                let (file, asked) = (f.clone(), ranges.clone());
                reads.push(Read {
                    answer: Task::new(Box::pin(async move {
                        if spare {
                            file.get_spare(&asked, why).await
                        } else {
                            file.get(&asked, why).await
                        }
                    })),
                    ranges,
                    data: data.clone(),
                    may_fail: failing,
                    may_change: replaced,
                    spare,
                });
            }
            10..15 if !reads.is_empty() => {
                let i = saturating_usize(rng.below(wide(reads.len())));
                if run(&mut reads[i]).1 {
                    reads.swap_remove(i);
                }
            }
            15 if !reads.is_empty() => {
                let i = saturating_usize(rng.below(wide(reads.len())));
                reads.swap_remove(i);
            }
            16 => {
                let r = ranges(&mut rng).remove(0);
                if let Some(b) = f.try_get(r.clone()) {
                    assert!(b[..] == *part(&data, &r), "wrong bytes in memory for {r:?}");
                }
            }
            17 => f.advise(Advice::WillNeed(ranges(&mut rng))),
            18 => rig.mem.hold(),
            19 => match rng.below(5) {
                0 => rig.store.clear(),
                1 => disk.evict(),
                2 => disk.be_cold(rng.below(2) == 0),
                3 => disk.fall_behind(rng.below(2) == 0),
                _ => rig.mem.release(),
            },
            20 => {
                rig.mem.fail_next(1 + rng.below(3));
                failing = true;
                reads.iter_mut().for_each(|r| r.may_fail = true);
            }
            21 => {
                finish(&rig, &parked, &mut reads);
                rig.mem.fail_next(0);
                failing = false;
                assert_eq!(rig.mem.flying(), 0);
            }
            22 if rng.below(3) == 0 => {
                versions += 1;
                rig.mem.put("f", version(versions).to_vec());
                replaced = true;
                reads.iter_mut().for_each(|r| r.may_change = true);
            }
            23 if replaced => {
                finish(&rig, &parked, &mut reads);
                data = version(versions);
                f = open(&rig, profile);
                replaced = false;
            }
            _ => {}
        }
    }
    finish(&rig, &parked, &mut reads);
    // every slot was given back
    let limiter = &rig.store.inner().limiter;
    let slots: Vec<_> = std::iter::from_fn(|| limiter.try_slot(None)).collect();
    assert_eq!(slots.len(), SLOTS);
    drop(slots);
    assert!(rig.mem.most_flying() <= wide(SLOTS));
}
