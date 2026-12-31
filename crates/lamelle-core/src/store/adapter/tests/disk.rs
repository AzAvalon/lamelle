//! The disk cache (`StoreOptions::disk_cache`): it reads back what it was given, keeps to its
//! own files, serves the next process on the directory (`keep`); and when things go wrong
//! (failed and mis-ranged requests, eviction under concurrent reads, a directory it cannot use,
//! links planted in it, another process sharing it, the leftovers of a process that died) a read
//! gets the object's exact pixels or a clean error, and later reads are not damaged.
//!
//! Every engine here fetches only the bytes its reads ask for: the
//! whole-object prefetch of the disk tier is off (`engine_over_unprefetched`). The tests of what
//! a second or a next process sees run those processes, as children of the test: this test
//! binary again, running [`child_process`] alone (ignored unless asked for), told what to do by
//! environment variables.
#![cfg(unix)]

use std::{
    ffi::OsStr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

use lamelle_testkit::slides::{hash, pixel, private_dir, tiff_bytes};
use rstest::rstest;

use crate::{
    ByteSize,
    api::{Engine, Image, Slide},
    core::error::{Error, Result},
    store::{
        DiskCache,
        adapter::faulty::{Fault, Faulty, counted, engine_over, engine_over_unprefetched},
    },
};

/// The slide of the tests: 2000 x 1500, 64 px tiles, 9 MB.
const W: u32 = 2000;
const H: u32 = 1500;

/// A scratch directory of the test's own, emptied, removed when dropped.
pub(super) struct Scratch(pub(super) PathBuf);

impl Scratch {
    pub(super) fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("lamelle-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A store holding the slide (2000 x 1500) at each of `names`.
fn store_with(names: &[&str]) -> Arc<Faulty> {
    let store = Faulty::new();
    for n in names {
        store.put(n, tiff_bytes(W, H, 64));
    }
    store
}

/// An engine reading `store` at `mem://b/...` through the disk cache `cache`, fetching only the
/// bytes its reads ask for (no whole-object prefetch, no hedges: the tests count requests and
/// arm faults).
fn engine_with(store: &Arc<Faulty>, cache: DiskCache) -> Engine {
    engine_over_unprefetched("b", Arc::clone(store), counted().disk_cache(Some(cache)))
}

fn open(engine: &Engine, name: &str) -> Slide {
    engine.open(format!("mem://b/{name}").as_str()).unwrap()
}

fn read(s: &Slide, x: i64, y: i64, w: u32, h: u32) -> Result<Image> {
    s.read(crate::ReadRequest::at_level(0, x, y, w, h))
}

/// Every pixel of a region read at (`x`, `y`) of level 0 is the slide's.
fn assert_exact(img: &Image, x: i64, y: i64, what: &str) {
    let w = i64::from(img.width());
    for j in 0..i64::from(img.height()) {
        for i in 0..w {
            let at = usize::try_from((j * w + i) * 3).unwrap();
            assert_eq!(
                img.as_bytes()[at..at + 3],
                pixel(x + i, y + j),
                "{what}: pixel ({}, {})",
                x + i,
                y + j
            );
        }
    }
}

/// Whether `e` is the store's error.
fn is_storage(e: &Error) -> bool {
    match e {
        Error::Storage(_) => true,
        Error::Shared(e) => is_storage(e),
        _ => false,
    }
}

/// The engine's disk counters: hits, their bytes, bytes on disk, bytes skipped (all 0 before
/// its store is made).
fn disk_stats(engine: &Engine) -> [u64; 4] {
    engine.stats().store.map_or([0; 4], |s| {
        [
            s.disk_hits,
            s.disk_hit_bytes,
            s.disk_bytes,
            s.disk_skipped_bytes,
        ]
    })
}

/// Waits until the engine's store and disk tier are quiet: no request sent and no disk byte
/// read or written for 100 ms (the background prefetches done).
fn wait_quiet(engine: &Engine) {
    let now = || {
        (
            engine
                .stats()
                .store
                .map(|s| (s.requests, s.bytes_requested)),
            disk_stats(engine),
        )
    };
    wait_for(Duration::from_secs(60), "the store quiet", || {
        let before = now();
        std::thread::sleep(Duration::from_millis(100));
        before == now()
    });
}

/// The requests the engine's store sent so far.
fn requests(engine: &Engine) -> u64 {
    engine.stats().store.map_or(0, |s| s.requests)
}

/// The cache's own files (32 hex digits, `.spans`) in its directory.
fn cache_files(cache: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(private_dir(cache))
        .map(|d| {
            d.filter_map(|e| e.ok()?.file_name().into_string().ok())
                .filter(|n| n.len() >= 32 && n[..32].bytes().all(|b| b.is_ascii_hexdigit()))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// The disk writer hands bytes to the disk behind the reads: lets it catch up.
fn settle() {
    std::thread::sleep(Duration::from_millis(400));
}

/// A request that fails while bytes are claimed (overlapping reads wait for the claimer): the
/// reads that wait for it fail cleanly, none waits forever, and once the store answers every read gets its exact
/// pixels, from the store then from disk.
#[rstest]
#[timeout(Duration::from_secs(120))]
fn failed_fetches_release_their_claims(#[values(1, 0)] times: usize) {
    let t = Scratch::new(&format!("dc-claims-{times}"));
    let store = store_with(&["claims/slide.tif"]);
    let engine = engine_with(&store, DiskCache::new(t.0.join("cache")));
    let s = open(&engine, "claims/slide.tif");
    engine.clear();
    match times {
        0 => store.sticky(Some(Fault::Fail)),
        n => store.arm(Fault::Fail, n),
    }
    let regions: Vec<(i64, i64)> = (0..8).map(|i| ((i % 4) * 250, (i / 4) * 300)).collect();
    let read_all = |s: &Slide| -> Vec<Result<Image>> {
        std::thread::scope(|scope| {
            let hs: Vec<_> = regions
                .iter()
                .map(|&(x, y)| {
                    let s = s.clone();
                    scope.spawn(move || read(&s, x, y, 400, 400))
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        })
    };
    let got = read_all(&s);
    store.disarm();
    let failed = got.iter().filter(|r| r.is_err()).count();
    if times == 0 {
        assert_eq!(failed, got.len(), "every request fails");
    }
    for (&(x, y), r) in regions.iter().zip(&got) {
        match r {
            Ok(img) => assert_exact(img, x, y, "read through the fault"),
            Err(e) => assert!(is_storage(e), "{e}"),
        }
    }
    for pass in ["store", "disk"] {
        for (&(x, y), r) in regions.iter().zip(read_all(&s)) {
            assert_exact(&r.unwrap(), x, y, pass);
        }
        settle();
        engine.clear();
    }
}

/// An answer for another range than the one asked, once: once the store answers right, a read
/// from a clean slate (memory caches dropped, the disk cache kept) gets its exact pixels, and
/// so does the whole slide (the shifted answer may be of a request the read sent ahead).
#[rstest]
#[timeout(Duration::from_secs(120))]
fn a_misranged_answer_does_not_stay_on_disk() {
    let t = Scratch::new("dc-shift");
    let store = store_with(&["shift/slide.tif"]);
    let engine = engine_with(&store, DiskCache::new(t.0.join("cache")));
    let s = open(&engine, "shift/slide.tif");
    let (x, y) = (600, 700);
    // the tile table first: the answer shifted below is of tile bytes only
    read(&s, x, y, 1, 1).unwrap();
    engine.clear();
    store.arm(Fault::Shift(3), 1);
    let sent = store.gets();
    let _ = read(&s, x, y, 300, 300);
    store.disarm();
    // the read sent a request: the shifted answer was one of its
    assert!(
        store.gets() > sent,
        "the region was on disk before the fault"
    );
    settle();
    engine.clear();
    let img = read(&s, x, y, 300, 300).unwrap();
    assert_exact(&img, x, y, "read from a clean slate");
    let all = read(&s, 0, 0, W, H).unwrap();
    assert_exact(&all, 0, 0, "the whole slide from a clean slate");
}

/// A budget of a few blocks under reads of several objects from several threads: objects are
/// evicted while others read them, every read gets its exact pixels, and the bytes kept end up
/// within the budget.
#[rstest]
#[timeout(Duration::from_secs(300))]
fn eviction_under_concurrent_reads_keeps_pixels_exact() {
    let t = Scratch::new("dc-evict");
    // one object (9.4 MB) fits, two do not: objects are evicted, and the one being read stays
    // on disk long enough to be hit (a budget under one object evicts it as it is fetched)
    const BUDGET: u64 = 12 << 20;
    let names = ["e0.tif", "e1.tif", "e2.tif", "e3.tif"];
    let store = store_with(&names);
    let engine = engine_with(
        &store,
        DiskCache::new(t.0.join("cache")).max_bytes(ByteSize::bytes(BUDGET)),
    );
    let slides: Vec<Slide> = names.iter().map(|n| open(&engine, n)).collect();
    std::thread::scope(|scope| {
        for t in 0..8usize {
            let (slides, engine) = (slides.clone(), engine.clone());
            scope.spawn(move || {
                for k in 0..24usize {
                    let s = &slides[(t + k) % slides.len()];
                    let (x, y) = (
                        i64::try_from((t * 211 + k * 97) % 1700).unwrap(),
                        i64::try_from((t * 157 + k * 131) % 1200).unwrap(),
                    );
                    let img = read(s, x, y, 300, 300).unwrap();
                    assert_exact(&img, x, y, &format!("thread {t} read {k}"));
                    if k % 6 == 5 {
                        engine.clear();
                    }
                }
            });
        }
    });
    settle();
    let [hits, _, on_disk, _] = disk_stats(&engine);
    assert!(hits > 0, "{:?}", engine.stats().store);
    assert!(
        on_disk <= BUDGET,
        "{on_disk} bytes on disk, budget {BUDGET}"
    );
}

/// What makes the cache's directory unusable: its base a file, its private directory a link or
/// open to others. The cache is off (nothing written there, no hit), the reads exact.
#[rstest]
#[case::base_is_a_file("file")]
#[case::private_dir_is_a_link("link")]
#[case::private_dir_open_to_others("open")]
#[timeout(Duration::from_secs(60))]
fn an_unusable_cache_dir_turns_the_cache_off(#[case] how: &str) {
    let t = Scratch::new(&format!("dc-unusable-{how}"));
    let dir = t.0.as_path();
    let cache = dir.join("cache");
    match how {
        "file" => std::fs::write(&cache, b"not a directory").unwrap(),
        "link" => {
            std::fs::create_dir_all(&cache).unwrap();
            std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
            std::os::unix::fs::symlink(dir.join("elsewhere"), private_dir(&cache)).unwrap();
        }
        _ => {
            std::fs::create_dir_all(private_dir(&cache)).unwrap();
            let open = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(private_dir(&cache), open).unwrap();
        }
    }
    let store = store_with(&["u.tif"]);
    let engine = engine_with(&store, DiskCache::new(&cache));
    for _ in 0..2 {
        engine.clear();
        let s = open(&engine, "u.tif");
        assert_exact(&read(&s, 900, 800, 200, 200).unwrap(), 900, 800, how);
    }
    settle();
    assert_eq!(disk_stats(&engine), [0; 4]);
    // what made it unusable is left as it was, nothing written through it
    match how {
        "file" => assert_eq!(std::fs::read(&cache).unwrap(), b"not a directory"),
        "link" => assert_eq!(std::fs::read_dir(dir.join("elsewhere")).unwrap().count(), 0),
        _ => assert_eq!(std::fs::read_dir(private_dir(&cache)).unwrap().count(), 0),
    }
}

/// A link planted where an object's file goes (by name) is not followed: the file it points to
/// is left as it was, the object is read uncached, its pixels exact.
#[rstest]
#[timeout(Duration::from_secs(60))]
fn a_link_at_an_objects_file_is_not_followed() {
    let t = Scratch::new("dc-link");
    let dir = t.0.as_path();
    let cache = dir.join("cache");
    let store = store_with(&["l.tif"]);
    let engine = engine_with(&store, DiskCache::new(&cache));
    // its file's name, from a first open
    {
        let s = open(&engine, "l.tif");
        read(&s, 0, 0, 10, 10).unwrap();
    }
    settle();
    engine.clear();
    let files = cache_files(&cache);
    assert_eq!(files.len(), 1, "{files:?}");
    let file = private_dir(&cache).join(&files[0]);
    let victim = dir.join("victim");
    std::fs::write(&victim, b"not the cache's").unwrap();
    std::fs::remove_file(&file).unwrap();
    std::os::unix::fs::symlink(&victim, &file).unwrap();
    let s = open(&engine, "l.tif");
    assert_exact(
        &read(&s, 1200, 900, 300, 200).unwrap(),
        1200,
        900,
        "uncached",
    );
    settle();
    assert_eq!(std::fs::read(&victim).unwrap(), b"not the cache's");
    assert!(std::fs::symlink_metadata(&file).unwrap().is_symlink());
}

/// Set in a child process (see [`child_process`]): what it runs, the test's directory, and the
/// ETag of its objects or the width of its slide.
const ROLE: &str = "LAMELLE_TEST_DISK_ROLE";
const DIR: &str = "LAMELLE_TEST_DISK_DIR";
const ARG: &str = "LAMELLE_TEST_DISK_ARG";

/// This test binary again, running [`child_process`] alone, its environment `env`.
fn child(role: &str, dir: &Path, arg: &str) -> Child {
    // the harness names a test by its path in the crate, without the crate's name
    let module = module_path!()
        .split_once("::")
        .map_or(module_path!(), |(_, m)| m);
    let name = format!("{module}::child_process");
    Command::new(std::env::current_exe().unwrap())
        .args([name.as_str(), "--exact", "--ignored", "--nocapture"])
        .env(ROLE, role)
        .env(DIR, dir)
        .env(ARG, OsStr::new(arg))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

/// Waits for a child; fails with its output unless it ran its test and passed. Its standard
/// output.
fn passed(c: Child) -> String {
    let out = c.wait_with_output().unwrap();
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    );
    assert!(
        out.status.success() && stdout.contains("1 passed"),
        "child:\n{stdout}\n{stderr}"
    );
    stdout
}

/// The line of a child's output after `prefix`.
fn printed<'a>(out: &'a str, prefix: &str) -> &'a str {
    out.lines()
        .find_map(|l| l.strip_prefix(prefix))
        .unwrap_or_else(|| panic!("no {prefix:?} in {out}"))
}

/// A child killed if the test fails before it is waited for (it would wait for files that
/// never come).
struct Running(Option<Child>);

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// Waits up to `limit` for `done`.
fn wait_for(limit: Duration, what: &str, done: impl Fn() -> bool) {
    let t = Instant::now();
    while !done() {
        assert!(t.elapsed() < limit, "waited {limit:?} for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The child processes of the tests here, ignored unless run by them: [`peer`],
/// [`kept_step`] or [`kept_engine`], as the environment says. Run alone, it does nothing.
#[test]
#[ignore = "a child process of the tests of this file, run by them"]
fn child_process() {
    let (Ok(role), Some(dir), Some(arg)) = (
        std::env::var(ROLE),
        std::env::var_os(DIR),
        std::env::var_os(ARG),
    ) else {
        return;
    };
    let (dir, arg) = (PathBuf::from(dir), arg.into_string().unwrap());
    match role.as_str() {
        "peer" => peer(&dir, arg == "keep"),
        "kept-step" => kept_step(&dir, &arg),
        "kept-engine" => kept_engine(&dir, arg.parse().unwrap()),
        _ => panic!("no child {role:?}"),
    }
}

/// Two processes of one user given the same cache directory (the workers of one server) read
/// the same object. The directory is one process's: the peer, whose cache started first, holds
/// its lock; this process runs with its cache off. Both read exact pixels, before and after the
/// other opened the object, and the peer's cache is not touched.
#[rstest]
#[timeout(Duration::from_secs(120))]
fn two_processes_share_a_cache_dir(#[values(false, true)] keep: bool) {
    let t = Scratch::new(&format!("dc-shared-{keep}"));
    let dir = t.0.as_path();
    let (ready, go, done, end) = (
        dir.join("ready"),
        dir.join("go"),
        dir.join("done"),
        dir.join("end"),
    );
    let (x, y) = (500, 400);
    let mut peer = Running(Some(child("peer", dir, if keep { "keep" } else { "" })));
    wait_for(Duration::from_secs(60), "the peer to start", || {
        ready.exists()
    });
    // this cache starts once the peer's holds the directory
    let store = store_with(&["shared.tif", "warm.tif"]);
    let engine = engine_with(&store, DiskCache::new(dir.join("cache")).keep(keep));
    let s = open(&engine, "shared.tif");
    assert_exact(&read(&s, x, y, 300, 300).unwrap(), x, y, "first read");
    settle();
    std::fs::write(&go, b"").unwrap();
    wait_for(Duration::from_secs(60), "the peer to read", || {
        done.exists()
    });
    engine.clear();
    let img = read(&s, x, y, 300, 300).unwrap();
    assert_exact(&img, x, y, "read again after the peer opened the object");
    // the lock held by the peer: this process ran without a disk cache
    assert_eq!(disk_stats(&engine), [0; 4]);
    // the peer ends (its lock goes with its process) and passed
    std::fs::write(&end, b"").unwrap();
    passed(peer.0.take().unwrap());
}

/// The peer of [`two_processes_share_a_cache_dir`], a child process: its cache started (its
/// directory locked) before the first process reads; it reads the same object once that one
/// has, from its own cache, and holds the directory until told to end.
fn peer(dir: &Path, keep: bool) {
    let store = store_with(&["shared.tif", "warm.tif"]);
    let engine = engine_with(&store, DiskCache::new(dir.join("cache")).keep(keep));
    let warm = open(&engine, "warm.tif");
    read(&warm, 0, 0, 10, 10).unwrap();
    std::fs::write(dir.join("ready"), b"").unwrap();
    wait_for(Duration::from_secs(60), "go", || dir.join("go").exists());
    let s = open(&engine, "shared.tif");
    for pass in ["fetched", "from disk"] {
        engine.clear();
        assert_exact(&read(&s, 1500, 1200, 64, 64).unwrap(), 1500, 1200, pass);
        settle();
    }
    let [hits, _, on_disk, _] = disk_stats(&engine);
    assert!(hits > 0 && on_disk > 0, "{:?}", engine.stats().store);
    std::fs::write(dir.join("done"), b"").unwrap();
    wait_for(Duration::from_secs(60), "end", || dir.join("end").exists());
}

/// With `DiskCache::keep`, the next process reads an object from disk (one request: its open),
/// whatever its ETag holds: the separators of the record's key, a line break (a plain ETag is
/// [`kept_cache_serves_a_new_process`]). Each step is a child process: the next one takes the
/// cache directory's lock once the one before has exited.
#[rstest]
#[case::etag_with_hashes("\"v#1#2\"")]
#[case::etag_like_a_key("\"1:s/1:p#100#1:e\"")]
#[case::etag_with_a_line_break("\"v\n1\r\\\"")]
#[timeout(Duration::from_secs(120))]
fn kept_objects_serve_the_next_process(#[case] etag: &str) {
    let t = Scratch::new(&format!("dc-keep-etag-{}", hash(etag.as_bytes())));
    let requests: Vec<u64> = (0..2)
        .map(|_| {
            let out = passed(child("kept-step", &t.0, etag));
            printed(&out, "REQUESTS ").parse().unwrap()
        })
        .collect();
    assert!(requests[0] > 1, "the first process fetches: {requests:?}");
    assert_eq!(
        requests[1], 1,
        "the second process reads from disk: {requests:?}"
    );
}

/// A step of [`kept_objects_serve_the_next_process`], a child process: the read, the requests
/// it sent printed, then a wait for its spans to be recorded.
fn kept_step(dir: &Path, etag: &str) {
    let store = store_with(&["k.tif"]);
    store.set_etag(Some(etag));
    let engine = engine_with(&store, DiskCache::new(dir.join("cache")).keep(true));
    let before = requests(&engine);
    let s = open(&engine, "k.tif");
    assert_exact(&read(&s, 300, 200, 400, 300).unwrap(), 300, 200, etag);
    println!("REQUESTS {}", requests(&engine) - before);
    // the spans are recorded at most every 2 s, checked every second
    std::thread::sleep(Duration::from_millis(3500));
}

/// The leftovers of a process that died, with `DiskCache::keep`: a record being written, an
/// object file without its record, a record without its object file, a record whose object has
/// another size or which lists a span past its end. They are removed when the cache starts
/// (their bytes cannot be trusted); files of other names are left alone; reads are exact.
#[rstest]
#[timeout(Duration::from_secs(60))]
fn leftovers_of_a_dead_process_are_removed() {
    let t = Scratch::new("dc-leftovers");
    let cache = t.0.join("cache");
    let own = private_dir(&cache);
    let names = [
        "00000000000000000000000000000001.spans.tmp",
        "00000000000000000000000000000002",
        "00000000000000000000000000000003.spans",
        "00000000000000000000000000000004",
        "00000000000000000000000000000004.spans",
        "00000000000000000000000000000005",
        "00000000000000000000000000000005.spans",
    ];
    std::fs::create_dir_all(&own).unwrap();
    std::fs::set_permissions(&own, std::fs::Permissions::from_mode(0o700)).unwrap();
    let record = |key: &str, spans: &str| format!("lamelle disk cache 1\n{key}\n{spans}");
    let files: [(&str, Vec<u8>); 7] = [
        (names[0], record("1:s/1:p#100#1:e", "0 10\n").into_bytes()),
        (names[1], vec![7; 100]),
        (names[2], record("1:s/1:p#100#1:e", "0 10\n").into_bytes()),
        // its key says 100 bytes, its file holds 50
        (names[3], vec![7; 50]),
        (names[4], record("1:s/1:q#100#1:e", "0 10\n").into_bytes()),
        // a span past the end of its 100 bytes
        (names[5], vec![7; 100]),
        (
            names[6],
            record("1:s/1:r#100#1:e", "0 10\n90 101\n").into_bytes(),
        ),
    ];
    for (n, b) in &files {
        std::fs::write(own.join(n), b).unwrap();
    }
    // not the cache's names: notes, and 16 hex digits (a cache file name has 32)
    let others = ["notes.txt", "0000000000000006", "0000000000000006.spans"];
    for n in others {
        std::fs::write(own.join(n), b"mine").unwrap();
    }
    let store = store_with(&["d.tif"]);
    let engine = engine_with(&store, DiskCache::new(&cache).keep(true));
    let s = open(&engine, "d.tif");
    assert_exact(&read(&s, 100, 100, 200, 200).unwrap(), 100, 100, "read");
    assert!(disk_stats(&engine)[2] > 0, "{:?}", engine.stats().store);
    // removed at the cache's start, the first open
    for n in names {
        assert!(!own.join(n).exists(), "{n} left");
    }
    for n in others {
        assert_eq!(std::fs::read(own.join(n)).unwrap(), b"mine", "{n}");
    }
}

/// A cache directory as an earlier process left it: open to all, the cache's own directory in
/// it holding a file of someone else, a hex name that is not the cache's (16 digits) and a stale
/// file of the cache.
fn used_cache_dir(t: &Scratch) -> PathBuf {
    let cache = t.0.join("cache");
    let own = private_dir(&cache);
    std::fs::create_dir_all(&own).unwrap();
    std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o777)).unwrap();
    std::fs::set_permissions(&own, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(own.join("keep-me.txt"), b"not the cache's").unwrap();
    std::fs::write(own.join("00000000000000ff"), b"not the cache's").unwrap();
    std::fs::write(own.join("000000000000000000000000000000ff"), b"stale").unwrap();
    cache
}

/// The cache keeps to a directory of its user's own inside the one given (left open to all),
/// removes its own stale files only, creates its files for their owner only, and a closed
/// object closes its file (a server opening thousands of objects kept one descriptor per
/// object), its bytes still serving the next open.
#[test]
fn the_cache_keeps_to_its_own_files_and_closes_them() {
    let t = Scratch::new("disk-cache-fds");
    let cache = used_cache_dir(&t);
    let dir = private_dir(&cache);
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let store = Faulty::new();
    for i in 0..32 {
        store.put(&format!("g{i}.tif"), tiff_bytes(700, 500, 64));
    }
    let engine = engine_with(&store, DiskCache::new(&cache));
    let read_object = |i: usize| {
        let s = open(&engine, &format!("g{i}.tif"));
        hash(read(&s, 100, 100, 300, 200).unwrap().as_bytes())
    };
    let want = read_object(0);
    assert_eq!(mode(&cache), 0o777, "the directory given is not changed");
    assert_eq!(mode(&dir), 0o700);
    let fds = || std::fs::read_dir("/proc/self/fd").unwrap().count();
    let before = fds();
    for i in 1..32 {
        assert_eq!(read_object(i), want);
    }
    // the disk writer may still hold the last objects for a moment
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        fds() <= before + 4,
        "{} descriptors, {before} before",
        fds()
    );
    for other in ["keep-me.txt", "00000000000000ff"] {
        assert_eq!(
            std::fs::read(dir.join(other)).unwrap(),
            b"not the cache's",
            "another file is left alone: {other}"
        );
    }
    assert!(
        !dir.join("000000000000000000000000000000ff").exists(),
        "a stale file of the cache goes"
    );
    for e in std::fs::read_dir(&dir).unwrap() {
        let e = e.unwrap();
        if e.file_name() != "keep-me.txt" && e.file_name() != "00000000000000ff" {
            let mode = e.metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o077, 0, "{:?} {mode:o}", e.file_name());
        }
    }
    // a closed object's bytes serve its next open from disk
    let hits = disk_stats(&engine)[0];
    engine.clear();
    assert_eq!(read_object(3), want);
    assert!(disk_stats(&engine)[0] > hits);
}

/// The disk cache reads back what it was given: bytes still with the disk writer, and bytes on
/// disk, give the same pixels.
#[test]
fn reads_come_back_from_the_disk_cache() {
    let t = Scratch::new("disk-cache-store");
    let cache = used_cache_dir(&t);
    let store = Faulty::new();
    store.put("grid.tif", tiff_bytes(4000, 3000, 64));
    let engine = engine_with(&store, DiskCache::new(&cache));
    let regions = [
        (0, 0, 512, 512),
        (1000, 700, 600, 400),
        (3000, 2200, 700, 500),
    ];
    let read_all = || {
        engine.clear();
        let s = open(&engine, "grid.tif");
        regions
            .iter()
            .map(|&(x, y, w, h)| hash(read(&s, x, y, w, h).unwrap().as_bytes()))
            .collect::<Vec<_>>()
    };
    let before = disk_stats(&engine)[0];
    let first = read_all();
    // at once: some bytes may still be with the disk writer
    let second = read_all();
    std::thread::sleep(Duration::from_millis(500));
    let third = read_all();
    assert_eq!(first, second);
    assert_eq!(first, third);
    assert!(disk_stats(&engine)[0] > before, "read from the cache");
}

/// A slide opened again once its blocks left memory, its first block still on disk: the open
/// asks only whether the object changed, and takes the block from disk. Replaced, its new bytes
/// are fetched and read.
#[test]
fn a_reopen_takes_the_first_block_from_disk() {
    let t = Scratch::new("dc-reopen-first");
    let store = store_with(&["slide.tif"]);
    let engine = engine_with(&store, DiskCache::new(t.0.join("cache")));
    drop(open(&engine, "slide.tif"));
    wait_quiet(&engine);
    engine.clear();
    let s = open(&engine, "slide.tif");
    assert_eq!((store.conditional(), store.not_modified()), (1, 1));
    assert_exact(&read(&s, 100, 100, 64, 64).unwrap(), 100, 100, "reopened");
    drop(s);
    wait_quiet(&engine);
    engine.clear();
    store.put("slide.tif", tiff_bytes(1900, H, 64));
    let s = open(&engine, "slide.tif");
    assert_eq!((store.conditional(), store.not_modified()), (2, 1));
    assert_eq!(s.levels()[0].width, 1900, "the object that replaced it");
    assert_exact(&read(&s, 100, 100, 64, 64).unwrap(), 100, 100, "replaced");
}

/// A step of [`kept_cache_serves_a_new_process`], a child process: opens the slide (`width` x
/// 1500, the last object put at its name) through a disk cache kept in `dir`, reads a region,
/// waits for the spans to be recorded; prints the pixels' hash and the requests sent.
fn kept_engine(dir: &Path, width: u32) {
    let store = Faulty::new();
    if width != W {
        // a replaced object: another size, another ETag
        store.put("grid.tif", tiff_bytes(W, H, 64));
    }
    store.put("grid.tif", tiff_bytes(width, H, 64));
    let engine = engine_with(&store, DiskCache::new(dir.join("cache")).keep(true));
    let before = requests(&engine);
    let slide = open(&engine, "grid.tif");
    let img = read(&slide, 100, 50, 600, 400).unwrap();
    let sent = requests(&engine) - before;
    // spans are recorded at most every 2 seconds, checked every second
    std::thread::sleep(Duration::from_millis(3500));
    println!("RESULT {} {sent}", hash(img.as_bytes()));
}

/// Runs a step of [`kept_cache_serves_a_new_process`] in a child process: (hash, requests).
fn kept_process(dir: &Path, width: u32) -> (u64, u64) {
    let out = passed(child("kept-engine", dir, &width.to_string()));
    let (h, r) = printed(&out, "RESULT ").split_once(' ').unwrap();
    (h.parse().unwrap(), r.parse().unwrap())
}

/// The disk cache kept across processes (`DiskCache::keep`): a new process reads the bytes an
/// earlier one fetched from local disk, without a request, and fetches a replaced object again.
/// Each step runs in a child process of this test.
#[test]
fn kept_cache_serves_a_new_process() {
    let t = Scratch::new("disk-cache-keep");

    let (h1, r1) = kept_process(&t.0, W);
    assert!(r1 > 1, "the first process fetches: {r1} requests");
    let (h2, r2) = kept_process(&t.0, W);
    assert_eq!(h2, h1, "the same pixels");
    // the open asks the store for the object's size and ETag; the rest comes from disk
    assert_eq!(r2, 1, "the second process reads from disk");

    // a replaced object (another size, another ETag) is fetched again
    let (h3, r3) = kept_process(&t.0, 1900);
    assert!(r3 > 1, "a replaced object is fetched: {r3} requests");
    assert_eq!(h3, h1, "the region holds the same pixels in the new object");
}

/// A reopen of an object the whole-object prefetch put on disk does not read it back: the
/// prefetch skips the chunks on disk (it read the whole object from disk at every open, a
/// warm pass of a small slide paid that in CPU). With readahead on or off, the reopen reads
/// its tables and its tile's block from disk (1.06 of 9.4 MB), under a quarter of the object.
#[rstest]
#[case::readahead_off(ByteSize::ZERO)]
#[case::readahead_on(ByteSize::mib(8))]
fn a_reopen_does_not_read_the_object_back(#[case] readahead: ByteSize) {
    let t = Scratch::new(&format!("dc-whole-reopen-{}", readahead.as_bytes()));
    let store = store_with(&["whole/slide.tif"]);
    let len = u64::try_from(tiff_bytes(W, H, 64).len()).unwrap();
    let opts = counted()
        .readahead(readahead)
        .disk_cache(Some(DiskCache::new(t.0.join("cache"))));
    let engine = engine_over("b", Arc::clone(&store), opts);
    let s = open(&engine, "whole/slide.tif");
    wait_for(Duration::from_secs(60), "the object on disk", || {
        disk_stats(&engine)[2] >= len
    });
    drop(s);
    engine.clear();
    wait_quiet(&engine);
    let [hits, hit_bytes, ..] = disk_stats(&engine);
    let s = open(&engine, "whole/slide.tif");
    let img = read(&s, 100, 100, 64, 64).unwrap();
    assert_exact(&img, 100, 100, "the reopened slide");
    // the reopen's prefetch done: what it would read back is counted
    wait_quiet(&engine);
    let [hits_now, hit_bytes_now, ..] = disk_stats(&engine);
    let back = hit_bytes_now - hit_bytes;
    assert!(
        back < len / 4,
        "{} disk hits, {back} bytes read back of {len}",
        hits_now - hits
    );
}

/// Reads spread over a slide, then the same reads once their blocks left memory: all their
/// bytes are on disk, so nothing is fetched but the open. Their reads from disk are not a scan
/// to run ahead of, however close to one another they are.
#[test]
fn reads_repeated_from_disk_fetch_nothing() {
    let t = Scratch::new("dc-repeated");
    let store = Faulty::new();
    store.put("slide.tif", tiff_bytes(8000, 4000, 64));
    let opts = counted()
        .readahead(ByteSize::mib(8))
        .disk_cache(Some(DiskCache::new(t.0.join("cache"))));
    let engine = engine_over_unprefetched("b", Arc::clone(&store), opts);
    let pass = || {
        let s = open(&engine, "slide.tif");
        let opened = requests(&engine);
        for i in 0..60i64 {
            let (x, y) = (i * 3797 % 7900, i * 1913 % 3900);
            assert_exact(&read(&s, x, y, 64, 64).unwrap(), x, y, "a repeated read");
        }
        wait_quiet(&engine);
        requests(&engine) - opened
    };
    assert!(pass() > 0, "the first pass fetches");
    engine.clear();
    assert_eq!(pass(), 0, "the second reads what is on disk");
}
