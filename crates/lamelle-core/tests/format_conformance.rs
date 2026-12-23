//! What every format driver must do, checked on every driver of the registry: the test walks
//! `fuzzing::driver_targets` and opens the seeds of each target (`fuzz/seeds/<target>/`), so a
//! driver is covered from the day it is registered, without a line here.
//!
//! * a seed opens with its driver, and with the whole registry as the same slide;
//! * a slide of files cut short, or with a number or a text changed, opens or is refused: no
//!   panic, no error of kind `Internal`, no more memory or time than a ceiling;
//! * a storage that fails during the open fails the open: no level or image goes missing;
//! * every pixel a level paints lies in its data regions.
//!
//! The quick run takes a sample of the damages; `LAMELLE_CONFORMANCE=full` takes all of them.
//! Each check collects what it finds over all the formats before it fails.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    collections::BTreeMap,
    ops::Range,
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use lamelle_core::{
    Access, Blob, BoxFut, Bytes, Dir, Engine, Entry, ErrorKind, Location, MemBlob, MemDir,
    PixelFormat, ReadRequest, Result, Slide, StorageClass, StorageError, Version,
    fuzzing::{driver_targets, engine, exercise, files, open},
};

struct Peak;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is forwarded to `System`, which upholds the contract; the counters only
// observe the sizes.
unsafe impl GlobalAlloc for Peak {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        // SAFETY: the caller upholds the contract of `alloc`, which `System` takes as it is.
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            let live = LIVE.fetch_add(l.size(), Relaxed) + l.size();
            PEAK.fetch_max(live, Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Relaxed);
        // SAFETY: `p` came from `alloc` or `realloc` with `l`, as `dealloc` requires.
        unsafe { System.dealloc(p, l) };
    }
}

#[global_allocator]
static ALLOC: Peak = Peak;

/// One check at a time: they share the heap counters when one process runs them all.
static ONE: Mutex<()> = Mutex::new(());

fn alone() -> MutexGuard<'static, ()> {
    ONE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Most heap one damaged slide may hold over what was live, on the engine of the fuzz targets:
/// its caches (40 MiB), four chunks of its `decode_pixels` in RGB for the read and its two
/// decode threads.
const MOST_HEAP: usize = 256 << 20;
/// Longest a damaged slide of at most 64 KiB may take to open and to read, in a debug build of
/// a busy machine.
const MOST_TIME: Duration = Duration::from_secs(10);

type Files = Vec<(String, Vec<u8>)>;

/// One seed of a target.
struct Seed {
    target: &'static str,
    path: &'static str,
    name: String,
    files: Files,
}

/// Every seed of every target, at least one each.
fn seeds() -> Vec<Seed> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds");
    let mut out = Vec::new();
    for (target, path, _) in driver_targets() {
        let dir = root.join(target);
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("{target} has no seed in {}: {e}", dir.display()))
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert!(!names.is_empty(), "{target} has no seed");
        for name in names {
            let data = std::fs::read(dir.join(&name)).unwrap();
            let (_, files) = files(target, &data).unwrap();
            out.push(Seed {
                target,
                path,
                name,
                files: files.into_iter().map(|(n, b)| (n.to_string(), b)).collect(),
            });
        }
    }
    out
}

fn memory(files: &Files) -> Arc<dyn Dir> {
    let mut dir = MemDir::new();
    for (name, bytes) in files {
        let blob: Arc<MemBlob> = Arc::new(MemBlob::new(bytes.clone()));
        dir.insert(name, blob).unwrap();
    }
    Arc::new(dir)
}

fn full() -> bool {
    std::env::var("LAMELLE_CONFORMANCE").is_ok_and(|v| v == "full")
}

/// What the checks found, by format.
#[derive(Default)]
struct Found(BTreeMap<String, Vec<String>>);

impl Found {
    fn add(&mut self, s: &Seed, what: String) {
        self.0
            .entry(format!("{} ({})", s.target, s.name))
            .or_default()
            .push(what);
    }

    fn done(self) {
        let mut text = String::new();
        for (format, found) in &self.0 {
            text += &format!("{format}: {} found\n", found.len());
            for f in found.iter().take(12) {
                text += &format!("    {f}\n");
            }
        }
        assert!(self.0.is_empty(), "\n{text}");
    }
}

