//! Waits, modes and errors of the read loop. Each test states a rule the loop
//! keeps.

use std::{
    collections::BTreeMap,
    ops::Range,
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    task::{Context, Waker},
    thread,
    time::Duration,
};

use bytes::Bytes;
use smallvec::{SmallVec, smallvec};

use super::{
    ReadJob,
    checks::{CountSpawn, Pattern, Queue, Window, core_of, grid_slide, pixel, state},
    chunk, read,
    read::Mode,
};
use crate::core::{
    buf::PoolBuf,
    cache::Claimed,
    chunk::{Chunk, ChunkKey, ChunkKind, SlideId},
    error::{CodecName, CorruptKind, Error, Result, corrupt},
    geom::{Extent, Rect, Size},
    io::{Access, Blob, BoxFut, Version},
    limits::Limits,
    owner::{Core, CoreParts},
    pixel::{PixelFormat, SampleLayout},
    plan::{PlanError, Tables},
    size::ByteSize,
    source::{
        BlobId, Codec, Container, DecodeCx, DecodeReq, Decoders, DerivedKey, FrameInfo, ImageDesc,
        Input, Layout, LevelSource, Metadata, Missing, Plane, SlideDesc, SlideIdentity, Synthesize,
    },
    task::{Spawn, block_on},
    tuning::Tuning,
};

/// Drops every spawned future without running it, as a runtime does at shutdown.
struct Drops;

impl Spawn for Drops {
    fn spawn(&self, _: BoxFut<'static, ()>) {}

    fn spawn_blocking(&self, _: BoxFut<'static, ()>) {}
}

fn core_with(
    dec: Arc<dyn Decoders>,
    spawner: Arc<dyn Spawn>,
    chunk_cache: u64,
    tuning: Tuning,
) -> Core {
    Core::new(CoreParts {
        limits: Limits::default(),
        chunk_cache,
        metadata_cache: 1 << 20,
        derived_cache: 1 << 20,
        threads: 2,
        decoders: dec,
        spawner,
        tuning,
    })
    .unwrap()
}

fn key0(index: u64) -> ChunkKey {
    ChunkKey {
        slide: SlideId(1),
        image: 0,
        level: 0,
        kind: ChunkKind::Pixels { reduce: 0 },
        index,
    }
}

/// The pixels the `Pattern` decoder gives chunk `index` of `tile` pixels.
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

fn assert_tile(window: &Window, index: u64, tile: u32) {
    for y in 0..tile {
        for x in 0..tile {
            let at = ((y * tile + x) * 3) as usize;
            assert_eq!(
                &window.buf[at..at + 3],
                &pixel(index, x, y),
                "pixel {x},{y}"
            );
        }
    }
}

/// A `Pool` producer that meets a chunk another read owns awaits it: one poll returns at
/// once. Blocking there would hold a thread of the spawner (the store's runtime) for as long as
/// the other read takes.
#[test]
fn a_pool_producer_awaits_a_chunk_another_read_owns() {
    let (desc, dec) = grid_slide(2, 2, 8);
    let queue = Queue::new();
    let core = core_with(dec, queue.clone(), 32 << 20, Tuning::default());
    let slide = state(desc);
    let Claimed::Mine(claim) = core
        .cache(crate::core::source::CacheClass::Chunks)
        .claim(key0(0))
    else {
        panic!("the test owns chunk 0");
    };
    let mut window = Window::new(PixelFormat::Rgb8, 8, 8);
    {
        let job = ReadJob {
            slide: &slide,
            image: 0,
            level: 0,
            rect: Rect::new(0, 0, 8, 8),
            reduce: 0,
            cache: true,
        };
        let mut reading = pin!(read(&core, job, &mut window, Mode::Pool));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(reading.as_mut().poll(&mut cx).is_pending());
        let mut producer = queue.take();
        let (tx, rx) = mpsc::channel();
        let poller = thread::spawn(move || {
            let mut cx = Context::from_waker(Waker::noop());
            let first = producer.as_mut().poll(&mut cx).is_pending();
            tx.send(first).unwrap();
            producer
        });
        let first = rx.recv_timeout(Duration::from_secs(5));
        claim.publish(Ok(pattern_chunk(0, 8))).unwrap();
        assert_eq!(
            first,
            Ok(true),
            "the producer's first poll returned while it waits"
        );
        let producer = poller.join().unwrap();
        block_on(producer);
        block_on(reading).unwrap();
    }
    assert_tile(&window, 0, 8);
}

/// A read that waits for another read's chunk is parked: the decode rule does not count it.
#[test]
fn a_waiting_read_is_not_counted_as_active() {
    let (desc, dec) = grid_slide(2, 2, 8);
    let core = core_of(dec, CountSpawn::new());
    let slide = state(desc);
    let Claimed::Mine(claim) = core
        .cache(crate::core::source::CacheClass::Chunks)
        .claim(key0(0))
    else {
        panic!("the test owns chunk 0");
    };
    let reader = {
        let core = core.clone();
        let slide = Arc::clone(&slide);
        thread::spawn(move || {
            let mut window = Window::new(PixelFormat::Rgb8, 8, 8);
            let job = ReadJob {
                slide: &slide,
                image: 0,
                level: 0,
                rect: Rect::new(0, 0, 8, 8),
                reduce: 0,
                cache: true,
            };
            block_on(read(&core, job, &mut window, Mode::Caller)).unwrap();
            window
        })
    };
    while claim.listeners() == 0 {
        thread::sleep(Duration::from_millis(1));
    }
    thread::sleep(Duration::from_millis(20));
    let active = core.pool().active();
    claim.publish(Ok(pattern_chunk(0, 8))).unwrap();
    let window = reader.join().unwrap();
    assert_eq!(active, 0, "the waiting read was counted");
    assert_tile(&window, 0, 8);
}

/// A `Pool` read whose producer the spawner drops unpolled (a runtime shutting down) ends with
/// an error instead of waiting forever.
#[test]
fn a_dropped_producer_ends_the_pool_read() {
    let (desc, dec) = grid_slide(2, 2, 8);
    let core = core_with(dec, Arc::new(Drops), 32 << 20, Tuning::default());
    let slide = state(desc);
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut window = Window::new(PixelFormat::Rgb8, 8, 8);
        let job = ReadJob {
            slide: &slide,
            image: 0,
            level: 0,
            rect: Rect::new(0, 0, 8, 8),
            reduce: 0,
            cache: true,
        };
        tx.send(block_on(read(&core, job, &mut window, Mode::Pool)).is_err())
            .unwrap();
    });
    assert_eq!(rx.recv_timeout(Duration::from_secs(5)), Ok(true));
}

