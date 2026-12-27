use std::{ops::Range, path::Path, time::Duration};

use bytes::Bytes;
use futures_util::FutureExt;
use rstest::rstest;

use super::super::{files::private_dir, record::FLUSH, writer::WRITE_COST};
use super::{
    evict::SingleFlight,
    threads::{LOCK_RETRY, LOCK_WAIT},
    *,
};

#[test]
fn one_eviction_at_a_time() {
    let flag = AtomicBool::new(false);
    let first = SingleFlight::take(&flag).unwrap();
    assert!(SingleFlight::take(&flag).is_none(), "another thread evicts");
    drop(first);
    assert!(SingleFlight::take(&flag).is_some(), "released when done");
    let panicked = std::thread::scope(|s| {
        s.spawn(|| {
            let _g = SingleFlight::take(&flag).unwrap();
            panic!("an eviction that panicked");
        })
        .join()
    });
    assert!(panicked.is_err());
    assert!(
        SingleFlight::take(&flag).is_some(),
        "released by a panic too"
    );
}

/// What may wait for the disk follows the memory the store was given.
#[rstest]
#[case::the_default(1 << 30, 256 << 20)]
#[case::a_quarter(256 << 20, 64 << 20)]
#[case::little(8 << 20, 16 << 20)]
#[case::none(0, 16 << 20)]
#[case::a_lot(16 << 30, 256 << 20)]
fn bytes_waiting_follow_the_block_cache(#[case] block_cache: u64, #[case] most: u64) {
    assert_eq!(max_unwritten(block_cache), most);
}