/// The largest heap and the longest time of a format's damaged slides.
#[derive(Default)]
struct Worst(BTreeMap<&'static str, (usize, usize, Duration, String)>);

impl Worst {
    fn add(&mut self, target: &'static str, heap: usize, time: Duration, what: &str) {
        let w = self.0.entry(target).or_default();
        w.0 += 1;
        if heap > w.1 {
            w.1 = heap;
            w.3 = what.to_string();
        }
        w.2 = w.2.max(time);
    }

    fn print(&self) {
        for (t, (n, heap, time, what)) in &self.0 {
            println!(
                "{t}: {n} slides, at most {} KiB ({what}), {time:?}",
                heap >> 10
            );
        }
    }
}

/// Opens and reads `files` as `seed`'s format; what went wrong.
fn survives(
    engine: &Engine,
    seed: &Seed,
    files: &Files,
    what: &str,
    worst: &mut Worst,
) -> Vec<String> {
    let dir = memory(files);
    engine.clear();
    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    let start = Instant::now();
    let run = catch_unwind(AssertUnwindSafe(|| match open(engine, seed.target, dir) {
        Ok(slide) => exercise(&slide),
        Err(e) if e.kind() == ErrorKind::Internal => panic!("internal error: {e}"),
        Err(_) => {}
    }));
    let time = start.elapsed();
    let heap = PEAK.load(Relaxed).saturating_sub(before);
    worst.add(seed.target, heap, time, what);
    let mut found = Vec::new();
    if let Err(p) = run {
        let why = p
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| p.downcast_ref::<&str>().map(ToString::to_string))
            .unwrap_or_default();
        found.push(format!("{what}: panic: {why}"));
    }
    if heap > MOST_HEAP {
        found.push(format!("{what}: {} MiB of heap", heap >> 20));
    }
    if time > MOST_TIME {
        found.push(format!("{what}: {time:?}"));
    }
    found
}

/// `seed`'s files with file `at` replaced.
fn with(seed: &Seed, at: usize, bytes: Vec<u8>) -> Files {
    let mut files = seed.files.clone();
    files[at].1 = bytes;
    files
}

/// Levels, properties, associated images, profile and data regions, as text.
fn describe(s: &Slide) -> String {
    let mut out = format!("{:?}\n{:?}\n", s.info(), s.properties());
    for (i, l) in s.levels().iter().enumerate() {
        out += &format!("{l:?} {:?}\n", s.data_regions(i).map_err(|e| e.kind()));
    }
    for a in s.associated() {
        out += &format!("{} {}x{}\n", a.name, a.width, a.height);
    }
    out + &format!(
        "{:?}",
        s.icc_profile()
            .map(|p| p.map(|p| p.len()))
            .map_err(|e| e.kind())
    )
}

/// The pixels of level `i` from its corner (at most 512 a side), with alpha.
fn corner(s: &Slide, i: usize) -> Result<(u32, u32, Vec<u8>)> {
    let l = &s.levels()[i];
    let side = |n: u64| u32::try_from(n.min(512)).unwrap();
    let (w, h) = (side(l.width), side(l.height));
    let read = ReadRequest::at_level(i, 0, 0, w, h).with_format(PixelFormat::Rgba8);
    Ok((w, h, s.read(read)?.into_bytes()))
}

/// Each seed opens with its driver, and the registry gives it to the same driver; one seed of
/// each target at least has pixels to read.
#[test]
fn seeds_open_with_their_driver() {
    let _one = alone();
    let (mut found, engine) = (Found::default(), engine());
    let mut read: BTreeMap<&str, bool> = BTreeMap::new();
    for seed in seeds() {
        let alone = match open(&engine, seed.target, memory(&seed.files)) {
            Ok(s) => s,
            Err(e) => {
                found.add(&seed, format!("does not open: {e}"));
                continue;
            }
        };
        println!(
            "{} ({}): {} levels, {} associated images",
            seed.target,
            seed.name,
            alone.levels().len(),
            alone.associated().len()
        );
        *read.entry(seed.target).or_default() |= corner(&alone, 0).is_ok();
        match engine.open(Location::Dir(memory(&seed.files), seed.path.into())) {
            Ok(any) if describe(&any) == describe(&alone) => {}
            Ok(any) => found.add(&seed, format!("the registry opens it as {:?}", any.info())),
            Err(e) => found.add(&seed, format!("the registry refuses it: {e}")),
        }
    }
    let blind: Vec<&str> = read
        .iter()
        .filter(|(_, ok)| !**ok)
        .map(|(t, _)| *t)
        .collect();
    assert!(blind.is_empty(), "no seed of {blind:?} has pixels to read");
    found.done();
}