/// `chunk` returns the chunk it produced, whether or not the cache keeps it.
#[test]
fn a_chunk_is_returned_without_a_cache() {
    for mode in [Mode::Caller, Mode::Pool, Mode::Lane, Mode::Here] {
        let (desc, dec) = grid_slide(2, 2, 8);
        let spawn = CountSpawn::new();
        let core = core_with(dec, spawn.clone(), 0, Tuning::default());
        let slide = state(desc);
        let got = block_on(chunk(&core, &slide, 0, 0, 3, mode)).unwrap();
        spawn.join();
        let Chunk::U8 { size, data, .. } = &*got else {
            panic!("pixels");
        };
        assert_eq!(*size, Size { w: 8, h: 8 });
        assert_eq!(&data[..3], &pixel(3, 0, 0), "{mode:?}");
    }
}

/// Decodes chunk 1 with an error, the others as `Pattern` does.
struct FailOne(Pattern);

impl Decoders for FailOne {
    fn probe(&self, c: &Codec, p: &[Bytes]) -> Result<FrameInfo> {
        self.0.probe(c, p)
    }

    fn decode(&self, c: &Codec, p: &[Bytes], req: &DecodeReq, cx: &DecodeCx<'_>) -> Result<Chunk> {
        if req.at.index == 1 {
            return Err(corrupt(CorruptKind::Inconsistent, "chunk 1"));
        }
        self.0.decode(c, p, req, cx)
    }

    fn can_reduce(&self, c: &Codec, s: u8) -> bool {
        self.0.can_reduce(c, s)
    }

