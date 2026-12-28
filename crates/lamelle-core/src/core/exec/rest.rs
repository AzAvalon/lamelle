//! More executor tests. Each one fails if the read loop
//! skips a rule: paint order, missing chunks, one need per round, claims, a dropped producer,
//! one fetch per blob, derived inputs, bands, and a shared error.

use std::{
    collections::BTreeMap,
    future::poll_fn,
    ops::Range,
    pin::pin,
    sync::{
        Arc, Barrier, Condvar, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    task::{Context, Poll, Waker},
    thread,
    time::Duration,
};

use bytes::Bytes;
use smallvec::smallvec;

use super::{
    Mode, ReadJob,
    checks::{CountSpawn, Queue, Window, pixel, state},
    read,
};
use crate::core::{
    buf::PoolBuf,
    cache::{Claimed, Outcome},
    chunk::{Chunk, ChunkKey, ChunkKind, SlideId, pack_region},
    error::{CodecName, CorruptKind, Error, ErrorKind, Limit, Result, corrupt},
    geom::{Extent, Grid, Point, Rect, Size},
    io::{Access, Blob, BoxFut, Version},
    limits::Limits,
    owner::CoreParts,
    pixel::{PixelFormat, SampleLayout},
    plan::{Need, PlanError, TableId, Tables},
    size::ByteSize,
    source::{
        BlobId, CacheClass, ChunkIndex, Codec, Container, DecodeCx, DecodeReq, Decoders,
        DerivedKey, FrameInfo, ImageDesc, Input, Layout, LevelSource, Loc, Metadata, Missing,
        Plane, RawLayout, SlideDesc, SlideIdentity, Synthesize,
    },
    task::{Spawn, block_on},
    tuning::Tuning,
};

fn as_dec(dec: &Arc<PatternDec>) -> Arc<dyn Decoders> {
    Arc::clone(dec) as Arc<dyn Decoders>
}

fn rgb(
    core: &crate::core::owner::Core,
    slide: &Arc<super::SlideState>,
    rect: Rect,
    mode: Mode,
) -> Vec<u8> {
    let mut window = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
    block_on(read(
        core,
        ReadJob {
            slide,
            image: 0,
            level: 0,
            rect,
            reduce: 0,
            cache: true,
        },
        &mut window,
        mode,
    ))
    .unwrap();
    window.buf
}

fn meta() -> Metadata {
    Metadata {
        container: Container::Tiff,
        vendor: None,
        flavor: "test",
        mpp: None,
        objective_power: None,
        bounds: None,
        background: [9, 8, 7],
    }
}

fn loc(i: u64, tile: u32) -> Loc {
    Loc {
        blob: BlobId(0),
        ranges: smallvec![i..i + 1],
        codec: 0,
        size: Size { w: tile, h: tile },
    }
}

struct BytesBlob {
    bytes: Bytes,
    gets: AtomicUsize,
    last_ranges: AtomicUsize,
    /// `false`: `try_get` answers. `true`: only `get` answers, so a cold read is counted.
    cold: bool,
}

impl BytesBlob {
    fn warm(n: usize) -> Arc<BytesBlob> {
        Arc::new(BytesBlob {
            bytes: Bytes::from(vec![1u8; n]),
            gets: AtomicUsize::new(0),
            last_ranges: AtomicUsize::new(0),
            cold: false,
        })
    }

    fn cold(n: usize) -> Arc<BytesBlob> {
        let mut b = Self::warm(n);
        Arc::get_mut(&mut b).unwrap().cold = true;
        b
    }
}

impl Blob for BytesBlob {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }
    fn version(&self) -> Option<Version> {
        None
    }
    fn try_get(&self, range: Range<u64>) -> Option<Bytes> {
        if self.cold {
            return None;
        }
        self.slice(&range)
    }
    fn get<'a>(&'a self, ranges: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.last_ranges.store(ranges.len(), Ordering::SeqCst);
        let out: Result<Vec<_>> = ranges
            .iter()
            .map(|r| {
                self.slice(r)
                    .ok_or_else(|| corrupt(CorruptKind::OutOfRange, "range"))
            })
            .collect();
        Box::pin(std::future::ready(out))
    }
}

impl BytesBlob {
    fn slice(&self, range: &Range<u64>) -> Option<Bytes> {
        let start = usize::try_from(range.start).ok()?;
        let end = usize::try_from(range.end).ok()?;
        (start <= end && end <= self.bytes.len()).then(|| self.bytes.slice(start..end))
    }
}

struct PatternDec {
    calls: AtomicUsize,
    /// Decodes of each chunk index, for the shared-input test.
    by_index: Mutex<Vec<u64>>,
    /// Fail this many decodes, then succeed.
    fail: AtomicUsize,
    /// Block the first decode until `release`.
    hold: Option<Arc<Hold>>,
}

struct Hold {
    release: AtomicBool,
    entered: AtomicUsize,
    pair: Mutex<bool>,
    cv: Condvar,
}

impl Hold {
    fn new() -> Arc<Hold> {
        Arc::new(Hold {
            release: AtomicBool::new(false),
            entered: AtomicUsize::new(0),
            pair: Mutex::new(false),
            cv: Condvar::new(),
        })
    }

    fn wait(&self) {
        let mut go = self.pair.lock().unwrap();
        while !*go {
            go = self.cv.wait(go).unwrap();
        }
    }

    fn go(&self) {
        *self.pair.lock().unwrap() = true;
        self.cv.notify_all();
    }
}

impl Decoders for PatternDec {
    fn probe(&self, _: &Codec, _: &[Bytes]) -> Result<FrameInfo> {
        panic!("probe");
    }
    fn decode(&self, _: &Codec, _: &[Bytes], req: &DecodeReq, cx: &DecodeCx<'_>) -> Result<Chunk> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.by_index.lock().unwrap().push(req.at.index);
        if let Some(hold) = &self.hold {
            let n = hold.entered.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                hold.wait();
            }
        }
        if self.fail.load(Ordering::SeqCst) > 0 {
            self.fail.fetch_sub(1, Ordering::SeqCst);
            return Err(corrupt(CorruptKind::Other, "bad tile"));
        }
        let d = 1u32 << req.reduce.min(3);
        let w = (req.expect.w / d).max(1);
        let h = (req.expect.h / d).max(1);
        let mut data = Vec::with_capacity(w as usize * h as usize * 3);
        for y in 0..h {
            for x in 0..w {
                data.extend_from_slice(&pixel(req.at.index, x, y));
            }
        }
        let chunk = Chunk::U8 {
            size: Size { w, h },
            layout: SampleLayout::RGB8,
            data: cx.bufs.pixels_from(&data),
        };
        Ok(chunk)
    }
    fn can_reduce(&self, _: &Codec, shift: u8) -> bool {
        (1..=3).contains(&shift)
    }
    fn heavy_pixels(&self, _: &Codec) -> u64 {
        u64::MAX
    }
    fn name(&self, _: &Codec) -> CodecName {
        CodecName::Raw
    }
}

fn pattern() -> Arc<PatternDec> {
    Arc::new(PatternDec {
        calls: AtomicUsize::new(0),
        by_index: Mutex::new(Vec::new()),
        fail: AtomicUsize::new(0),
        hold: None,
    })
}

struct ListIndex {
    locs: Vec<Option<Loc>>,
}

impl ChunkIndex for ListIndex {
    fn locate_many(
        &self,
        chunks: &[u64],
        _: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        for &c in chunks {
            out.push(self.locs.get(c as usize).cloned().flatten());
        }
        Ok(())
    }
}

struct TwoLevel {
    rounds: AtomicUsize,
    tile: u32,
}

impl ChunkIndex for TwoLevel {
    fn locate_many(
        &self,
        chunks: &[u64],
        _: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        let n = self.rounds.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            return Err(PlanError::Need(Need {
                wants: smallvec![(BlobId(0), 0..8)],
            }));
        }
        if n == 1 {
            return Err(PlanError::Need(Need {
                wants: smallvec![(BlobId(0), 8..16)],
            }));
        }
        for &c in chunks {
            out.push(Some(loc(c, self.tile)));
        }
        Ok(())
    }
}

fn grid_desc(
    cols: u32,
    rows: u32,
    tile: u32,
    index: Arc<dyn ChunkIndex>,
    blob: Arc<dyn Blob>,
    missing: Missing,
) -> SlideDesc {
    let grid = Grid {
        extent: Extent {
            w: u64::from(cols * tile),
            h: u64::from(rows * tile),
        },
        tile: Size { w: tile, h: tile },
        origin: Point::default(),
        clipped_edge: true,
    };
    level_desc(
        grid.extent,
        grid.tile,
        Layout::Grid { grid, index },
        blob,
        missing,
    )
}

fn level_desc(
    extent: Extent,
    tile: Size,
    layout: Layout,
    blob: Arc<dyn Blob>,
    missing: Missing,
) -> SlideDesc {
    SlideDesc {
        identity: SlideIdentity {
            driver: "test",
            location: "mem".into(),
            versions: vec![None],
            limits: None,
        },
        meta: meta(),
        properties: BTreeMap::new(),
        images: vec![ImageDesc {
            plane: Plane::default(),
            layout: SampleLayout::RGB8,
            background: [9, 8, 7],
            levels: vec![level(extent, tile, layout, missing)],
        }],
        associated: Vec::new(),
        icc: None,
        blobs: vec![blob],
        profile: crate::core::io::ProfileId(0),
    }
}

fn level(extent: Extent, tile: Size, layout: Layout, missing: Missing) -> LevelSource {
    LevelSource {
        extent,
        downsample: 1.0,
        tile_hint: tile,
        layout,
        codecs: smallvec![Codec::Raw(RawLayout::Bgr { wide: false })],
        missing,
        access: Access::Tiles,
        regions: None,
    }
}

fn with_limits(
    dec: Arc<dyn Decoders>,
    spawn: Arc<CountSpawn>,
    limits: Limits,
    band: u64,
    cache: u64,
) -> crate::core::owner::Core {
    crate::core::owner::Core::new(CoreParts {
        limits,
        chunk_cache: cache,
        metadata_cache: 1 << 20,
        derived_cache: 1 << 20,
        threads: 2,
        decoders: dec,
        spawner: spawn,
        tuning: Tuning {
            band_bytes: band,
            ..Tuning::default()
        },
    })
    .unwrap()
}

fn engine(dec: Arc<dyn Decoders>, spawn: Arc<CountSpawn>) -> crate::core::owner::Core {
    with_limits(
        dec,
        spawn,
        Limits::default(),
        Tuning::default().band_bytes,
        32 << 20,
    )
}

/// A core whose producers wait in `queue` for the test to poll them, so a test decides when
/// each one runs.
fn queued(dec: Arc<dyn Decoders>, queue: Arc<Queue>) -> crate::core::owner::Core {
    crate::core::owner::Core::new(CoreParts {
        limits: Limits::default(),
        chunk_cache: 32 << 20,
        metadata_cache: 1 << 20,
        derived_cache: 1 << 20,
        threads: 2,
        decoders: dec,
        spawner: queue as Arc<dyn Spawn>,
        tuning: Tuning::default(),
    })
    .unwrap()
}

/// The job of `rect` on `level` of `slide`, cached.
fn job_of(slide: &Arc<super::SlideState>, level: u16, rect: Rect) -> ReadJob<'_> {
    ReadJob {
        slide,
        image: 0,
        level,
        rect,
        reduce: 0,
        cache: true,
    }
}

/// Chunk `index` of level 0, as the core keys it.
fn key0(index: u64) -> ChunkKey {
    ChunkKey {
        slide: SlideId(1),
        image: 0,
        level: 0,
        kind: ChunkKind::Pixels { reduce: 0 },
        index,
    }
}

/// The chunk `PatternDec` decodes for `index`, `tile` pixels square.
fn pattern_chunk(index: u64, tile: u32) -> Chunk {
    let mut data = Vec::new();
    for y in 0..tile {
        for x in 0..tile {
            data.extend_from_slice(&pixel(index, x, y));
        }
    }
    Chunk::U8 {
        size: Size { w: tile, h: tile },
        layout: SampleLayout::RGB8,
        data: PoolBuf::detached(data),
    }
}

/// True when `buf`, a `tile`-pixel square RGB window, holds chunk `index` as `PatternDec`
/// decodes it.
fn is_tile(buf: &[u8], index: u64, tile: u32) -> bool {
    (0..tile).all(|y| {
        (0..tile).all(|x| {
            let at = ((y * tile + x) * 3) as usize;
            buf[at..at + 3] == pixel(index, x, y)
        })
    })
}

/// Polls `fut` once, with a waker that does nothing.
fn poll_once<F: Future + ?Sized>(fut: std::pin::Pin<&mut F>) -> bool {
    fut.poll(&mut Context::from_waker(Waker::noop()))
        .is_pending()
}

#[test]
fn placed_later_is_on_top() {
    let dec = pattern();
    let blob = BytesBlob::warm(8);
    let items: Arc<[crate::core::source::Placed]> = Arc::from([
        crate::core::source::Placed {
            dst: Rect::new(0, 0, 4, 4),
            src: Point::default(),
            chunk: 0,
        },
        crate::core::source::Placed {
            dst: Rect::new(2, 0, 2, 2),
            src: Point::default(),
            chunk: 1,
        },
    ]);
    let index = Arc::new(ListIndex {
        locs: vec![Some(loc(0, 4)), Some(loc(1, 2))],
    });
    let desc = level_desc(
        Extent { w: 4, h: 4 },
        Size { w: 4, h: 4 },
        Layout::Placed {
            spatial: crate::core::source::SpatialIndex::new(Arc::clone(&items)),
            items,
            index,
        },
        blob,
        Missing::Background,
    );
    let spawn = CountSpawn::new();
    let core = engine(as_dec(&dec), Arc::clone(&spawn));
    let slide = state(desc);
    for mode in [Mode::Caller, Mode::Pool] {
        core.cache(CacheClass::Chunks).clear();
        let buf = rgb(&core, &slide, Rect::new(0, 0, 4, 4), mode);
        // Later item covers x = 2, 3 of the first row.
        assert_eq!(&buf[0..3], &pixel(0, 0, 0), "{mode:?}");
        let overlap = 2 * 3;
        assert_eq!(&buf[overlap..overlap + 3], &pixel(1, 0, 0), "{mode:?}");
    }
    spawn.join();
}

#[test]
fn missing_background_and_derive() {
    let dec = pattern();
    let blob = BytesBlob::warm(4);
    let index = Arc::new(ListIndex {
        locs: vec![Some(loc(0, 4)), None],
    });
    let desc = grid_desc(2, 1, 4, index, blob, Missing::Background);
    let spawn = CountSpawn::new();
    let core = engine(as_dec(&dec), Arc::clone(&spawn));
    let slide = state(desc);
    let buf = rgb(&core, &slide, Rect::new(0, 0, 8, 4), Mode::Caller);
    assert_eq!(&buf[0..3], &pixel(0, 0, 0));
    assert_eq!(&buf[4 * 3..4 * 3 + 3], &[9, 8, 7]);

    let solid = Arc::new(Solid([4, 5, 6]));
    let index = Arc::new(ListIndex {
        locs: vec![Some(loc(0, 4)), None],
    });
    let desc = grid_desc(2, 1, 4, index, BytesBlob::warm(4), Missing::Derive(solid));
    let core = engine(as_dec(&dec), Arc::clone(&spawn));
    let slide = state(desc);
    let buf = rgb(&core, &slide, Rect::new(0, 0, 8, 4), Mode::Pool);
    assert_eq!(&buf[0..3], &pixel(0, 0, 0));
    assert_eq!(&buf[4 * 3..4 * 3 + 3], &[4, 5, 6]);
    spawn.join();
}

struct Solid([u8; 3]);

impl Synthesize for Solid {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        if !rect.is_empty() {
            out.push(rect);
        }
    }
    fn key(&self, _: Rect) -> DerivedKey {
        DerivedKey::Uncached
    }
    fn inputs(&self, _: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        Ok(Vec::new())
    }
    fn compose(&self, piece: Rect, _: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        let n = piece.w as usize * piece.h as usize;
        let mut data = Vec::with_capacity(n * 3);
        for _ in 0..n {
            data.extend_from_slice(&self.0);
        }
        Ok(Chunk::U8 {
            size: piece.size(),
            layout: SampleLayout::RGB8,
            data: cx.bufs.pixels_from(&data),
        })
    }
}

#[test]
fn need_rounds_are_merged() {
    let dec = pattern();
    let index = Arc::new(TwoLevel {
        rounds: AtomicUsize::new(0),
        tile: 4,
    });
    let desc = grid_desc(
        4,
        4,
        4,
        index.clone(),
        BytesBlob::warm(32),
        Missing::Background,
    );
    let spawn = CountSpawn::new();
    let core = engine(as_dec(&dec), Arc::clone(&spawn));
    let slide = state(desc);
    let buf = rgb(&core, &slide, Rect::new(0, 0, 16, 16), Mode::Caller);
    assert_eq!(&buf[0..3], &pixel(0, 0, 0));
    // Two needs, then one locate that answers every chunk. Not one need per chunk.
    assert_eq!(index.rounds.load(Ordering::SeqCst), 3);

    let index = Arc::new(TwoLevel {
        rounds: AtomicUsize::new(0),
        tile: 4,
    });
    let desc = grid_desc(4, 4, 4, index, BytesBlob::warm(32), Missing::Background);
    let limits = Limits {
        plan_rounds: 1,
        ..Limits::default()
    };
    let core = with_limits(
        as_dec(&pattern()),
        spawn.clone(),
        limits,
        Tuning::default().band_bytes,
        32 << 20,
    );
    let slide = state(desc);
    let err = block_on(read(
        &core,
        ReadJob {
            slide: &slide,
            image: 0,
            level: 0,
            rect: Rect::new(0, 0, 16, 16),
            reduce: 0,
            cache: true,
        },
        &mut Window::new(PixelFormat::Rgb8, 16, 16),
        Mode::Pool,
    ))
    .unwrap_err();
    match err {
        Error::Corrupt(c) => assert_eq!(c.what, CorruptKind::PlanLoop),
        other => panic!("expected a plan loop, got {other}"),
    }
    spawn.join();
}

