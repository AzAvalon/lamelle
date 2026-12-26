use std::task::{Context, Wake, Waker};

use futures_util::future::join_all;
use rstest::rstest;

use super::*;
use crate::{
    core::{error::StorageClass, task::block_on},
    store::{mem::MemBackend, policy::MERGE_GAP, sync::Receiver},
};

fn limiter() -> Limiter {
    Limiter::new(64, 0, MERGE_GAP)
}

fn target(mem: &Arc<MemBackend>, key: &str) -> Target {
    Target {
        backend: Remote::Handed(mem.clone()),
        key: Arc::from(key),
        version: None,
        slots: None,
        disk: None,
        seen: None,
        reserved: None,
        lands: None,
    }
}

fn data(n: u32) -> Vec<u8> {
    (0..n).map(|i| (i * 31 % 251) as u8).collect()
}

fn cut(data: &[u8], r: &Range<u64>) -> Vec<u8> {
    data[saturating_usize(r.start)..saturating_usize(r.end)].to_vec()
}

fn key_of(t: &Target) -> Key {
    (t.backend.address(), t.key.clone(), t.version.clone())
}

fn queue_len(l: &Limiter, key: &Key) -> usize {
    lock(&l.queued).get(key).map_or(0, Vec::len)
}

/// Requests queued behind full slots for nearby bytes of one object go out as one GET, and
/// each gets exactly its bytes; a request far from them stays apart.
#[test]
fn queued_neighbours_share_one_request() {
    let data = data(4 << 20);
    let mem = Arc::new(MemBackend::default());
    mem.put("q", data.clone());
    let l = limiter();
    let t = target(&mem, "q");
    // every slot taken: the requests below queue
    let held: Vec<Slot> = (0..64).map(|_| l.try_slot(None).unwrap()).collect();
    assert!(l.try_slot(None).is_none());
    let mut ranges: Vec<Range<u64>> = (0..8u64).map(|i| i * 10_000..i * 10_000 + 5_000).collect();
    ranges.push(3 << 20..(3 << 20) + 100);
    let mut tasks: Vec<_> = ranges
        .iter()
        .map(|r| Box::pin(l.get(&t, r.clone())))
        .collect();
    let mut cx = Context::from_waker(Waker::noop());
    for task in &mut tasks {
        assert!(task.as_mut().poll(&mut cx).is_pending());
    }
    let key = key_of(&t);
    assert_eq!(queue_len(&l, &key), ranges.len());
    assert_eq!(mem.gets(), 0);
    drop(held);
    let got = block_on(join_all(tasks));
    for (r, b) in ranges.iter().zip(got) {
        assert_eq!(&b.unwrap()[..], &cut(&data, r)[..], "{r:?}");
    }
    assert_eq!(l.counts().2, 7);
    assert_eq!(queue_len(&l, &key), 0);
    assert!(!lock(&l.queued).contains_key(&key), "queue emptied");
    // one GET for the eight neighbours, one for the request far away
    assert_eq!(mem.gets(), 2);
    assert_eq!(l.counts().0, 2);
    let mut asked: Vec<Range<u64>> = mem.asked().into_iter().map(|(_, r)| r).collect();
    asked.sort_unstable_by_key(|r| r.start);
    assert_eq!(asked, [0..75_000, 3 << 20..(3 << 20) + 100]);
}

/// The request that gets the slot is not always the lowest range: it gets its own bytes
/// out of the merged reply all the same.
#[test]
fn the_leading_request_gets_its_own_slice() {
    let data = data(100_000);
    let mem = Arc::new(MemBackend::default());
    mem.put("q", data.clone());
    let l = Limiter::new(1, 0, MERGE_GAP);
    let t = target(&mem, "q");
    let held = l.try_slot(None).unwrap();
    // the first to queue leads; it is the highest range, then the middle one
    let ranges: [Range<u64>; 3] = [20_000..25_000, 0..5_000, 10_000..15_000];
    let mut tasks: Vec<_> = ranges
        .iter()
        .map(|r| Box::pin(l.get(&t, r.clone())))
        .collect();
    let mut cx = Context::from_waker(Waker::noop());
    for task in &mut tasks {
        assert!(task.as_mut().poll(&mut cx).is_pending());
    }
    drop(held);
    let got = block_on(join_all(tasks));
    for (r, b) in ranges.iter().zip(got) {
        assert_eq!(&b.unwrap()[..], &cut(&data, r)[..], "{r:?}");
    }
    assert_eq!(mem.asked(), [("q".to_string(), 0..25_000)]);
    assert_eq!(l.counts().2, 2);
}

