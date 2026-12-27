use std::{
    pin::Pin,
    sync::atomic::{AtomicUsize, Ordering},
    task::{Context, Wake, Waker},
};

use rstest::rstest;

use super::*;
use crate::{
    core::{
        cursor::saturating_usize,
        error::StorageClass,
        io::{Advice, Blob, BoxFut, ProfileId},
        limits::Limits,
        size::ByteSize,
        task::block_on,
    },
    store::{
        StoreOptions,
        mem::{Inline, MemBackend, MemDisk, Rig, pattern},
    },
};

const MIB: u64 = 1 << 20;

type Reply<'a> = BoxFut<'a, Result<Vec<Bytes>>>;

/// Counts the wake-ups of one task.
#[derive(Default)]
struct Woken(AtomicUsize);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

/// The range number `i` of the tests: no two are in one block, and none is in the first, which the
/// open brings.
fn range(i: u64) -> [Range<u64>; 1] {
    let start = 2 * (i + 1) * MIB + 7;
    [start..start + 3000]
}

/// The bytes of a file holding `n` ranges.
fn data(n: u64) -> Vec<u8> {
    pattern(saturating_usize(2 * (n + 1) * MIB))
}

fn cut(data: &[u8], r: &Range<u64>) -> Vec<u8> {
    data[saturating_usize(r.start)..saturating_usize(r.end)].to_vec()
}

/// A store of `slots` request slots without readahead, and a file of 16 ranges in it, read as
/// `profile` says.
fn rig(slots: usize, profile: ProfileId) -> (Rig, Arc<RemoteBlob>) {
    let opts = StoreOptions::default()
        .readahead(ByteSize::ZERO)
        .max_requests(slots);
    let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
    rig.mem.put("f", data(16));
    let f = rig.open("f");
    f.advise(Advice::Profile(profile));
    (rig, f)
}

fn poll(fut: &mut Reply<'_>) -> Poll<Result<Vec<Bytes>>> {
    Pin::new(fut).poll(&mut Context::from_waker(Waker::noop()))
}

/// Lets the request `fut` waits for answer, and holds the others again.
fn finish(mem: &MemBackend, mut fut: Reply<'_>) {
    mem.release();
    assert!(matches!(poll(&mut fut), Poll::Ready(Ok(_))));
    mem.hold();
}

/// The number of each range asked so far.
fn asked(mem: &MemBackend) -> Vec<u64> {
    mem.asked()
        .iter()
        .map(|(_, r)| r.start / (2 * MIB) - 1)
        .collect()
}

/// Spare fetches leave a slot to the reads, and a read that waits for a slot gets the next one,
/// whoever waited before it.
#[rstest]
fn reads_come_before_spare_fetches(
    #[values(ProfileId::DEFAULT, ProfileId::VMS)] profile: ProfileId,
) {
    let (rig, f) = rig(4, profile);
    let ranges: Vec<_> = (0..8).map(range).collect();
    rig.mem.hold();
    let mut spare: Vec<Reply<'_>> = ranges[..6]
        .iter()
        .map(|r| f.get_spare(r, Access::Tiles))
        .collect();
    for s in &mut spare {
        assert!(poll(s).is_pending());
    }
    assert_eq!(asked(&rig.mem), [0, 1, 2]);
    let (mut one, mut two) = (
        f.get(&ranges[6], Access::Tiles),
        f.get(&ranges[7], Access::Tiles),
    );
    assert!(poll(&mut one).is_pending());
    assert_eq!(asked(&rig.mem), [0, 1, 2, 6]);
    assert!(poll(&mut two).is_pending());
    assert_eq!(rig.mem.flying(), 4);

    finish(&rig.mem, spare.remove(0));
    for s in &mut spare {
        assert!(poll(s).is_pending());
    }
    assert!(poll(&mut two).is_pending());
    assert_eq!(asked(&rig.mem), [0, 1, 2, 6, 7]);

    // the reads are done: the others go on, within their share
    finish(&rig.mem, one);
    finish(&rig.mem, two);
    for s in &mut spare {
        assert!(poll(s).is_pending());
    }
    assert_eq!(asked(&rig.mem), [0, 1, 2, 6, 7, 3]);
    rig.mem.release();
    for (s, r) in spare.into_iter().zip(&ranges[1..]) {
        assert_eq!(&block_on(s).unwrap()[0][..], &cut(&data(16), &r[0])[..]);
    }
    assert_eq!(rig.mem.gets(), 8);
}