/// What a [`Script`] step asks for: a scan piece (`missed`, `piece`) or table bytes.
#[derive(Clone)]
enum Ask {
    Scan(Range<u64>, Range<u64>),
    Table(Range<u64>),
}

/// An index that asks for its steps' bytes one step a round, each step's asks in one need, then
/// locates every chunk. A step is done when every scan's missed range is at hand
/// ([`Tables::scan_bytes`](crate::core::plan::Tables::scan_bytes)) and every table range is
/// ([`Tables::bytes`](crate::core::plan::Tables::bytes)). Past 64 calls it fails: a read that
/// loops ends.
struct Script {
    steps: Vec<Vec<Ask>>,
    done: AtomicUsize,
    calls: AtomicUsize,
}

impl Script {
    fn new(steps: Vec<Vec<Ask>>) -> Arc<Script> {
        Arc::new(Script {
            steps,
            done: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
        })
    }
}

impl ChunkIndex for Script {
    fn locate_many(
        &self,
        chunks: &[u64],
        t: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) >= 64 {
            return Err(PlanError::Fail(corrupt(CorruptKind::Other, "looped")));
        }
        while let Some(step) = self.steps.get(self.done.load(Ordering::SeqCst)) {
            let mut wants = smallvec::SmallVec::new();
            for ask in step {
                let got = match ask {
                    Ask::Scan(missed, piece) => t
                        .scan_bytes(BlobId(0), missed.clone())
                        .map_err(|_| t.scan_need(BlobId(0), missed.clone(), piece.clone())),
                    Ask::Table(r) => t.bytes(BlobId(0), r.clone()),
                };
                match got {
                    Ok(_) => {}
                    Err(PlanError::Need(n)) => wants.extend(n.wants),
                    Err(e) => return Err(e),
                }
            }
            if !wants.is_empty() {
                return Err(PlanError::Need(Need { wants }));
            }
            self.done.fetch_add(1, Ordering::SeqCst);
        }
        for &c in chunks {
            out.push(Some(loc(c, 4)));
        }
        Ok(())
    }
}

/// One cold read of a 4 x 4 tile located by `index` over a cold blob of `len` bytes, under
/// `limits`.
fn read_under(index: Arc<dyn ChunkIndex>, len: usize, limits: Limits) -> Result<()> {
    let desc = grid_desc(1, 1, 4, index, BytesBlob::cold(len), Missing::Background);
    let spawn = CountSpawn::new();
    let core = with_limits(
        as_dec(&pattern()),
        spawn.clone(),
        limits,
        Tuning::default().band_bytes,
        32 << 20,
    );
    let slide = state(desc);
    let got = block_on(read(
        &core,
        ReadJob {
            slide: &slide,
            image: 0,
            level: 0,
            rect: Rect::new(0, 0, 4, 4),
            reduce: 0,
            cache: true,
        },
        &mut Window::new(PixelFormat::Rgb8, 4, 4),
        Mode::Caller,
    ));
    spawn.join();
    got
}

fn rounds(n: u64) -> Limits {
    Limits {
        plan_rounds: n,
        ..Limits::default()
    }
}

fn plan_loop(r: Result<()>) -> bool {
    matches!(r, Err(Error::Corrupt(c)) if c.what == CorruptKind::PlanLoop)
}

/// An index whose every chunk has 8 table bytes of its own, all those missing asked in one round.
/// The tables of the chunks from `endless` on name others without end.
struct PerChunk {
    endless: u64,
    rounds: AtomicUsize,
}

impl ChunkIndex for PerChunk {
    fn locate_many(
        &self,
        chunks: &[u64],
        t: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        let mut wants = smallvec::SmallVec::new();
        for &c in chunks {
            let start = match c >= self.endless {
                true => 256 + self.rounds.load(Ordering::SeqCst) as u64 * 8,
                false => c * 8,
            };
            match t.bytes(BlobId(0), start..start + 8) {
                Ok(_) => {}
                Err(PlanError::Need(n)) => wants.extend(n.wants),
                Err(e) => return Err(e),
            }
        }
        if !wants.is_empty() {
            self.rounds.fetch_add(1, Ordering::SeqCst);
            return Err(PlanError::Need(Need { wants }));
        }
        out.extend(chunks.iter().map(|&c| Some(loc(c, 4))));
        Ok(())
    }
}

/// A large read is made in bands, and each takes the rounds its own chunks need: 20 bands of one
/// round are read under a limit of 1. Tables without an end still end the read, in the band that
/// meets them, after the rounds of one band.
#[test]
fn each_band_has_its_own_rounds() {
    let read_all = |endless: u64, limit: u64, mode: Mode| {
        let index = Arc::new(PerChunk {
            endless,
            rounds: AtomicUsize::new(0),
        });
        let asked = index.clone();
        let blob = BytesBlob::cold(4096);
        let slide = state(grid_desc(1, 20, 4, index, blob, Missing::Background));
        let spawn = CountSpawn::new();
        // a band of one chunk
        let core = with_limits(as_dec(&pattern()), spawn.clone(), rounds(limit), 48, 0);
        let mut window = Window::new(PixelFormat::Rgb8, 4, 80);
        let job = ReadJob {
            slide: &slide,
            image: 0,
            level: 0,
            rect: Rect::new(0, 0, 4, 80),
            reduce: 0,
            cache: true,
        };
        let got = block_on(read(&core, job, &mut window, mode));
        spawn.join();
        (got, asked.rounds.load(Ordering::SeqCst))
    };
    for mode in [Mode::Caller, Mode::Pool] {
        let (got, asked) = read_all(u64::MAX, 1, mode);
        assert!(got.is_ok(), "{mode:?}: {got:?}");
        // the bands after the first are asked for once together, to announce their bytes
        assert_eq!(asked, 20 + 1, "{mode:?}");
        for (endless, limit) in [(0, 1), (0, 8), (12, 8), (19, 3)] {
            let (got, asked) = read_all(endless, limit, mode);
            assert!(plan_loop(got), "{mode:?}: {endless} {limit}");
            // the last one is asked and not fetched
            assert_eq!(asked as u64, endless + limit + 2, "{mode:?}: {endless}");
        }
    }
}

/// A need with no wants fetches nothing, so it moves nothing; its round
/// is charged and the read ends at `plan_rounds`, not in a loop.
#[test]
fn an_empty_need_round_is_charged() {
    struct Empty(AtomicUsize);
    impl ChunkIndex for Empty {
        fn locate_many(
            &self,
            _: &[u64],
            _: &Tables<'_>,
            _: &mut Vec<Option<Loc>>,
        ) -> std::result::Result<(), PlanError> {
            if self.0.fetch_add(1, Ordering::SeqCst) >= 64 {
                return Err(PlanError::Fail(corrupt(CorruptKind::Other, "looped")));
            }
            Err(PlanError::Need(Need {
                wants: smallvec::SmallVec::new(),
            }))
        }
    }
    let script = Script::new(Vec::new());
    assert!(read_under(script, 64, rounds(1)).is_ok());
    let got = read_under(Arc::new(Empty(AtomicUsize::new(0))), 64, rounds(8));
    assert!(plan_loop(got), "the empty rounds end at plan_rounds");
}

/// Through the executor, a round that mixes a forward scan piece with a
/// table range is charged (each want decides, not the first), and the furthest of two scan
/// pieces of one blob in one round, asked in falling order, sets how far the scan reached: a
/// later piece behind it is charged.
#[test]
fn scan_rounds_are_free_only_when_every_piece_moves_forward() {
    let mixed = || {
        Script::new(vec![
            vec![Ask::Scan(0..8, 0..8), Ask::Table(32..40)],
            vec![Ask::Scan(8..16, 8..16), Ask::Table(40..48)],
        ])
    };
    assert!(
        plan_loop(read_under(mixed(), 64, rounds(1))),
        "two charged rounds"
    );
    assert!(read_under(mixed(), 64, rounds(2)).is_ok());
    let falling = || {
        Script::new(vec![
            vec![Ask::Scan(100..200, 100..200), Ask::Scan(0..50, 0..50)],
            // behind 200: charged
            vec![Ask::Scan(60..100, 60..100)],
            vec![Ask::Table(300..310)],
        ])
    };
    assert!(
        plan_loop(read_under(falling(), 512, rounds(1))),
        "two charged rounds"
    );
    assert!(read_under(falling(), 512, rounds(2)).is_ok());
    // every piece at or past the furthest one of its blob: free
    let forward = Script::new(vec![
        vec![Ask::Scan(0..50, 0..100), Ask::Scan(200..250, 200..300)],
        vec![Ask::Scan(300..350, 300..400), Ask::Scan(400..450, 400..500)],
        vec![Ask::Table(500..510)],
    ]);
    assert!(read_under(forward, 512, rounds(1)).is_ok());
    // A piece that starts a few bytes before the reach (a walk whose
    // last piece ended inside an item header asks again from that header) and ends past it,
    // starting past where the last piece started: free
    let overlap = Script::new(vec![
        vec![Ask::Scan(0..50, 0..100)],
        vec![Ask::Scan(96..150, 96..200)],
        vec![Ask::Scan(196..250, 196..300)],
        vec![Ask::Table(500..510)],
    ]);
    assert!(read_under(overlap, 512, rounds(1)).is_ok());
    // a piece that starts where the last one started does not move forward: charged
    let again = Script::new(vec![
        vec![Ask::Scan(0..50, 0..100)],
        vec![Ask::Scan(0..150, 0..200)],
        vec![Ask::Table(500..510)],
    ]);
    assert!(plan_loop(read_under(again, 512, rounds(1))));
    assert!(
        read_under(
            Script::new(vec![
                vec![Ask::Scan(0..50, 0..100)],
                vec![Ask::Scan(0..150, 0..200)],
                vec![Ask::Table(500..510)],
            ]),
            512,
            rounds(2)
        )
        .is_ok()
    );
}

/// A free round moves each blob's scan
/// forward and fetches again at most what it moves. 20 pieces of
/// 101 bytes, each one byte past the last, are charged (they fetch 2,020 bytes of 120); a piece
/// inside the last one is charged; a piece that starts behind the furthest start of its blob
/// (not only behind the earliest) is charged.
#[test]
fn free_scan_rounds_fetch_at_most_twice_what_they_move() {
    let one_byte = || {
        let mut steps: Vec<Vec<Ask>> = (0..20u64)
            .map(|k| vec![Ask::Scan(k + 100..k + 101, k..k + 101)])
            .collect();
        steps.push(vec![Ask::Table(500..510)]);
        Script::new(steps)
    };
    assert!(plan_loop(read_under(one_byte(), 512, rounds(8))));
    assert!(read_under(one_byte(), 512, rounds(20)).is_ok());
    // a piece inside the last one (its bytes dropped by a round between): charged
    let inside = || {
        Script::new(vec![
            vec![Ask::Scan(0..50, 0..100)],
            vec![Ask::Table(500..510)],
            vec![Ask::Scan(60..61, 10..90)],
        ])
    };
    assert!(plan_loop(read_under(inside(), 512, rounds(1))));
    assert!(read_under(inside(), 512, rounds(2)).is_ok());
    // the furthest start of the blob (500), not the earliest (0), is what a piece starts past
    let starts = || {
        Script::new(vec![
            vec![Ask::Scan(0..10, 0..100), Ask::Scan(500..510, 500..600)],
            vec![Ask::Scan(1100..1200, 450..1200)],
            vec![Ask::Table(2000..2010)],
        ])
    };
    assert!(plan_loop(read_under(starts(), 4096, rounds(1))));
    assert!(read_under(starts(), 4096, rounds(2)).is_ok());
    // the same, starting past 500 and fetching again less than it moves: free
    let past = Script::new(vec![
        vec![Ask::Scan(0..10, 0..100), Ask::Scan(500..510, 500..600)],
        vec![Ask::Scan(1100..1200, 550..1200)],
        vec![Ask::Table(2000..2010)],
    ]);
    assert!(read_under(past, 4096, rounds(1)).is_ok());
}

/// A round is judged on its scan pieces as fetched, after
/// they are shortened to the room left under `tile_table_bytes`. 20 pieces asked 5,000 bytes
/// long, each one byte past the last, shortened to about 150: as fetched, each moves the scan by
/// a byte and fetches about 150 again, so the rounds are charged, as when the pieces are asked
/// that long.
#[test]
fn scan_rounds_are_judged_on_the_pieces_as_fetched() {
    let steps = |piece: u64| {
        let mut steps: Vec<Vec<Ask>> = (0..20u64)
            .map(|k| vec![Ask::Scan(k..k + 100, k..k + piece)])
            .collect();
        steps.push(vec![Ask::Table(5900..5910)]);
        Script::new(steps)
    };
    let limits = |plan_rounds| Limits {
        plan_rounds,
        tile_table_bytes: ByteSize::bytes(150),
        ..Limits::default()
    };
    assert!(plan_loop(read_under(steps(5000), 6000, limits(1))));
    assert!(plan_loop(read_under(steps(100), 6000, limits(1))));
    // the 19 pieces after the first and the table round charged
    assert!(plan_loop(read_under(steps(5000), 6000, limits(19))));
    assert!(read_under(steps(5000), 6000, limits(20)).is_ok());
    assert!(read_under(steps(100), 6000, limits(20)).is_ok());
    // shortened pieces that each start past the last one's end move forward: free
    let apart = || {
        let mut steps: Vec<Vec<Ask>> = (0..20u64)
            .map(|k| vec![Ask::Scan(200 * k..200 * k + 100, 200 * k..200 * k + 2000)])
            .collect();
        steps.push(vec![Ask::Table(5900..5910)]);
        Script::new(steps)
    };
    assert!(
        read_under(
            apart(),
            6000,
            Limits {
                plan_rounds: 1,
                tile_table_bytes: ByteSize::bytes(150),
                ..Limits::default()
            }
        )
        .is_ok()
    );
}

/// The scan pieces of one blob in one round are judged in the
/// order of their starts, each against the ends of the pieces before it. Ten pieces of one
/// blob a round, each one byte past the last and ending at the same byte, fetch about ten times
/// what they move: charged. Ten pieces that follow each other: free.
#[test]
fn the_pieces_of_one_blob_in_a_round_are_judged_in_order() {
    let nested = || {
        let mut steps: Vec<Vec<Ask>> = (0..10u64)
            .map(|k| {
                let e = 100 * k;
                (0..10u64)
                    .map(|i| Ask::Scan(e + i..e + i + 1, e + i..e + 100))
                    .collect()
            })
            .collect();
        steps.push(vec![Ask::Table(1500..1510)]);
        Script::new(steps)
    };
    assert!(plan_loop(read_under(nested(), 2000, rounds(1))));
    assert!(plan_loop(read_under(nested(), 2000, rounds(10))));
    assert!(read_under(nested(), 2000, rounds(11)).is_ok());
    // asked in falling order, judged in rising order: free
    let following = Script::new(
        (0..10u64)
            .map(|k| {
                let e = 100 * k;
                (0..10u64)
                    .rev()
                    .map(|i| Ask::Scan(e + 10 * i..e + 10 * i + 1, e + 10 * i..e + 10 * i + 10))
                    .collect()
            })
            .chain([vec![Ask::Table(1500..1510)]])
            .collect(),
    );
    assert!(read_under(following, 2000, rounds(1)).is_ok());
}

/// Scan pieces of one round that together pass `tile_table_bytes` are
/// shortened to fit it, each to whole lengths of its missed range and never short of it, so the
/// read goes on. When the missed ranges do not fit together, the round serves the
/// pieces that fit: this script needs all three at once, so it asks again in charged rounds and
/// ends at `plan_rounds`; when not one fits, the read fails on the limit.
#[test]
fn scan_pieces_of_a_round_are_shortened_to_fit_the_table_bytes() {
    let three = || {
        Script::new(vec![vec![
            Ask::Scan(0..100, 0..600),
            Ask::Scan(1000..1100, 1000..1600),
            Ask::Scan(2000..2100, 2000..2600),
        ]])
    };
    let limits = |ttb| Limits {
        tile_table_bytes: ByteSize::bytes(ttb),
        ..Limits::default()
    };
    assert!(read_under(three(), 4096, limits(1000)).is_ok());
    assert!(
        read_under(three(), 4096, limits(300)).is_ok(),
        "the missed ranges fit"
    );
    assert!(plan_loop(read_under(three(), 4096, limits(299))));
    match read_under(three(), 4096, limits(99)) {
        Err(Error::LimitExceeded { limit, .. }) => assert_eq!(limit, Limit::TileTableBytes),
        other => panic!("expected the table bytes limit, got {other:?}"),
    }
}

