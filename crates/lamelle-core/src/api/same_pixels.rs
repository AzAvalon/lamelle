//! Every way to read a slide gives the same pixels: from files with and without the memory map,
//! from memory, from a store with and without a disk cache, blocking and async, into the
//! caller's memory, from several threads, with caches too small to keep anything.
//!
//! The slides are the synthetic corpus and one fuzz seed of every driver, so a new driver is
//! covered from the day it has a seed. The questions (windows, levels, reductions, Deep Zoom
//! tiles) are drawn from a seed printed with every run: `LAMELLE_TEST_SEED=<seed>` asks the
//! same ones again, or others. The reference is the plainest read: one thread, no cache, whole
//! chunks, on the calling thread. It is itself checked against the whole level.
//!
//! One engine serves all the slides of a way, so a cache key two slides share shows here too.

use std::{path::Path, sync::Arc, thread};

use lamelle_testkit::{corpus::synthetic, slides::TempDir};
use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as ObjPath};
use rstest::rstest;

use crate::{
    ByteSize,
    api::{Engine, EngineBuilder, Location, ReadRequest, Slide},
    core::{
        error::{ErrorKind, Result},
        exec::{OutLayout, Sink},
        geom::Region,
        io::MemDir,
        pixel::PixelFormat,
        task::block_on,
        test_rng::Rng,
        tuning::{DecodeOn, RegionDecode, Tuning},
    },
    deepzoom::{DeepZoom, DeepZoomOptions},
    formats::fuzz_driver,
    fuzzing::{driver_targets, files},
    local::LocalOptions,
    store::{DiskCache, StoreOptions},
};

/// The questions of a run that does not name its seed.
const SEED: u64 = 0x5eed_2026;
/// Windows asked of each slide, and tiles of each of its Deep Zoom pyramids.
const WINDOWS: usize = 14;
const TILES: usize = 4;
/// The longest side of a window.
const SIDE: u64 = 300;

/// A slide of the test: the path to open and the files.
struct Subject {
    name: String,
    open: String,
    files: Vec<(String, Vec<u8>)>,
}

/// The slides of the corpus that open, and for each fuzz target the first seed that its own driver
/// opens: another driver may read the same file (the generic TIFF one reads most of them).
fn subjects() -> Vec<Subject> {
    let mut out: Vec<Subject> = synthetic()
        .into_iter()
        .map(|s| Subject {
            name: s.name.into(),
            open: s.open,
            files: s.files,
        })
        .filter(|s| opened_by(s).is_some())
        .collect();
    let seeds = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds");
    for (target, _, _) in driver_targets() {
        let driver = fuzz_driver(target).unwrap().0.info().name;
        let mut paths: Vec<_> = std::fs::read_dir(seeds.join(target))
            .unwrap()
            .map(|f| f.unwrap().path())
            .collect();
        paths.sort();
        let seed = paths.into_iter().find_map(|p| {
            let (open, files) = files(target, &std::fs::read(p).unwrap())?;
            let subject = Subject {
                name: format!("seed-of-{target}"),
                open: open.into(),
                files: files.into_iter().map(|(n, b)| (n.into(), b)).collect(),
            };
            (opened_by(&subject) == Some(driver)).then_some(subject)
        });
        out.push(seed.unwrap_or_else(|| panic!("the driver {driver} opens no seed of {target}")));
    }
    out
}

/// The name of the driver that opens `s`, when one does.
fn opened_by(s: &Subject) -> Option<&'static str> {
    let slide = plain().open(in_memory(s)).ok()?;
    Some(slide.state().desc.identity.driver)
}

fn in_memory(s: &Subject) -> Location {
    let mut dir = MemDir::new();
    for (name, bytes) in &s.files {
        dir = dir.with(name, bytes.clone()).unwrap();
    }
    Location::Dir(Arc::new(dir), s.open.clone())
}