/// Requests in blocks that share a GET get blocks of their own, which keep nothing of the others,
/// whether they are all cut at the same places or not.
#[rstest]
#[case::the_same_places(&[(0..2_000, 1_000), (3_000..4_000, 1_000), (5_000..5_500, 1_000)])]
#[case::other_places(&[(0..2_000, 1_000), (2_500..4_100, 1_000)])]
#[case::one_block_at_another_place(&[(0..2_000, 1_000), (2_500..3_500, 1_000)])]
#[case::other_sizes(&[(0..2_000, 1_000), (2_000..2_500, 250), (4_000..4_010, WHOLE)])]
fn blocks_of_a_shared_reply_are_their_own(#[case] asked: &[(Range<u64>, usize)]) {
    let data = data(5_500);
    let mem = Arc::new(MemBackend::default());
    mem.put("q", data.clone());
    let l = Limiter::new(1, 0, MERGE_GAP);
    let t = target(&mem, "q");
    let held = l.try_slot(None).unwrap();
    let mut tasks: Vec<_> = asked
        .iter()
        .map(|(r, block)| Box::pin(l.get_blocks(&t, r.clone(), *block)))
        .collect();
    let mut cx = Context::from_waker(Waker::noop());
    for task in &mut tasks {
        assert!(task.as_mut().poll(&mut cx).is_pending());
    }
    drop(held);
    let got = block_on(join_all(tasks));
    assert_eq!(mem.gets(), 1);
    for ((r, block), got) in asked.iter().zip(got) {
        let got = got.unwrap();
        assert_eq!(got, cut(&data, r).chunks(*block).collect::<Vec<_>>());
        if *block != WHOLE {
            assert!(got.iter().all(Bytes::is_unique), "{r:?}");
        }
    }
}

/// A queue of its own: the key of an object nobody reads.
fn queue_of(l: &Limiter, ranges: &[(u64, u64)]) -> (Key, Vec<Receiver<Answer>>) {
    let mem = Remote::Handed(Arc::new(MemBackend::default()));
    let key: Key = (mem.address(), Arc::from("take-along"), None);
    let mut rxs = Vec::new();
    let mut q = lock(&l.queued);
    for (i, &(a, b)) in ranges.iter().enumerate() {
        let (tx, rx) = oneshot();
        q.entry(key.clone()).or_default().push(Waiting {
            id: i as u64,
            range: a..b,
            block: WHOLE,
            tx,
        });
        rxs.push(rx);
    }
    (key, rxs)
}

fn ranges_of(v: &[Waiting]) -> Vec<(u64, u64)> {
    let mut r: Vec<(u64, u64)> = v.iter().map(|w| (w.range.start, w.range.end)).collect();
    r.sort_unstable();
    r
}