#[test]
fn cross_claims_do_not_deadlock() {
    let dec = pattern();
    let desc = grid_desc(
        2,
        1,
        4,
        Arc::new(ListIndex {
            locs: vec![Some(loc(0, 4)), Some(loc(1, 4))],
        }),
        BytesBlob::warm(4),
        Missing::Background,
    );
    let spawn = CountSpawn::new();
    let core = engine(as_dec(&dec), Arc::clone(&spawn));
    let slide = state(desc);
    for i in 0..1000 {
        core.cache(CacheClass::Chunks).clear();
        let mode_a = if i % 2 == 0 { Mode::Caller } else { Mode::Pool };
        let mode_b = if i % 3 == 0 { Mode::Pool } else { Mode::Caller };
        let (ca, sa) = (core.clone(), Arc::clone(&slide));
        let (cb, sb) = (core.clone(), Arc::clone(&slide));
        let a = thread::spawn(move || rgb(&ca, &sa, Rect::new(0, 0, 8, 4), mode_a));
        let b = thread::spawn(move || rgb(&cb, &sb, Rect::new(0, 0, 8, 4), mode_b));
        let (ba, bb) = (a.join().unwrap(), b.join().unwrap());
        assert_eq!(&ba[0..3], &pixel(0, 0, 0), "iter {i}");
        assert_eq!(&bb[4 * 3..4 * 3 + 3], &pixel(1, 0, 0), "iter {i}");
    }
    spawn.join();
}

/// A decode error reaches the read that owns the claim. A read that waits on that claim
/// claims the chunk again and here succeeds. The error is not cached; the success is.
///
/// The owner's decode is held until the waiter is known to wait: the waiter is a `Pool` read
/// whose producer the test polls, and one poll leaves it waiting on the owner's claim.
#[test]
fn failed_claim_is_retried() {
    let hold = Hold::new();
    let dec = Arc::new(PatternDec {
        calls: AtomicUsize::new(0),
        by_index: Mutex::new(Vec::new()),
        fail: AtomicUsize::new(1),
        hold: Some(Arc::clone(&hold)),
    });
    let desc = grid_desc(
        1,
        1,
        4,
        Arc::new(ListIndex {
            locs: vec![Some(loc(0, 4))],
        }),
        BytesBlob::warm(4),
        Missing::Background,
    );
    let queue = Queue::new();
    let core = queued(as_dec(&dec), Arc::clone(&queue));
    let slide = state(desc);
    let rect = Rect::new(0, 0, 4, 4);
    let owner = {
        let (core, slide) = (core.clone(), Arc::clone(&slide));
        thread::spawn(move || {
            let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
            block_on(read(
                &core,
                job_of(&slide, 0, rect),
                &mut window,
                Mode::Caller,
            ))
        })
    };
    while hold.entered.load(Ordering::SeqCst) == 0 {
        thread::yield_now();
    }
    let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
    let mut waiter = Box::pin(read(
        &core,
        job_of(&slide, 0, rect),
        &mut window,
        Mode::Pool,
    ));
    assert!(poll_once(waiter.as_mut()));
    let mut producer = queue.take();
    assert!(
        poll_once(producer.as_mut()),
        "the producer waits on the owner"
    );
    hold.go();
    let err = owner.join().unwrap().unwrap_err();
    assert!(err.to_string().contains("bad tile"), "{err}");
    block_on(producer);
    block_on(waiter).expect("the waiter claims the chunk again and decodes it");
    assert!(is_tile(&window.buf, 0, 4));
    assert_eq!(dec.calls.load(Ordering::SeqCst), 2);
    // The failure is not cached: the success is, so a third read decodes nothing.
    let buf = rgb(&core, &slide, rect, Mode::Caller);
    assert!(is_tile(&buf, 0, 4));
    assert_eq!(dec.calls.load(Ordering::SeqCst), 2);
}

struct GateBlob {
    release: Arc<AtomicBool>,
    entered: Arc<AtomicUsize>,
    wake: Arc<Mutex<Option<Waker>>>,
}

impl Blob for GateBlob {
    fn len(&self) -> u64 {
        8
    }
    fn version(&self) -> Option<Version> {
        None
    }
    fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
        None
    }
    fn get<'a>(&'a self, ranges: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        let release = Arc::clone(&self.release);
        let entered = Arc::clone(&self.entered);
        let wake = Arc::clone(&self.wake);
        Box::pin(async move {
            entered.fetch_add(1, Ordering::SeqCst);
            poll_fn(|cx| {
                if release.load(Ordering::SeqCst) {
                    Poll::Ready(())
                } else {
                    *wake.lock().unwrap() = Some(cx.waker().clone());
                    Poll::Pending
                }
            })
            .await;
            let out = ranges
                .iter()
                .map(|r| Bytes::from(vec![1u8; (r.end - r.start) as usize]))
                .collect();
            Ok(out)
        })
    }
}

fn gate_blob() -> (Arc<GateBlob>, Arc<AtomicBool>, Arc<AtomicUsize>) {
    let release = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicUsize::new(0));
    let blob = Arc::new(GateBlob {
        release: Arc::clone(&release),
        entered: Arc::clone(&entered),
        wake: Arc::new(Mutex::new(None)),
    });
    (blob, release, entered)
}

/// A `Pool` read dropped mid-fetch leaves no waiter stuck (invariant I5).
///
/// First the read alone is dropped: its producer goes on, the fetch ends, and the read that
/// waits on the chunk gets it. Then the producer is dropped too, mid-fetch, as a runtime that
/// shuts down drops its tasks: the claim it held is abandoned, and the read that waits on it
/// claims the chunk again and produces it itself.
#[test]
fn abandoned_claim_is_taken_over() {
    let dec = pattern();
    let release = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicUsize::new(0));
    let wake = Arc::new(Mutex::new(None));
    let blob = Arc::new(GateBlob {
        release: Arc::clone(&release),
        entered: Arc::clone(&entered),
        wake: Arc::clone(&wake),
    });
    let desc = grid_desc(
        1,
        1,
        4,
        Arc::new(ListIndex {
            locs: vec![Some(loc(0, 4))],
        }),
        blob,
        Missing::Background,
    );
    let spawn = CountSpawn::new();
    let core = engine(as_dec(&dec), Arc::clone(&spawn));
    let slide = state(desc);
    let stop = Arc::new(AtomicBool::new(false));
    let caller_wake = Arc::new(Mutex::new(None::<Waker>));
    let (core_a, slide_a, stop_a, wake_a) = (
        core.clone(),
        Arc::clone(&slide),
        Arc::clone(&stop),
        Arc::clone(&caller_wake),
    );
    let owner = thread::spawn(move || {
        block_on(async move {
            let job = ReadJob {
                slide: &slide_a,
                image: 0,
                level: 0,
                rect: Rect::new(0, 0, 4, 4),
                reduce: 0,
                cache: true,
            };
            let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
            let read_fut = read(&core_a, job, &mut window, Mode::Pool);
            let mut read_fut = pin!(read_fut);
            poll_fn(|cx| {
                *wake_a.lock().unwrap() = Some(cx.waker().clone());
                if stop_a.load(Ordering::SeqCst) {
                    return Poll::Ready(Ok(()));
                }
                read_fut.as_mut().poll(cx)
            })
            .await
        })
    });
    while entered.load(Ordering::SeqCst) == 0 {
        thread::yield_now();
    }
    let (tx, rx) = mpsc::channel();
    let (core_b, slide_b) = (core.clone(), Arc::clone(&slide));
    thread::spawn(move || {
        let buf = rgb(&core_b, &slide_b, Rect::new(0, 0, 4, 4), Mode::Caller);
        tx.send(buf).ok();
    });
    thread::sleep(Duration::from_millis(50));
    stop.store(true, Ordering::SeqCst);
    if let Some(w) = caller_wake.lock().unwrap().take() {
        w.wake();
    }
    release.store(true, Ordering::SeqCst);
    if let Some(w) = wake.lock().unwrap().take() {
        w.wake();
    }
    let buf = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("a waiter stayed blocked");
    assert_eq!(&buf[0..3], &pixel(0, 0, 0));
    owner.join().unwrap().unwrap();
    spawn.join();

    // The take-over: the producer that owns the claim is dropped while another read waits on it.
    let dec = pattern();
    let (blob, release, entered) = gate_blob();
    let desc = grid_desc(
        1,
        1,
        4,
        Arc::new(ListIndex {
            locs: vec![Some(loc(0, 4))],
        }),
        blob,
        Missing::Background,
    );
    let queue = Queue::new();
    let core = queued(as_dec(&dec), Arc::clone(&queue));
    let slide = state(desc);
    let rect = Rect::new(0, 0, 4, 4);
    let mut window_a = Window::new(PixelFormat::Rgb8, 4, 4);
    let mut read_a = Box::pin(read(
        &core,
        job_of(&slide, 0, rect),
        &mut window_a,
        Mode::Pool,
    ));
    assert!(poll_once(read_a.as_mut()));
    let mut producer_a = queue.take();
    assert!(poll_once(producer_a.as_mut()));
    assert_eq!(
        entered.load(Ordering::SeqCst),
        1,
        "the first producer holds the claim and waits in its fetch"
    );
    let mut window_b = Window::new(PixelFormat::Rgb8, 4, 4);
    let mut read_b = Box::pin(read(
        &core,
        job_of(&slide, 0, rect),
        &mut window_b,
        Mode::Pool,
    ));
    assert!(poll_once(read_b.as_mut()));
    let mut producer_b = queue.take();
    assert!(poll_once(producer_b.as_mut()));
    assert_eq!(
        entered.load(Ordering::SeqCst),
        1,
        "the second producer waits on the first one's claim"
    );
    drop(read_a);
    drop(producer_a);
    release.store(true, Ordering::SeqCst);
    block_on(producer_b);
    block_on(read_b).expect("the waiter takes the abandoned chunk over");
    assert!(is_tile(&window_b.buf, 0, 4));
    assert_eq!(entered.load(Ordering::SeqCst), 2, "the waiter fetched it");
    assert_eq!(dec.calls.load(Ordering::SeqCst), 1, "and decoded it once");
    assert!(
        core.cache(CacheClass::Chunks).get(&key0(0)).is_some(),
        "and published it"
    );
}

/// Counts the pieces a synthesizer composes.
struct Composes {
    inner: Down,
    composed: AtomicUsize,
}

impl Synthesize for Composes {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        self.inner.pieces(rect, out);
    }
    fn key(&self, piece: Rect) -> DerivedKey {
        self.inner.key(piece)
    }
    fn inputs(&self, piece: Rect, t: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        self.inner.inputs(piece, t)
    }
    fn compose(&self, piece: Rect, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        self.composed.fetch_add(1, Ordering::SeqCst);
        self.inner.compose(piece, got, cx)
    }
}

/// Cancellation: a producer whose read was dropped abandons the claims it has not
/// started and that nobody waits on. Here its one piece waits for an input another read owns;
/// the read is dropped; the input arrives. The producer must not compose the piece, and the
/// piece's claim is released: the next read composes it.
#[test]
fn a_dropped_pool_read_abandons_what_it_has_not_started() {
    let synth = Arc::new(Composes {
        inner: Down {
            from: u16::MAX,
            inputs: AtomicUsize::new(0),
            region: false,
        },
        composed: AtomicUsize::new(0),
    });
    let desc = derived_slide(
        vec![Arc::clone(&synth) as Arc<dyn Synthesize>],
        BytesBlob::warm(8),
    );
    let dec = pattern();
    let queue = Queue::new();
    let core = queued(as_dec(&dec), Arc::clone(&queue));
    let slide = state(desc);
    let rect = Rect::new(0, 0, 4, 4);
    let Claimed::Mine(input) = core.cache(CacheClass::Chunks).claim(key0(0)) else {
        panic!("the test owns the piece's input");
    };
    let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
    let mut reading = Box::pin(read(
        &core,
        job_of(&slide, 1, rect),
        &mut window,
        Mode::Pool,
    ));
    assert!(poll_once(reading.as_mut()));
    let mut producer = queue.take();
    assert!(poll_once(producer.as_mut()));
    assert_eq!(input.listeners(), 1, "the producer waits for the input");
    drop(reading);
    input.publish(Ok(pattern_chunk(0, 4))).unwrap();
    block_on(producer);
    assert_eq!(
        synth.composed.load(Ordering::SeqCst),
        0,
        "the producer of a dropped read composed a piece nobody waits for"
    );
    let (tx, rx) = mpsc::channel();
    {
        let (core, slide) = (core.clone(), Arc::clone(&slide));
        thread::spawn(move || {
            let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
            let done = block_on(read(
                &core,
                job_of(&slide, 1, rect),
                &mut window,
                Mode::Caller,
            ));
            tx.send(done.map(|()| window.buf)).ok();
        });
    }
    let buf = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the abandoned piece's claim was left in the table")
        .unwrap();
    assert!(is_tile(&buf, 0, 4));
    assert_eq!(synth.composed.load(Ordering::SeqCst), 1);
    assert_eq!(
        dec.calls.load(Ordering::SeqCst),
        0,
        "the input came from the cache"
    );
}

#[test]
fn stalled_future_does_not_block_others() {
    let dec = pattern();
    let desc = grid_desc(
        1,
        1,
        4,
        Arc::new(ListIndex {
            locs: vec![Some(loc(0, 4))],
        }),
        BytesBlob::warm(4),
        Missing::Background,
    );
    let spawn = CountSpawn::new();
    let core = engine(as_dec(&dec), Arc::clone(&spawn));
    let slide = state(desc);
    let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
    let mut stalled = pin!(read(
        &core,
        ReadJob {
            slide: &slide,
            image: 0,
            level: 0,
            rect: Rect::new(0, 0, 4, 4),
            reduce: 0,
            cache: true,
        },
        &mut window,
        Mode::Pool,
    ));
    // Polled once, never again: its producer runs detached and may already have sent the band
    // (then the first poll is Ready), or not. Either way the read below must not wait for it.
    let mut cx = Context::from_waker(Waker::noop());
    let _ = stalled.as_mut().poll(&mut cx);
    let (tx, rx) = mpsc::channel();
    let (core_b, slide_b) = (core.clone(), Arc::clone(&slide));
    thread::spawn(move || {
        tx.send(rgb(&core_b, &slide_b, Rect::new(0, 0, 4, 4), Mode::Caller))
            .ok();
    });
    let buf = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("a stalled pool read blocked the next one");
    assert_eq!(&buf[0..3], &pixel(0, 0, 0));
    spawn.join();
}

#[test]
fn fetch_is_one_batch() {
    let dec = pattern();
    let blob = BytesBlob::cold(16);
    let desc = grid_desc(
        2,
        2,
        4,
        Arc::new(ListIndex {
            locs: (0..4).map(|i| Some(loc(i, 4))).collect(),
        }),
        Arc::clone(&blob) as Arc<dyn Blob>,
        Missing::Background,
    );
    let spawn = CountSpawn::new();
    let core = engine(as_dec(&dec), Arc::clone(&spawn));
    let slide = state(desc);
    let _ = rgb(&core, &slide, Rect::new(0, 0, 8, 8), Mode::Caller);
    assert_eq!(
        blob.gets.load(Ordering::SeqCst),
        1,
        "a cold region is one get"
    );
    assert_eq!(blob.last_ranges.load(Ordering::SeqCst), 4);
    let _ = rgb(&core, &slide, Rect::new(0, 0, 8, 8), Mode::Pool);
    assert_eq!(
        blob.gets.load(Ordering::SeqCst),
        1,
        "a warm region fetches nothing"
    );
    spawn.join();
}

struct Down {
    from: u16,
    inputs: AtomicUsize,
    region: bool,
}

impl Synthesize for Down {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        if !rect.is_empty() {
            out.push(rect);
        }
    }
    fn key(&self, piece: Rect) -> DerivedKey {
        if self.region {
            let _ = piece;
            DerivedKey::Region
        } else {
            DerivedKey::Chunk(0)
        }
    }
    fn inputs(&self, piece: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        self.inputs.fetch_add(1, Ordering::SeqCst);
        Ok(vec![if self.from == u16::MAX {
            Input::Stored {
                level: 0,
                kind: ChunkKind::Pixels { reduce: 0 },
                index: 0,
                loc: loc(0, piece.w.max(piece.h).max(1)),
            }
        } else {
            Input::Read {
                level: self.from,
                rect: piece,
                alpha: false,
                reduce: 0,
                fallback: false,
            }
        }])
    }
    fn compose(&self, piece: Rect, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        let data = match got.first().map(Arc::as_ref) {
            Some(Chunk::U8 { data, .. }) => data.as_slice().to_vec(),
            _ => vec![0; piece.w as usize * piece.h as usize * 3],
        };
        Ok(Chunk::U8 {
            size: piece.size(),
            layout: SampleLayout::RGB8,
            data: cx.bufs.pixels_from(&data),
        })
    }
}

fn derived_slide(layers: Vec<Arc<dyn Synthesize>>, blob: Arc<dyn Blob>) -> SlideDesc {
    let extent = Extent { w: 8, h: 8 };
    let tile = Size { w: 4, h: 4 };
    let mut levels = vec![level(
        extent,
        tile,
        Layout::Grid {
            grid: Grid {
                extent,
                tile,
                origin: Point::default(),
                clipped_edge: true,
            },
            index: Arc::new(ListIndex {
                locs: vec![
                    Some(loc(0, 4)),
                    Some(loc(1, 4)),
                    Some(loc(2, 4)),
                    Some(loc(3, 4)),
                ],
            }),
        },
        Missing::Background,
    )];
    for synth in layers {
        levels.push(level(
            extent,
            tile,
            Layout::Derived(synth),
            Missing::Background,
        ));
    }
    SlideDesc {
        identity: SlideIdentity {
            driver: "test",
            location: "mem".into(),
            versions: vec![None],
            limits: None,
        },
        meta: meta(),
        properties: BTreeMap::new(),
        images: vec![ImageDesc {
            plane: Plane::default(),
            layout: SampleLayout::RGB8,
            background: [9, 8, 7],
            levels,
        }],
        associated: Vec::new(),
        icc: None,
        blobs: vec![blob],
        profile: crate::core::io::ProfileId(0),
    }
}