/// The engine of the reference.
fn plain() -> Engine {
    Engine::builder()
        .threads(1)
        .tile_cache(0)
        .deepzoom_cache(0)
        .tuning(Tuning {
            fan_out: false,
            decode_on: DecodeOn::Caller,
            region_decode: RegionDecode::Off,
            recycle: false,
            ..Tuning::default()
        })
        .build()
        .unwrap()
}

/// One question to a slide.
#[derive(Clone, Debug)]
enum Ask {
    Window(ReadRequest),
    /// A tile (level, column, row) of the pyramid with these options.
    Tile(DeepZoomOptions, usize, u64, u64),
    Associated(String),
    Icc,
    Regions(usize),
}

/// What a slide answers: bytes, or the kind of its error.
#[derive(Debug, PartialEq)]
enum Answer {
    Pixels(u32, u32, Vec<u8>),
    Icc(Option<Vec<u8>>),
    Regions(Vec<Region>),
    Refused(ErrorKind),
}

/// The pyramids asked for: native levels, and composed levels with overlap over reduced
/// decodes.
fn pyramids() -> [DeepZoomOptions; 2] {
    [
        DeepZoomOptions::default()
            .with_tile_size(100)
            .with_overlap(0),
        DeepZoomOptions::default()
            .with_tile_size(62)
            .with_overlap(1)
            .with_reduced_decode(true)
            .with_composed_levels(true),
    ]
}

/// The questions asked of `s`.
fn asks(s: &Slide, rng: &mut Rng) -> Vec<Ask> {
    let mut out = vec![Ask::Icc];
    out.extend((0..s.levels().len()).map(Ask::Regions));
    out.extend(
        s.associated()
            .iter()
            .map(|a| Ask::Associated(a.name.clone())),
    );
    let side = |v: u64| i64::try_from(v).unwrap();
    for _ in 0..WINDOWS {
        let level = usize::try_from(rng.below(s.levels().len() as u64)).unwrap();
        let (l, base) = (&s.levels()[level], &s.levels()[0]);
        let w = u32::try_from(1 + rng.below((l.width + l.width / 4 + 8).min(SIDE))).unwrap();
        let h = u32::try_from(1 + rng.below((l.height + l.height / 4 + 8).min(SIDE))).unwrap();
        let request = if rng.below(4) == 0 {
            let x = rng.range_i64(-i64::from(w), side(base.width) + 4);
            let y = rng.range_i64(-i64::from(h), side(base.height) + 4);
            ReadRequest::at_level0(level, x, y, w, h)
        } else {
            let x = rng.range_i64(-i64::from(w), side(l.width) + 4);
            let y = rng.range_i64(-i64::from(h), side(l.height) + 4);
            ReadRequest::at_level(level, x, y, w, h)
        };
        let format = rng.pick(&[PixelFormat::Rgb8, PixelFormat::Rgba8, PixelFormat::Bgra8]);
        let reduce = rng.pick(&[0, 0, 0, 1, 2, 3]);
        out.push(Ask::Window(request.with_format(format).with_reduce(reduce)));
    }
    for options in pyramids() {
        let pyramid = DeepZoom::new(s, options).unwrap();
        for _ in 0..TILES {
            let level = usize::try_from(rng.below(pyramid.level_count() as u64)).unwrap();
            let (cols, rows) = pyramid.level_tiles()[level];
            out.push(Ask::Tile(options, level, rng.below(cols), rng.below(rows)));
        }
    }
    out
}

/// The calls a way reads with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Calls {
    Blocking,
    Async,
    /// `read_into`, into rows longer than the window.
    Into,
    IntoAsync,
}

/// The caller's memory: rows with [`Rows::PAD`] bytes between them, which a read must not touch.
struct Rows {
    request: ReadRequest,
    data: Vec<u8>,
}

impl Rows {
    const PAD: usize = 5;
    const MARK: u8 = 0xa5;

    fn new(request: ReadRequest) -> Rows {
        let mut rows = Rows {
            request,
            data: Vec::new(),
        };
        let len = rows.layout().stride * request.size().1 as usize;
        rows.data = vec![Rows::MARK; len];
        rows
    }