/// The queued requests a request takes along: the run of merging ranges (the rule of a
/// batch, 32 KiB apart by default) it falls in, in offset order, and only that run.
/// `ranges[me]` is the request that got a slot.
#[rstest]
#[case::neighbours(&[(0, 10), (20, 30), (100, 110), (10_000_000, 10_000_010)], 2, &[(0, 10), (20, 30)], &[(10_000_000, 10_000_010)])]
#[case::alone_far_away(&[(0, 10), (20, 30), (5_000_000, 5_000_010)], 2, &[], &[(0, 10), (20, 30)])]
#[case::first_of_a_run(&[(0, 10), (20, 30), (5_000_000, 5_000_010)], 0, &[(20, 30)], &[(5_000_000, 5_000_010)])]
#[case::last_of_a_run(&[(5_000_000, 5_000_010), (0, 10), (20, 30)], 2, &[(0, 10)], &[(5_000_000, 5_000_010)])]
#[case::at_the_gap(&[(0, 10), (10 + 32 * 1024, 10 + 32 * 1024 + 1)], 0, &[(10 + 32 * 1024, 10 + 32 * 1024 + 1)], &[])]
#[case::one_past_the_gap(&[(0, 10), (11 + 32 * 1024, 12 + 32 * 1024)], 0, &[], &[(11 + 32 * 1024, 12 + 32 * 1024)])]
#[case::overlapping(&[(0, 100), (50, 60), (0, 100)], 1, &[(0, 100), (0, 100)], &[])]
#[case::alone(&[(0, 10)], 0, &[], &[])]
// the useful bytes of the run add up: 60 KiB of gap is bridged after 70 KiB of ranges
#[case::useful_bytes_add_up(&[(0, 40_000), (50_000, 80_000), (140_000, 140_010)], 0, &[(50_000, 80_000), (140_000, 140_010)], &[])]
#[case::useful_bytes_of_one_range_do_not_bridge(&[(0, 40_000), (100_000, 100_010)], 0, &[], &[(100_000, 100_010)])]
#[case::past_the_merge_cap(&[(0, 10), (20, (8 << 20) + 1)], 0, &[], &[(20, (8 << 20) + 1)])]
fn queued_requests_taken_along(
    #[case] ranges: &[(u64, u64)],
    #[case] me: usize,
    #[case] along: &[(u64, u64)],
    #[case] left: &[(u64, u64)],
) {
    let l = limiter();
    let (key, _rxs) = queue_of(&l, ranges);
    let r = ranges[me].0..ranges[me].1;
    let got = l.take_along(&key, me as u64, &r).unwrap();
    assert_eq!(ranges_of(&got), along);
    assert_eq!(l.counts().2, along.len() as u64);
    let q = lock(&l.queued);
    match q.get(&key) {
        Some(rest) => assert_eq!(ranges_of(rest), left),
        None => assert!(left.is_empty(), "queue removed, {left:?} expected"),
    }
}

/// Requests whose caller is gone leave the queue and are not taken along; a request no
/// longer queued (another took it) gets `None`.
#[test]
fn gone_and_taken_requests() {
    let l = limiter();
    let (key, mut rxs) = queue_of(&l, &[(0, 10), (20, 30), (40, 50)]);
    // the caller of 20..30 gave up
    drop(rxs.remove(1));
    let got = l.take_along(&key, 0, &(0..10)).unwrap();
    assert_eq!(ranges_of(&got), [(40, 50)]);
    assert!(!lock(&l.queued).contains_key(&key), "emptied");
    assert!(l.take_along(&key, 0, &(0..10)).is_none());
    let (key, _rxs) = queue_of(&l, &[(0, 10)]);
    assert!(
        l.take_along(&key, 7, &(0..10)).is_none(),
        "an id never queued"
    );
}

/// A back-end's slots: while its only one is taken, its next request waits, other
/// back-ends' do not; without a cap of its own (the default) a back-end has none.
#[test]
fn requests_to_one_store_wait_for_its_slots() {
    let a = Remote::Handed(Arc::new(MemBackend::default()));
    let b = Remote::Handed(Arc::new(MemBackend::default()));
    assert!(limiter().backend_slots(&a).is_none());
    assert!(Limiter::new(64, 64, MERGE_GAP).backend_slots(&a).is_none());
    let l = Limiter::new(64, 1, MERGE_GAP);
    let one = l.backend_slots(&a).unwrap();
    assert!(Arc::ptr_eq(&one, &l.backend_slots(&a).unwrap()));
    let other = l.backend_slots(&b).unwrap();
    assert!(!Arc::ptr_eq(&one, &other));
    let first = block_on(l.slot(Some(&one)));
    assert!(
        l.try_slot(Some(&one)).is_none(),
        "the back-end's slot is taken"
    );
    assert!(
        l.try_slot(Some(&other)).is_some(),
        "another back-end's request goes"
    );
    assert!(l.try_slot(None).is_some());
    drop(first);
    assert!(l.try_slot(Some(&one)).is_some());
}

/// A request that fails fails those it took along with its error: none is sent again.
#[test]
fn a_failed_request_fails_those_it_took_along() {
    let data = data(100_000);
    let mem = Arc::new(MemBackend::default());
    mem.put("q", data.clone());
    let l = Limiter::new(1, 0, MERGE_GAP);
    let t = target(&mem, "q");
    let held = l.try_slot(None).unwrap();
    let ranges: Vec<Range<u64>> = (0..3u64).map(|i| i * 1000..i * 1000 + 10).collect();
    let mut tasks: Vec<_> = ranges
        .iter()
        .map(|r| Box::pin(l.get(&t, r.clone())))
        .collect();
    let mut cx = Context::from_waker(Waker::noop());
    for task in &mut tasks {
        assert!(task.as_mut().poll(&mut cx).is_pending());
    }
    mem.fail_next(1);
    drop(held);
    let got = block_on(join_all(tasks));
    for b in &got {
        assert!(
            matches!(b, Err(Error::Storage(e)) if e.class == StorageClass::Server),
            "{b:?}"
        );
    }
    assert_eq!(mem.gets(), 1);
    // the store answers again: so do the requests
    assert_eq!(
        &block_on(l.get(&t, ranges[1].clone())).unwrap()[..],
        &cut(&data, &ranges[1])[..]
    );
}