#[test]
fn derived_inputs_resolve_bottom_up() {
    let dec = pattern();
    let d1 = Arc::new(Down {
        from: 0,
        inputs: AtomicUsize::new(0),
        region: false,
    });
    let d2 = Arc::new(Down {
        from: 1,
        inputs: AtomicUsize::new(0),
        region: false,
    });
    let desc = derived_slide(
        vec![d1, Arc::clone(&d2) as Arc<dyn Synthesize>],
        BytesBlob::warm(8),
    );
    let spawn = CountSpawn::new();
    let core = engine(as_dec(&dec), Arc::clone(&spawn));
    let slide = state(desc);
    let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
    block_on(read(
        &core,
        ReadJob {
            slide: &slide,
            image: 0,
            level: 2,
            rect: Rect::new(0, 0, 4, 4),
            reduce: 0,
            cache: true,
        },
        &mut window,
        Mode::Caller,
    ))
    .unwrap();
    assert_eq!(&window.buf[0..3], &pixel(0, 0, 0));

    let limits = Limits {
        derive_depth: 1,
        ..Limits::default()
    };
    let core = with_limits(
        as_dec(&pattern()),
        spawn.clone(),
        limits,
        Tuning::default().band_bytes,
        32 << 20,
    );
    let err = block_on(read(
        &core,
        ReadJob {
            slide: &slide,
            image: 0,
            level: 2,
            rect: Rect::new(0, 0, 4, 4),
            reduce: 0,
            cache: false,
        },
        &mut Window::new(PixelFormat::Rgb8, 4, 4),
        Mode::Pool,
    ))
    .unwrap_err();
    match err {
        Error::LimitExceeded {
            limit: Limit::DeriveDepth,
            ..
        } => {}
        other => panic!("expected derive_depth, got {other}"),
    }
    let _ = d2;
    spawn.join();
}

/// A derived level made by a nested read (`Input::Read`) of a level with a missing tile, on a
/// background that is not black: the gap of the nested read is the image's background, not
/// zeros, in both modes.
#[test]
fn a_nested_read_fills_its_gaps_with_the_background() {
    let down = Arc::new(Down {
        from: 0,
        inputs: AtomicUsize::new(0),
        region: false,
    });
    let mut desc = derived_slide(vec![down], BytesBlob::warm(8));
    let extent = Extent { w: 8, h: 8 };
    let tile = Size { w: 4, h: 4 };
    // level 0 without its tile 1 (x 4..8, y 0..4)
    desc.images[0].levels[0] = level(
        extent,
        tile,
        Layout::Grid {
            grid: Grid {
                extent,
                tile,
                origin: Point::default(),
                clipped_edge: true,
            },
            index: Arc::new(ListIndex {
                locs: vec![Some(loc(0, 4)), None, Some(loc(2, 4)), Some(loc(3, 4))],
            }),
        },
        Missing::Background,
    );
    let spawn = CountSpawn::new();
    let core = engine(as_dec(&pattern()), Arc::clone(&spawn));
    let slide = state(desc);
    for mode in [Mode::Caller, Mode::Pool] {
        core.cache(CacheClass::Chunks).clear();
        let mut window = Window::new(PixelFormat::Rgb8, 8, 8);
        block_on(read(
            &core,
            job_of(&slide, 1, Rect::new(0, 0, 8, 8)),
            &mut window,
            mode,
        ))
        .unwrap();
        let at = |x: usize, y: usize| &window.buf[(y * 8 + x) * 3..(y * 8 + x) * 3 + 3];
        assert_eq!(at(0, 0), pixel(0, 0, 0), "{mode:?}: tile 0");
        assert_eq!(at(4, 4), pixel(3, 0, 0), "{mode:?}: tile 3");
        for y in 0..4 {
            for x in 4..8 {
                assert_eq!(at(x, y), [9, 8, 7], "{mode:?}: the gap at {x},{y}");
            }
        }
    }
    spawn.join();
}

/// A piece that reads level 0 two pixels down and right of itself, with alpha, and paints
/// `[1, 2, 3]` where level 0 has no data.
struct Shifted;

impl Synthesize for Shifted {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        out.push(rect);
    }
    fn key(&self, _: Rect) -> DerivedKey {
        DerivedKey::Uncached
    }
    fn inputs(&self, piece: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        Ok(vec![Input::Read {
            level: 0,
            rect: Rect::new(piece.x + 2, piece.y + 2, piece.w, piece.h),
            alpha: true,
            reduce: 0,
            fallback: false,
        }])
    }
    fn compose(&self, piece: Rect, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        let Some(Chunk::U8 { size, layout, data }) = got.first().map(Arc::as_ref) else {
            panic!("pixels");
        };
        assert_eq!(*size, piece.size());
        assert_eq!(layout.channels, 4, "an RGBA window");
        let rgb: Vec<u8> = data
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| {
                if p[3] == 255 {
                    [p[0], p[1], p[2]]
                } else {
                    assert_eq!(p, &[0, 0, 0, 0], "no data is transparent black");
                    [1, 2, 3]
                }
            })
            .collect();
        Ok(Chunk::U8 {
            size: piece.size(),
            layout: SampleLayout::RGB8,
            data: cx.bufs.pixels_from(&rgb),
        })
    }
}

/// A nested read with alpha says where the other level has no data: its missing tile and the
/// pixels past its edges are transparent black, the rest opaque, in both modes.
#[test]
fn a_nested_read_with_alpha_shows_where_there_is_no_data() {
    let mut desc = derived_slide(vec![Arc::new(Shifted)], BytesBlob::warm(8));
    let extent = Extent { w: 8, h: 8 };
    let tile = Size { w: 4, h: 4 };
    desc.images[0].levels[0] = level(
        extent,
        tile,
        Layout::Grid {
            grid: Grid {
                extent,
                tile,
                origin: Point::default(),
                clipped_edge: true,
            },
            index: Arc::new(ListIndex {
                locs: vec![Some(loc(0, 4)), None, Some(loc(2, 4)), Some(loc(3, 4))],
            }),
        },
        Missing::Background,
    );
    let spawn = CountSpawn::new();
    let core = engine(as_dec(&pattern()), Arc::clone(&spawn));
    let slide = state(desc);
    for mode in [Mode::Caller, Mode::Pool] {
        core.cache(CacheClass::Chunks).clear();
        let mut window = Window::new(PixelFormat::Rgb8, 8, 8);
        block_on(read(
            &core,
            job_of(&slide, 1, Rect::new(0, 0, 8, 8)),
            &mut window,
            mode,
        ))
        .unwrap();
        for y in 0..8u32 {
            for x in 0..8u32 {
                let (sx, sy) = (x + 2, y + 2);
                let want = if sx >= 8 || sy >= 8 || (sx >= 4 && sy < 4) {
                    [1, 2, 3]
                } else {
                    let t = u64::from((sy / 4) * 2 + sx / 4);
                    pixel(t, sx % 4, sy % 4)
                };
                let at = ((y * 8 + x) * 3) as usize;
                assert_eq!(window.buf[at..at + 3], want, "{mode:?} at {x},{y}");
            }
        }
    }
    spawn.join();
}

#[test]
fn bands_bound_memory() {
    let dec = Arc::new(PatternDec {
        calls: AtomicUsize::new(0),
        by_index: Mutex::new(Vec::new()),
        fail: AtomicUsize::new(0),
        hold: None,
    });
    let cols = 4u32;
    let rows = 8u32;
    let tile = 8u32;
    let desc = grid_desc(
        cols,
        rows,
        tile,
        Arc::new(ListIndex {
            locs: (0..u64::from(cols * rows))
                .map(|i| Some(loc(i, tile)))
                .collect(),
        }),
        BytesBlob::warm((cols * rows) as usize + 4),
        Missing::Background,
    );
    let spawn = CountSpawn::new();
    // One row of decoded pixels, so a read that kept every row would hold eight times as much.
    let row_bytes = u64::from(cols) * u64::from(tile) * u64::from(tile) * 3;
    let core = with_limits(
        as_dec(&dec),
        Arc::clone(&spawn),
        Limits::default(),
        row_bytes,
        0,
    );
    let slide = state(desc);
    let buf = rgb(
        &core,
        &slide,
        Rect::new(0, 0, cols * tile, rows * tile),
        Mode::Caller,
    );
    assert_eq!(&buf[0..3], &pixel(0, 0, 0));
    // The decoder takes every chunk's buffer from the core's pool: its peak is what the read
    // held at once. A chunk is `tile * tile * 3` bytes, under the size the pool rounds.
    let weight = (tile * tile * 3) as usize;
    // what the chunk cache keeps is not the read's
    core.cache(CacheClass::Chunks).clear();
    let (live, peak) = core.bufs().live_and_peak();
    assert!(peak > 0, "no chunk was counted");
    let chunks = peak / weight;
    assert!(
        chunks <= cols as usize,
        "held {chunks} chunks, one band is {cols}"
    );
    assert_eq!(live, 0, "a band was kept after the read");
    spawn.join();
}

#[test]
fn region_piece_is_claimed_before_inputs() {
    let dec = pattern();
    let down = Arc::new(Down {
        from: u16::MAX,
        inputs: AtomicUsize::new(0),
        region: true,
    });
    let desc = derived_slide(
        vec![Arc::clone(&down) as Arc<dyn Synthesize>],
        BytesBlob::warm(8),
    );
    let spawn = CountSpawn::new();
    let core = engine(as_dec(&dec), Arc::clone(&spawn));
    let slide = state(desc);
    let rect = Rect::new(0, 0, 4, 4);
    let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
    let job = ReadJob {
        slide: &slide,
        image: 0,
        level: 1,
        rect,
        reduce: 0,
        cache: true,
    };
    block_on(read(&core, job, &mut window, Mode::Caller)).unwrap();
    assert_eq!(down.inputs.load(Ordering::SeqCst), 1);
    let job = ReadJob {
        slide: &slide,
        image: 0,
        level: 1,
        rect,
        reduce: 0,
        cache: true,
    };
    block_on(read(&core, job, &mut window, Mode::Pool)).unwrap();
    assert_eq!(
        down.inputs.load(Ordering::SeqCst),
        1,
        "a cached region piece must not ask for its inputs"
    );
    spawn.join();
}

