use std::time::{Duration, Instant};

use rstest::rstest;

use super::{
    super::{tier::DiskOptions, writer::WRITE_COST},
    *,
};

fn scratch(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("lamelle-unit-mirror-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Waits until `done` holds, at most 10 s.
fn wait_until(done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// An object evicted while a read of its file runs (its spans looked at, the file not read
/// yet): the read is a miss, never the holes the eviction left read as the object's bytes.
#[test]
fn a_read_racing_an_eviction_is_a_miss() {
    let base = scratch("evicted-read");
    let disk = Disk::new(DiskOptions::new(&base));
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    m.write(0, &Bytes::from(vec![7u8; 300]));
    // on disk, no longer in memory: the read goes to the file
    wait_until(|| disk.unwritten.load(Ordering::Relaxed) == 0 && lock(&m.unwritten).is_empty());
    assert_eq!(m.read(&(0..300)).unwrap(), vec![7u8; 300]);
    let hits = disk.stats().hits;
    *lock(&disk.faults.before_file_read) = Some(Box::new(|m: &Mirror| m.clear()));
    assert_eq!(m.read(&(0..300)), None, "the holes served as bytes");
    assert!(
        lock(&disk.faults.before_file_read).is_none(),
        "the eviction ran in the read"
    );
    assert_eq!(disk.stats().hits, hits, "no hit counted");
    assert!(m.has(&(0..1)) == Some(false));
    drop(m);
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

/// An eviction, then a fetch of the same range with the same bytes at the same address (a
/// store in memory answers with slices of one buffer), both between the disk writer's
/// pwrite of the first write and its end: the end of the first write leaves the second's
/// bytes with the reads. Taking them off made a read of the truncated file serve zeros.
#[test]
fn a_write_ending_after_an_eviction_leaves_the_next_write_of_its_range() {
    let base = scratch("rewritten");
    let disk = Disk::new(DiskOptions::new(&base));
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    let data = Bytes::from(vec![7u8; 300]);
    *lock(&disk.faults.after_pwrite) = Some(Box::new({
        let (m, data) = (Arc::clone(&m), data.clone());
        move |_: &Mirror| {
            // the second write stays with the writer: its bytes are only in memory
            m.disk.faults.writer_dead.store(true, Ordering::Relaxed);
            m.clear();
            m.write(0, &data);
        }
    }));
    m.write(0, &data);
    // the first write ended: only the second one's bytes are with the writer
    wait_until(|| {
        lock(&disk.faults.after_pwrite).is_none()
            && disk.unwritten.load(Ordering::Relaxed) == 300 + WRITE_COST
    });
    assert_eq!(
        m.read(&(0..300)).as_deref(),
        Some(&[7u8; 300][..]),
        "the holes of the truncated file served as bytes"
    );
    // the dead writer dropped the second write, which held the mirror
    wait_until(|| Arc::strong_count(&m) == 1);
    drop(m);
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

/// A longer run replaced a short one still in memory, whose own write then fails and takes
/// the start of both off the disk's spans. The short run fetched and written again leaves the
/// longer one in memory: the reads of its rest would get the holes of the file.
#[test]
fn a_run_written_again_after_a_failed_write_leaves_a_longer_one_in_memory() {
    let base = scratch("again-over-long");
    let disk = Disk::new(DiskOptions::new(&base));
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    *lock(&disk.faults.during_pwrite) = Some(Box::new({
        let m = Arc::clone(&m);
        move || {
            m.write(0, &Bytes::from(vec![7u8; 400]));
            m.disk.faults.disk_full.store(true, Ordering::Relaxed);
        }
    }));
    let rest = Arc::new(Mutex::new(None));
    *lock(&disk.faults.after_pwrite) = Some(Box::new({
        let rest = Arc::clone(&rest);
        move |m: &Mirror| {
            assert!(
                m.has(&(0..100)) == Some(false),
                "the failed write is off the spans"
            );
            m.disk.faults.disk_full.store(false, Ordering::Relaxed);
            m.disk.faults.writer_dead.store(true, Ordering::Relaxed);
            let m = m.disk.object("s3://b", "a", 1_000, "E").unwrap();
            m.write(0, &Bytes::from(vec![7u8; 100]));
            *lock(&rest) = Some((m.read(&(0..100)), m.read(&(100..400))));
        }
    }));
    m.write(0, &Bytes::from(vec![7u8; 100]));
    wait_until(|| lock(&rest).is_some());
    let (start, end) = lock(&rest).take().unwrap();
    assert_eq!(start.as_deref(), Some(&[7u8; 100][..]));
    assert_eq!(end.as_deref(), Some(&[7u8; 300][..]), "holes");
    drop(m);
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

/// A short run written at the offset of a longer one still in memory (an open's first block
/// over a run of readahead) does not take its place: the reads of the rest of the longer run
/// would get the holes of the file.
#[test]
fn a_short_write_does_not_replace_a_longer_one_in_memory() {
    let base = scratch("short-over-long");
    // the writer writes nothing: what it is handed stays in memory
    let disk = Disk::with_faults(DiskOptions::new(&base), |f| {
        f.writer_dead.store(true, Ordering::Relaxed);
    });
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    m.write(0, &Bytes::from(vec![7u8; 300]));
    m.write(0, &Bytes::from(vec![7u8; 100]));
    assert_eq!(
        m.read(&(0..300)).as_deref(),
        Some(&[7u8; 300][..]),
        "holes served as bytes"
    );
    assert_eq!(
        disk.unwritten.load(Ordering::Relaxed),
        300 + WRITE_COST,
        "counted once"
    );
    // a longer run at the offset does take the place of a shorter one
    m.write(0, &Bytes::from(vec![7u8; 400]));
    assert_eq!(m.read(&(0..400)).as_deref(), Some(&[7u8; 400][..]));
    wait_until(|| Arc::strong_count(&m) == 1);
    drop(m);
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

/// A system that refuses the reads without waiting (`preadv2` unknown to the kernel or to a
/// sandbox) serves the bytes on disk all the same, by reads that wait.
#[test]
fn a_refused_read_without_waiting_is_no_miss() {
    let base = scratch("nowait");
    let disk = Disk::with_faults(DiskOptions::new(&base), |f| {
        f.nowait_refused.store(true, Ordering::Relaxed);
    });
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    m.write(0, &Bytes::from(vec![7u8; 300]));
    wait_until(|| disk.unwritten.load(Ordering::Relaxed) == 0 && lock(&m.unwritten).is_empty());
    let got = m.read_nowait(&[0..300, 300..400]);
    assert!(
        matches!(got[..], [Err(OnDisk), Ok(None)]),
        "on disk; a miss"
    );
    assert_eq!(m.read(&(0..300)).as_deref(), Some(&[7u8; 300][..]));
    drop(m);
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

/// An eviction swaps the spans out and only then truncates the file: a look at the spans
/// during that truncate takes the lock at once.
#[test]
fn an_eviction_does_not_hold_the_spans_across_its_file_io() {
    let base = scratch("evict-lock");
    let disk = Disk::new(DiskOptions::new(&base));
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    m.write(0, &Bytes::from(vec![7u8; 300]));
    wait_until(|| disk.unwritten.load(Ordering::Relaxed) == 0 && lock(&m.unwritten).is_empty());
    *lock(&disk.faults.during_evict_io) = Some(Box::new(|m: &Mirror| {
        assert!(
            m.have.try_read().is_ok(),
            "the spans lock was held across the eviction's file I/O"
        );
    }));
    m.clear();
    assert!(lock(&disk.faults.during_evict_io).is_none(), "the hook ran");
    assert!(m.has(&(0..1)) == Some(false));
    drop(m);
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

/// A pwrite on the writer thread does not hold `file_io`: a fetch listing new bytes returns
/// while that pwrite is still in progress.
#[test]
fn a_write_does_not_wait_for_the_disk_writer() {
    let base = scratch("writer-wait");
    let disk = Disk::new(DiskOptions::new(&base));
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    *lock(&disk.faults.during_pwrite) = Some(Box::new(move || {
        let _ = entered_tx.send(());
        // bounded: a pwrite that holds the lock a write takes fails the test, not hang it
        let _ = go_rx.recv_timeout(Duration::from_secs(2));
    }));
    let writer = std::thread::spawn({
        let m = Arc::clone(&m);
        move || m.write_out(0, 0, &Bytes::from(vec![9u8; 32]))
    });
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the pwrite started");
    let started = Instant::now();
    m.write(100, &Bytes::from(vec![1u8; 16]));
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "a fetch waited for the disk writer"
    );
    go_tx.send(()).unwrap();
    writer.join().unwrap();
    drop(m);
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

/// Listing a span takes `file_io`, which an eviction holds until the truncate finishes.
#[test]
fn a_write_waits_for_the_truncate() {
    let base = scratch("truncate-wait");
    let disk = Disk::new(DiskOptions::new(&base));
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    let gate = Arc::clone(&m);
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _io = lock(&gate.file_io);
        let _ = held_tx.send(());
        let _ = release_rx.recv();
    });
    held_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let wrote = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let wrote_flag = Arc::clone(&wrote);
    let writer = std::thread::spawn({
        let m = Arc::clone(&m);
        move || {
            m.write(0, &Bytes::from(vec![3u8; 8]));
            wrote_flag.store(true, Ordering::Relaxed);
        }
    });
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        !wrote.load(Ordering::Relaxed),
        "a write listed a span during the truncate lock"
    );
    release_tx.send(()).unwrap();
    holder.join().unwrap();
    writer.join().unwrap();
    assert!(wrote.load(Ordering::Relaxed));
    drop(m);
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

/// A busy spans lock does not block, and it is not a claim that the bytes are on disk.
#[test]
fn a_look_at_busy_spans_does_not_wait() {
    let base = scratch("has-busy");
    let disk = Disk::new(DiskOptions::new(&base));
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    let held = write_lock(&m.have);
    let started = Instant::now();
    assert_eq!(m.has(&(0..1)), None);
    assert!(started.elapsed() < Duration::from_millis(200));
    drop(held);
    drop(m);
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

/// An object opened again while its last mirror is being dropped (every reader gone, the
/// tier not told yet) gets a mirror of its own, its file made anew: the bytes of the one
/// dropped are taken off the tier's total, which counts only the bytes on disk (its budget).
#[test]
fn a_mirror_superseded_while_dropped_leaves_the_total() {
    let base = scratch("superseded");
    let disk = Disk::new(DiskOptions::new(&base));
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    m.write(0, &Bytes::from(vec![1u8; 300]));
    assert_eq!(disk.stats().bytes, 300);
    // the disk writer done with it: the test drops the last reference
    wait_until(|| Arc::strong_count(&m) == 1);
    let next: Arc<Mutex<Option<Arc<Mirror>>>> = Arc::default();
    let slot = Arc::clone(&next);
    *lock(&disk.faults.mirror_dropped) = Some(Box::new(move |d: &Arc<Disk>| {
        *lock(&slot) = d.object("s3://b", "a", 1_000, "E");
    }));
    drop(m);
    let next = lock(&next).take().expect("opened again in the drop");
    assert!(next.has(&(0..1)) == Some(false), "its file made anew");
    assert_eq!(disk.stats().bytes, 0, "the bytes gone still counted");
    next.write(0, &Bytes::from(vec![2u8; 100]));
    assert_eq!(disk.stats().bytes, 100);
    assert_eq!(next.read(&(0..100)).unwrap(), vec![2u8; 100]);
    drop(next);
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn rw_locks_outlive_a_panic_holding_them() {
    let l = RwLock::new(2);
    let _ = std::thread::scope(|s| {
        s.spawn(|| {
            let _w = write_lock(&l);
            panic!("a decoder bug");
        })
        .join()
    });
    assert!(l.is_poisoned());
    assert_eq!(*read_lock(&l), 2);
    *write_lock(&l) = 3;
    assert_eq!(*read_lock(&l), 3);
}

/// A wait is ready once its signal is given, whether it was polled before or not, and its
/// waker is woken.
#[test]
fn waits_are_ready_once_the_fetch_ends() {
    use std::{sync::atomic::AtomicUsize, task::Wake};

    struct Count(AtomicUsize);
    impl Wake for Count {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    let count = Arc::new(Count(AtomicUsize::new(0)));
    let waker = Waker::from(Arc::clone(&count));
    let mut cx = Context::from_waker(&waker);
    let signal = Signal::new();
    let (mut polled, mut late) = (Fetched(Arc::clone(&signal)), Fetched(Arc::clone(&signal)));
    assert!(Pin::new(&mut polled).poll(&mut cx).is_pending());
    assert!(Pin::new(&mut polled).poll(&mut cx).is_pending());
    signal.give();
    assert_eq!(count.0.load(Ordering::Relaxed), 1, "woken once");
    assert!(Pin::new(&mut polled).poll(&mut cx).is_ready());
    assert!(Pin::new(&mut late).poll(&mut cx).is_ready());
}

/// A few bytes on their way in the middle of a request are fetched with the rest of it: one
/// request, which waits for no other. Many are waited for.
#[rstest]
#[case::few("few", 400..450, vec![0..1_000], false)]
#[case::many("many", 400..600, vec![0..400, 600..1_000], true)]
#[case::few_at_the_end("end", 950..1_000, vec![0..950], true)]
fn bytes_on_their_way_are_bridged(
    #[case] name: &str,
    #[case] on_the_way: Range<u64>,
    #[case] own: Vec<Range<u64>>,
    #[case] waits: bool,
) {
    let base = scratch(&format!("bridged-{name}"));
    let disk = Disk::new(DiskOptions::new(&base));
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    let (_, first, _) = m.claim(&on_the_way, 0);
    let (gaps, _claim, others) = m.claim(&(0..1_000), 100);
    assert_eq!((gaps, !others.is_empty()), (own, waits));
    drop((first, m, disk));
    std::fs::remove_dir_all(&base).unwrap();
}

/// A request that fetches the bytes of another one with its own does not depend on it: whichever of
/// the two fails or is given up, what the other wrote is on disk, and the rest can be claimed.
#[rstest]
#[case::the_other_fails("other-fails", false, vec![])]
#[case::the_bridging_one_fails("bridging-fails", true, vec![0..400, 450..1_000])]
fn bridged_requests_fail_alone(
    #[case] name: &str,
    #[case] bridging_fails: bool,
    #[case] left: Vec<Range<u64>>,
) {
    let base = scratch(name);
    let disk = Disk::new(DiskOptions::new(&base));
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    let (_, other, _) = m.claim(&(400..450), 0);
    let (gaps, bridging, waits) = m.claim(&(0..1_000), 100);
    assert_eq!((gaps, waits.len()), (vec![0..1_000], 0));
    if bridging_fails {
        drop(bridging);
        m.write(400, &Bytes::from(vec![7u8; 50]));
        drop(other);
    } else {
        drop(other);
        m.write(0, &Bytes::from(vec![7u8; 1_000]));
        drop(bridging);
    }
    let (gaps, again, waits) = m.claim(&(0..1_000), 0);
    assert_eq!((gaps, waits.len()), (left, 0));
    drop((again, m, disk));
    std::fs::remove_dir_all(&base).unwrap();
}