    fn heavy_pixels(&self, c: &Codec) -> u64 {
        self.0.heavy_pixels(c)
    }

    fn name(&self, _: &Codec) -> CodecName {
        CodecName::Raw
    }
}

/// One failed decode fails the read, and the chunks decoded beside it are still published:
/// the next read finds them.
#[test]
fn a_failed_decode_does_not_drop_the_others() {
    let (desc, _) = grid_slide(3, 1, 8);
    let dec = Arc::new(FailOne(Pattern {
        calls: AtomicUsize::new(0),
    }));
    let core = core_of(dec, CountSpawn::new());
    let slide = state(desc);
    let mut window = Window::new(PixelFormat::Rgb8, 24, 8);
    let job = ReadJob {
        slide: &slide,
        image: 0,
        level: 0,
        rect: Rect::new(0, 0, 24, 8),
        reduce: 0,
        cache: true,
    };
    assert!(block_on(read(&core, job, &mut window, Mode::Caller)).is_err());
    let cache = core.cache(crate::core::source::CacheClass::Chunks);
    assert!(cache.get(&key0(0)).is_some(), "chunk 0");
    assert!(cache.get(&key0(2)).is_some(), "chunk 2");
    assert!(cache.get(&key0(1)).is_none(), "an error is not cached");
}

/// A blob of a store: nothing without a fetch.
struct Remote {
    gets: AtomicUsize,
}

impl Blob for Remote {
    fn len(&self) -> u64 {
        1 << 20
    }

    fn version(&self) -> Option<Version> {
        None
    }

    fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
        None
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        let out = ranges
            .iter()
            .map(|r| Bytes::from(vec![5u8; (r.end - r.start) as usize]))
            .collect();
        Box::pin(std::future::ready(Ok(out)))
    }
}

/// Pieces of 4 x 4 pixels, each needing its own table byte before it names its inputs (none).
struct Needy;

impl Synthesize for Needy {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        let x0 = rect.x.div_euclid(4) * 4;
        let mut x = x0;
        while x < rect.x_end() {
            out.push(Rect::new(x, 0, 4, 4));
            x += 4;
        }
    }

    fn key(&self, _: Rect) -> DerivedKey {
        DerivedKey::Uncached
    }

    fn inputs(&self, piece: Rect, t: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        let at = piece.x as u64;
        t.bytes(BlobId(0), at..at + 1)?;
        Ok(Vec::new())
    }

    fn compose(&self, piece: Rect, _: &[Arc<Chunk>], _: &DecodeCx<'_>) -> Result<Chunk> {
        Ok(Chunk::U8 {
            size: piece.size(),
            layout: SampleLayout::RGB8,
            data: PoolBuf::detached(vec![1u8; (piece.w * piece.h * 3) as usize]),
        })
    }
}

fn derived_slide(synth: Arc<dyn Synthesize>, blob: Arc<dyn Blob>, w: u64) -> SlideDesc {
    SlideDesc {
        identity: SlideIdentity {
            driver: "test",
            location: "mem".into(),
            versions: vec![None],
            limits: None,
        },
        meta: Metadata {
            container: Container::Isyntax,
            vendor: None,
            flavor: "test",
            mpp: None,
            objective_power: None,
            bounds: None,
            background: [0, 0, 0],
        },
        properties: BTreeMap::new(),
        images: vec![ImageDesc {
            plane: Plane::default(),
            layout: SampleLayout::RGB8,
            background: [0, 0, 0],
            levels: vec![LevelSource {
                extent: Extent { w, h: 4 },
                downsample: 1.0,
                tile_hint: Size { w: 4, h: 4 },
                layout: Layout::Derived(synth),
                codecs: SmallVec::new(),
                missing: Missing::Background,
                access: Access::Tiles,
                regions: None,
            }],
        }],
        associated: Vec::new(),
        icc: None,
        blobs: vec![blob],
        profile: crate::core::io::ProfileId(0),
    }
}