#[test]
fn region_synthesis_decodes_each_input_once() {
    let dec = pattern();
    let down = Arc::new(Down {
        from: u16::MAX,
        inputs: AtomicUsize::new(0),
        region: true,
    });
    let desc = derived_slide(vec![down], BytesBlob::warm(8));
    let spawn = CountSpawn::new();
    let core = engine(as_dec(&dec), Arc::clone(&spawn));
    let slide = state(desc);
    let start = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for rect in [Rect::new(0, 0, 4, 4), Rect::new(2, 0, 4, 4)] {
        let (core, slide, start) = (core.clone(), Arc::clone(&slide), Arc::clone(&start));
        handles.push(thread::spawn(move || {
            start.wait();
            let mut window = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
            block_on(read(
                &core,
                ReadJob {
                    slide: &slide,
                    image: 0,
                    level: 1,
                    rect,
                    reduce: 0,
                    cache: true,
                },
                &mut window,
                Mode::Caller,
            ))
            .unwrap();
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    let seen = dec.by_index.lock().unwrap().clone();
    assert_eq!(
        seen.iter().filter(|i| **i == 0).count(),
        1,
        "a shared stored input was decoded more than once: {seen:?}"
    );
    spawn.join();
}

#[test]
fn unpackable_region_is_counted() {
    let dec = pattern();
    let down = Arc::new(Down {
        from: u16::MAX,
        inputs: AtomicUsize::new(0),
        region: true,
    });
    let desc = derived_slide(
        vec![Arc::clone(&down) as Arc<dyn Synthesize>],
        BytesBlob::warm(8),
    );
    let spawn = CountSpawn::new();
    let core = engine(as_dec(&dec), Arc::clone(&spawn));
    let slide = state(desc);
    let rect = Rect::new(1 << 20, 0, 2, 2);
    assert!(pack_region(rect).is_none());
    for _ in 0..2 {
        let mut window = Window::new(PixelFormat::Rgb8, 2, 2);
        block_on(read(
            &core,
            ReadJob {
                slide: &slide,
                image: 0,
                level: 1,
                rect,
                reduce: 0,
                cache: true,
            },
            &mut window,
            Mode::Caller,
        ))
        .unwrap();
        assert_eq!(&window.buf[0..3], &pixel(0, 0, 0));
    }
    assert_eq!(
        down.inputs.load(Ordering::SeqCst),
        2,
        "an unpackable piece was cached"
    );
    assert!(
        core.stats().chunks.uncached_regions >= 1,
        "uncached regions were not counted"
    );
    spawn.join();
}

/// N reads that wait on a chunk whose decode fails each get `Error::Shared`, of the owner's
/// kind: first `Caller` waiters on their own threads, then `Pool` waiters polled by the test.
/// Each `Pool` waiter retries alone, so the one that claims the chunk again is the only
/// listener of its own failure: its error is shared too.
#[test]
fn shared_error_reaches_every_waiter() {
    let hold = Hold::new();
    let dec = Arc::new(PatternDec {
        calls: AtomicUsize::new(0),
        by_index: Mutex::new(Vec::new()),
        fail: AtomicUsize::new(u32::MAX as usize),
        hold: Some(Arc::clone(&hold)),
    });
    let desc = grid_desc(
        1,
        1,
        4,
        Arc::new(ListIndex {
            locs: vec![Some(loc(0, 4))],
        }),
        BytesBlob::warm(4),
        Missing::Background,
    );
    let spawn = CountSpawn::new();
    let core = engine(dec.clone(), Arc::clone(&spawn));
    let slide = state(desc);
    let (core_o, slide_o) = (core.clone(), Arc::clone(&slide));
    let owner = thread::spawn(move || {
        block_on(read(
            &core_o,
            ReadJob {
                slide: &slide_o,
                image: 0,
                level: 0,
                rect: Rect::new(0, 0, 4, 4),
                reduce: 0,
                cache: true,
            },
            &mut Window::new(PixelFormat::Rgb8, 4, 4),
            Mode::Caller,
        ))
    });
    while hold.entered.load(Ordering::SeqCst) == 0 {
        thread::yield_now();
    }
    let start = Arc::new(Barrier::new(4));
    let mut waiters = Vec::new();
    for _ in 0..4 {
        let (core, slide, start) = (core.clone(), Arc::clone(&slide), Arc::clone(&start));
        waiters.push(thread::spawn(move || {
            start.wait();
            block_on(read(
                &core,
                ReadJob {
                    slide: &slide,
                    image: 0,
                    level: 0,
                    rect: Rect::new(0, 0, 4, 4),
                    reduce: 0,
                    cache: true,
                },
                &mut Window::new(PixelFormat::Rgb8, 4, 4),
                Mode::Caller,
            ))
        }));
    }
    thread::sleep(Duration::from_millis(50));
    hold.go();
    let owner_err = owner.join().unwrap().unwrap_err();
    assert!(owner_err.to_string().contains("bad tile"), "{owner_err}");
    let mut kinds = Vec::new();
    for handle in waiters {
        let err = handle.join().unwrap().unwrap_err();
        assert!(matches!(err, Error::Shared(_)), "waiter got {err}");
        kinds.push(err.kind());
    }
    assert!(
        kinds
            .iter()
            .all(|k| *k == kinds[0] && *k == ErrorKind::BadInput)
    );
    spawn.join();

    let hold = Hold::new();
    let dec = Arc::new(PatternDec {
        calls: AtomicUsize::new(0),
        by_index: Mutex::new(Vec::new()),
        fail: AtomicUsize::new(u32::MAX as usize),
        hold: Some(Arc::clone(&hold)),
    });
    let desc = grid_desc(
        1,
        1,
        4,
        Arc::new(ListIndex {
            locs: vec![Some(loc(0, 4))],
        }),
        BytesBlob::warm(4),
        Missing::Background,
    );
    let queue = Queue::new();
    let core = queued(as_dec(&dec), Arc::clone(&queue));
    let slide = state(desc);
    let rect = Rect::new(0, 0, 4, 4);
    let owner = {
        let (core, slide) = (core.clone(), Arc::clone(&slide));
        thread::spawn(move || {
            let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
            block_on(read(
                &core,
                job_of(&slide, 0, rect),
                &mut window,
                Mode::Caller,
            ))
        })
    };
    while hold.entered.load(Ordering::SeqCst) == 0 {
        thread::yield_now();
    }
    let mut windows: Vec<Window> = (0..4)
        .map(|_| Window::new(PixelFormat::Rgb8, 4, 4))
        .collect();
    let mut waiters = Vec::new();
    for window in &mut windows {
        let mut reading = Box::pin(read(&core, job_of(&slide, 0, rect), window, Mode::Pool));
        assert!(poll_once(reading.as_mut()));
        let mut producer = queue.take();
        assert!(
            poll_once(producer.as_mut()),
            "the producer waits on the owner"
        );
        waiters.push((reading, producer));
    }
    hold.go();
    let owner_err = owner.join().unwrap().unwrap_err();
    assert_eq!(owner_err.kind(), ErrorKind::BadInput, "{owner_err}");
    for (i, (reading, producer)) in waiters.into_iter().enumerate() {
        block_on(producer);
        let err = block_on(reading).unwrap_err();
        assert!(matches!(err, Error::Shared(_)), "waiter {i} got {err}");
        assert_eq!(err.kind(), ErrorKind::BadInput, "waiter {i}");
    }
}

/// A derived level of 4 x 4 pieces with no inputs, cached by cell (`x / 4 + 2 * (y / 4)` on the
/// 8 x 8 level of `derived_slide`). The piece of cell `bad` fails to compose.
struct FailsOne {
    bad: u64,
}

fn cell_of(piece: Rect) -> u64 {
    u64::try_from(piece.x / 4 + 2 * (piece.y / 4)).unwrap_or(u64::MAX)
}

impl Synthesize for FailsOne {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        let (x0, y0) = (rect.x.div_euclid(4).max(0), rect.y.div_euclid(4).max(0));
        let x1 = (rect.x_end() + 3).div_euclid(4);
        let y1 = (rect.y + i64::from(rect.h) + 3).div_euclid(4);
        for cy in y0..y1 {
            for cx in x0..x1 {
                out.push(Rect::new(cx * 4, cy * 4, 4, 4));
            }
        }
    }
    fn key(&self, piece: Rect) -> DerivedKey {
        DerivedKey::Chunk(cell_of(piece))
    }
    fn inputs(&self, _: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        Ok(Vec::new())
    }
    fn compose(&self, piece: Rect, _: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        if cell_of(piece) == self.bad {
            return Err(corrupt(CorruptKind::Other, "bad piece"));
        }
        Ok(Chunk::U8 {
            size: piece.size(),
            layout: SampleLayout::RGB8,
            data: cx
                .bufs
                .pixels_from(&vec![6u8; piece.w as usize * piece.h as usize * 3]),
        })
    }
}

/// Piece `cell` of the derived level 1 of `slide`, as the core keys it.
fn piece_key(slide: &super::SlideState, cell: u64) -> ChunkKey {
    ChunkKey {
        slide: slide.id,
        image: 0,
        level: 1,
        kind: ChunkKind::Derived { variant: 0 },
        index: cell,
    }
}

/// Pieces composed in one pass are all published before the first error
/// returns. Here four pieces compose together and the second one fails: the read fails, and the
/// other three are in the cache. Returning at the failure would abandon the pieces after it.
#[test]
fn a_failed_compose_does_not_drop_the_others() {
    for mode in [Mode::Caller, Mode::Pool] {
        let desc = derived_slide(vec![Arc::new(FailsOne { bad: 1 })], BytesBlob::warm(8));
        let spawn = CountSpawn::new();
        let core = engine(as_dec(&pattern()), Arc::clone(&spawn));
        let slide = state(desc);
        let mut window = Window::new(PixelFormat::Rgb8, 8, 8);
        let err = block_on(read(
            &core,
            job_of(&slide, 1, Rect::new(0, 0, 8, 8)),
            &mut window,
            mode,
        ))
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::BadInput, "{mode:?}: {err}");
        let cache = core.cache(CacheClass::Chunks);
        for cell in [0, 2, 3] {
            assert!(
                cache.get(&piece_key(&slide, cell)).is_some(),
                "{mode:?}: piece {cell} was dropped with the failure"
            );
        }
        assert!(
            cache.get(&piece_key(&slide, 1)).is_none(),
            "{mode:?}: an error is not cached"
        );
        spawn.join();
    }
}

/// Cancellation: a producer abandons only the chunks no waiter is left for. Here the
/// read is dropped while its piece waits for an input, but another waiter listens on the
/// piece's claim. Once the input arrives the producer composes and publishes the piece, and the
/// waiter gets it: abandoning it would send the waiter back to claim and produce it again.
#[test]
fn a_dropped_pool_read_still_produces_what_another_waits_for() {
    let synth = Arc::new(Composes {
        inner: Down {
            from: u16::MAX,
            inputs: AtomicUsize::new(0),
            region: false,
        },
        composed: AtomicUsize::new(0),
    });
    let desc = derived_slide(
        vec![Arc::clone(&synth) as Arc<dyn Synthesize>],
        BytesBlob::warm(8),
    );
    let dec = pattern();
    let queue = Queue::new();
    let core = queued(as_dec(&dec), Arc::clone(&queue));
    let slide = state(desc);
    let Claimed::Mine(input) = core.cache(CacheClass::Chunks).claim(key0(0)) else {
        panic!("the test owns the piece's input");
    };
    let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
    let mut reading = Box::pin(read(
        &core,
        job_of(&slide, 1, Rect::new(0, 0, 4, 4)),
        &mut window,
        Mode::Pool,
    ));
    assert!(poll_once(reading.as_mut()));
    let mut producer = queue.take();
    assert!(poll_once(producer.as_mut()));
    assert_eq!(input.listeners(), 1, "the producer waits for the input");
    let piece = piece_key(&slide, 0);
    let Claimed::Theirs(waiter) = core.cache(CacheClass::Chunks).claim(piece) else {
        panic!("the producer owns the piece");
    };
    drop(reading);
    input.publish(Ok(pattern_chunk(0, 4))).unwrap();
    block_on(producer);
    assert_eq!(
        synth.composed.load(Ordering::SeqCst),
        1,
        "the producer of a dropped read abandoned a piece another read waits for"
    );
    match block_on(waiter) {
        Outcome::Ready(chunk) => match chunk.as_ref() {
            Chunk::U8 { data, .. } => assert!(is_tile(data.as_slice(), 0, 4)),
            _ => panic!("the piece is not 8-bit"),
        },
        Outcome::Failed(err) => panic!("the waiter got an error: {err}"),
        Outcome::Abandoned => panic!("the waiter's piece was abandoned"),
    }
    assert!(core.cache(CacheClass::Chunks).get(&piece).is_some());
    assert_eq!(
        dec.calls.load(Ordering::SeqCst),
        0,
        "the input came from the test"
    );
}

/// Claims resolve: a read that fails publishes its error on every claim it still
/// holds. Here the piece's input fails to decode while another read waits on the piece: the
/// waiter gets the decode error. Dropping the piece's claim with the failed read would tell it
/// `Abandoned`, and after three such rounds a waiter returned "the read was cancelled" (the
/// iSyntax test `bad_codeblocks_fail_cleanly`, four threads on one damaged tile).
#[test]
fn a_failed_read_publishes_its_error_on_the_pieces_it_holds() {
    // `Pool`: the producer's decode runs on a pool thread, held until the test has claimed.
    let hold = Hold::new();
    let dec = Arc::new(PatternDec {
        calls: AtomicUsize::new(0),
        by_index: Mutex::new(Vec::new()),
        fail: AtomicUsize::new(u32::MAX as usize),
        hold: Some(Arc::clone(&hold)),
    });
    let desc = derived_slide(
        vec![Arc::new(Down {
            from: u16::MAX,
            inputs: AtomicUsize::new(0),
            region: false,
        })],
        BytesBlob::warm(8),
    );
    let queue = Queue::new();
    let core = queued(as_dec(&dec), Arc::clone(&queue));
    let slide = state(desc);
    let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
    let mut reading = Box::pin(read(
        &core,
        job_of(&slide, 1, Rect::new(0, 0, 4, 4)),
        &mut window,
        Mode::Pool,
    ));
    assert!(poll_once(reading.as_mut()));
    let mut producer = queue.take();
    assert!(
        poll_once(producer.as_mut()),
        "the producer waits for its decode"
    );
    let cache = core.cache(CacheClass::Chunks);
    let Claimed::Theirs(piece) = cache.claim(piece_key(&slide, 0)) else {
        panic!("the producer owns the piece");
    };
    let Claimed::Theirs(input) = cache.claim(key0(0)) else {
        panic!("the producer owns the piece's input");
    };
    hold.go();
    block_on(producer);
    let err = block_on(reading).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::BadInput, "{err}");
    for (what, waiter) in [("input", input), ("piece", piece)] {
        match block_on(waiter) {
            Outcome::Failed(e) => {
                assert_eq!(e.kind(), ErrorKind::BadInput, "{what}: {e}");
                assert!(e.to_string().ends_with("bad tile"), "{what}: {e}");
            }
            Outcome::Ready(_) => panic!("the {what} was produced"),
            Outcome::Abandoned => panic!("the {what} was abandoned by a read that failed"),
        }
    }
    assert!(
        cache.get(&piece_key(&slide, 0)).is_none(),
        "an error is not cached"
    );
    assert_eq!(dec.calls.load(Ordering::SeqCst), 1);

    // `Caller`: the owner's thread decodes inline; the test claims while that decode is held.
    let hold = Hold::new();
    let dec = Arc::new(PatternDec {
        calls: AtomicUsize::new(0),
        by_index: Mutex::new(Vec::new()),
        fail: AtomicUsize::new(u32::MAX as usize),
        hold: Some(Arc::clone(&hold)),
    });
    let desc = derived_slide(
        vec![Arc::new(Down {
            from: u16::MAX,
            inputs: AtomicUsize::new(0),
            region: false,
        })],
        BytesBlob::warm(8),
    );
    let spawn = CountSpawn::new();
    let core = engine(as_dec(&dec), Arc::clone(&spawn));
    let slide = state(desc);
    let owner = {
        let (core, slide) = (core.clone(), Arc::clone(&slide));
        thread::spawn(move || {
            let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
            block_on(read(
                &core,
                job_of(&slide, 1, Rect::new(0, 0, 4, 4)),
                &mut window,
                Mode::Caller,
            ))
        })
    };
    while hold.entered.load(Ordering::SeqCst) == 0 {
        thread::yield_now();
    }
    let Claimed::Theirs(piece) = core.cache(CacheClass::Chunks).claim(piece_key(&slide, 0)) else {
        panic!("the owner holds the piece while it decodes");
    };
    hold.go();
    let err = owner.join().unwrap().unwrap_err();
    assert_eq!(err.kind(), ErrorKind::BadInput, "{err}");
    match block_on(piece) {
        Outcome::Failed(e) => assert!(e.to_string().ends_with("bad tile"), "{e}"),
        Outcome::Ready(_) => panic!("the piece was produced"),
        Outcome::Abandoned => panic!("Caller: the piece was abandoned by a read that failed"),
    }
    spawn.join();
}

/// A blob whose fetch waits until `open`, then fails.
struct FailingFetch {
    open: AtomicBool,
    entered: AtomicUsize,
    wake: Mutex<Option<Waker>>,
}

impl FailingFetch {
    fn new() -> Arc<FailingFetch> {
        Arc::new(FailingFetch {
            open: AtomicBool::new(false),
            entered: AtomicUsize::new(0),
            wake: Mutex::new(None),
        })
    }

    /// Lets the fetch end. `open` and the waker are read and set under one lock, so the fetch
    /// either sees `open` or leaves a waker that this call wakes.
    fn release(&self) {
        let waker = {
            let mut wake = self.wake.lock().unwrap();
            self.open.store(true, Ordering::SeqCst);
            wake.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl Blob for FailingFetch {
    fn len(&self) -> u64 {
        8
    }
    fn version(&self) -> Option<Version> {
        None
    }
    fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
        None
    }
    fn get<'a>(&'a self, _: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        Box::pin(async move {
            self.entered.fetch_add(1, Ordering::SeqCst);
            poll_fn(|cx| {
                let mut wake = self.wake.lock().unwrap();
                if self.open.load(Ordering::SeqCst) {
                    Poll::Ready(())
                } else {
                    *wake = Some(cx.waker().clone());
                    Poll::Pending
                }
            })
            .await;
            Err(Error::Io(std::io::Error::other("fetch failed")))
        })
    }
}

/// The derived level 1 of `derived_slide`: one piece over the stored chunk 0 of level 0.
fn down_from_level_0() -> Down {
    Down {
        from: u16::MAX,
        inputs: AtomicUsize::new(0),
        region: false,
    }
}

/// Asserts that a waiter got the read's error, not a chunk and not `Abandoned`.
fn assert_failed_with(what: &str, waiter: impl Future<Output = Outcome>, message: &str) {
    match block_on(waiter) {
        Outcome::Failed(e) => assert!(e.to_string().ends_with(message), "{what}: {e}"),
        Outcome::Ready(_) => panic!("the {what} was produced"),
        Outcome::Abandoned => panic!("the {what} was abandoned by a read that failed"),
    }
}

/// A failed read publishes its error on the inputs it holds, not only on its pieces. Here the
/// fetch of the piece's input fails while one read waits on the piece and another on the
/// input: both get the fetch error. Dropping the input's claim tells its waiter `Abandoned`.
/// `Pool` and `Caller`.
#[test]
fn a_failed_fetch_publishes_its_error_on_the_inputs_and_pieces_it_holds() {
    // `Pool`: the producer is polled on this thread until it waits in its fetch.
    let blob = FailingFetch::new();
    let desc = derived_slide(vec![Arc::new(down_from_level_0())], blob.clone());
    let queue = Queue::new();
    let core = queued(as_dec(&pattern()), Arc::clone(&queue));
    let slide = state(desc);
    let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
    let mut reading = Box::pin(read(
        &core,
        job_of(&slide, 1, Rect::new(0, 0, 4, 4)),
        &mut window,
        Mode::Pool,
    ));
    assert!(poll_once(reading.as_mut()));
    let mut producer = queue.take();
    assert!(
        poll_once(producer.as_mut()),
        "the producer waits in its fetch"
    );
    assert_eq!(blob.entered.load(Ordering::SeqCst), 1);
    let cache = core.cache(CacheClass::Chunks);
    let Claimed::Theirs(piece) = cache.claim(piece_key(&slide, 0)) else {
        panic!("the producer owns the piece");
    };
    let Claimed::Theirs(input) = cache.claim(key0(0)) else {
        panic!("the producer owns the piece's input");
    };
    blob.release();
    block_on(producer);
    let err = block_on(reading).unwrap_err();
    assert!(err.to_string().ends_with("fetch failed"), "{err}");
    assert_failed_with("input", input, "fetch failed");
    assert_failed_with("piece", piece, "fetch failed");

    // `Caller`: the owner's thread fetches inline; the test claims while that fetch waits.
    let blob = FailingFetch::new();
    let desc = derived_slide(vec![Arc::new(down_from_level_0())], blob.clone());
    let spawn = CountSpawn::new();
    let core = engine(as_dec(&pattern()), Arc::clone(&spawn));
    let slide = state(desc);
    let owner = {
        let (core, slide) = (core.clone(), Arc::clone(&slide));
        thread::spawn(move || {
            let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
            block_on(read(
                &core,
                job_of(&slide, 1, Rect::new(0, 0, 4, 4)),
                &mut window,
                Mode::Caller,
            ))
        })
    };
    while blob.entered.load(Ordering::SeqCst) == 0 {
        thread::yield_now();
    }
    let cache = core.cache(CacheClass::Chunks);
    let Claimed::Theirs(piece) = cache.claim(piece_key(&slide, 0)) else {
        panic!("the owner holds the piece while it fetches");
    };
    let Claimed::Theirs(input) = cache.claim(key0(0)) else {
        panic!("the owner holds the piece's input while it fetches");
    };
    blob.release();
    let err = owner.join().unwrap().unwrap_err();
    assert!(err.to_string().ends_with("fetch failed"), "{err}");
    assert_failed_with("input", input, "fetch failed");
    assert_failed_with("piece", piece, "fetch failed");
    spawn.join();
}

/// A synthesizer whose `inputs` waits for the test, then fails: a plan error while the read
/// already holds the piece.
struct FailsInputs {
    hold: Arc<Hold>,
}

impl Synthesize for FailsInputs {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        if !rect.is_empty() {
            out.push(rect);
        }
    }
    fn key(&self, _: Rect) -> DerivedKey {
        DerivedKey::Chunk(0)
    }
    fn inputs(&self, _: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        self.hold.entered.fetch_add(1, Ordering::SeqCst);
        self.hold.wait();
        Err(PlanError::Fail(corrupt(CorruptKind::Other, "no inputs")))
    }
    fn compose(&self, _: Rect, _: &[Arc<Chunk>], _: &DecodeCx<'_>) -> Result<Chunk> {
        unreachable!("the inputs failed")
    }
}

/// A read whose plan fails after it claimed a piece publishes the plan error on that piece.
#[test]
fn a_failed_plan_publishes_its_error_on_the_pieces_it_holds() {
    let hold = Hold::new();
    let desc = derived_slide(
        vec![Arc::new(FailsInputs {
            hold: Arc::clone(&hold),
        })],
        BytesBlob::warm(8),
    );
    let spawn = CountSpawn::new();
    let core = engine(as_dec(&pattern()), Arc::clone(&spawn));
    let slide = state(desc);
    let owner = {
        let (core, slide) = (core.clone(), Arc::clone(&slide));
        thread::spawn(move || {
            let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
            block_on(read(
                &core,
                job_of(&slide, 1, Rect::new(0, 0, 4, 4)),
                &mut window,
                Mode::Caller,
            ))
        })
    };
    while hold.entered.load(Ordering::SeqCst) == 0 {
        thread::yield_now();
    }
    let Claimed::Theirs(piece) = core.cache(CacheClass::Chunks).claim(piece_key(&slide, 0)) else {
        panic!("the owner holds the piece while it plans");
    };
    hold.go();
    let err = owner.join().unwrap().unwrap_err();
    assert!(err.to_string().ends_with("no inputs"), "{err}");
    assert_failed_with("piece", piece, "no inputs");
    spawn.join();
}

/// `Down` with an uncached piece: the piece holds no claim, its stored input does.
struct UncachedDown(Down);

impl Synthesize for UncachedDown {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        self.0.pieces(rect, out)
    }
    fn key(&self, _: Rect) -> DerivedKey {
        DerivedKey::Uncached
    }
    fn inputs(
        &self,
        piece: Rect,
        tables: &Tables<'_>,
    ) -> std::result::Result<Vec<Input>, PlanError> {
        self.0.inputs(piece, tables)
    }
    fn compose(&self, piece: Rect, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        self.0.compose(piece, got, cx)
    }
}