/// A read of what a spare fetch waits to ask for sends its own request at once, and the spare
/// fetch, woken, uses it.
#[rstest]
fn a_waiting_fetch_uses_the_request_of_a_read(
    #[values(ProfileId::DEFAULT, ProfileId::VMS)] profile: ProfileId,
) {
    let (rig, f) = rig(4, profile);
    let ranges: Vec<_> = (0..4).map(range).collect();
    rig.mem.hold();
    let mut spare: Vec<Reply<'_>> = ranges
        .iter()
        .map(|r| f.get_spare(r, Access::Tiles))
        .collect();
    for s in &mut spare[..3] {
        assert!(poll(s).is_pending());
    }
    let woken = Arc::new(Woken::default());
    let waker = Waker::from(woken.clone());
    let mut cx = Context::from_waker(&waker);
    assert!(Pin::new(&mut spare[3]).poll(&mut cx).is_pending());
    assert_eq!(rig.store.inner().flights.len(), 3, "it is not recorded");
    let mut read = f.get(&ranges[3], Access::Tiles);
    assert!(poll(&mut read).is_pending());
    assert_eq!(asked(&rig.mem), [0, 1, 2, 3]);
    assert!(woken.0.load(Ordering::Relaxed) > 0);
    assert!(Pin::new(&mut spare[3]).poll(&mut cx).is_pending());
    rig.mem.release();
    for got in [block_on(read), block_on(spare.remove(3))] {
        assert_eq!(&got.unwrap()[0][..], &cut(&data(16), &ranges[3][0])[..]);
    }
    assert_eq!(rig.mem.gets(), 4);
}