    /// The window's bytes, once the bytes between the rows were checked.
    fn pixels(self) -> Vec<u8> {
        let row = self.layout().stride - Rows::PAD;
        let mut out = Vec::new();
        for r in self.data.chunks(row + Rows::PAD) {
            out.extend_from_slice(&r[..row]);
            assert_eq!(r[row..], [Rows::MARK; Rows::PAD], "bytes between two rows");
        }
        out
    }
}

impl Sink for Rows {
    fn layout(&self) -> OutLayout {
        let ((w, h), format) = (self.request.size(), self.request.pixel_format());
        let stride = w as usize * format.bytes_per_pixel() + Rows::PAD;
        OutLayout::new(format, w, h, stride)
    }

    fn rows(&mut self, y: u32, n: u32) -> &mut [u8] {
        let stride = self.layout().stride;
        &mut self.data[y as usize * stride..(y + n) as usize * stride]
    }
}

fn answer(s: &Slide, ask: &Ask, calls: Calls) -> Answer {
    let waits = matches!(calls, Calls::Async | Calls::IntoAsync);
    let got = match ask {
        Ask::Window(r) if matches!(calls, Calls::Into | Calls::IntoAsync) => {
            let mut rows = Rows::new(*r);
            let done = if waits {
                block_on(s.read_into_async(*r, &mut rows))
            } else {
                s.read_into(*r, &mut rows)
            };
            let (w, h) = r.size();
            done.map(|()| Answer::Pixels(w, h, rows.pixels()))
        }
        Ask::Window(r) if waits => block_on(s.read_async(*r)).map(pixels),
        Ask::Window(r) => s.read(*r).map(pixels),
        Ask::Tile(options, level, col, row) => DeepZoom::new(s, *options).and_then(|pyramid| {
            if waits {
                block_on(pyramid.tile_async(*level, *col, *row)).map(pixels)
            } else {
                pyramid.tile(*level, *col, *row).map(pixels)
            }
        }),
        Ask::Associated(name) if waits => block_on(s.read_associated_async(name)).map(pixels),
        Ask::Associated(name) => s.read_associated(name).map(pixels),
        Ask::Icc if waits => block_on(s.icc_profile_async()).map(icc),
        Ask::Icc => s.icc_profile().map(icc),
        Ask::Regions(level) if waits => block_on(s.data_regions_async(*level)).map(Answer::Regions),
        Ask::Regions(level) => s.data_regions(*level).map(Answer::Regions),
    };
    got.unwrap_or_else(|e| Answer::Refused(e.kind()))
}

fn pixels(i: crate::Image) -> Answer {
    Answer::Pixels(i.width(), i.height(), i.into_bytes())
}

fn icc(p: Option<crate::Bytes>) -> Answer {
    Answer::Icc(p.map(|b| b.to_vec()))
}

/// Where a way finds the slides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Files,
    /// Files read with `pread`.
    Unmapped,
    Memory,
    Store,
    /// A store with a disk cache: every slide twice, the second time on a new engine that finds
    /// on disk a part of the bytes the first one fetched, and asks the store for the rest.
    Disk,
}

/// What the engine of a way changes from the default one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Setting {
    Default,
    /// Caches that keep next to nothing, bands of one chunk row.
    Small,
    /// Every read that paints a part of a chunk decodes that part only, where the codec can.
    Parts,
}

fn engine(setting: Setting, store: StoreOptions, place: Place) -> Engine {
    let builder: EngineBuilder = Engine::builder()
        .threads(2)
        .local(LocalOptions::default().mmap(place != Place::Unmapped));
    let builder = match setting {
        Setting::Default => builder.store(store),
        Setting::Small => builder
            .tile_cache(20 << 10)
            .metadata_cache(1 << 10)
            .deepzoom_cache(10 << 10)
            .tuning(Tuning {
                band_bytes: 1,
                ..Tuning::default()
            })
            .store(
                store
                    .block_cache_bytes(ByteSize::kib(16))
                    .max_block_bytes(ByteSize::kib(4))
                    .readahead(ByteSize::ZERO),
            ),
        Setting::Parts => builder.store(store).tuning(Tuning {
            region_decode: RegionDecode::Always,
            ..Tuning::default()
        }),
    };
    builder.build().unwrap()
}