/// A failed read that holds only an input claim still publishes its error on it. Here the piece
/// is uncached, so only its stored input is claimed; the input's fetch fails while another read
/// waits on the input: that read gets the fetch error, not `Abandoned`.
#[test]
fn a_failed_fetch_publishes_its_error_on_the_input_of_an_uncached_piece() {
    let blob = FailingFetch::new();
    let desc = derived_slide(
        vec![Arc::new(UncachedDown(down_from_level_0()))],
        blob.clone(),
    );
    let queue = Queue::new();
    let core = queued(as_dec(&pattern()), Arc::clone(&queue));
    let slide = state(desc);
    let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
    let mut reading = Box::pin(read(
        &core,
        job_of(&slide, 1, Rect::new(0, 0, 4, 4)),
        &mut window,
        Mode::Pool,
    ));
    assert!(poll_once(reading.as_mut()));
    let mut producer = queue.take();
    assert!(
        poll_once(producer.as_mut()),
        "the producer waits in its fetch"
    );
    assert_eq!(blob.entered.load(Ordering::SeqCst), 1);
    let Claimed::Theirs(input) = core.cache(CacheClass::Chunks).claim(key0(0)) else {
        panic!("the producer owns the piece's input");
    };
    blob.release();
    block_on(producer);
    let err = block_on(reading).unwrap_err();
    assert!(err.to_string().ends_with("fetch failed"), "{err}");
    assert_failed_with("input", input, "fetch failed");
}

/// A placed item whose source starts left of or above its chunk has no chunk pixel for the
/// top-left of its destination. The read never paints the chunk shifted to its origin: the item
/// is refused, or its destination keeps the background.
#[test]
fn a_negative_source_offset_never_paints_the_chunk_shifted() {
    for src in [Point { x: -1, y: 0 }, Point { x: 0, y: -1 }] {
        for mode in [Mode::Caller, Mode::Pool] {
            let items: Arc<[crate::core::source::Placed]> =
                Arc::from([crate::core::source::Placed {
                    dst: Rect::new(0, 0, 4, 4),
                    src,
                    chunk: 0,
                }]);
            let desc = level_desc(
                Extent { w: 4, h: 4 },
                Size { w: 4, h: 4 },
                Layout::Placed {
                    spatial: crate::core::source::SpatialIndex::new(Arc::clone(&items)),
                    items,
                    index: Arc::new(ListIndex {
                        locs: vec![Some(loc(0, 4))],
                    }),
                },
                BytesBlob::warm(8),
                Missing::Background,
            );
            let spawn = CountSpawn::new();
            let core = engine(as_dec(&pattern()), Arc::clone(&spawn));
            let slide = state(desc);
            let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
            match block_on(read(
                &core,
                job_of(&slide, 0, Rect::new(0, 0, 4, 4)),
                &mut window,
                mode,
            )) {
                Ok(()) => assert!(
                    window.buf.chunks(3).all(|px| px == [9, 8, 7]),
                    "{src:?} {mode:?}: the chunk was painted from its origin"
                ),
                Err(err) => assert_eq!(err.kind(), ErrorKind::BadInput, "{src:?} {mode:?}"),
            }
            spawn.join();
        }
    }
}

// ---------- clear, owned paint order, 16-bit ----------

/// One piece per 4 x 4 cell, composed (not read) and kept in the derived cache. Counts its
/// composes.
struct Composed {
    composes: AtomicUsize,
}

impl Synthesize for Composed {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        let (x0, x1) = (
            rect.x.div_euclid(4),
            (rect.x + i64::from(rect.w) + 3).div_euclid(4),
        );
        let (y0, y1) = (
            rect.y.div_euclid(4),
            (rect.y + i64::from(rect.h) + 3).div_euclid(4),
        );
        for cy in y0.max(0)..y1.min(1) {
            for cx in x0.max(0)..x1.min(2) {
                out.push(Rect::new(cx * 4, cy * 4, 4, 4));
            }
        }
    }
    fn key(&self, piece: Rect) -> DerivedKey {
        DerivedKey::Chunk(u64::try_from(piece.x / 4).unwrap())
    }
    fn cache(&self) -> CacheClass {
        CacheClass::Derived
    }
    fn inputs(&self, _: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        Ok(Vec::new())
    }
    fn compose(&self, piece: Rect, _: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        self.composes.fetch_add(1, Ordering::SeqCst);
        let cell = u64::try_from(piece.x / 4).unwrap();
        let mut data = Vec::new();
        for y in 0..piece.h {
            for x in 0..piece.w {
                data.extend_from_slice(&pixel(cell + 20, x, y));
            }
        }
        Ok(Chunk::U8 {
            size: piece.size(),
            layout: SampleLayout::RGB8,
            data: cx.bufs.pixels_from(&data),
        })
    }
}

/// "every cache": `Core::clear` empties the derived cache too. Composed pieces are
/// kept there, a warm read composes nothing, and after a clear the same read composes every
/// piece again.
#[test]
fn a_cleared_core_composes_again() {
    let synth = Arc::new(Composed {
        composes: AtomicUsize::new(0),
    });
    let desc = level_desc(
        Extent { w: 8, h: 4 },
        Size { w: 4, h: 4 },
        Layout::Derived(Arc::clone(&synth) as Arc<dyn Synthesize>),
        BytesBlob::warm(8),
        Missing::Background,
    );
    let spawn = CountSpawn::new();
    let core = engine(as_dec(&pattern()), Arc::clone(&spawn));
    let slide = state(desc);
    let composes = || synth.composes.load(Ordering::SeqCst);
    for mode in [Mode::Caller, Mode::Pool] {
        core.clear();
        let before = composes();
        let first = rgb(&core, &slide, Rect::new(0, 0, 8, 4), mode);
        assert_eq!(composes(), before + 2, "{mode:?}: two pieces composed");
        assert_eq!(&first[0..3], &pixel(20, 0, 0), "{mode:?}");
        assert_eq!(&first[4 * 3..4 * 3 + 3], &pixel(21, 0, 0), "{mode:?}");
        let s = core.stats();
        assert_eq!(s.derived.entries, 2, "{mode:?}: kept in the derived cache");
        assert_eq!(s.chunks.entries, 0, "{mode:?}: not with the stored tiles");
        let warm = rgb(&core, &slide, Rect::new(0, 0, 8, 4), mode);
        assert_eq!(warm, first, "{mode:?}");
        assert_eq!(
            composes(),
            before + 2,
            "{mode:?}: a warm read composes nothing"
        );
        core.clear();
        let s = core.stats();
        assert_eq!((s.derived.entries, s.derived.bytes), (0, 0), "{mode:?}");
        let cold = rgb(&core, &slide, Rect::new(0, 0, 8, 4), mode);
        assert_eq!(cold, first, "{mode:?}");
        assert_eq!(
            composes(),
            before + 4,
            "{mode:?}: a read after the clear composes again"
        );
    }
    spawn.join();
}

/// Reads `rect` of `level` into a window of the caller's in `format`.
fn sink_read(
    core: &crate::core::owner::Core,
    slide: &Arc<super::SlideState>,
    level: u16,
    rect: Rect,
    format: PixelFormat,
    mode: Mode,
) -> Vec<u8> {
    let mut window = Window::new(format, rect.w, rect.h);
    block_on(read(core, job_of(slide, level, rect), &mut window, mode)).unwrap();
    window.buf
}

/// Reads `rect` of `level` into a buffer of the read's own, in `format`.
fn owned_read(
    core: &crate::core::owner::Core,
    slide: &Arc<super::SlideState>,
    level: u16,
    rect: Rect,
    format: PixelFormat,
    mode: Mode,
) -> Vec<u8> {
    block_on(super::read_owned(
        core,
        job_of(slide, level, rect),
        format,
        mode,
    ))
    .unwrap()
}

/// When `plan.ordered`, the owned path paints in plan order like a caller's sink:
/// three placed items overlapping in one band, each later one on top, read into a buffer of
/// the read's own in one band and in a band per row, in both modes.
#[test]
fn owned_reads_keep_the_order_of_overlapping_paints() {
    // item 0 covers the level, item 1 its top right 3 x 3, item 2 its bottom right 2 x 2:
    // the three overlap at (2..4, 2..3)
    let items: Arc<[crate::core::source::Placed]> = Arc::from([
        crate::core::source::Placed {
            dst: Rect::new(0, 0, 4, 4),
            src: Point::default(),
            chunk: 0,
        },
        crate::core::source::Placed {
            dst: Rect::new(1, 0, 3, 3),
            src: Point::default(),
            chunk: 1,
        },
        crate::core::source::Placed {
            dst: Rect::new(2, 2, 2, 2),
            src: Point::default(),
            chunk: 2,
        },
    ]);
    // the item on top at (x, y), and its chunk pixel there
    let top = |x: i64, y: i64| {
        items
            .iter()
            .rev()
            .find(|p| {
                (p.dst.x..p.dst.x + i64::from(p.dst.w)).contains(&x)
                    && (p.dst.y..p.dst.y + i64::from(p.dst.h)).contains(&y)
            })
            .map(|p| {
                pixel(
                    p.chunk,
                    u32::try_from(x - p.dst.x).unwrap(),
                    u32::try_from(y - p.dst.y).unwrap(),
                )
            })
    };
    for band in [Tuning::default().band_bytes, 1] {
        let desc = level_desc(
            Extent { w: 4, h: 4 },
            Size { w: 4, h: 4 },
            Layout::Placed {
                spatial: crate::core::source::SpatialIndex::new(Arc::clone(&items)),
                items: Arc::clone(&items),
                index: Arc::new(ListIndex {
                    locs: vec![Some(loc(0, 4)), Some(loc(1, 3)), Some(loc(2, 2))],
                }),
            },
            BytesBlob::warm(8),
            Missing::Background,
        );
        let spawn = CountSpawn::new();
        let core = with_limits(
            as_dec(&pattern()),
            Arc::clone(&spawn),
            Limits::default(),
            band,
            32 << 20,
        );
        let slide = state(desc);
        for rect in [
            Rect::new(0, 0, 4, 4),
            Rect::new(2, 1, 2, 3),
            Rect::new(-1, -1, 6, 6),
        ] {
            let mut want = Vec::new();
            for y in 0..i64::from(rect.h) {
                for x in 0..i64::from(rect.w) {
                    let (lx, ly) = (rect.x + x, rect.y + y);
                    let inside = (0..4).contains(&lx) && (0..4).contains(&ly);
                    want.extend_from_slice(&if inside {
                        top(lx, ly).expect("item 0 covers the level")
                    } else {
                        [9, 8, 7]
                    });
                }
            }
            for mode in [Mode::Caller, Mode::Pool] {
                core.clear();
                let owned = owned_read(&core, &slide, 0, rect, PixelFormat::Rgb8, mode);
                assert_eq!(owned, want, "owned {rect:?} {mode:?} band {band}");
                let sink = sink_read(&core, &slide, 0, rect, PixelFormat::Rgb8, mode);
                assert_eq!(sink, want, "sink {rect:?} {mode:?} band {band}");
                // warm: every chunk from the cache, painted again in plan order
                let owned = owned_read(&core, &slide, 0, rect, PixelFormat::Rgb8, mode);
                assert_eq!(owned, want, "warm owned {rect:?} {mode:?} band {band}");
            }
        }
        spawn.join();
    }
}

/// Decodes 16-bit chunks of `layout`: sample `c` of pixel (`x`, `y`) of chunk `index` is
/// [`wide_sample`], so both bytes of every sample tell where it came from.
struct WideDec {
    layout: SampleLayout,
}

fn wide_sample(index: u64, x: u32, y: u32, c: u32) -> u16 {
    u16::try_from(
        (index * 4099 + u64::from(x) * 257 + u64::from(y) * 31 + u64::from(c) * 7) % 65_521,
    )
    .unwrap()
}

impl Decoders for WideDec {
    fn probe(&self, _: &Codec, _: &[Bytes]) -> Result<FrameInfo> {
        panic!("probe");
    }
    fn decode(&self, _: &Codec, _: &[Bytes], req: &DecodeReq, cx: &DecodeCx<'_>) -> Result<Chunk> {
        let (w, h) = (req.expect.w, req.expect.h);
        let mut data = Vec::new();
        for y in 0..h {
            for x in 0..w {
                for c in 0..u32::from(self.layout.channels) {
                    data.push(wide_sample(req.at.index, x, y, c));
                }
            }
        }
        Ok(Chunk::U16 {
            size: Size { w, h },
            layout: self.layout,
            data: cx.bufs.pixels_from(&data),
        })
    }
    fn can_reduce(&self, _: &Codec, _: u8) -> bool {
        false
    }
    fn heavy_pixels(&self, _: &Codec) -> u64 {
        u64::MAX
    }
    fn name(&self, _: &Codec) -> CodecName {
        CodecName::Raw
    }
}

/// One piece per 4 x 4 cell of the level, made by a nested read of level 0 at the same place
/// and returned as it came.
struct ReadsLevel0;

impl Synthesize for ReadsLevel0 {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        let (x0, x1) = (
            rect.x.div_euclid(4),
            (rect.x + i64::from(rect.w) + 3).div_euclid(4),
        );
        let (y0, y1) = (
            rect.y.div_euclid(4),
            (rect.y + i64::from(rect.h) + 3).div_euclid(4),
        );
        for cy in y0.max(0)..y1.min(2) {
            for cx in x0.max(0)..x1.min(3) {
                out.push(Rect::new(cx * 4, cy * 4, 4, 4));
            }
        }
    }
    fn key(&self, _: Rect) -> DerivedKey {
        DerivedKey::Uncached
    }
    fn inputs(&self, piece: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        Ok(vec![Input::Read {
            level: 0,
            rect: piece,
            alpha: false,
            reduce: 0,
            fallback: false,
        }])
    }
    fn compose(&self, _: Rect, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        match &*got[0] {
            Chunk::U16 { size, layout, data } => Ok(Chunk::U16 {
                size: *size,
                layout: *layout,
                data: cx.bufs.pixels_from(data),
            }),
            Chunk::U8 { layout, .. } => Err(corrupt(
                CorruptKind::Inconsistent,
                format!("the nested read of a 16-bit level gave 8-bit samples ({layout:?})"),
            )),
            _ => Err(corrupt(CorruptKind::Inconsistent, "no pixels")),
        }
    }
}

/// A 12 x 8 slide of 16-bit `layout` in tiles of 4 (3 x 2 tiles), level 1 composed from
/// nested reads of level 0.
fn wide_slide(layout: SampleLayout) -> (Arc<super::SlideState>, Arc<WideDec>) {
    let grid = Grid {
        extent: Extent { w: 12, h: 8 },
        tile: Size { w: 4, h: 4 },
        origin: Point::default(),
        clipped_edge: true,
    };
    let index = Arc::new(ListIndex {
        locs: (0..6).map(|i| Some(loc(i, 4))).collect(),
    });
    let mut desc = level_desc(
        grid.extent,
        grid.tile,
        Layout::Grid { grid, index },
        BytesBlob::warm(8),
        Missing::Background,
    );
    desc.images[0].layout = layout;
    let nested = level(
        grid.extent,
        grid.tile,
        Layout::Derived(Arc::new(ReadsLevel0)),
        Missing::Background,
    );
    desc.images[0].levels.push(nested);
    (state(desc), Arc::new(WideDec { layout }))
}

/// The native-endian bytes level 0 of [`wide_slide`] holds in `rect`, the background (the red
/// of `[9, 8, 7]` widened, every channel of it for RGB) outside.
fn wide_window(layout: SampleLayout, rect: Rect) -> Vec<u8> {
    let channels = u32::from(layout.channels);
    let mut out = Vec::new();
    for y in rect.y..rect.y + i64::from(rect.h) {
        for x in rect.x..rect.x + i64::from(rect.w) {
            for c in 0..channels {
                let s = if (0..12).contains(&x) && (0..8).contains(&y) {
                    let (x, y) = (u32::try_from(x).unwrap(), u32::try_from(y).unwrap());
                    wide_sample(u64::from((y / 4) * 3 + x / 4), x % 4, y % 4, c)
                } else {
                    u16::from([9u8, 8, 7][usize::try_from(c).unwrap() % 3])
                };
                out.extend_from_slice(&s.to_ne_bytes());
            }
        }
    }
    out
}

const RGB16: SampleLayout = SampleLayout {
    channels: 3,
    sample: crate::core::pixel::SampleType::U16,
    color: crate::core::pixel::Color::Rgb,
};

/// The owned path for 16-bit samples: a read of a level whose chunks decode to
/// `Chunk::U16`, into a buffer of the read's own, holds what a read into a caller's window
/// holds, which is every sample of the chunks, both bytes.
#[test]
fn owned_sixteen_bit_reads_match_sink_reads() {
    for (layout, format) in [
        (SampleLayout::GRAY16, PixelFormat::Gray16),
        (RGB16, PixelFormat::Rgb16),
    ] {
        let (slide, dec) = wide_slide(layout);
        for band in [Tuning::default().band_bytes, 1] {
            let spawn = CountSpawn::new();
            let core = with_limits(
                Arc::clone(&dec) as Arc<dyn Decoders>,
                Arc::clone(&spawn),
                Limits::default(),
                band,
                32 << 20,
            );
            for rect in [
                Rect::new(0, 0, 12, 8),
                Rect::new(3, 2, 6, 5),
                Rect::new(-2, -1, 16, 11),
            ] {
                let want = wide_window(layout, rect);
                for mode in [Mode::Caller, Mode::Pool] {
                    let sink = sink_read(&core, &slide, 0, rect, format, mode);
                    assert_eq!(sink, want, "sink {format:?} {rect:?} {mode:?} band {band}");
                    let owned = owned_read(&core, &slide, 0, rect, format, mode);
                    assert_eq!(
                        owned, want,
                        "owned {format:?} {rect:?} {mode:?} band {band}"
                    );
                }
            }
            spawn.join();
        }
    }
}