/// Twelve pieces that each miss a table byte cost one need round, not twelve: past
/// `plan_rounds` (8) the read would fail.
#[test]
fn the_needs_of_every_piece_are_one_round() {
    let remote = Arc::new(Remote {
        gets: AtomicUsize::new(0),
    });
    let desc = derived_slide(Arc::new(Needy), remote.clone(), 48);
    let core = core_of(
        Arc::new(Pattern {
            calls: AtomicUsize::new(0),
        }),
        CountSpawn::new(),
    );
    let slide = state(desc);
    let mut window = Window::new(PixelFormat::Rgb8, 48, 4);
    let job = ReadJob {
        slide: &slide,
        image: 0,
        level: 0,
        rect: Rect::new(0, 0, 48, 4),
        reduce: 0,
        cache: true,
    };
    block_on(read(&core, job, &mut window, Mode::Caller)).unwrap();
    assert_eq!(remote.gets.load(Ordering::SeqCst), 1);
    assert!(window.buf.iter().all(|&b| b == 1));
}

/// Records the name of each thread that decodes.
struct Where {
    inner: Pattern,
    threads: Mutex<Vec<String>>,
}

impl Decoders for Where {
    fn probe(&self, c: &Codec, p: &[Bytes]) -> Result<FrameInfo> {
        self.inner.probe(c, p)
    }

    fn decode(&self, c: &Codec, p: &[Bytes], req: &DecodeReq, cx: &DecodeCx<'_>) -> Result<Chunk> {
        self.threads
            .lock()
            .unwrap()
            .push(thread::current().name().unwrap_or("").to_string());
        self.inner.decode(c, p, req, cx)
    }

    fn can_reduce(&self, c: &Codec, s: u8) -> bool {
        self.inner.can_reduce(c, s)
    }

    fn heavy_pixels(&self, c: &Codec) -> u64 {
        self.inner.heavy_pixels(c)
    }

    fn name(&self, _: &Codec) -> CodecName {
        CodecName::Raw
    }
}

/// A piece made of a nested read of level 0.
struct Nested;

impl Synthesize for Nested {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        out.push(rect);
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
        let Chunk::U8 { size, layout, data } = &*got[0] else {
            return Err(Error::Cancelled);
        };
        Ok(Chunk::U8 {
            size: *size,
            layout: *layout,
            data: cx.bufs.pixels_from(&data[..]),
        })
    }
}

/// In `Pool` mode every decode is a pool job, the decodes of a nested read too.
#[test]
fn a_nested_read_of_a_pool_read_decodes_on_the_pool() {
    let (mut desc, _) = grid_slide(2, 2, 8);
    let extent = desc.images[0].levels[0].extent;
    desc.images[0].levels.push(LevelSource {
        extent,
        downsample: 1.0,
        tile_hint: Size { w: 8, h: 8 },
        layout: Layout::Derived(Arc::new(Nested)),
        codecs: smallvec![],
        missing: Missing::Background,
        access: Access::Tiles,
        regions: None,
    });
    let dec = Arc::new(Where {
        inner: Pattern {
            calls: AtomicUsize::new(0),
        },
        threads: Mutex::new(Vec::new()),
    });
    let spawn = CountSpawn::new();
    let core = core_of(dec.clone(), spawn.clone());
    let slide = state(desc);
    let mut window = Window::new(PixelFormat::Rgb8, 16, 16);
    let job = ReadJob {
        slide: &slide,
        image: 0,
        level: 1,
        rect: Rect::new(0, 0, 16, 16),
        reduce: 0,
        cache: true,
    };
    block_on(read(&core, job, &mut window, Mode::Pool)).unwrap();
    spawn.join();
    let threads = dec.threads.lock().unwrap().clone();
    assert_eq!(threads.len(), 4);
    assert!(
        threads.iter().all(|name| name.starts_with("lamelle-")),
        "{threads:?}"
    );
    let at = ((9 * 16 + 9) * 3) as usize;
    assert_eq!(&window.buf[at..at + 3], &pixel(3, 1, 1));
}