/// The answers of `s` to `asks`, `threads` threads at once, each in an order of its own,
/// against `want`.
fn check(s: &Slide, asks: &[Ask], want: &[Answer], calls: Calls, threads: u64, what: &str) {
    let one = |thread: u64| {
        let mut rng = Rng::new(thread + 1);
        let mut order: Vec<usize> = (0..asks.len()).collect();
        for i in (1..order.len()).rev() {
            order.swap(i, usize::try_from(rng.below(i as u64 + 1)).unwrap());
        }
        for i in order {
            let got = answer(s, &asks[i], calls);
            assert!(
                got == want[i],
                "{what}: {:?} answers {}, the reference {}",
                asks[i],
                shown(&got),
                shown(&want[i])
            );
        }
    };
    if threads == 1 {
        return one(0);
    }
    thread::scope(|scope| {
        for t in 0..threads {
            scope.spawn(move || one(t));
        }
    });
}

/// An answer without its pixels.
fn shown(a: &Answer) -> String {
    match a {
        Answer::Pixels(w, h, data) => {
            let hash = lamelle_testkit::slides::hash(data);
            format!("{w} x {h} pixels {hash:016x}")
        }
        a => format!("{a:?}"),
    }
}

/// The reference's window is the part of the whole level it names, and the background outside.
/// False when there is nothing to compare: another answer than a window of pixels, or a level
/// that is refused as a whole (a damaged tile elsewhere, more pixels than one read may hold).
fn crop(s: &Slide, r: ReadRequest, got: &Answer) -> bool {
    let (Some((x, y)), 0, Answer::Pixels(w, _, data)) = (r.location(), r.reduce(), got) else {
        return false;
    };
    let l = &s.levels()[r.level()];
    let (Ok(lw), Ok(lh)) = (u32::try_from(l.width), u32::try_from(l.height)) else {
        return false;
    };
    let format = r.pixel_format();
    let whole = ReadRequest::at_level(r.level(), 0, 0, lw, lh).with_format(format);
    let far = ReadRequest::at_level(r.level(), -9, -9, 1, 1).with_format(format);
    let (Ok(whole), Ok(far)) = (s.read(whole), s.read(far)) else {
        return false;
    };
    let bpp = format.bytes_per_pixel();
    for (i, p) in data.chunks(bpp).enumerate() {
        let i = i64::try_from(i).unwrap();
        let (px, py) = (x + i % i64::from(*w), y + i / i64::from(*w));
        let inside = (0..i64::from(lw)).contains(&px) && (0..i64::from(lh)).contains(&py);
        let want = if inside {
            let at = usize::try_from(py * i64::from(lw) + px).unwrap() * bpp;
            &whole.as_bytes()[at..at + bpp]
        } else {
            far.as_bytes()
        };
        assert_eq!(p, want, "{r:?}: pixel ({px}, {py}) of the level");
    }
    true
}

/// The seed of this run.
fn seed() -> u64 {
    std::env::var("LAMELLE_TEST_SEED").map_or(SEED, |s| s.parse().expect("LAMELLE_TEST_SEED"))
}

/// The reference's slide and its answers: (questions, answers).
fn reference(engine: &Engine, s: &Subject, rng: &mut Rng) -> (Slide, Vec<Ask>, Vec<Answer>) {
    let slide = engine.open(in_memory(s)).unwrap();
    let asks = asks(&slide, rng);
    let want = asks
        .iter()
        .map(|a| answer(&slide, a, Calls::Blocking))
        .collect();
    (slide, asks, want)
}