/// The caller of a request that took others along gives it up: they ask alone.
#[test]
fn a_request_given_up_leaves_those_it_took_along_to_ask_alone() {
    let data = data(100_000);
    let mem = Arc::new(MemBackend::default());
    mem.put("q", data.clone());
    let l = Limiter::new(1, 0, MERGE_GAP);
    let t = target(&mem, "q");
    let held = l.try_slot(None).unwrap();
    let mut leads = Box::pin(l.get(&t, 0..10));
    let mut taken = Box::pin(l.get(&t, 1000..1010));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(leads.as_mut().poll(&mut cx).is_pending());
    assert!(taken.as_mut().poll(&mut cx).is_pending());
    mem.hold();
    drop(held);
    assert!(leads.as_mut().poll(&mut cx).is_pending());
    assert_eq!(queue_len(&l, &key_of(&t)), 0, "taken along");
    drop(leads);
    mem.release();
    assert_eq!(
        &block_on(taken).unwrap()[..],
        &cut(&data, &(1000..1010))[..]
    );
}

/// A caller that gives up while queued leaves the queue, and holds no slot.
#[test]
fn a_request_given_up_leaves_the_queue() {
    let mem = Arc::new(MemBackend::default());
    mem.put("q", data(1000));
    let l = Limiter::new(1, 0, MERGE_GAP);
    let t = target(&mem, "q");
    let held = l.try_slot(None).unwrap();
    let key = key_of(&t);
    {
        let mut task = Box::pin(l.get(&t, 0..10));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(task.as_mut().poll(&mut cx).is_pending());
        assert_eq!(queue_len(&l, &key), 1);
    }
    assert!(!lock(&l.queued).contains_key(&key));
    drop(held);
    assert!(l.try_slot(None).is_some(), "the slot is free again");
    assert_eq!(mem.gets(), 0);
}

/// A reply shorter than the range asked is an error, for the request and for those it
/// took along.
#[test]
fn short_replies_are_refused() {
    let mem = Arc::new(MemBackend::default());
    mem.put("q", data(1000));
    mem.answer_short(true);
    let l = limiter();
    let t = target(&mem, "q");
    match block_on(l.get(&t, 10..20)) {
        Err(Error::Storage(e)) => {
            assert_eq!(e.class, StorageClass::ShortRead)
        }
        other => panic!("{other:?}"),
    }
    // past the end of the object: the store answers what it has
    mem.answer_short(false);
    assert!(block_on(l.get(&t, 990..1010)).is_err());
    assert_eq!(
        &block_on(l.get(&t, 990..1000)).unwrap()[..],
        &data(1000)[990..]
    );
}

/// A GET is in the air until its reply, timed and sized once answered, counted failed when
/// it fails, and cancelled when its caller gives up before its reply.
#[test]
fn gets_answered_failed_and_given_up() {
    use crate::store::StoreStats;

    let stats = |l: &Limiter| {
        let mut s = StoreStats::default();
        l.meter().fill(&mut s);
        s
    };
    let mem = Arc::new(MemBackend::default());
    mem.put("q", data(1000));
    let l = limiter();
    let t = target(&mem, "q");
    block_on(l.get(&t, 0..10)).unwrap();
    mem.fail_next(1);
    assert!(block_on(l.get(&t, 0..10)).is_err());
    mem.hold();
    {
        let mut task = Box::pin(l.get(&t, 10..30));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(task.as_mut().poll(&mut cx).is_pending());
        assert_eq!(stats(&l).in_flight, 1);
    }
    mem.release();
    let s = stats(&l);
    assert_eq!((s.in_flight, s.peak_in_flight), (0, 1));
    assert_eq!(
        (s.service.count(), s.sizes.sum(), s.failed, s.cancelled),
        (1, 10, 1, 1)
    );
}