/// Bytes past what may wait for the disk are not kept, and are counted.
#[test]
fn bytes_the_disk_is_too_far_behind_for_are_not_kept() {
    let base = scratch("behind");
    let opts = DiskOptions {
        max_unwritten: 100 + WRITE_COST,
        ..DiskOptions::new(&base)
    };
    // nothing handed to the writer reaches the disk
    let disk = Disk::with_faults(opts, |f| f.writer_dead.store(true, Ordering::Relaxed));
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    m.write(0, &bytes(101, 1));
    assert_eq!(m.has(&(0..1)), Some(false));
    assert_eq!(disk.stats().skipped, 101);
    m.write(0, &bytes(100, 1));
    assert_eq!(m.has(&(0..100)), Some(true));
    drop(m);
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

/// Writes of a few bytes are bounded too, by what each takes in memory: thousands of them wait for
/// the disk writer, none is made by the request that brought its bytes.
#[test]
fn small_writes_wait_within_the_bound() {
    let base = scratch("small");
    let opts = DiskOptions {
        max_unwritten: 2 << 20,
        ..DiskOptions::new(&base)
    };
    let disk = Disk::new(opts);
    let m = disk.object("s3://b", "a", 40_000, "E").unwrap();
    // the writer waits for this lock before each write
    let stopped = lock(&disk.writing);
    for i in 0..20_000 {
        m.write(2 * i, &bytes(1, 1));
    }
    let waiting = lock(&m.unwritten).len();
    assert!((4_100..20_000).contains(&waiting), "{waiting} writes wait");
    assert_eq!(disk.stats().skipped, 20_000 - waiting as u64);
    drop(stopped);
    drop(m);
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lamelle-unit-disk-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn bytes(n: usize, v: u8) -> Bytes {
    Bytes::from(vec![v; n])
}

/// The parts one request reads are one hit, counted once they are all read; a request that finds
/// some of them missing is none.
#[test]
fn the_parts_of_a_request_are_one_hit() {
    let base = scratch("one-hit");
    let disk = Disk::new(DiskOptions::new(&base));
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    // the writer waits for this lock before each write: the pieces stay in memory
    let stopped = lock(&disk.writing);
    m.write(0, &bytes(300, 7));
    let count = || (disk.stats().hits, disk.stats().hit_bytes);
    let got = m.read_parts(&[0..100, 100..200, 250..300], true).unwrap();
    assert_eq!(got.unwrap().iter().map(Bytes::len).sum::<usize>(), 250);
    assert_eq!(count(), (1, 250));
    assert!(m.read_parts(&[0..100, 250..301], true).unwrap().is_none());
    assert!(m.read_parts(&[], true).unwrap().unwrap().is_empty());
    assert_eq!(count(), (1, 250));
    drop(stopped);
    drop((m, disk));
    std::fs::remove_dir_all(&base).unwrap();
}

/// Bytes written are read back, from memory before the writer is done and from the file
/// after; reads are counted; a range with a byte missing is a miss.
#[test]
fn bytes_written_are_read_back() {
    let base = scratch("rw");
    let disk = Disk::new(DiskOptions::new(&base));
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    assert!(Arc::ptr_eq(
        &m,
        &disk.object("s3://b", "a", 1_000, "E").unwrap()
    ));
    // the writer waits for this lock before each write: the pieces stay in memory
    let stopped = lock(&disk.writing);
    m.write(100, &bytes(100, 7));
    // past the object: cut at its end
    m.write(950, &bytes(100, 8));
    assert!(m.has(&(100..200)) == Some(true) && m.has(&(950..1_000)) == Some(true));
    assert!(m.has(&(0..200)) == Some(false));
    let part = m.read(&(150..200)).unwrap();
    assert_eq!(part, vec![7; 50]);
    assert_eq!(m.read(&(950..1_000)).unwrap(), vec![8; 50]);
    assert_eq!(m.read(&(0..200)), None);
    let inverted = Range {
        start: 200,
        end: 100,
    };
    assert_eq!(m.read(&inverted), None, "an inverted range");
    let s = disk.stats();
    assert_eq!((s.hits, s.hit_bytes, s.bytes), (2, 100, 150));
    assert!(part.is_unique(), "it keeps the larger piece");
    drop(stopped);
    // on disk once the writer is done
    while disk.unwritten.load(Ordering::Relaxed) > 0 {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(lock(&m.unwritten).is_empty());
    assert_eq!(m.read(&(100..200)).unwrap(), vec![7; 100]);
    for b in m.read_nowait(&[100..150, 150..200]).into_iter().flatten() {
        assert_eq!(b.unwrap(), vec![7; 50]);
    }
    drop(m);
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

/// A request fetches the gaps nobody fetches, and waits for those another request claimed
/// until that claim is dropped.
#[test]
fn claims_split_the_gaps_and_wait() {
    let base = scratch("claim");
    let disk = Disk::new(DiskOptions::new(&base));
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    m.write(300, &bytes(100, 1));
    let (own, first, waits) = m.claim(&(0..500), 0);
    assert_eq!(own, vec![0..300, 400..500]);
    assert!(waits.is_empty());
    let (own, second, mut waits) = m.claim(&(200..700), 0);
    assert_eq!(own, vec![500..700]);
    assert_eq!(waits.len(), 1);
    assert!(second.is_some());
    assert_eq!((&mut waits[0]).now_or_never(), None, "the first fetch runs");
    drop(first);
    assert_eq!((&mut waits[0]).now_or_never(), Some(()));
    let (own, third, waits) = m.claim(&(600..650), 0);
    assert!(own.is_empty() && third.is_none());
    assert_eq!(waits.len(), 1, "the second fetch runs");
    drop(second);
    assert_eq!(
        futures_util::future::join_all(waits).now_or_never(),
        Some(vec![()])
    );
    drop(m);
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

/// Past the budget, the least recently used objects go whole, down to 90 % of it.
#[test]
fn eviction_drops_the_least_recently_used_objects() {
    let base = scratch("evict");
    let disk = Disk::new(DiskOptions {
        max_bytes: 1_000,
        ..DiskOptions::new(&base)
    });
    let objects: Vec<Arc<Mirror>> = (0..3)
        .map(|i| disk.object("s3://b", &format!("{i}"), 1_000, "E").unwrap())
        .collect();
    objects[0].write(0, &bytes(400, 1));
    objects[1].write(0, &bytes(400, 2));
    assert!(objects[0].read(&(0..10)).is_some(), "0 used after 1");
    objects[2].write(0, &bytes(400, 3));
    assert!(
        objects[1].has(&(0..1)) == Some(false),
        "the least recently used"
    );
    assert!(objects[0].has(&(0..400)) == Some(true) && objects[2].has(&(0..400)) == Some(true));
    assert_eq!(disk.stats().bytes, 800);
    drop(objects);
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

/// An object kept that is evicted has no name any more when the lock on the objects kept is released,
/// and still has its bytes: they are freed after it. One used since it was picked stays.
#[test]
fn an_evicted_file_is_freed_after_the_lock() {
    let base = scratch("evict-kept");
    let disk = Disk::new(DiskOptions::new(&base));
    let object = disk.object("s3://b", "0", 1_000, "E").unwrap();
    object.write(0, &bytes(400, 1));
    while disk.unwritten.load(Ordering::Relaxed) > 0 {
        std::thread::sleep(Duration::from_millis(1));
    }
    let path = object.path.clone();
    drop(object);
    let key = object_key("s3://b", "0", 1_000, "E");
    let used = until_kept(&disk, &key);
    assert!(disk.remove_kept(&key, used + 1).is_none());
    assert!(path.exists());
    let file = disk.remove_kept(&key, used).unwrap();
    assert!(!path.exists());
    assert_eq!(file.metadata().unwrap().len(), 1_000);
    assert_eq!(disk.stats().bytes, 0);
    assert!(disk.remove_kept(&key, used).is_none());
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

/// When the object `key`, whose last reader is gone, was last used.
fn until_kept(disk: &Disk, key: &str) -> u64 {
    loop {
        // the writer may hold the object a little longer
        if let Some(kept) = lock(&disk.kept).get(key) {
            return kept.used;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A disk that gets full before the budget: the least recently used objects make room, and
/// the cache keeps to what the disk holds from then on.
#[test]
fn a_full_disk_lowers_the_budget() {
    let base = scratch("full");
    let disk = Disk::new(DiskOptions::new(&base));
    let objects: Vec<Arc<Mirror>> = (0..3)
        .map(|i| disk.object("s3://b", &format!("{i}"), 1_000, "E").unwrap())
        .collect();
    let written = || {
        while disk.unwritten.load(Ordering::Relaxed) > 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        // the writer is done with the failure too
        drop(lock(&disk.writing));
    };
    objects[0].write(0, &bytes(400, 1));
    objects[1].write(0, &bytes(400, 2));
    written();
    disk.faults.disk_full.store(true, Ordering::Relaxed);
    objects[2].write(0, &bytes(400, 3));
    written();
    assert!(objects[2].has(&(0..1)) == Some(false), "not kept");
    assert!(
        objects[0].has(&(0..1)) == Some(false),
        "the least recently used made room"
    );
    assert!(objects[1].has(&(0..400)) == Some(true));
    disk.faults.disk_full.store(false, Ordering::Relaxed);
    objects[2].write(0, &bytes(400, 3));
    assert_eq!(disk.stats().bytes, 800);
    objects[0].write(0, &bytes(100, 1));
    assert!(disk.stats().bytes <= 800, "past what the disk held");
    written();
    // a while later the cache may use the whole budget again, and less if the disk is still full
    for is_full in [false, true] {
        *lock(&disk.full_until) = Some(Instant::now());
        for (object, v) in objects.iter().zip(1..) {
            disk.faults.disk_full.store(is_full, Ordering::Relaxed);
            object.write(0, &bytes(400 + 100 * usize::from(is_full), v));
            written();
        }
        let held = disk.stats().bytes;
        assert_eq!(held == 1_200, !is_full, "{held}");
        assert_eq!(lock(&disk.full_until).is_some(), is_full);
    }
    drop(objects);
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

/// A tier whose lock file is removed while it lives does nothing more to the directory: the
/// tier that takes it reads the bytes of its objects, never the holes of a file the first
/// one emptied.
#[cfg(unix)]
#[test]
fn a_tier_that_lost_its_directory_leaves_it_alone() {
    let base = scratch("lost");
    let opts = || DiskOptions {
        keep: true,
        max_bytes: 100,
        ..DiskOptions::new(&base)
    };
    let first = Disk::with_faults(opts(), |f| f.no_flusher.store(true, Ordering::Relaxed));
    let m = first.object("s3://b", "a", 1_000, "E").unwrap();
    m.write(0, &bytes(100, 5));
    while first.unwritten.load(Ordering::Relaxed) > 0 {
        std::thread::sleep(Duration::from_millis(1));
    }
    m.flush(Duration::ZERO);
    std::fs::remove_file(private_dir(&base).unwrap().join(".lock")).unwrap();
    let second = Disk::new(opts());
    let theirs = second.object("s3://b", "a", 1_000, "E").unwrap();
    assert_eq!(theirs.read(&(0..100)).unwrap(), vec![5; 100]);
    // over 90 % of its budget: the first would empty the file both have open
    first.evict();
    assert_eq!(theirs.read(&(0..100)).unwrap(), vec![5; 100], "holes");
    assert!(first.object("s3://b", "b", 1_000, "E").is_none(), "off");
    m.write(100, &bytes(100, 6));
    assert!(m.has(&(100..200)) == Some(false), "kept nothing more");
    // and the first trusts nothing the second may have emptied
    theirs.clear();
    assert_eq!(m.read(&(0..100)), None, "holes");
    let got = m.read_nowait(&[0..50, 50..100]);
    assert!(got.iter().all(|g| matches!(g, Ok(None))), "holes");
    drop((m, theirs));
    drop(first);
    drop(second);
    std::fs::remove_dir_all(&base).unwrap();
}

/// A lock file removed, moved away or replaced ends the reads of the tier that held it, one
/// on its way too: its bytes, read before the check, are not given.
#[cfg(unix)]
#[rstest]
#[case::removed("removed", |lock: &Path| std::fs::remove_file(lock).unwrap())]
#[case::moved("moved", |lock: &Path| std::fs::rename(lock, lock.with_file_name("x")).unwrap())]
#[case::replaced("replaced", |lock: &Path| {
    let new = lock.with_file_name("new");
    File::create(&new).unwrap();
    std::fs::rename(new, lock).unwrap();
})]
fn reads_end_with_the_lock_file(
    #[case] name: &str,
    #[case] take: fn(&Path),
    #[values(false, true)] nowait: bool,
) {
    let base = scratch(&format!("lock-{name}-{nowait}"));
    let disk = Disk::new(DiskOptions::new(&base));
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    m.write(0, &bytes(100, 5));
    while disk.unwritten.load(Ordering::Relaxed) > 0 {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(m.read(&(0..100)).unwrap(), vec![5; 100]);
    // past the clock tick of the last change of the lock file
    std::thread::sleep(Duration::from_millis(50));
    let lock_file = private_dir(&base).unwrap().join(".lock");
    *lock(&disk.faults.before_file_read) = Some(Box::new(move |_| take(&lock_file)));
    if nowait {
        let got = m.read_nowait(&[0..50, 50..100]);
        assert!(!got.iter().any(|g| matches!(g, Ok(Some(_)))), "given");
    } else {
        assert_eq!(m.read(&(0..100)), None, "given");
    }
    assert_eq!(m.read(&(0..100)), None, "given later");
    assert_eq!(disk.stats().hits, 1, "the read before");
    drop(m);
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

/// Without `keep`, the cache's own files of a directory go when the tier starts; other files
/// stay. With `keep`, an object's bytes come back after a restart.
#[test]
fn a_new_tier_empties_or_keeps_the_directory() {
    let base = scratch("start");
    let dir = private_dir(&base).unwrap();
    let own = dir.join("0123456789abcdef0123456789abcdef");
    std::fs::write(&own, "old").unwrap();
    std::fs::write(dir.join("notes.txt"), "mine").unwrap();
    let disk = Disk::new(DiskOptions::new(&base));
    assert!(!own.exists());
    assert!(dir.join("notes.txt").exists());
    drop(disk);

    let opts = || DiskOptions {
        keep: true,
        ..DiskOptions::new(&base)
    };
    let disk = Disk::with_faults(opts(), |f| f.no_flusher.store(true, Ordering::Relaxed));
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    m.write(0, &bytes(100, 5));
    while disk.unwritten.load(Ordering::Relaxed) > 0 {
        std::thread::sleep(Duration::from_millis(1));
    }
    *lock(&m.record.as_ref().unwrap().written) = Instant::now().checked_sub(FLUSH).unwrap();
    m.flush(FLUSH);
    drop(m);
    drop(disk);
    let disk = Disk::new(opts());
    assert_eq!(disk.stats().bytes, 100);
    let m = disk.object("s3://b", "a", 1_000, "E").unwrap();
    assert_eq!(m.read(&(0..100)).unwrap(), vec![5; 100]);
    assert!(
        disk.object("s3://b", "a", 1_000, "F")
            .unwrap()
            .read(&(0..1))
            .is_none()
    );
    drop(m);
    drop(disk);
    std::fs::remove_dir_all(&base).unwrap();
}

/// A directory is one tier's: a second tier on it is off, and its retry thread ends when it
/// is dropped. A directory that cannot be made leaves the tier off.
#[test]
fn a_directory_is_one_tiers() {
    let base = scratch("lock");
    let first = Disk::new(DiskOptions::new(&base));
    assert!(first.object("s3://b", "a", 10, "E").is_some());
    let second = Disk::new(DiskOptions::new(&base));
    assert!(second.object("s3://b", "a", 10, "E").is_none());
    assert_eq!(lock(&second.threads).len(), 1, "the retry thread");
    let t = Instant::now();
    drop(second);
    assert!(t.elapsed() < LOCK_RETRY / 10, "the retry thread stopped");
    drop(first);
    let file = base.join("a-file");
    std::fs::write(&file, "x").unwrap();
    let off = Disk::new(DiskOptions::new(&file));
    assert!(off.object("s3://b", "a", 10, "E").is_none());
    assert_eq!(off.stats(), DiskStats::default());
    std::fs::remove_dir_all(&base).unwrap();
}

/// Every thread of a tier ends with it: its drop returns once its disk writer,
/// its flush thread (`keep`) and its lock retry thread have ended, however long they take.
#[test]
fn the_threads_of_a_tier_end_with_it() {
    let base = scratch("threads");
    let opts = DiskOptions {
        keep: true,
        ..DiskOptions::new(&base)
    };
    let slow = |f: &Faults| *lock(&f.exit_delay) = Duration::from_millis(300);
    let first = Disk::with_faults(opts.clone(), slow);
    assert!(first.object("s3://b", "a", 10, "E").is_some(), "on");
    // the directory is the first's: the second is off, retrying the lock
    let second = Disk::with_faults(opts, slow);
    assert_eq!(
        lock(&first.threads).len(),
        2,
        "the writer and the flush thread"
    );
    assert_eq!(lock(&second.threads).len(), 1, "the retry thread");
    let ended = |d: &Disk| Arc::clone(&d.faults.ended);
    let (first_ended, second_ended) = (ended(&first), ended(&second));
    drop(second);
    assert_eq!(
        second_ended.load(Ordering::SeqCst),
        1,
        "the retry thread ended"
    );
    drop(first);
    assert_eq!(
        first_ended.load(Ordering::SeqCst),
        2,
        "the writer and flusher ended"
    );
    std::fs::remove_dir_all(&base).unwrap();
}

/// A tier on a directory another holds never waits for it (the first URL open of an engine
/// may run on an application's async task): it starts off at once, and
/// on as soon as the lock is free, within the background tries of the first 3 seconds.
#[test]
fn a_busy_directory_is_not_waited_for() {
    let base = scratch("busy");
    let first = Disk::new(DiskOptions::new(&base));
    let t = Instant::now();
    let second = Disk::new(DiskOptions::new(&base));
    assert!(t.elapsed() < LOCK_WAIT / 10, "waited {:?}", t.elapsed());
    assert!(second.object("s3://b", "a", 10, "E").is_none());
    drop(first);
    let deadline = Instant::now() + LOCK_WAIT;
    while second.object("s3://b", "a", 10, "E").is_none() {
        assert!(Instant::now() < deadline, "not on once the lock was free");
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(second);
    std::fs::remove_dir_all(&base).unwrap();
}