/// The reference windows are parts of whole levels, and most questions have an answer. One question
/// in five is a window that can be compared: the others are reduced, placed from level 0, or of a
/// level that is refused as a whole.
#[test]
fn the_reference_reads_parts_of_whole_levels() {
    println!("LAMELLE_TEST_SEED={}", seed());
    let mut rng = Rng::new(seed());
    let engine = plain();
    let (mut asked, mut answered, mut cropped) = (0, 0, 0);
    for s in subjects() {
        let (slide, asks, want) = reference(&engine, &s, &mut rng);
        for (ask, got) in asks.iter().zip(&want) {
            asked += 1;
            answered += usize::from(!matches!(got, Answer::Refused(_)));
            if let Ask::Window(r) = ask {
                cropped += usize::from(crop(&slide, *r, got));
            }
        }
    }
    println!("{asked} questions, {answered} answered, {cropped} compared to the level");
    assert!(answered * 2 > asked, "{answered} of {asked} answered");
    assert!(
        cropped * 8 > asked,
        "{cropped} of {asked} compared to the level"
    );
}

/// Every way to read answers every question as the reference does.
#[rstest]
#[case::files(Place::Files, Setting::Default, Calls::Blocking, 1)]
#[case::files_async(Place::Files, Setting::Default, Calls::Async, 1)]
#[case::files_unmapped(Place::Unmapped, Setting::Default, Calls::IntoAsync, 1)]
#[case::files_small_caches(Place::Files, Setting::Small, Calls::Into, 1)]
#[case::files_parts(Place::Files, Setting::Parts, Calls::Blocking, 1)]
#[case::files_threads(Place::Files, Setting::Default, Calls::Blocking, 4)]
#[case::unmapped_threads_small_caches(Place::Unmapped, Setting::Small, Calls::Async, 4)]
#[case::memory_threads(Place::Memory, Setting::Default, Calls::Into, 4)]
#[case::store(Place::Store, Setting::Default, Calls::Blocking, 1)]
#[case::store_async_parts(Place::Store, Setting::Parts, Calls::Async, 1)]
#[case::store_threads_small_caches(Place::Store, Setting::Small, Calls::IntoAsync, 4)]
#[case::disk(Place::Disk, Setting::Default, Calls::Blocking, 1)]
#[case::disk_threads_small_caches(Place::Disk, Setting::Small, Calls::Async, 4)]
fn every_way_reads_the_same(
    #[case] place: Place,
    #[case] setting: Setting,
    #[case] calls: Calls,
    #[case] threads: u64,
) {
    println!("LAMELLE_TEST_SEED={}", seed());
    let mut rng = Rng::new(seed());
    let dir = TempDir::new("same-pixels");
    let objects: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let plain = plain();
    let answers: Vec<_> = subjects()
        .into_iter()
        .map(|s| {
            let (slide, asks, want) = reference(&plain, &s, &mut rng);
            save(&s, &dir, &objects);
            (s, slide, asks, want)
        })
        .collect();
    let store = match place {
        Place::Disk => StoreOptions::default()
            .disk_cache(Some(DiskCache::new(dir.0.join("disk-cache")).keep(true))),
        _ => StoreOptions::default(),
    };
    let passes: &[&str] = if place == Place::Disk {
        &["cold", "warm"]
    } else {
        &["the only"]
    };
    for pass in passes {
        let engine = engine(setting, store.clone(), place);
        if matches!(place, Place::Store | Place::Disk) {
            engine
                .remotes()
                .with_client("mem://same", Arc::clone(&objects))
                .unwrap();
        }
        for (s, reference, asks, want) in &answers {
            let what = format!("{} ({pass} pass)", s.name);
            let slide = open(&engine, location(s, &dir, place), calls)
                .unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(slide.levels(), reference.levels(), "{what}");
            assert_eq!(slide.properties(), reference.properties(), "{what}");
            assert_eq!(slide.associated(), reference.associated(), "{what}");
            check(&slide, asks, want, calls, threads, &what);
        }
        if *pass == "warm" {
            let stats = engine.stats().store.unwrap();
            assert!(stats.disk_hits > 0, "nothing was read from the disk cache");
        }
    }
}

/// Windows in a line of a scan, and its lines at most.
const COLUMNS: i64 = 16;
const LINES: i64 = 4;