/// A hit is counted, though the cache writes no counter on its hit path: the read adds its
/// hits once.
#[test]
fn a_warm_read_counts_its_hits() {
    for mode in [Mode::Caller, Mode::Pool, Mode::Lane, Mode::Here] {
        let (desc, dec) = grid_slide(2, 2, 8);
        let spawn = CountSpawn::new();
        let core = core_of(dec, spawn.clone());
        let slide = state(desc);
        let mut window = Window::new(PixelFormat::Rgb8, 16, 16);
        for _ in 0..2 {
            let job = ReadJob {
                slide: &slide,
                image: 0,
                level: 0,
                rect: Rect::new(0, 0, 16, 16),
                reduce: 0,
                cache: true,
            };
            block_on(read(&core, job, &mut window, mode)).unwrap();
        }
        spawn.join();
        let stats = core.cache(crate::core::source::CacheClass::Chunks).stats();
        assert_eq!((stats.hits, stats.misses), (4, 4), "{mode:?}");
    }
}

/// A cached chunk returned by `chunk` counts as a hit.
#[test]
fn a_cached_chunk_counts_its_hit() {
    let (desc, dec) = grid_slide(2, 2, 8);
    let spawn = CountSpawn::new();
    let core = core_of(dec, spawn.clone());
    let slide = state(desc);
    block_on(chunk(&core, &slide, 0, 0, 1, Mode::Caller)).unwrap();
    block_on(chunk(&core, &slide, 0, 0, 1, Mode::Caller)).unwrap();
    spawn.join();
    let stats = core.cache(crate::core::source::CacheClass::Chunks).stats();
    assert_eq!((stats.hits, stats.misses), (1, 1));
}

/// One piece of 4 x 4 that needs `0..n` of blob 0 as table bytes before it names its inputs
/// (none).
struct NeedsBytes(u64);

impl Synthesize for NeedsBytes {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        let _ = rect;
        out.push(Rect::new(0, 0, 4, 4));
    }

    fn key(&self, _: Rect) -> DerivedKey {
        DerivedKey::Uncached
    }

    fn inputs(&self, _: Rect, t: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        t.bytes(BlobId(0), 0..self.0)?;
        Ok(Vec::new())
    }

    fn compose(&self, piece: Rect, _: &[Arc<Chunk>], _: &DecodeCx<'_>) -> Result<Chunk> {
        Ok(Chunk::U8 {
            size: piece.size(),
            layout: SampleLayout::RGB8,
            data: PoolBuf::detached(vec![3u8; (piece.w * piece.h * 3) as usize]),
        })
    }
}

/// Level 0 needs `n` table bytes; level 1 is a nested read of level 0.
fn nested_needs(n: u64, remote: Arc<Remote>) -> SlideDesc {
    let mut desc = derived_slide(Arc::new(NeedsBytes(n)), remote, 4);
    let level0 = &desc.images[0].levels[0];
    let extent = level0.extent;
    desc.images[0].levels.push(LevelSource {
        extent,
        downsample: 1.0,
        tile_hint: Size { w: 4, h: 4 },
        layout: Layout::Derived(Arc::new(Nested)),
        codecs: smallvec![],
        missing: Missing::Background,
        access: Access::Tiles,
        regions: None,
    });
    desc
}

fn read_level1(core: &Core, slide: &Arc<super::SlideState>) -> Result<()> {
    let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
    let job = ReadJob {
        slide,
        image: 0,
        level: 1,
        rect: Rect::new(0, 0, 4, 4),
        reduce: 0,
        cache: true,
    };
    block_on(read(core, job, &mut window, Mode::Caller))
}

/// A nested read's tables have the core's limits: its table bytes are held to
/// `tile_table_bytes`.
#[test]
fn a_nested_read_keeps_the_table_limit() {
    let remote = Arc::new(Remote {
        gets: AtomicUsize::new(0),
    });
    let slide = state(nested_needs(1000, remote));
    let core = Core::new(CoreParts {
        limits: Limits {
            tile_table_bytes: ByteSize::bytes(100),
            ..Limits::default()
        },
        chunk_cache: 1 << 20,
        metadata_cache: 1 << 20,
        derived_cache: 1 << 20,
        threads: 2,
        decoders: Arc::new(Pattern {
            calls: AtomicUsize::new(0),
        }),
        spawner: CountSpawn::new(),
        tuning: Tuning::default(),
    })
    .unwrap();
    let got = read_level1(&core, &slide);
    assert!(
        matches!(
            got,
            Err(Error::LimitExceeded {
                limit: crate::core::error::Limit::TileTableBytes,
                ..
            })
        ),
        "{got:?}"
    );
}