/// A fetch dropped while it waits leaves nothing behind, and takes no wake-up from the others.
#[test]
fn a_fetch_dropped_while_it_waits() {
    let (rig, f) = rig(2, ProfileId::DEFAULT);
    let ranges: Vec<_> = (0..3).map(range).collect();
    rig.mem.hold();
    let mut sent = f.get_spare(&ranges[0], Access::Tiles);
    assert!(poll(&mut sent).is_pending());
    let mut gone = f.get_spare(&ranges[1], Access::Tiles);
    let mut waits = f.get_spare(&ranges[2], Access::Tiles);
    let woken = [Arc::new(Woken::default()), Arc::new(Woken::default())];
    for (s, w) in [&mut gone, &mut waits].into_iter().zip(&woken) {
        let waker = Waker::from(w.clone());
        assert!(
            Pin::new(s)
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
    }
    // the one that would be first in line is woken, then dropped before it is polled
    rig.mem.release();
    assert!(matches!(poll(&mut sent), Poll::Ready(Ok(_))));
    drop(gone);
    assert!(woken.iter().all(|w| w.0.load(Ordering::Relaxed) > 0));
    assert!(matches!(poll(&mut waits), Poll::Ready(Ok(_))));
    assert_eq!(asked(&rig.mem), [0, 2]);
    assert_eq!(rig.store.inner().flights.len(), 0);
    // its share is whole again
    rig.mem.hold();
    let mut again = f.get_spare(&ranges[1], Access::Tiles);
    assert!(poll(&mut again).is_pending());
    assert_eq!(asked(&rig.mem), [0, 2, 1]);
}

/// A fetch dropped after its request was sent does not fail the read that joined it; with no read
/// the request is given up, and its slot is free.
#[rstest]
fn a_fetch_dropped_after_it_is_sent(
    #[values(ProfileId::DEFAULT, ProfileId::VMS)] profile: ProfileId,
) {
    let (rig, f) = rig(2, profile);
    let ranges: Vec<_> = (0..2).map(range).collect();
    rig.mem.hold();
    let mut spare = f.get_spare(&ranges[0], Access::Tiles);
    assert!(poll(&mut spare).is_pending());
    let mut read = f.get(&ranges[0], Access::Tiles);
    assert!(poll(&mut read).is_pending());
    drop(spare);
    assert_eq!(rig.mem.flying(), 1);
    finish(&rig.mem, read);
    assert_eq!(rig.mem.gets(), 1);

    let mut spare = f.get_spare(&ranges[1], Access::Tiles);
    assert!(poll(&mut spare).is_pending());
    assert_eq!(rig.mem.flying(), 1);
    drop(spare);
    assert_eq!(rig.mem.flying(), 0);
    let mut spare = f.get_spare(&ranges[1], Access::Tiles);
    assert!(poll(&mut spare).is_pending());
    assert_eq!(rig.mem.flying(), 1);
}

/// What is in memory, on disk or on its way needs no slot: it is given while reads hold them all,
/// and by a store of one slot, which spares none.
#[rstest]
fn bytes_at_hand_need_no_slot(#[values(ProfileId::DEFAULT, ProfileId::VMS)] profile: ProfileId) {
    let opts = StoreOptions::default()
        .readahead(ByteSize::ZERO)
        .max_requests(1);
    let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
    let bytes = data(4);
    rig.mem.put("f", bytes.clone());
    rig.store.set_disk(Arc::new(MemDisk::default()));
    let f = rig.open("f");
    f.advise(Advice::Profile(profile));
    let ranges: Vec<_> = (0..4).map(range).collect();
    block_on(f.get(&ranges[1], Access::Tiles)).unwrap();
    rig.mem.hold();
    let mut read = f.get(&ranges[2], Access::Tiles);
    assert!(poll(&mut read).is_pending());
    let mut joined = f.get_spare(&ranges[2], Access::Tiles);
    assert!(poll(&mut joined).is_pending());
    let before = rig.mem.gets();
    let got = block_on(f.get_spare(&ranges[1], Access::Tiles)).unwrap();
    assert_eq!(&got[0][..], &cut(&bytes, &ranges[1][0])[..]);
    let refused = block_on(f.get_spare(&ranges[3], Access::Tiles));
    assert!(matches!(refused, Err(Error::NotAdmitted)), "{refused:?}");
    rig.mem.release();
    let got = block_on(joined).unwrap();
    assert_eq!(&got[0][..], &cut(&bytes, &ranges[2][0])[..]);
    assert_eq!(rig.mem.gets(), before);
    // nor while nothing else is asked for
    drop(read);
    let refused = block_on(f.get_spare(&ranges[3], Access::Tiles));
    assert!(matches!(refused, Err(Error::NotAdmitted)), "{refused:?}");
}

/// A spare fetch gives the bytes a read gives, and refuses and fails as it does.
#[rstest]
fn spare_fetches_answer_as_reads(
    #[values(
        ProfileId::DEFAULT,
        ProfileId::VMS,
        ProfileId::MRXS,
        ProfileId::NDPI,
        ProfileId::DICOM
    )]
    profile: ProfileId,
    #[values(Access::Tiles, Access::Metadata)] why: Access,
    #[values(false, true)] disk: bool,
) {
    let opts = StoreOptions::default().max_requests(4);
    let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
    let bytes = data(7);
    rig.mem.put("f", bytes.clone());
    if disk {
        rig.store.set_disk(Arc::new(MemDisk::default()));
    }
    let f = rig.open("f");
    f.advise(Advice::Profile(profile));
    let long = 3 * MIB..12 * MIB + 5;
    let ranges = [
        5 * MIB..5 * MIB + 10,
        2 * MIB - 1..2 * MIB + 1,
        9 * MIB..9 * MIB,
        long,
        16 * MIB - 1..16 * MIB,
        5 * MIB..5 * MIB + 10,
    ];
    for _ in 0..2 {
        let got = block_on(f.get_spare(&ranges, why)).unwrap();
        for (b, r) in got.iter().zip(&ranges) {
            assert_eq!(&b[..], &cut(&bytes, r)[..], "{r:?}");
        }
        assert_eq!(got.len(), ranges.len());
    }
    let past = [0..1, 16 * MIB - 1..16 * MIB + 1];
    let want = block_on(f.get(&past, why)).unwrap_err().to_string();
    let got = block_on(f.get_spare(&past, why)).unwrap_err().to_string();
    assert_eq!(got, want);
}