/// The windows of a scan over `level` of `s`, line by line, by rows or by columns. None on a level
/// too small for windows that differ.
fn windows(s: &Slide, level: usize, reduce: u8, columns: bool) -> Vec<ReadRequest> {
    let l = &s.levels()[level];
    let (long, short) = if columns {
        (l.height, l.width)
    } else {
        (l.width, l.height)
    };
    let step = i64::try_from(long >> reduce).unwrap() / COLUMNS;
    if step == 0 {
        return Vec::new();
    }
    let lines = i64::try_from(short >> reduce).unwrap() / step;
    let side = u32::try_from(step).unwrap();
    let window = move |line: i64, at: i64| {
        let (x, y) = if columns { (line, at) } else { (at, line) };
        ReadRequest::at_level(level, x * step, y * step, side, side).with_reduce(reduce)
    };
    (0..lines.min(LINES))
        .flat_map(|line| (0..COLUMNS).map(move |at| window(line, at)))
        .collect()
}

/// The windows of a scan have the pixels of the reference when they were prepared before their reads.
#[rstest]
#[case::files(Place::Files)]
#[case::files_unmapped(Place::Unmapped)]
#[case::store(Place::Store)]
#[case::disk(Place::Disk)]
fn a_scan_prepared_ahead_reads_the_same(
    #[case] place: Place,
    #[values(false, true)] columns: bool,
) {
    let dir = TempDir::new("same-scans");
    let objects: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let plain = plain();
    let store = match place {
        Place::Disk => {
            StoreOptions::default().disk_cache(Some(DiskCache::new(dir.0.join("disk-cache"))))
        }
        _ => StoreOptions::default(),
    };
    let engine = engine(Setting::Default, store, place);
    engine
        .remotes()
        .with_client("mem://same", Arc::clone(&objects))
        .unwrap();
    let (mut scans, mut prepared) = (0, 0);
    for s in subjects() {
        save(&s, &dir, &objects);
        let reference = plain.open(in_memory(&s)).unwrap();
        let levels = 0..reference.levels().len();
        for (level, reduce) in levels.flat_map(|level| [(level, 0), (level, 1)]) {
            // opened for each scan: nothing of it is decoded yet
            let slide = engine.open(location(&s, &dir, place)).unwrap();
            let (mut pixels, mut ready) = (false, false);
            for window in windows(&slide, level, reduce, columns) {
                let ask = Ask::Window(window);
                let want = answer(&reference, &ask, Calls::Blocking);
                ready |= slide.state().ahead.has_ready();
                slide.state().ahead.lose();
                let got = answer(&slide, &ask, Calls::Blocking);
                assert!(got == want, "{}: {window:?}", s.name);
                pixels |= matches!(got, Answer::Pixels(..));
            }
            scans += usize::from(pixels);
            prepared += usize::from(ready);
        }
    }
    println!("{prepared} of {scans} scans were prepared ahead");
    // half of the scans by rows, one in five by columns: fewer on a machine with much else to do
    assert!(prepared * 10 >= scans, "{prepared} of {scans}");
}

/// Puts the files of `s` in `dir` and in `objects`.
fn save(s: &Subject, dir: &TempDir, objects: &Arc<dyn ObjectStore>) {
    for (name, bytes) in &s.files {
        let path = dir.0.join(&s.name).join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
        let key = ObjPath::from(format!("{}/{name}", s.name));
        block_on(objects.put(&key, bytes.clone().into())).unwrap();
    }
}

/// Where `place` finds `s`, once saved.
fn location(s: &Subject, dir: &TempDir, place: Place) -> Location {
    match place {
        Place::Files | Place::Unmapped => dir.0.join(&s.name).join(&s.open).into(),
        Place::Memory => in_memory(s),
        Place::Store | Place::Disk => format!("mem://same/{}/{}", s.name, s.open).into(),
    }
}

fn open(engine: &Engine, location: Location, calls: Calls) -> Result<Slide> {
    match calls {
        Calls::Async | Calls::IntoAsync => block_on(engine.open_async(location)),
        Calls::Blocking | Calls::Into => engine.open(location),
    }
}