/// Requests are counted with the bytes they ask for.
#[test]
fn requests_count() {
    let mem = Arc::new(MemBackend::default());
    mem.put("q", data(1000));
    let l = limiter();
    let t = target(&mem, "q");
    block_on(l.get(&t, 0..10)).unwrap();
    block_on(l.get(&t, 100..400)).unwrap();
    assert_eq!(l.counts(), (2, 310, 0));
}

/// The slots spare fetches may hold: some always stay for the reads, and a limiter of one slot
/// spares none.
#[rstest]
#[case::one(1, 0, 0)]
#[case::two(2, 0, 1)]
#[case::three(3, 0, 2)]
#[case::eight(8, 0, 6)]
#[case::the_default(64, 0, 48)]
#[case::one_for_a_backend(64, 1, 0)]
#[case::a_backend_with_a_cap(64, 6, 4)]
fn slots_to_spare(#[case] max: usize, #[case] per_backend: usize, #[case] spare: usize) {
    let l = Limiter::new(max, per_backend, 0);
    assert_eq!(l.spare_slots(), spare);
    let held: Vec<Slot> = std::iter::from_fn(|| l.try_spare(None)).collect();
    assert_eq!(held.len(), spare);
    drop(held);
    assert_eq!(l.try_spare(None).is_some(), spare > 0);
}

/// The parts of a long request leave a quarter of the slots free, whoever holds the others: the
/// store's, and those of a back-end with a cap.
#[rstest]
#[case::one(1, 0, 0, 0)]
#[case::two(2, 0, 0, 1)]
#[case::two_one_taken(2, 0, 1, 0)]
#[case::four(4, 0, 0, 3)]
#[case::eight_three_taken(8, 0, 3, 3)]
#[case::eight_six_taken(8, 0, 6, 0)]
#[case::the_default(64, 0, 1, 47)]
#[case::a_backend_with_a_cap(64, 6, 1, 3)]
#[case::a_backend_nearly_full(8, 7, 5, 0)]
fn parts_leave_a_quarter_free(
    #[case] max: usize,
    #[case] per_backend: usize,
    #[case] taken: usize,
    #[case] parts: usize,
) {
    let mem = target(&Arc::new(MemBackend::default()), "q").backend;
    let l = Limiter::new(max, per_backend, 0);
    let own = l.backend_slots(&mem);
    let _reads: Vec<Slot> = (0..taken)
        .map(|_| l.try_slot(own.as_ref()).unwrap())
        .collect();
    let held: Vec<Slot> = std::iter::from_fn(|| l.try_part(own.as_ref())).collect();
    assert_eq!(held.len(), parts);
    // what is left is the reads'
    assert_eq!(
        l.try_slot(own.as_ref()).is_some(),
        own.map_or(max, |_| per_backend) > taken + parts
    );
}

/// Spare fetches and the parts they are sent in stay together within the spare slots.
#[test]
fn a_spare_fetch_in_parts_stays_within_the_spare_slots() {
    let l = Limiter::new(8, 0, 0);
    let first = l.try_spare(None).unwrap();
    let parts: Vec<Slot> = std::iter::from_fn(|| l.try_part(None)).take(3).collect();
    let others: Vec<Slot> = std::iter::from_fn(|| l.try_spare(None)).collect();
    assert_eq!((parts.len(), others.len()), (3, 2));
    assert_eq!(l.all.free(), 2);
    drop(first);
    drop(parts);
    let again: Vec<Slot> = std::iter::from_fn(|| l.try_spare(None)).collect();
    assert_eq!(again.len(), 4);
}

/// Who is told that a slot is free finds it: a spare one is no longer counted then.
#[test]
fn a_free_slot_is_there_when_it_is_told() {
    struct Looks(Limiter, Mutex<Option<Slot>>);
    impl Wake for Looks {
        fn wake(self: Arc<Self>) {
            let mut found = lock(&self.1);
            if found.is_none() {
                *found = self.0.try_spare(None);
            }
        }
    }
    let looks = Arc::new(Looks(Limiter::new(2, 0, 0), Mutex::default()));
    let held = looks.0.try_spare(None).unwrap();
    assert!(looks.0.try_spare(None).is_none());
    let mut listener = looks.0.changes().listener(0, 0..1);
    listener.listen(&Context::from_waker(&Waker::from(looks.clone())));
    drop(held);
    assert!(lock(&looks.1).is_some());
}