/// Every file cut short: at each of its first bytes, then at points spread over it.
#[test]
fn files_cut_short() {
    let _one = alone();
    let (mut found, mut worst, engine) = (Found::default(), Worst::default(), engine());
    let (first, spread) = if full() { (2048, 512) } else { (96, 24) };
    for seed in seeds() {
        for (at, (name, bytes)) in seed.files.iter().enumerate() {
            let step = (bytes.len() / spread).max(1);
            for len in (0..bytes.len()).filter(|&n| n < first || n % step == 0) {
                let cut = with(&seed, at, bytes[..len].to_vec());
                let what = format!("{name} cut at {len}");
                for f in survives(&engine, &seed, &cut, &what, &mut worst) {
                    found.add(&seed, f);
                }
            }
        }
    }
    worst.print();
    found.done();
}

/// Values at the limits of what a field holds.
const VALUES: [u64; 9] = [
    0,
    1,
    1 << 16,
    1 << 24,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_ffff,
    1 << 62,
    u64::MAX,
];

/// Every number of a file set to the values at its limits: 2, 4 and 8 bytes, in both byte orders,
/// at each offset (a sample of them in the quick run).
#[test]
fn numbers_at_their_limits() {
    let _one = alone();
    let (mut found, mut worst, engine) = (Found::default(), Worst::default(), engine());
    let (step, most) = if full() { (1, 1500) } else { (7, 220) };
    for seed in seeds() {
        for (at, (name, bytes)) in seed.files.iter().enumerate() {
            // structures are at the two ends of these small files, pixels in the middle
            let ends = |o: &usize| *o < most || *o + most > bytes.len();
            for (n, o) in (0..bytes.len()).step_by(step).filter(ends).enumerate() {
                for (k, v) in VALUES.into_iter().enumerate() {
                    if !full() && (n + k) % 3 != 0 {
                        continue;
                    }
                    let width = match v {
                        0..=0xffff => 2,
                        0x1_0000..=0xffff_ffff => 4,
                        _ => 8,
                    };
                    for big in [false, true] {
                        let raw = if big {
                            v.to_be_bytes()[8 - width..].to_vec()
                        } else {
                            v.to_le_bytes()[..width].to_vec()
                        };
                        let Some(old) = bytes.get(o..o + width).filter(|b| **b != raw[..]) else {
                            continue;
                        };
                        let mut b = bytes.clone();
                        debug_assert_eq!(old.len(), raw.len());
                        b[o..o + width].copy_from_slice(&raw);
                        let what = format!("{name} at {o}: {v:#x} in {width} bytes, big {big}");
                        for f in survives(&engine, &seed, &with(&seed, at, b), &what, &mut worst) {
                            found.add(&seed, f);
                        }
                    }
                }
            }
        }
    }
    worst.print();
    found.done();
}

/// The runs of digits of `b` among printable text.
fn digits(b: &[u8]) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if !b[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let text =
            |b: Option<&u8>| b.is_some_and(|b| b.is_ascii_graphic() || b" \r\n\t".contains(b));
        if start > 0 && text(b.get(start - 1)) && text(b.get(i)) {
            out.push(start..i);
        }
    }
    out
}

/// Every number written in text (XML, key files, descriptions) replaced: in place in a file of
/// binary data, by a value of any length in a file of text.
#[test]
fn texts_at_their_limits() {
    let _one = alone();
    let (mut found, mut worst, engine) = (Found::default(), Worst::default(), engine());
    for seed in seeds() {
        for (at, (name, bytes)) in seed.files.iter().enumerate() {
            let runs = digits(bytes);
            let step = if full() { 1 } else { runs.len() / 60 + 1 };
            let is_text = std::str::from_utf8(bytes).is_ok();
            for r in runs.into_iter().step_by(step) {
                let n = r.len();
                let mut values: Vec<Vec<u8>> = vec![vec![b'9'; n], vec![b'0'; n]];
                if n > 1 {
                    values.push(format!("{:>n$}", "-1").into_bytes());
                }
                if is_text {
                    let long = [
                        "4294967296",
                        "18446744073709551616",
                        "-9223372036854775808",
                        "1e309",
                        "NaN",
                        "",
                    ];
                    values.extend(long.map(|v| v.as_bytes().to_vec()));
                }
                for v in values {
                    let mut b = bytes.clone();
                    let what = format!("{name} at {}: {}", r.start, String::from_utf8_lossy(&v));
                    b.splice(r.clone(), v);
                    for f in survives(&engine, &seed, &with(&seed, at, b), &what, &mut worst) {
                        found.add(&seed, f);
                    }
                }
            }
        }
    }
    worst.print();
    found.done();
}

/// A store whose request number `fail` (opens, listings and reads) fails once.
struct Flaky {
    inner: Arc<dyn Dir>,
    made: Arc<AtomicUsize>,
    fail: usize,
}