/// A request of a spare fetch that fails gives its error, frees its slot and leaves nothing.
#[rstest]
fn a_failed_spare_fetch(#[values(ProfileId::DEFAULT, ProfileId::VMS)] profile: ProfileId) {
    let (rig, f) = rig(2, profile);
    let r = range(1);
    rig.mem.fail_next(1);
    match block_on(f.get_spare(&r, Access::Tiles)) {
        Err(Error::Storage(e)) => assert_eq!(e.class, StorageClass::Server),
        other => panic!("{other:?}"),
    }
    assert_eq!(rig.store.inner().flights.len(), 0);
    let got = block_on(f.get_spare(&r, Access::Tiles)).unwrap();
    assert_eq!(&got[0][..], &cut(&data(16), &r[0])[..]);
}

/// A free slot wakes one of the fetches that wait, and that one goes.
#[test]
fn a_free_slot_wakes_one_fetch() {
    let (rig, f) = rig(4, ProfileId::DEFAULT);
    let ranges: Vec<_> = (0..12).map(range).collect();
    rig.mem.hold();
    let mut sent: Vec<Reply<'_>> = Vec::new();
    let mut waiting: Vec<(Reply<'_>, Arc<Woken>)> = Vec::new();
    for r in &ranges {
        let woken = Arc::new(Woken::default());
        let mut spare = f.get_spare(r, Access::Tiles);
        let waker = Waker::from(woken.clone());
        let pending = Pin::new(&mut spare).poll(&mut Context::from_waker(&waker));
        assert!(pending.is_pending());
        if sent.len() < 3 {
            sent.push(spare);
        } else {
            waiting.push((spare, woken));
        }
    }
    let woken = |w: &[(Reply<'_>, Arc<Woken>)]| -> Vec<usize> {
        w.iter().map(|(_, w)| w.0.load(Ordering::Relaxed)).collect()
    };
    while !waiting.is_empty() {
        let gets = rig.mem.gets();
        finish(&rig.mem, sent.remove(0));
        let mut one = vec![0; waiting.len()];
        one[0] = 1;
        assert_eq!(woken(&waiting), one);
        let (mut next, _) = waiting.remove(0);
        assert!(poll(&mut next).is_pending());
        assert_eq!(rig.mem.gets(), gets + 1);
        sent.push(next);
    }
}

/// A fetch woken for a free slot that finds its bytes on their way leaves the slot to the next.
#[test]
fn a_fetch_that_needs_no_slot_wakes_the_next() {
    let (rig, f) = rig(4, ProfileId::DEFAULT);
    let ranges: Vec<_> = (0..5).map(range).collect();
    rig.mem.hold();
    let mut spare: Vec<Reply<'_>> = ranges
        .iter()
        .map(|r| f.get_spare(r, Access::Tiles))
        .collect();
    let woken: Vec<Arc<Woken>> = spare.iter().map(|_| Arc::default()).collect();
    for (s, w) in spare.iter_mut().zip(&woken) {
        let waker = Waker::from(w.clone());
        let polled = Pin::new(s).poll(&mut Context::from_waker(&waker));
        assert!(polled.is_pending());
    }
    let last = |w: &[Arc<Woken>]| w[4].0.load(Ordering::Relaxed);
    finish(&rig.mem, spare.remove(0));
    let mut read = f.get(&ranges[3], Access::Tiles);
    assert!(poll(&mut read).is_pending());
    assert_eq!(last(&woken), 0);
    assert!(poll(&mut spare[2]).is_pending());
    assert_eq!(last(&woken), 1);
}

/// A slot that is of no use for the back-end of the first fetch that waits goes to the next.
#[test]
fn a_full_back_end_leaves_the_slot_to_another() {
    // two slots for each back-end: spare fetches hold one at most
    let opts = StoreOptions::default()
        .readahead(ByteSize::ZERO)
        .max_requests(8)
        .max_requests_per_backend(2);
    let one = Rig::with(opts, Limits::default(), Arc::new(Inline));
    let two = Rig::on(Arc::default(), one.store.clone());
    let files: Vec<_> = [&one, &two]
        .iter()
        .map(|rig| {
            rig.mem.put("f", data(16));
            let f = rig.open("f");
            rig.mem.hold();
            f
        })
        .collect();
    let ranges: Vec<_> = (0..6).map(range).collect();
    let mut sent = files[1].get_spare(&ranges[0], Access::Tiles);
    let mut reads = [1, 2].map(|i| files[0].get(&ranges[i], Access::Tiles));
    // a slot given back is told twice, for the back-end and for the store: two are woken
    let mut full = [3, 4].map(|i| files[0].get_spare(&ranges[i], Access::Tiles));
    let mut free = files[1].get_spare(&ranges[5], Access::Tiles);
    assert!(poll(&mut sent).is_pending());
    assert!(reads.iter_mut().all(|r| poll(r).is_pending()));
    assert!(full.iter_mut().all(|s| poll(s).is_pending()));
    let woken = Arc::new(Woken::default());
    let waker = Waker::from(woken.clone());
    let polled = Pin::new(&mut free).poll(&mut Context::from_waker(&waker));
    assert!(polled.is_pending());
    finish(&two.mem, sent);
    assert_eq!(woken.0.load(Ordering::Relaxed), 0);
    assert!(poll(&mut full[0]).is_pending());
    assert_eq!(woken.0.load(Ordering::Relaxed), 1);
    assert!(poll(&mut free).is_pending());
    assert_eq!(two.mem.gets(), 2);
}

/// What a fetch finds partly on disk it asks for on the one slot it was given.
#[rstest]
fn a_fetch_of_many_gaps_holds_one_slot(
    #[values(ProfileId::DEFAULT, ProfileId::VMS)] profile: ProfileId,
) {
    let opts = StoreOptions::default()
        .readahead(ByteSize::ZERO)
        .max_requests(4);
    let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
    let bytes = data(4);
    rig.mem.put("f", bytes.clone());
    rig.store.set_disk(Arc::new(MemDisk::default()));
    let f = rig.open("f");
    f.advise(Advice::Profile(profile));
    let r = [4 * MIB..6 * MIB];
    let there = |i: u64| {
        let start = 4 * MIB + (2 * i + 1) * 300_000;
        start..start + 200_000
    };
    for on_disk in (0..3).map(there) {
        let part = cut(&bytes, &on_disk).into();
        let copy = f.target.disk.as_ref().unwrap();
        copy.write(on_disk.start, &part);
    }
    let got = block_on(f.get_spare(&r, Access::Tiles)).unwrap();
    assert!(got[0][..] == cut(&bytes, &r[0])[..]);
    assert_eq!((rig.mem.gets(), rig.mem.most_flying()), (4, 1));
}

/// Bytes in memory are given from there: what is on disk is not looked at.
#[test]
fn memory_comes_before_the_disk() {
    let opts = StoreOptions::default().readahead(ByteSize::ZERO);
    let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
    rig.mem.put("f", data(1));
    rig.store.set_disk(Arc::new(MemDisk::default()));
    let f = rig.open("f");
    f.advise(Advice::Profile(ProfileId::VMS));
    block_on(f.get(&range(0), Access::Metadata)).unwrap();
    let [r] = range(0);
    let copy = f.target.disk.as_ref().unwrap();
    copy.write(r.start, &vec![0; 3000].into());
    let got = block_on(f.get_spare(std::slice::from_ref(&r), Access::Tiles)).unwrap();
    assert!(got[0][..] == cut(&data(1), &r)[..]);
}

/// A spare fetch reads from disk the bytes it wants, not the blocks holding them, which would be
/// asked for without a slot if they left the disk meanwhile. A read brings the blocks to memory.
#[test]
fn bytes_on_disk_are_read_alone() {
    let opts = StoreOptions::default().readahead(ByteSize::ZERO);
    let rig = Rig::with(opts, Limits::default(), Arc::new(Inline));
    let bytes = data(4);
    rig.mem.put("f", bytes.clone());
    let disk = Arc::new(MemDisk::default());
    rig.store.set_disk(disk.clone());
    disk.be_cold(true);
    let f = rig.open("f");
    f.advise(Advice::Profile(ProfileId::NDPI));
    let copy = f.target.disk.as_ref().unwrap();
    copy.write(0, &bytes.clone().into());
    let (before, at) = (rig.mem.gets(), Blocks::of(f.id, &f.policy()));
    let r = range(1);
    let spare = block_on(f.get_spare(&r, Access::Tiles)).unwrap();
    assert!(spare[0][..] == cut(&bytes, &r[0])[..]);
    assert_eq!(f.in_memory(at, &r[0]), None);
    let read = block_on(f.get(&r, Access::Tiles)).unwrap();
    assert_eq!(read, spare);
    assert_eq!(f.in_memory(at, &r[0]), Some(read[0].clone()));
    assert_eq!(rig.mem.gets(), before);
}

/// Reads and spare fetches of many threads at once all end, with the right bytes, and give every
/// slot back.
#[test]
fn fetches_of_many_threads_all_end() {
    let (rig, f) = rig(3, ProfileId::DEFAULT);
    let bytes = data(16);
    std::thread::scope(|s| {
        for t in 0..8u64 {
            let (f, bytes, store) = (&f, &bytes, &rig.store);
            s.spawn(move || {
                for i in 0..400u64 {
                    let r = range((i * (t + 1)) % 16);
                    let got = if t < 6 {
                        block_on(f.get_spare(&r, Access::Tiles))
                    } else {
                        block_on(f.get(&r, Access::Tiles))
                    };
                    assert!(got.unwrap()[0][..] == cut(bytes, &r[0])[..]);
                    if i % 16 == t {
                        store.clear();
                    }
                }
            });
        }
    });
    let limiter = &rig.store.inner().limiter;
    let slots: Vec<_> = std::iter::from_fn(|| limiter.try_slot(None)).collect();
    assert_eq!(slots.len(), 3);
}

/// Bytes asked for ahead of the reads go out in requests of 2 MiB at most, in whole blocks or
/// chunks, and are priced before they are asked for.
#[rstest]
#[case::blocks(ProfileId::APERIO)]
#[case::chunks_of_a_file_read_by_exact_ranges(ProfileId::ISYNTAX)]
fn long_ranges_take_short_requests(#[case] profile: ProfileId) {
    let data = pattern(16 << 20);
    let rig = Rig::new();
    rig.mem.put("f", data.clone());
    let f = rig.open("f");
    f.advise(Advice::Profile(profile));
    let before = rig.mem.gets();
    for (asked, gets) in [(2 * MIB..4 * MIB, 1), (4 * MIB..9 * MIB, 4)] {
        let ranges = std::slice::from_ref(&asked);
        assert_eq!(f.to_fetch(ranges).bytes, asked.end - asked.start);
        let got = block_on(f.get_spare(ranges, Access::Tiles)).unwrap();
        let of = saturating_usize(asked.start)..saturating_usize(asked.end);
        assert_eq!(&got[0][..], &data[of]);
        assert_eq!(f.to_fetch(ranges).bytes, 0);
        assert_eq!(rig.mem.gets() - before, gets);
    }
}

/// Blocks near each other go out in one request with those between them, as many again at most. Only
/// those that were asked for are priced.
#[rstest]
#[case::near(&[8, 11], 1)]
#[case::far(&[8, 12], 2)]
#[case::more_between_them(&[8, 11, 14], 2)]
fn near_blocks_share_a_request(#[case] asked: &[u64], #[case] gets: u64) {
    const BLOCK: u64 = 256 << 10;
    let data = pattern(16 << 20);
    let rig = Rig::new();
    rig.mem.put("f", data.clone());
    let f = rig.open("f");
    f.advise(Advice::Profile(ProfileId::MRXS));
    let before = rig.mem.gets();
    let ranges: Vec<Range<u64>> = asked
        .iter()
        .map(|k| k * BLOCK + 7..k * BLOCK + 3000)
        .collect();
    assert_eq!(
        f.to_fetch(&ranges).bytes,
        BLOCK * asked.iter().fold(0, |n, _| n + 1)
    );
    let got = block_on(f.get_spare(&ranges, Access::Tiles)).unwrap();
    for (r, got) in ranges.iter().zip(got) {
        assert_eq!(got, cut(&data, r));
    }
    assert_eq!(rig.mem.gets() - before, gets);
}

/// Blocks on their way bring none of those between them: no more is sent uncounted than what is
/// counted, and nothing when that is nothing.
#[test]
fn blocks_on_their_way_ask_for_nothing_more() {
    const BLOCK: u64 = 256 << 10;
    let rig = Rig::new();
    rig.mem.put("f", pattern(16 << 20));
    let f = rig.open("f");
    f.advise(Advice::Profile(ProfileId::MRXS));
    let of = |blocks: &[u64]| -> Vec<Range<u64>> {
        let ranges = blocks.iter().map(|k| k * BLOCK + 7..k * BLOCK + 3000);
        ranges.collect()
    };
    rig.mem.hold();
    let apart = [8, 11, 14, 17].map(|k| of(&[k]));
    let mut coming = apart.each_ref().map(|r| f.get_spare(r, Access::Tiles));
    for fetch in &mut coming {
        assert!(poll(fetch).is_pending());
    }
    // 24 is between two that are missing, 10 is not
    for (asked, missing, gets) in [
        (&[8, 11, 14, 17][..], 0, 0),
        (&[8, 10, 11], 1, 1),
        (&[23, 25], 2, 1),
    ] {
        let ranges = of(asked);
        assert_eq!(f.to_fetch(&ranges).bytes, missing * BLOCK, "{asked:?}");
        let before = rig.mem.gets();
        let mut spare = f.get_spare(&ranges, Access::Tiles);
        assert!(poll(&mut spare).is_pending());
        assert_eq!(rig.mem.gets() - before, gets, "{asked:?}");
    }
}

/// With a disk cache, the readahead chunks of a file read by exact ranges are large. The bytes asked
/// for ahead of the reads come in blocks when those are smaller.
#[rstest]
#[case::blocks(ProfileId::MRXS, 256 << 10)]
#[case::one_size(ProfileId::ISYNTAX, 1 << 20)]
fn the_smaller_of_blocks_and_chunks_is_fetched(#[case] profile: ProfileId, #[case] bytes: u64) {
    let rig = Rig::new();
    rig.mem.put("f", data(4));
    rig.store.set_disk(Arc::new(MemDisk::default()));
    let f = rig.open("f");
    f.advise(Advice::Profile(profile));
    let r = range(1);
    assert_eq!(f.to_fetch(&r).bytes, bytes);
    block_on(f.get_spare(&r, Access::Tiles)).unwrap();
    // a read finds them
    let before = rig.mem.gets();
    let got = block_on(f.get(&r, Access::Tiles)).unwrap();
    assert_eq!(got[0], cut(&data(4), &r[0]));
    assert_eq!(rig.mem.gets(), before);
}

/// Bytes on disk are priced as what the fetch then holds in memory, the bytes between two near ranges
/// included, and not as bytes of the store. Once in memory they are not counted any more.
#[test]
fn bytes_on_disk_are_priced_apart() {
    const BLOCK: u64 = 256 << 10;
    let bytes = data(16);
    let rig = Rig::new();
    rig.mem.put("f", bytes.clone());
    rig.store.set_disk(Arc::new(MemDisk::default()));
    let f = rig.open("f");
    f.advise(Advice::Profile(ProfileId::MRXS));
    let [first] = range(3);
    let near = first.end + 1000..first.end + 3000;
    let [far] = range(5);
    let missing = range(7);
    let on_disk = [first.clone(), near.clone(), far.clone()];
    let copy = f.target.disk.as_ref().unwrap();
    for r in [first.start..near.end, far.clone()] {
        copy.write(r.start, &cut(&bytes, &r).into());
    }
    let read = near.end - first.start + (far.end - far.start);
    let of = |ranges: &[Range<u64>]| f.to_fetch(ranges);
    let need = |bytes, on_disk| ToFetch { bytes, on_disk };
    assert_eq!(of(&on_disk), need(0, read));
    assert_eq!(of(&[&on_disk[..], &missing].concat()), need(BLOCK, read));
    // they come from the disk alone
    let before = rig.mem.gets();
    let got = block_on(f.get_spare(&on_disk, Access::Tiles)).unwrap();
    assert_eq!(rig.mem.gets(), before);
    for (r, got) in on_disk.iter().zip(got) {
        assert_eq!(got, cut(&bytes, r));
    }
    block_on(f.get_spare(&missing, Access::Tiles)).unwrap();
    assert_eq!(of(&missing), need(0, 0));
}

/// A file whose scans are led reads nothing ahead of its reads when it has a disk cache and steps of
/// 2 MiB or more, or when that is to be alone.
#[test]
fn a_led_file_does_not_read_ahead() {
    for (on, on_disk, alone, reads_ahead) in [
        (true, true, false, false),
        (true, false, true, false),
        (true, false, false, true),
        (false, true, true, true),
    ] {
        let rig = if on_disk {
            Rig::with_disk(Arc::new(MemDisk::default()))
        } else {
            Rig::new()
        };
        // too large to be fetched whole onto the disk
        rig.mem.put("f", pattern(65 << 20));
        let f = rig.open("f");
        f.advise(Advice::Profile(ProfileId::APERIO));
        f.advise(Advice::Led { on, alone });
        for i in 0..8 {
            let start = 2 * MIB + i * MIB;
            block_on(f.get(&[start..start + MIB], Access::Tiles)).unwrap();
        }
        assert_eq!(f.ra.prefetches() > 0, reads_ahead);
    }
}

/// Whole chunks go on being fetched for a file read by exact ranges while the windows after one
/// use the chunks it brought, and are given up when they do not.
#[rstest]
#[case::every_line_uses_them(8, 1)]
#[case::one_line_uses_them(1, 8)]
fn chunks_are_fetched_while_they_are_used(#[case] lines: u64, #[case] apart: u64) {
    let rig = Rig::new();
    let len = 64 * MIB * apart;
    rig.mem.put("f", pattern(saturating_usize(len)));
    let f = rig.open("f");
    f.advise(Advice::Profile(ProfileId::ISYNTAX));
    let part = MIB / 16;
    for chunk in 1..64 {
        for line in 0..lines {
            let start = chunk * apart * MIB + line * part;
            block_on(f.get_spare(&[start..start + part], Access::Tiles)).unwrap();
        }
    }
    assert_eq!(f.ra.spare_pays(), lines > 1);
}