/// A nested read (`read_buf`) of a 16-bit level: a level composed from nested reads of level 0
/// reads level 0's samples, into a caller's window and into a buffer of the read's own.
#[test]
fn nested_sixteen_bit_reads_match_level_0() {
    for (layout, format) in [
        (SampleLayout::GRAY16, PixelFormat::Gray16),
        (RGB16, PixelFormat::Rgb16),
    ] {
        let (slide, dec) = wide_slide(layout);
        let spawn = CountSpawn::new();
        let core = engine(Arc::clone(&dec) as Arc<dyn Decoders>, Arc::clone(&spawn));
        for rect in [Rect::new(0, 0, 12, 8), Rect::new(3, 2, 6, 5)] {
            let want = wide_window(layout, rect);
            for mode in [Mode::Caller, Mode::Pool] {
                let sink = sink_read(&core, &slide, 1, rect, format, mode);
                assert_eq!(sink, want, "sink {format:?} {rect:?} {mode:?}");
                let owned = owned_read(&core, &slide, 1, rect, format, mode);
                assert_eq!(owned, want, "owned {format:?} {rect:?} {mode:?}");
            }
        }
        spawn.join();
    }
}

/// A [`Down`] that writes down the `decode_pixels` each compose ran under.
struct ComposeSeesLimits {
    inner: Down,
    seen: Mutex<Vec<u64>>,
}

impl Synthesize for ComposeSeesLimits {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        self.inner.pieces(rect, out);
    }
    fn key(&self, piece: Rect) -> DerivedKey {
        self.inner.key(piece)
    }
    fn inputs(&self, piece: Rect, t: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        self.inner.inputs(piece, t)
    }
    fn compose(&self, piece: Rect, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        self.seen.lock().unwrap().push(cx.limits.decode_pixels);
        self.inner.compose(piece, got, cx)
    }
}

/// A derived chunk (an Aperio tile rebuilt from the finer level)
/// is composed under the slide's own limits, on the pool and on the caller's thread. (Aperio's
/// rebuild reads its limit at open; a compose that decodes would read it here.)
#[test]
fn a_compose_runs_under_the_slides_limits() {
    let own = Limits::default().decode_pixels - 7;
    for (id, mode) in [(5, Mode::Caller), (6, Mode::Pool)] {
        let synth = Arc::new(ComposeSeesLimits {
            inner: Down {
                from: u16::MAX,
                inputs: AtomicUsize::new(0),
                region: false,
            },
            seen: Mutex::new(Vec::new()),
        });
        let desc = derived_slide(
            vec![Arc::clone(&synth) as Arc<dyn Synthesize>],
            BytesBlob::warm(8),
        );
        let slide = Arc::new(super::SlideState {
            limits: Some(Arc::new(Limits {
                decode_pixels: own,
                ..Limits::default()
            })),
            desc: Arc::new(desc),
            id: SlideId(id),
            blocking_io: true,
            extra: std::sync::RwLock::default(),
            ahead: Default::default(),
        });
        let spawn = CountSpawn::new();
        let core = engine(as_dec(&pattern()), Arc::clone(&spawn));
        let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
        block_on(read(
            &core,
            job_of(&slide, 1, Rect::new(0, 0, 4, 4)),
            &mut window,
            mode,
        ))
        .unwrap();
        assert_eq!(*synth.seen.lock().unwrap(), [own], "{mode:?}");
        spawn.join();
    }
}

/// The room the scan pieces of a round share is what is left after the
/// round's other wants and after what the read already pinned, so a round that fits once the
/// pieces are shortened reads, whether its table range is in the same round or pinned earlier.
#[test]
fn scan_pieces_fit_the_room_left_by_other_wants_and_pins() {
    let limits = |ttb| Limits {
        tile_table_bytes: ByteSize::bytes(ttb),
        ..Limits::default()
    };
    // a table range and two scan pieces in one round that must be shortened
    let mixed = Script::new(vec![vec![
        Ask::Table(0..300),
        Ask::Scan(400..500, 100..1100),
        Ask::Scan(5000..5100, 5000..6000),
    ]]);
    let got = read_under(mixed, 8192, limits(1300));
    assert!(got.is_ok(), "mixed: {got:?}");
    // a table pinned in an earlier round, then two scan pieces that must be shortened
    let pinned = Script::new(vec![
        vec![Ask::Table(0..300)],
        vec![
            Ask::Scan(400..500, 100..1100),
            Ask::Scan(5000..5100, 5000..6000),
        ],
    ]);
    let got = read_under(pinned, 8192, limits(1300));
    assert!(got.is_ok(), "pinned: {got:?}");
}

/// A blob whose long reads (a walk's scan piece, more than 1 KiB) take 100 ms and are counted:
/// the reads that start together overlap while the first one walks.
struct SlowWalkBlob {
    bytes: Bytes,
    walk_gets: AtomicUsize,
}

impl Blob for SlowWalkBlob {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }
    fn version(&self) -> Option<Version> {
        None
    }
    fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
        None
    }
    fn get<'a>(&'a self, ranges: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        if ranges.iter().any(|r| r.end - r.start > 1024) {
            self.walk_gets.fetch_add(1, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(100));
        }
        let out = ranges
            .iter()
            .map(|r| {
                let (a, b) = (usize::try_from(r.start), usize::try_from(r.end));
                match (a, b) {
                    (Ok(a), Ok(b)) if a <= b && b <= self.bytes.len() => Ok(self.bytes.slice(a..b)),
                    _ => Err(corrupt(CorruptKind::OutOfRange, "range")),
                }
            })
            .collect();
        Box::pin(std::future::ready(out))
    }
}

/// An index whose table is a walk over the whole blob, read as one scan piece (a DICOM level
/// without an offset table): counts the walks finished.
struct WalkIndex {
    len: u64,
    walks: AtomicUsize,
}

impl ChunkIndex for WalkIndex {
    fn locate_many(
        &self,
        chunks: &[u64],
        t: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        let id = TableId {
            image: 0,
            level: 0,
            tag: 9,
        };
        let sum = t.parsed::<u64>(id, |t| {
            let bytes = t.scan_bytes(BlobId(0), 0..self.len)?;
            self.walks.fetch_add(1, Ordering::SeqCst);
            Ok((bytes.iter().map(|&b| u64::from(b)).sum(), 64))
        })?;
        assert_eq!(*sum, self.len, "the walk's table");
        for &c in chunks {
            out.push(Some(loc(c, 4)));
        }
        Ok(())
    }
}

/// Eight reads of eight tiles started together, each needing the level's table (a walk over
/// the whole blob, fetched in a slow round): one read walks, the seven others wait for its
/// table. The walk's bytes are fetched once and walked once, in `Caller` and in `Pool` mode.
/// Without one build at a time each read walks: eight fetches.
#[test]
fn concurrent_reads_walk_a_shared_table_once() {
    for mode in [Mode::Caller, Mode::Pool] {
        let len = 64 << 10;
        let blob = Arc::new(SlowWalkBlob {
            bytes: Bytes::from(vec![1u8; len]),
            walk_gets: AtomicUsize::new(0),
        });
        let index = Arc::new(WalkIndex {
            len: len as u64,
            walks: AtomicUsize::new(0),
        });
        let desc = grid_desc(8, 1, 4, index.clone(), blob.clone(), Missing::Background);
        let spawn = CountSpawn::new();
        let core = engine(as_dec(&pattern()), spawn.clone());
        let slide = state(desc);
        let start = Barrier::new(8);
        thread::scope(|s| {
            let reads: Vec<_> = (0..8u32)
                .map(|i| {
                    let (core, slide, start) = (&core, &slide, &start);
                    s.spawn(move || {
                        start.wait();
                        rgb(core, slide, Rect::new(i64::from(i * 4), 0, 4, 4), mode)
                    })
                })
                .collect();
            for (i, r) in reads.into_iter().enumerate() {
                let got = r.join().unwrap();
                assert!(is_tile(&got, i as u64, 4), "{mode:?} tile {i}");
            }
        });
        spawn.join();
        assert_eq!(
            blob.walk_gets.load(Ordering::SeqCst),
            1,
            "{mode:?}: fetches of the walk"
        );
        assert_eq!(index.walks.load(Ordering::SeqCst), 1, "{mode:?}: walks");
        assert_eq!(core.meta().building(), 0, "{mode:?}: no claim left");
    }
}

/// A level's regions found from a [`WalkIndex`]'s table.
struct WalkRegions(Arc<WalkIndex>);

impl crate::core::source::DataRegions for WalkRegions {
    fn regions(
        &self,
        t: &Tables<'_>,
    ) -> std::result::Result<Vec<crate::core::geom::Region>, PlanError> {
        self.0.locate_many(&[0], t, &mut Vec::new())?;
        Ok(vec![crate::core::geom::Region {
            x: 0,
            y: 0,
            width: 4,
            height: 4,
        }])
    }
}

/// Derived chunks whose inputs need a [`WalkIndex`]'s table: a solid piece once it is built.
struct WalkSynth(Arc<WalkIndex>);

impl Synthesize for WalkSynth {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        Solid([4, 5, 6]).pieces(rect, out);
    }
    fn key(&self, _: Rect) -> DerivedKey {
        DerivedKey::Uncached
    }
    fn inputs(&self, _: Rect, t: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        self.0.locate_many(&[0], t, &mut Vec::new())?;
        Ok(Vec::new())
    }
    fn compose(&self, piece: Rect, inputs: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        Solid([4, 5, 6]).compose(piece, inputs, cx)
    }
}

/// The need loops of `data_regions`, of `whole` (an associated image)
/// and of `expand` (a derived chunk's inputs) wait for a table another read builds, as
/// `locate`'s does: eight callers started together, one of them walks, the others wait for its
/// table, and every one gets its result. Failing on a wait instead fails seven of them.
#[test]
fn every_need_loop_waits_for_a_table_another_read_builds() {
    let len = 64 << 10;
    let walk = || {
        (
            Arc::new(SlowWalkBlob {
                bytes: Bytes::from(vec![1u8; len]),
                walk_gets: AtomicUsize::new(0),
            }),
            Arc::new(WalkIndex {
                len: len as u64,
                walks: AtomicUsize::new(0),
            }),
        )
    };
    let spawn = CountSpawn::new();
    let eight = |slide: &Arc<super::SlideState>, call: &(dyn Fn(u32) -> bool + Sync)| {
        let start = Barrier::new(8);
        thread::scope(|s| {
            let calls: Vec<_> = (0..8u32)
                .map(|i| {
                    let start = &start;
                    s.spawn(move || {
                        start.wait();
                        call(i)
                    })
                })
                .collect();
            for (i, c) in calls.into_iter().enumerate() {
                assert!(c.join().unwrap(), "call {i} of {}", slide.id.0);
            }
        });
    };
    let once =
        |what: &str, blob: &SlowWalkBlob, index: &WalkIndex, core: &crate::core::owner::Core| {
            assert_eq!(
                blob.walk_gets.load(Ordering::SeqCst),
                1,
                "{what}: fetches of the walk"
            );
            assert_eq!(index.walks.load(Ordering::SeqCst), 1, "{what}: walks");
            assert_eq!(core.meta().building(), 0, "{what}: no claim left");
        };
    // data_regions
    {
        let (blob, index) = walk();
        let mut desc = grid_desc(8, 1, 4, index.clone(), blob.clone(), Missing::Background);
        desc.images[0].levels[0].regions = Some(Arc::new(WalkRegions(index.clone())));
        let core = engine(as_dec(&pattern()), spawn.clone());
        let slide = state(desc);
        eight(&slide, &|_| {
            block_on(super::data_regions(&core, &slide, 0, 0))
                .is_ok_and(|r| r.len() == 1 && r[0].width == 4)
        });
        once("data_regions", &blob, &index, &core);
    }
    // whole
    {
        let (blob, index) = walk();
        let desc = grid_desc(8, 1, 4, index.clone(), blob.clone(), Missing::Background);
        let core = engine(as_dec(&pattern()), spawn.clone());
        let slide = state(desc);
        eight(&slide, &|_| {
            let src = &slide.desc.images[0].levels[0];
            block_on(super::whole(&core, &slide, src, Mode::Caller)).is_ok()
        });
        once("whole", &blob, &index, &core);
    }
    // expand
    {
        let (blob, index) = walk();
        let none = Arc::new(ListIndex {
            locs: vec![None; 8],
        });
        let synth = Arc::new(WalkSynth(index.clone()));
        let desc = grid_desc(8, 1, 4, none, blob.clone(), Missing::Derive(synth));
        let core = engine(as_dec(&pattern()), spawn.clone());
        let slide = state(desc);
        eight(&slide, &|i| {
            let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
            let job = ReadJob {
                slide: &slide,
                image: 0,
                level: 0,
                rect: Rect::new(i64::from(i * 4), 0, 4, 4),
                reduce: 0,
                cache: true,
            };
            block_on(read(&core, job, &mut window, Mode::Caller)).is_ok()
                && window.buf[..3] == [4, 5, 6]
        });
        once("expand", &blob, &index, &core);
    }
    spawn.join();
}

/// A reduced read of a window holding a chunk its level rebuilds (no
/// reduced plan for it) is refused, in both modes. The chunk's claim
/// gets the refusal; the window's other chunks are published as usual, so a read of a window
/// without the rebuilt chunk takes them. The full read still rebuilds it.
#[test]
fn reduced_read_of_a_rebuilt_chunk_is_refused() {
    let spawn = CountSpawn::new();
    for mode in [Mode::Caller, Mode::Pool] {
        let index = Arc::new(ListIndex {
            locs: vec![Some(loc(0, 4)), None],
        });
        let solid = Arc::new(Solid([4, 5, 6]));
        let desc = grid_desc(2, 1, 4, index, BytesBlob::warm(4), Missing::Derive(solid));
        let core = engine(as_dec(&pattern()), Arc::clone(&spawn));
        let slide = state(desc);
        let read_at = |rect: Rect, reduce: u8| {
            let mut window = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
            let job = ReadJob {
                slide: &slide,
                image: 0,
                level: 0,
                rect,
                reduce,
                cache: true,
            };
            block_on(read(&core, job, &mut window, mode)).map(|()| window.buf)
        };
        let key = |index: u64, reduce: u8| ChunkKey {
            slide: SlideId(1),
            image: 0,
            level: 0,
            kind: ChunkKind::Pixels { reduce },
            index,
        };
        match read_at(Rect::new(0, 0, 4, 2), 1) {
            Err(Error::InvalidRequest(crate::core::error::InvalidRequest::Reduce { shift: 1 })) => {
            }
            other => panic!("{mode:?}: {:?}", other.map(|b| b.len())),
        }
        let cache = core.cache(CacheClass::Chunks);
        assert!(
            cache.get(&key(0, 1)).is_some(),
            "{mode:?}: the stored chunk"
        );
        assert!(
            cache.get(&key(1, 1)).is_none(),
            "{mode:?}: nothing for the refused one"
        );
        // the stored chunk alone: read reduced, from the cache
        let alone = read_at(Rect::new(0, 0, 2, 2), 1).unwrap();
        assert_eq!(&alone[..3], &pixel(0, 0, 0));
        // at full resolution the chunk is rebuilt
        let full = read_at(Rect::new(0, 0, 8, 4), 0).unwrap();
        assert_eq!(&full[4 * 3..4 * 3 + 3], &[4, 5, 6]);
    }
    spawn.join();
}

/// A chunk stored but decoded absent (an Aperio tile whose JPEG marker was overwritten) under a
/// reduced read is rebuilt at full size, then shrunk by the box mean, rounded half up, and
/// published under the stored chunk's reduced key: the full-size render, then
/// `box_downscale`.
#[test]
fn reduced_read_of_an_absent_chunk_is_derived_full_then_shrunk() {
    let spawn = CountSpawn::new();
    // chunks of 16: shrunk by 2 and by 8, the most a reduced read takes
    for shift in [1u8, 3] {
        for mode in [Mode::Caller, Mode::Pool] {
            let t = 16u32;
            let d = 1u32 << shift;
            let seen = Arc::new(Mutex::new(Vec::new()));
            let synth = Arc::new(Ramp {
                seen: Arc::clone(&seen),
            });
            let index = Arc::new(ListIndex {
                locs: vec![Some(loc(0, t)), Some(loc(1, t))],
            });
            let desc = grid_desc(2, 1, t, index, BytesBlob::warm(4), Missing::Derive(synth));
            let dec = Arc::new(AbsentAt {
                inner: pattern(),
                index: 1,
            });
            let core = engine(dec as Arc<dyn Decoders>, Arc::clone(&spawn));
            let slide = state(desc);
            let (cw, ch) = (t / d, t / d);
            let mut window = Window::new(PixelFormat::Rgb8, 2 * cw, ch);
            let job = ReadJob {
                slide: &slide,
                image: 0,
                level: 0,
                rect: Rect::new(0, 0, 2 * cw, ch),
                reduce: shift,
                cache: true,
            };
            block_on(read(&core, job, &mut window, mode)).unwrap();
            let what = format!("1/{d} {mode:?}");
            assert_eq!(
                *seen.lock().unwrap(),
                [(16, 0, 16, 16)],
                "{what}: the rebuild draws the full cell"
            );
            // the ramp's boxes, each the mean of its pixels rounded half up
            let full = ramp(t, t);
            let (w, h, want) = crate::core::pixel::box_downscale_rgb8(t, t, &full, d).unwrap();
            assert_eq!((w, h), (cw, ch));
            let row = cw as usize * 3;
            for y in 0..ch as usize {
                let at = (y * 2 * cw as usize + cw as usize) * 3;
                assert_eq!(
                    &window.buf[at..at + row],
                    &want[y * row..(y + 1) * row],
                    "{what}: row {y}"
                );
            }
            let key = ChunkKey {
                slide: SlideId(1),
                image: 0,
                level: 0,
                kind: ChunkKind::Pixels { reduce: shift },
                index: 1,
            };
            let cached = core.cache(CacheClass::Chunks).get(&key).unwrap();
            assert_eq!(cached.size(), Some(Size { w: cw, h: ch }), "{what}");
        }
    }
    spawn.join();
}