struct FlakyBlob {
    inner: Arc<dyn Blob>,
    made: Arc<AtomicUsize>,
    fail: usize,
}

/// Counts a request; the failure of the one that must fail.
fn request(made: &AtomicUsize, fail: usize) -> Result<()> {
    if made.fetch_add(1, Relaxed) == fail {
        return Err(StorageError::of(StorageClass::Timeout, "s3://b/k").into());
    }
    Ok(())
}

impl Blob for FlakyBlob {
    fn len(&self) -> u64 {
        self.inner.len()
    }
    fn version(&self) -> Option<Version> {
        self.inner.version()
    }
    fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
        None
    }
    fn get<'a>(&'a self, ranges: &'a [Range<u64>], why: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            request(&self.made, self.fail)?;
            self.inner.get(ranges, why).await
        })
    }
}

impl Dir for Flaky {
    fn open<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<Arc<dyn Blob>>> {
        Box::pin(async move {
            request(&self.made, self.fail)?;
            Ok(Arc::new(FlakyBlob {
                inner: self.inner.open(path).await?,
                made: Arc::clone(&self.made),
                fail: self.fail,
            }) as Arc<dyn Blob>)
        })
    }
    fn list<'a>(&'a self, path: &'a str, max: usize) -> BoxFut<'a, Result<Vec<Entry>>> {
        Box::pin(async move {
            request(&self.made, self.fail)?;
            self.inner.list(path, max).await
        })
    }
    fn is_dir<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<bool>> {
        self.inner.is_dir(path)
    }
}

/// One request of the open fails, each in turn: the open fails as the storage did, or the slide
/// is the whole one. A slide that lacks a level, an image or a property would say nothing of it.
#[test]
fn a_failing_storage_fails_the_open() {
    let _one = alone();
    let mut found = Found::default();
    let mut counts = BTreeMap::new();
    for seed in seeds() {
        let flaky = |fail| {
            let made = Arc::new(AtomicUsize::new(0));
            let dir = Flaky {
                inner: memory(&seed.files),
                made: Arc::clone(&made),
                fail,
            };
            (Arc::new(dir) as Arc<dyn Dir>, made)
        };
        let engine = engine();
        let (dir, made) = flaky(usize::MAX);
        let Ok(whole) = open(&engine, seed.target, dir) else {
            continue;
        };
        let requests = made.load(Relaxed);
        counts.insert(format!("{} ({})", seed.target, seed.name), requests);
        let whole = describe(&whole);
        for fail in 0..requests {
            let (dir, _) = flaky(fail);
            match open(&engine, seed.target, dir) {
                Err(e) if e.kind() == ErrorKind::Retryable => {}
                Err(e) => found.add(
                    &seed,
                    format!("request {fail} of {requests}: {:?}: {e}", e.kind()),
                ),
                Ok(s) => {
                    let got = describe(&s);
                    if got != whole {
                        let lost = whole
                            .lines()
                            .find(|l| !got.contains(l))
                            .unwrap_or("something")
                            .chars()
                            .take(200)
                            .collect::<String>();
                        found.add(
                            &seed,
                            format!("request {fail} of {requests}: opens without {lost}"),
                        );
                    }
                }
            }
        }
    }
    println!("requests of an open: {counts:?}");
    found.done();
}

/// A pixel with data (alpha above 0) lies in one of the level's data regions.
#[test]
fn data_regions_hold_every_painted_pixel() {
    let _one = alone();
    let (mut found, engine) = (Found::default(), engine());
    for seed in seeds() {
        let Ok(s) = open(&engine, seed.target, memory(&seed.files)) else {
            continue;
        };
        for i in 0..s.levels().len() {
            let (Ok((w, h, px)), Ok(regions)) = (corner(&s, i), s.data_regions(i)) else {
                continue;
            };
            let inside = |x: i64, y: i64| {
                regions.iter().any(|r| {
                    let to = |at: i64, len: u64| at.saturating_add_unsigned(len);
                    (r.x..to(r.x, r.width)).contains(&x) && (r.y..to(r.y, r.height)).contains(&y)
                })
            };
            let outside = (0..h)
                .flat_map(|y| (0..w).map(move |x| (x, y)))
                .filter(|&(x, y)| px[(y as usize * w as usize + x as usize) * 4 + 3] != 0)
                .find(|&(x, y)| !inside(x.into(), y.into()));
            if let Some((x, y)) = outside {
                found.add(
                    &seed,
                    format!("level {i}: pixel {x},{y} outside {regions:?}"),
                );
            }
        }
    }
    found.done();
}
