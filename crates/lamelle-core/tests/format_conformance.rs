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
//! The quick run takes a sample of the damages; `LAMELLE_CONFORMANCE=full`
//! (`make conformance-full`) a far larger one, and a run under AddressSanitizer, where a slide
//! takes some twenty times longer, a smaller one: still every file, and every kind of damage on
//! every driver.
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

/// The small sample of AddressSanitizer.
fn few() -> bool {
    cfg!(lamelle_asan) && !full()
}

/// One of the `cases` (kind, damage) of each kind in `kinds`; `turn` moves the choice, so that
/// two files are not damaged at the same place.
fn one_of_each<T>(
    cases: Vec<(usize, T)>,
    kinds: impl Iterator<Item = usize>,
    turn: usize,
) -> Vec<(usize, T)> {
    let mut by_kind: BTreeMap<usize, Vec<T>> = BTreeMap::new();
    for (kind, case) in cases {
        by_kind.entry(kind).or_default().push(case);
    }
    let mut out = Vec::new();
    for (n, kind) in kinds.enumerate() {
        if let Some(mut of) = by_kind.remove(&kind) {
            // steps of a third or so: the first cases are at the start of the file, the last at
            // its end
            let at = (turn + n) * (of.len() / 3 + 1) % of.len();
            out.push((kind, of.swap_remove(at)));
        }
    }
    out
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
    // one in `share` of the first bytes, others in the next file
    let (first, share, spread) = match (full(), few()) {
        (true, _) => (2048, 1, 512),
        (_, true) => (96, 12, 4),
        _ => (96, 1, 24),
    };
    let mut turn = 0;
    for seed in seeds() {
        for (at, (name, bytes)) in seed.files.iter().enumerate() {
            let step = (bytes.len() / spread).max(1);
            turn += 1;
            let cuts = |n: &usize| {
                (*n < first && (n + turn).is_multiple_of(share)) || n.is_multiple_of(step)
            };
            for len in (0..bytes.len()).filter(cuts) {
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

/// The kinds of numbers: a value in a byte order.
const NUMBERS: usize = 2 * VALUES.len();

/// The numbers written in a file: of 2, 4 and 8 bytes, in both byte orders, a sample of the values
/// at each offset. Each is its kind, its offset and its bytes.
fn numbers(bytes: &[u8]) -> Vec<(usize, (usize, Vec<u8>))> {
    // one value in `share` at each offset, another set at the next one
    let (step, most, share) = if full() { (1, 1500, 3) } else { (7, 220, 12) };
    // structures are at the two ends of these small files, pixels in the middle
    let ends = |o: &usize| *o < most || *o + most > bytes.len();
    let mut out = Vec::new();
    for (n, o) in (0..bytes.len()).step_by(step).filter(ends).enumerate() {
        for (k, v) in VALUES.into_iter().enumerate() {
            if !(n + k).is_multiple_of(share) {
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
                if bytes.get(o..o + width).is_some_and(|b| *b != raw[..]) {
                    out.push((2 * k + usize::from(big), (o, raw)));
                }
            }
        }
    }
    out
}

/// Every number of a file set to the values at its limits, see [`numbers`].
#[test]
fn numbers_at_their_limits() {
    let _one = alone();
    let (mut found, mut worst, engine) = (Found::default(), Worst::default(), engine());
    let seeds = seeds();
    let holds_all = |bytes: &[u8]| {
        let cases = numbers(bytes);
        (0..NUMBERS).all(|kind| cases.iter().any(|c| c.0 == kind))
    };
    // files of each driver that hold every kind, and how many of them had their turn
    let mut whole: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for seed in &seeds {
        whole.entry(seed.target).or_default().0 +=
            seed.files.iter().filter(|(_, b)| holds_all(b)).count();
    }
    for seed in &seeds {
        for (at, (name, bytes)) in seed.files.iter().enumerate() {
            let mut cases = numbers(bytes);
            if few() {
                let (files, turn) = whole.get_mut(seed.target).unwrap();
                cases = if holds_all(bytes) {
                    // these files share the kinds out, one each at least
                    let share = NUMBERS.div_ceil(*files);
                    let mine = (*turn * share..(*turn + 1) * share).map(|kind| kind % NUMBERS);
                    *turn += 1;
                    one_of_each(cases, mine, *turn)
                } else {
                    cases.into_iter().take(1).collect()
                };
            }
            for (kind, (o, raw)) in cases {
                let v = VALUES[kind / 2];
                let big = kind % 2 == 1;
                let end = o + raw.len();
                let what = format!("{name} at {o}: {v:#x} in {} bytes, big {big}", raw.len());
                let mut b = bytes.clone();
                b[o..end].copy_from_slice(&raw);
                for f in survives(&engine, seed, &with(seed, at, b), &what, &mut worst) {
                    found.add(seed, f);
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
    let mut turn = 0;
    for seed in seeds() {
        for (at, (name, bytes)) in seed.files.iter().enumerate() {
            let runs = digits(bytes);
            let step = if full() { 1 } else { runs.len() / 30 + 1 };
            let is_text = std::str::from_utf8(bytes).is_ok();
            let mut cases = Vec::new();
            for r in runs.into_iter().step_by(step) {
                let n = r.len();
                let mut values: Vec<Vec<u8>> = vec![vec![b'9'; n], vec![b'0'; n]];
                // a run of one digit has no room for a sign in place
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
                let kinds = (0..2).chain((n > 1).then_some(2)).chain(3..);
                cases.extend(kinds.zip(values).map(|(kind, v)| (kind, (r.clone(), v))));
            }
            if few() {
                cases = one_of_each(cases, 0..9, turn);
                turn += 1;
            }
            for (_, (r, v)) in cases {
                let mut b = bytes.clone();
                let what = format!("{name} at {}: {}", r.start, String::from_utf8_lossy(&v));
                b.splice(r, v);
                for f in survives(&engine, &seed, &with(&seed, at, b), &what, &mut worst) {
                    found.add(&seed, f);
                }
            }
        }
    }
    worst.print();
    found.done();
}

/// Bytes changed anywhere, a few at a time, and files cut: the same damages on every run.
#[test]
fn damaged_anywhere() {
    let _one = alone();
    let (mut found, mut worst, engine) = (Found::default(), Worst::default(), engine());
    let cases = match (full(), few()) {
        (true, _) => 5000,
        (_, true) => 8,
        _ => 100,
    };
    // xorshift64*
    let mut state = 0x5eed_u64;
    let mut below = |n: usize| {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        (state.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 32) as usize % n.max(1)
    };
    for seed in seeds() {
        for case in 0..cases {
            let at = below(seed.files.len());
            let mut b = seed.files[at].1.clone();
            if below(8) == 0 {
                b.truncate(below(b.len()));
            }
            // the structures of a file are mostly in its first bytes
            let most = if below(2) == 0 { 4096 } else { usize::MAX };
            for _ in 0..below(8) {
                let i = below(b.len().min(most));
                let value = [0, 0xff, below(256) as u8, below(256) as u8][below(4)];
                if let Some(v) = b.get_mut(i) {
                    *v = value;
                }
            }
            let what = format!("damage {case}");
            for f in survives(&engine, &seed, &with(&seed, at, b), &what, &mut worst) {
                found.add(&seed, f);
            }
        }
    }
    worst.print();
    found.done();
}

/// What goes wrong at one request of an open.
#[derive(Clone, Copy, Debug)]
enum Fault {
    /// This request, an open, a listing or a read, has no answer in time.
    Timeout,
    /// This read of the slide's main file and every later one is refused, as after credentials
    /// that expire. A file beside it that is refused is left out by design.
    Denied,
    /// This read answers one byte less than asked.
    Short,
}

/// A store in memory whose request number `at` goes wrong; its files hold nothing at hand.
struct Faulty {
    inner: Arc<dyn Dir>,
    /// The path the slide is opened by.
    main: &'static str,
    requests: Arc<Requests>,
}

struct FaultyBlob {
    inner: Arc<dyn Blob>,
    main: bool,
    requests: Arc<Requests>,
}

struct Requests {
    made: AtomicUsize,
    /// `usize::MAX` once the slide is open: its reads all answer.
    at: AtomicUsize,
    fault: Fault,
}

impl Requests {
    /// Counts an open or a listing.
    fn name(&self) -> Result<()> {
        match self.fault {
            Fault::Timeout if self.made.fetch_add(1, Relaxed) == self.at.load(Relaxed) => {
                Err(StorageError::of(StorageClass::Timeout, "s3://b/k").into())
            }
            _ => Ok(()),
        }
    }

    /// Counts a read, of the slide's main file or of another; whether its answer is short.
    fn read(&self, main: bool) -> Result<bool> {
        let n = self.made.fetch_add(1, Relaxed);
        let at = self.at.load(Relaxed);
        let class = match self.fault {
            Fault::Timeout if n == at => StorageClass::Timeout,
            Fault::Denied if main && n >= at => StorageClass::Denied,
            Fault::Short => return Ok(n == at),
            _ => return Ok(false),
        };
        Err(StorageError::of(class, "s3://b/k").into())
    }
}

impl Blob for FaultyBlob {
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
            let short = self.requests.read(self.main)?;
            let mut got = self.inner.get(ranges, why).await?;
            if let Some(last) = got.last_mut().filter(|_| short) {
                last.truncate(last.len().saturating_sub(1));
            }
            Ok(got)
        })
    }
}

impl Dir for Faulty {
    fn open<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<Arc<dyn Blob>>> {
        Box::pin(async move {
            self.requests.name()?;
            Ok(Arc::new(FaultyBlob {
                inner: self.inner.open(path).await?,
                main: path == self.main,
                requests: Arc::clone(&self.requests),
            }) as Arc<dyn Blob>)
        })
    }
    fn list<'a>(&'a self, path: &'a str, max: usize) -> BoxFut<'a, Result<Vec<Entry>>> {
        Box::pin(async move {
            self.requests.name()?;
            self.inner.list(path, max).await
        })
    }
    fn is_dir<'a>(&'a self, path: &'a str) -> BoxFut<'a, Result<bool>> {
        self.inner.is_dir(path)
    }
}

/// Each request of the open goes wrong in turn: the open fails as the storage did, or the slide is
/// the whole one. A slide that lacks a level, an image or a property would say nothing of it. A
/// short answer may also be taken for a damaged file.
#[test]
fn a_failing_storage_fails_the_open() {
    let _one = alone();
    let mut found = Found::default();
    let mut counts = BTreeMap::new();
    for seed in seeds() {
        let engine = engine();
        let open_with = |fault, at| {
            let requests = Arc::new(Requests {
                made: AtomicUsize::new(0),
                at: AtomicUsize::new(at),
                fault,
            });
            let dir = Faulty {
                inner: memory(&seed.files),
                main: seed.path,
                requests: Arc::clone(&requests),
            };
            let slide = open(&engine, seed.target, Arc::new(dir));
            let made = requests.made.load(Relaxed);
            requests.at.store(usize::MAX, Relaxed);
            (slide.map(|s| describe(&s)), made)
        };
        let (Ok(whole), requests) = open_with(Fault::Timeout, usize::MAX) else {
            continue;
        };
        counts.insert(format!("{} ({})", seed.target, seed.name), requests);
        for fault in [Fault::Timeout, Fault::Denied, Fault::Short] {
            for at in 0..requests {
                let wrong = match open_with(fault, at).0 {
                    Ok(got) if got == whole => continue,
                    Ok(got) => {
                        let lost = whole.lines().find(|l| !got.contains(l));
                        let lost: String = lost.unwrap_or("something").chars().take(200).collect();
                        format!("opens without {lost}")
                    }
                    Err(e) => match (fault, e.kind()) {
                        (Fault::Timeout, ErrorKind::Retryable)
                        | (Fault::Denied, ErrorKind::Caller)
                        | (Fault::Short, ErrorKind::Retryable | ErrorKind::BadInput) => continue,
                        (_, kind) => format!("{kind:?}: {e}"),
                    },
                };
                found.add(&seed, format!("{fault:?} at {at} of {requests}: {wrong}"));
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