/// A nested read's tables are the slide's: a second read finds the table bytes the first
/// fetched in the metadata cache.
#[test]
fn a_nested_read_finds_the_slides_cached_tables() {
    let remote = Arc::new(Remote {
        gets: AtomicUsize::new(0),
    });
    let slide = state(nested_needs(16, remote.clone()));
    let core = core_of(
        Arc::new(Pattern {
            calls: AtomicUsize::new(0),
        }),
        CountSpawn::new(),
    );
    read_level1(&core, &slide).unwrap();
    assert_eq!(remote.gets.load(Ordering::SeqCst), 1);
    read_level1(&core, &slide).unwrap();
    assert_eq!(remote.gets.load(Ordering::SeqCst), 1, "fetched again");
}

/// A nested read looks its table bytes up under the slide's own id. A direct read of
/// level 0 caches them; the nested read of level 0 under level 1 must find them.
#[test]
fn a_nested_read_finds_what_a_direct_read_of_the_slide_cached() {
    let remote = Arc::new(Remote {
        gets: AtomicUsize::new(0),
    });
    let slide = state(nested_needs(16, remote.clone()));
    let core = core_of(
        Arc::new(Pattern {
            calls: AtomicUsize::new(0),
        }),
        CountSpawn::new(),
    );
    let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
    let job = ReadJob {
        slide: &slide,
        image: 0,
        level: 0,
        rect: Rect::new(0, 0, 4, 4),
        reduce: 0,
        cache: true,
    };
    block_on(read(&core, job, &mut window, Mode::Caller)).unwrap();
    assert_eq!(remote.gets.load(Ordering::SeqCst), 1);
    read_level1(&core, &slide).unwrap();
    assert_eq!(
        remote.gets.load(Ordering::SeqCst),
        1,
        "the nested read fetched again"
    );
}

/// One piece whose inputs need `k` table ranges one after the other: `k` need rounds.
struct Chain(u64);

impl Synthesize for Chain {
    fn pieces(&self, _: Rect, out: &mut Vec<Rect>) {
        out.push(Rect::new(0, 0, 4, 4));
    }

    fn key(&self, _: Rect) -> DerivedKey {
        DerivedKey::Uncached
    }

    fn inputs(&self, _: Rect, t: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        for r in 0..self.0 {
            t.bytes(BlobId(0), r * 100..r * 100 + 1)?;
        }
        Ok(Vec::new())
    }

    fn compose(&self, piece: Rect, _: &[Arc<Chunk>], _: &DecodeCx<'_>) -> Result<Chunk> {
        Ok(Chunk::U8 {
            size: piece.size(),
            layout: SampleLayout::RGB8,
            data: PoolBuf::detached(vec![3u8; (piece.w * piece.h * 3) as usize]),
        })
    }
}

/// A nested read has the core's `plan_rounds` (default 8): four rounds pass.
#[test]
fn a_nested_read_keeps_the_core_plan_rounds() {
    let remote = Arc::new(Remote {
        gets: AtomicUsize::new(0),
    });
    let mut desc = derived_slide(Arc::new(Chain(4)), remote.clone(), 4);
    let level0 = &desc.images[0].levels[0];
    let extent = level0.extent;
    desc.images[0].levels.push(LevelSource {
        extent,
        downsample: 1.0,
        tile_hint: Size { w: 4, h: 4 },
        layout: Layout::Derived(Arc::new(Nested)),
        codecs: smallvec![],
        missing: Missing::Background,
        access: Access::Tiles,
        regions: None,
    });
    let slide = state(desc);
    let core = core_of(
        Arc::new(Pattern {
            calls: AtomicUsize::new(0),
        }),
        CountSpawn::new(),
    );
    let got = read_level1(&core, &slide);
    eprintln!("{got:?}, {} fetches", remote.gets.load(Ordering::SeqCst));
    got.unwrap();
}