/// The pixels of [`Ramp`] for a `w` x `h` piece: sums of four of them fall on every remainder
/// of 4, so a box mean rounded down differs from one rounded half up.
fn ramp(w: u32, h: u32) -> Vec<u8> {
    let mut out = Vec::new();
    for y in 0..h {
        for x in 0..w {
            let v = u8::try_from((x * 3 + y * 5 + 1) % 7 * 31).unwrap();
            out.extend_from_slice(&[v, v.wrapping_add(1), v / 2]);
        }
    }
    out
}

/// The pieces a synthesizer was asked for: x, y, width, height.
type Asked = Arc<Mutex<Vec<(i64, i64, u32, u32)>>>;

/// A rebuild painting [`ramp`], noting the pieces it is asked for.
struct Ramp {
    seen: Asked,
}

impl Synthesize for Ramp {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        if !rect.is_empty() {
            out.push(rect);
        }
    }
    fn key(&self, _: Rect) -> DerivedKey {
        DerivedKey::Uncached
    }
    fn inputs(&self, _: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        Ok(Vec::new())
    }
    fn compose(&self, piece: Rect, _: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        self.seen
            .lock()
            .unwrap()
            .push((piece.x, piece.y, piece.w, piece.h));
        Ok(Chunk::U8 {
            size: piece.size(),
            layout: SampleLayout::RGB8,
            data: cx.bufs.pixels_from(&ramp(piece.w, piece.h)),
        })
    }
}

/// [`PatternDec`], with chunk `index` decoding absent (an overwritten Aperio tile).
struct AbsentAt {
    inner: Arc<PatternDec>,
    index: u64,
}

impl Decoders for AbsentAt {
    fn probe(&self, c: &Codec, p: &[Bytes]) -> Result<FrameInfo> {
        self.inner.probe(c, p)
    }
    fn decode(&self, c: &Codec, p: &[Bytes], req: &DecodeReq, cx: &DecodeCx<'_>) -> Result<Chunk> {
        if req.at.index == self.index {
            return Ok(Chunk::Absent);
        }
        self.inner.decode(c, p, req, cx)
    }
    fn can_reduce(&self, c: &Codec, shift: u8) -> bool {
        self.inner.can_reduce(c, shift)
    }
    fn heavy_pixels(&self, c: &Codec) -> u64 {
        self.inner.heavy_pixels(c)
    }
    fn name(&self, c: &Codec) -> CodecName {
        self.inner.name(c)
    }
}

/// A piece listing a reduced read and its fallback: the fallback is read only when the reduced
/// read is refused. Over a level that reduces, the fallback (here a level the slide does not
/// have, which would fail) is not read; over a window holding a rebuilt chunk, the reduced read
/// is refused and the fallback read whole.
#[test]
fn a_fallback_is_read_only_after_a_refusal() {
    let spawn = CountSpawn::new();
    for (missing, fallback_level, want) in [(false, 9, [1, 1, 1]), (true, 0, [2, 2, 2])] {
        for mode in [Mode::Caller, Mode::Pool] {
            let locs = if missing {
                vec![Some(loc(0, 4)), None]
            } else {
                vec![Some(loc(0, 4)), Some(loc(1, 4))]
            };
            let index = Arc::new(ListIndex { locs });
            let solid = Arc::new(Solid([4, 5, 6]));
            let desc = grid_desc(2, 1, 4, index, BytesBlob::warm(4), Missing::Derive(solid));
            let core = engine(as_dec(&pattern()), Arc::clone(&spawn));
            let slide = state(desc);
            let group = slide
                .extra_group(0, 1, 1, |_| {
                    Ok(vec![super::ExtraLevel {
                        image: 0,
                        extent: Extent { w: 2, h: 2 },
                        synth: Arc::new(Pick { fallback_level }),
                        depth: 4,
                    }])
                })
                .unwrap();
            let mut window = Window::new(PixelFormat::Rgb8, 2, 2);
            let job = ReadJob {
                slide: &slide,
                image: 0,
                level: group.levels()[0],
                rect: Rect::new(0, 0, 2, 2),
                reduce: 0,
                cache: true,
            };
            block_on(read(&core, job, &mut window, mode)).unwrap();
            assert_eq!(&window.buf[..3], &want, "missing {missing} {mode:?}");
        }
    }
    spawn.join();
}

/// The producer of a dropped `Pool` read keeps the group of its extra level: the level's number
/// goes to another group only once the producer ended, so it never reads, and never caches,
/// another pyramid's level.
#[test]
fn a_dropped_read_keeps_its_extra_level_until_its_producer_ends() {
    let index = Arc::new(ListIndex {
        locs: vec![Some(loc(0, 4))],
    });
    let desc = grid_desc(1, 1, 4, index, BytesBlob::warm(4), Missing::Background);
    let queue = Queue::new();
    let core = queued(as_dec(&pattern()), Arc::clone(&queue));
    let slide = state(desc);
    let register = |variant| {
        slide
            .extra_group(0, variant, 1, |_| {
                Ok(vec![super::ExtraLevel {
                    image: 0,
                    extent: Extent { w: 2, h: 2 },
                    synth: Arc::new(Pick { fallback_level: 0 }),
                    depth: 4,
                }])
            })
            .unwrap()
    };
    let group = register(1);
    let level = group.levels()[0];
    let mut window = Window::new(PixelFormat::Rgb8, 2, 2);
    let mut reading = Box::pin(read(
        &core,
        job_of(&slide, level, Rect::new(0, 0, 2, 2)),
        &mut window,
        Mode::Pool,
    ));
    assert!(poll_once(reading.as_mut()));
    let producer = queue.take();
    drop(reading);
    drop(group);
    let other = register(2);
    assert_ne!(other.levels()[0], level, "the producer still reads it");
    block_on(producer);
    let third = register(3);
    assert_eq!(third.levels()[0], level, "free once the producer ended");
}

/// Paints which input it got: 1 the reduced read, 2 the fallback.
struct Pick {
    fallback_level: u16,
}

impl Synthesize for Pick {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        if !rect.is_empty() {
            out.push(rect);
        }
    }
    fn key(&self, _: Rect) -> DerivedKey {
        DerivedKey::Uncached
    }
    fn inputs(&self, _: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        Ok(vec![
            Input::Read {
                level: 0,
                rect: Rect::new(0, 0, 4, 2),
                alpha: false,
                reduce: 1,
                fallback: false,
            },
            Input::Read {
                level: self.fallback_level,
                rect: Rect::new(0, 0, 8, 4),
                alpha: false,
                reduce: 0,
                fallback: true,
            },
        ])
    }
    fn compose(&self, piece: Rect, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        let v = match (got[0].as_ref(), got[1].as_ref()) {
            (Chunk::U8 { .. }, Chunk::Absent) => 1,
            (Chunk::Absent, Chunk::U8 { .. }) => 2,
            _ => 0,
        };
        let n = piece.w as usize * piece.h as usize;
        Ok(Chunk::U8 {
            size: piece.size(),
            layout: SampleLayout::RGB8,
            data: cx.bufs.pixels_from(&vec![v; n * 3]),
        })
    }
}

/// A chain of `n` extra levels, each read from the next, the last painting a solid colour.
struct Chain {
    next: Option<u16>,
}

impl Synthesize for Chain {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        if !rect.is_empty() {
            out.push(rect);
        }
    }
    fn key(&self, _: Rect) -> DerivedKey {
        DerivedKey::Uncached
    }
    fn inputs(&self, piece: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        Ok(self
            .next
            .map(|level| Input::Read {
                level,
                rect: piece,
                alpha: false,
                reduce: 0,
                fallback: false,
            })
            .into_iter()
            .collect())
    }
    fn compose(&self, piece: Rect, _: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        let n = piece.w as usize * piece.h as usize;
        Ok(Chunk::U8 {
            size: piece.size(),
            layout: SampleLayout::RGB8,
            data: cx.bufs.pixels_from(&vec![3u8; n * 3]),
        })
    }
}

/// The nesting bound of a read of an extra level: under the
/// default `derive_depth` it is the larger of 16 and the level's own bound, at most 32, so a
/// short pyramid never bounds a read below 16; a `derive_depth` the caller set, lower or
/// higher, is the bound.
#[test]
fn extra_levels_nest_within_their_bound() {
    let spawn = CountSpawn::new();
    // (chain length, the levels' own bound, the slide's derive_depth, read ok)
    for (n, own, limit, ok) in [
        (12u16, 2u32, None, true), // a short pyramid: 16, not 2
        (18, 2, None, false),      // past 16
        (18, 20, None, true),      // a pyramid of 20 levels
        (18, 40, None, true),      // at most the ceiling, 32
        (6, 20, Some(4), false),   // a lowered limit wins
        (18, 2, Some(20), true),   // a raised limit wins
        (19, 30, Some(17), false), // a raised limit wins over a deeper pyramid
        (33, 40, None, true),      // 32 deep: the ceiling
        (34, 40, None, false),     // past the ceiling, whatever the pyramid asks
    ] {
        let index = Arc::new(ListIndex {
            locs: vec![Some(loc(0, 4))],
        });
        let desc = grid_desc(1, 1, 4, index, BytesBlob::warm(4), Missing::Background);
        let core = engine(as_dec(&pattern()), Arc::clone(&spawn));
        let limits = limit.map(|d| {
            Arc::new(Limits {
                derive_depth: d,
                ..Limits::default()
            })
        });
        let slide = Arc::new(super::SlideState {
            limits,
            ..Arc::into_inner(state(desc)).unwrap()
        });
        let group = slide
            .extra_group(0, 1, usize::from(n), |levels| {
                Ok((0..usize::from(n))
                    .map(|i| super::ExtraLevel {
                        image: 0,
                        extent: Extent { w: 2, h: 2 },
                        synth: Arc::new(Chain {
                            next: levels.get(i + 1).copied(),
                        }),
                        depth: own,
                    })
                    .collect())
            })
            .unwrap();
        let mut window = Window::new(PixelFormat::Rgb8, 2, 2);
        let job = ReadJob {
            slide: &slide,
            image: 0,
            level: group.levels()[0],
            rect: Rect::new(0, 0, 2, 2),
            reduce: 0,
            cache: true,
        };
        let got = block_on(read(&core, job, &mut window, Mode::Caller));
        assert_eq!(got.is_ok(), ok, "{n} {own} {limit:?}: {got:?}");
        if let Err(e) = got {
            assert!(
                matches!(
                    e,
                    Error::LimitExceeded {
                        limit: Limit::DeriveDepth,
                        ..
                    }
                ),
                "{e}"
            );
        }
    }
    spawn.join();
}

/// A reduced nested read that fails for another reason than a refusal (a chunk that does not
/// decode) fails the piece: it is not taken for a refusal and read whole through the fallback.
#[test]
fn a_failed_reduced_read_is_not_a_refusal() {
    let spawn = CountSpawn::new();
    for mode in [Mode::Caller, Mode::Pool] {
        let index = Arc::new(ListIndex {
            locs: vec![Some(loc(0, 4)), Some(loc(1, 4))],
        });
        let desc = grid_desc(2, 1, 4, index, BytesBlob::warm(4), Missing::Background);
        // the first decode fails: the reduced read's; a fallback would decode afterwards
        let dec = pattern();
        dec.fail.store(1, Ordering::SeqCst);
        let core = engine(as_dec(&dec), Arc::clone(&spawn));
        let slide = state(desc);
        let group = slide
            .extra_group(0, 1, 1, |_| {
                Ok(vec![super::ExtraLevel {
                    image: 0,
                    extent: Extent { w: 2, h: 2 },
                    synth: Arc::new(Pick { fallback_level: 0 }),
                    depth: 4,
                }])
            })
            .unwrap();
        let mut window = Window::new(PixelFormat::Rgb8, 2, 2);
        let job = ReadJob {
            slide: &slide,
            image: 0,
            level: group.levels()[0],
            rect: Rect::new(0, 0, 2, 2),
            reduce: 0,
            cache: false,
        };
        match block_on(read(&core, job, &mut window, mode)) {
            Err(e) => assert!(!crate::core::error::refuses_reduce(&e), "{mode:?}: {e}"),
            Ok(()) => panic!(
                "{mode:?}: read whole after a failure, painted {:?}",
                &window.buf[..3]
            ),
        }
    }
    spawn.join();
}

/// Finds its chunks through a parsed table, which another read may be building.
struct TableIndex;

const TABLE: TableId = TableId {
    image: 0,
    level: 0,
    tag: 1,
};

impl ChunkIndex for TableIndex {
    fn locate_many(
        &self,
        chunks: &[u64],
        t: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        t.parsed::<u64>(TABLE, |_| Ok((1, 8)))?;
        out.extend(chunks.iter().map(|&c| Some(loc(c, 4))));
        Ok(())
    }
}

/// A `Here` read that meets a table another read is building waits without a claim: while its
/// caller does not poll it, a blocking read of its chunk ends. A producer then makes its chunk.
#[test]
fn a_here_read_that_waits_for_a_table_holds_no_claim() {
    let desc = grid_desc(
        1,
        1,
        4,
        Arc::new(TableIndex),
        BytesBlob::warm(4),
        Missing::Background,
    );
    let queue = Queue::new();
    let core = queued(as_dec(&pattern()), Arc::clone(&queue));
    let slide = state(desc);
    let limits = Limits::default();
    let builder = Tables::new(&slide.desc.blobs, core.meta(), slide.id, &limits);
    let begun = builder.parsed::<u64>(TABLE, |_| {
        Err(PlanError::Need(Need {
            wants: smallvec![(BlobId(0), 0..4)],
        }))
    });
    assert!(matches!(begun, Err(PlanError::Need(_))));
    let rect = Rect::new(0, 0, 4, 4);
    let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
    let mut reading = Box::pin(read(
        &core,
        job_of(&slide, 0, rect),
        &mut window,
        Mode::Here,
    ));
    assert!(poll_once(reading.as_mut()), "the table is not built");
    assert_eq!(
        core.cache(CacheClass::Chunks).claimed(),
        0,
        "the read waits while it holds a claim"
    );
    builder.give_up_claims();
    assert!(is_tile(&rgb(&core, &slide, rect, Mode::Caller), 0, 4));
    block_on(queue.take());
    block_on(reading).unwrap();
    assert!(is_tile(&window.buf, 0, 4));
}

/// A derived level of 4 x 4 pieces, each made from the stored chunk of its cell.
struct Cells;

impl Synthesize for Cells {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        FailsOne { bad: u64::MAX }.pieces(rect, out);
    }
    fn key(&self, piece: Rect) -> DerivedKey {
        DerivedKey::Chunk(cell_of(piece))
    }
    fn inputs(&self, piece: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        let index = cell_of(piece);
        Ok(vec![Input::Stored {
            level: 0,
            kind: ChunkKind::Pixels { reduce: 0 },
            index,
            loc: loc(index, 4),
        }])
    }
    fn compose(&self, piece: Rect, _: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        FailsOne { bad: u64::MAX }.compose(piece, &[], cx)
    }
}

/// A read of two pieces fails as the input of the first does not decode. A read waiting for the
/// first piece gets that error. One waiting for the second, which is not damaged, does not: the
/// piece's claim is abandoned, so the waiter makes the piece itself.
#[test]
fn a_failed_piece_does_not_fail_the_others() {
    let hold = Hold::new();
    let dec = Arc::new(PatternDec {
        calls: AtomicUsize::new(0),
        by_index: Mutex::new(Vec::new()),
        fail: AtomicUsize::new(1),
        hold: Some(Arc::clone(&hold)),
    });
    let core = queued(as_dec(&dec), Queue::new());
    let slide = state(derived_slide(vec![Arc::new(Cells)], BytesBlob::warm(8)));
    let owner = {
        let (core, slide) = (core.clone(), Arc::clone(&slide));
        thread::spawn(move || {
            let mut window = Window::new(PixelFormat::Rgb8, 8, 4);
            block_on(read(
                &core,
                job_of(&slide, 1, Rect::new(0, 0, 8, 4)),
                &mut window,
                Mode::Caller,
            ))
        })
    };
    while hold.entered.load(Ordering::SeqCst) == 0 {
        thread::yield_now();
    }
    let cache = core.cache(CacheClass::Chunks);
    let (Claimed::Theirs(bad), Claimed::Theirs(good)) = (
        cache.claim(piece_key(&slide, 0)),
        cache.claim(piece_key(&slide, 1)),
    ) else {
        panic!("the owner holds both pieces while it decodes");
    };
    hold.go();
    let err = owner.join().unwrap().unwrap_err();
    assert!(err.to_string().ends_with("bad tile"), "{err}");
    assert_failed_with("damaged piece", bad, "bad tile");
    assert!(
        matches!(block_on(good), Outcome::Abandoned),
        "the other piece got the damaged one's error"
    );
}

/// The number of an option set is kept for the sets asked for last: a set first asked for once
/// many others are known keeps its number too, and one in use is not forgotten.
#[test]
fn the_option_sets_asked_for_last_keep_their_numbers() {
    let core = queued(as_dec(&pattern()), Queue::new());
    let number = |set: u32| core.variant_of(&set.to_be_bytes(), 1 << 20).unwrap();
    let first = number(0);
    for set in 1..64 {
        number(set);
    }
    assert_eq!(number(0), first);
    let late = number(64);
    assert_eq!(number(64), late, "the last set asked for is forgotten");
    assert_eq!(number(0), first, "a set in use is forgotten");
}
