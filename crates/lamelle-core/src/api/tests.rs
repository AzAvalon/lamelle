//! The facade over local files, blobs of the caller's, and the default lanes.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    ByteSize,
    api::{Engine, Location, Slide},
    core::{
        error::{Error, InvalidRequest, Limit},
        exec::Ahead,
        geom::Region,
        io::{Blob, Dir, MemBlob, MemDir, Version},
        limits::Limits,
        pixel::PixelFormat,
        task::block_on,
        tuning::Tuning,
    },
    formats::tiff::{
        tag,
        testutil::{self, V},
    },
    store::StoreOptions,
    test_support::{Counting, engine},
};
use lamelle_testkit::slides::TempDir;

/// Tile side of the test slide.
const T: u32 = 16;
/// Bytes of one uncompressed RGB tile.
const TB: u32 = T * T * 3;

/// The value of byte `i` of tile `t`.
fn sample(t: u32, i: u32) -> u8 {
    u8::try_from((t * 53 + i * 7) % 251).unwrap()
}

/// A 40 x 24 RGB slide in tiles of 16 (3 x 2 tiles, the last column and row partial), tile 4
/// absent when `sparse`, with an ICC profile of 3 bytes.
fn slide_bytes(sparse: bool) -> Vec<u8> {
    let offsets: Vec<Option<u32>> = (0..6)
        .map(|t| (!(sparse && t == 4)).then_some(t * TB))
        .collect();
    let dir = vec![
        (tag::IMAGE_WIDTH, V::Long(vec![40])),
        (tag::IMAGE_LENGTH, V::Long(vec![24])),
        (tag::BITS_PER_SAMPLE, V::Short(vec![8, 8, 8])),
        (tag::COMPRESSION, V::Short(vec![1])),
        (tag::PHOTOMETRIC, V::Short(vec![2])),
        (tag::SAMPLES_PER_PIXEL, V::Short(vec![3])),
        (tag::TILE_WIDTH, V::Short(vec![16])),
        (tag::TILE_LENGTH, V::Short(vec![16])),
        (tag::TILE_OFFSETS, V::AtOr0(offsets)),
        (tag::TILE_BYTE_COUNTS, V::Long(vec![TB; 6])),
        (tag::ICC_PROFILE, V::Raw(7, 3, vec![9, 8, 7])),
    ];
    let tiles: Vec<u8> = (0..6)
        .flat_map(|t| (0..TB).map(move |i| sample(t, i)))
        .collect();
    testutil::build(&[dir], &tiles).0
}

/// The slide of [`slide_bytes`] (not sparse) with its tiles coded PackBits, as literal runs of
/// 128 bytes: the same pixels through a codec that is not uncompressed samples.
fn packed_slide_bytes() -> Vec<u8> {
    let tiles: Vec<Vec<u8>> = (0..6)
        .map(|t| {
            let raw: Vec<u8> = (0..TB).map(|i| sample(t, i)).collect();
            raw.chunks(128)
                .flat_map(|run| {
                    // a literal run of n bytes: n - 1, then the bytes
                    std::iter::once(u8::try_from(run.len() - 1).unwrap()).chain(run.iter().copied())
                })
                .collect()
        })
        .collect();
    let len = u32::try_from(tiles[0].len()).unwrap();
    let dir = vec![
        (tag::IMAGE_WIDTH, V::Long(vec![40])),
        (tag::IMAGE_LENGTH, V::Long(vec![24])),
        (tag::BITS_PER_SAMPLE, V::Short(vec![8, 8, 8])),
        (tag::COMPRESSION, V::Short(vec![32773])),
        (tag::PHOTOMETRIC, V::Short(vec![2])),
        (tag::SAMPLES_PER_PIXEL, V::Short(vec![3])),
        (tag::TILE_WIDTH, V::Short(vec![16])),
        (tag::TILE_LENGTH, V::Short(vec![16])),
        (
            tag::TILE_OFFSETS,
            V::AtOr0((0..6).map(|t| Some(t * len)).collect()),
        ),
        (tag::TILE_BYTE_COUNTS, V::Long(vec![len; 6])),
    ];
    testutil::build(&[dir], &tiles.concat()).0
}

/// The pixel (`x`, `y`) of the slide of [`slide_bytes`]: its tile's bytes, or white where the
/// slide is not.
fn pixel(x: i64, y: i64, sparse: bool) -> [u8; 3] {
    if !(0..40).contains(&x) || !(0..24).contains(&y) {
        return [255; 3];
    }
    let (x, y) = (u32::try_from(x).unwrap(), u32::try_from(y).unwrap());
    let t = (y / T) * 3 + x / T;
    if sparse && t == 4 {
        return [255; 3];
    }
    let i = ((y % T) * T + x % T) * 3;
    [sample(t, i), sample(t, i + 1), sample(t, i + 2)]
}

fn expected(x: i64, y: i64, w: u32, h: u32, sparse: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for j in 0..i64::from(h) {
        for i in 0..i64::from(w) {
            out.extend_from_slice(&pixel(x + i, y + j, sparse));
        }
    }
    out
}

fn write_slide(dir: &Path, sparse: bool) -> PathBuf {
    let path = dir.join("slide.tif");
    std::fs::write(&path, slide_bytes(sparse)).unwrap();
    path
}

/// The slide of [`write_slide`] (uncompressed: its small async reads run on the caller) and
/// its PackBits copy (its async reads run on a lane), in `dir`.
fn write_caller_and_lane_slides(dir: &Path) -> [PathBuf; 2] {
    let packed = dir.join("packed.tif");
    std::fs::write(&packed, packed_slide_bytes()).unwrap();
    [write_slide(dir, false), packed]
}

/// Windows inside, across the edges and outside the slide read the same blocking and async,
/// and as the tiles hold them.
#[test]
fn a_local_slide_reads_blocking_and_async_alike() {
    let dir = TempDir::new("reads");
    let path = write_slide(&dir, false);
    let engine = engine();
    let slide = engine.open(&path).unwrap();
    let async_slide = block_on(engine.open_async(&path)).unwrap();
    assert_eq!(slide.levels().len(), 1);
    let l = slide.levels()[0];
    assert_eq!(
        (l.width, l.height, l.tile_width, l.tile_height),
        (40, 24, 16, 16)
    );
    assert_eq!(slide.info().flavor, "generic-tiff");
    assert_eq!(slide.properties()["openslide.vendor"], "generic-tiff");
    for (x, y, w, h) in [
        (0, 0, 40, 24),
        (5, 3, 20, 17),
        (-7, -5, 12, 9),
        (30, 20, 30, 30),
        (100, 100, 4, 4),
        (15, 15, 2, 2),
    ] {
        let want = expected(x, y, w, h, false);
        let got = slide
            .read(crate::ReadRequest::at_level(0, x, y, w, h))
            .unwrap();
        assert_eq!((got.width(), got.height()), (w, h));
        assert_eq!(got.as_bytes(), want.as_slice(), "blocking {x},{y} {w}x{h}");
        let got =
            block_on(async_slide.read_async(crate::ReadRequest::at_level(0, x, y, w, h))).unwrap();
        assert_eq!(got.into_bytes(), want, "async {x},{y} {w}x{h}");
    }
    let empty = slide
        .read(crate::ReadRequest::at_level(0, 3, 3, 0, 5))
        .unwrap();
    assert!(empty.as_bytes().is_empty());
}

/// The engine counts its reads and each slide its own: blocking and async, `read_into` too,
/// those that returned pixels with their pixels and latency, those refused as failed.
#[test]
fn reads_are_counted_by_the_engine_and_each_slide() {
    use crate::ReadRequest;
    use crate::core::{exec::OutLayout, exec::Sink, telemetry::SlideStats};

    /// Packed RGB rows of 40 x 24.
    struct Rows(Vec<u8>);

    impl Sink for Rows {
        fn layout(&self) -> OutLayout {
            OutLayout::new(PixelFormat::Rgb8, 40, 24, 40 * 3)
        }

        fn rows(&mut self, y: u32, n: u32) -> &mut [u8] {
            let (a, z) = (y as usize * 120, (y + n) as usize * 120);
            &mut self.0[a..z]
        }
    }

    let dir = TempDir::new("counted-reads");
    let [plain, packed] = write_caller_and_lane_slides(&dir);
    let engine = engine();
    let (a, b) = (engine.open(&plain).unwrap(), engine.open(&packed).unwrap());
    let before = engine.stats().reads;
    a.read(ReadRequest::at_level(0, 0, 0, 40, 24)).unwrap();
    block_on(a.read_async(ReadRequest::at_level(0, 5, 3, 20, 17))).unwrap();
    block_on(b.read_async(ReadRequest::at_level(0, 0, 0, 16, 16))).unwrap();
    let mut rows = Rows(vec![0; 40 * 24 * 3]);
    b.read_into(ReadRequest::at_level(0, 0, 0, 40, 24), &mut rows)
        .unwrap();
    assert_eq!(rows.0, expected(0, 0, 40, 24, false));
    assert!(
        a.read(ReadRequest::at_level(7, 0, 0, 4, 4)).is_err(),
        "no level 7"
    );
    let s = engine.stats().reads;
    let reads = s.latency.since(&before.latency);
    assert_eq!(reads.count(), 4);
    assert!(reads.sum() > 0 && reads.quantile(1.0) > 0, "{reads:?}");
    assert_eq!(
        (s.pixels, s.failed, s.cancelled),
        (960 + 340 + 256 + 960, 1, 0)
    );
    let (sa, sb) = (a.stats(), b.stats());
    assert_eq!(
        (sa.reads, sa.pixels, sa.failed, sa.cancelled),
        (2, 960 + 340, 1, 0)
    );
    assert_eq!((sb.reads, sb.pixels, sb.failed), (2, 256 + 960, 0));
    assert!(sa.read_ns > 0 && sa.read_ns + sb.read_ns == reads.sum());
    // a clone counts with its slide; another open of the file apart
    let again = engine.open(&plain).unwrap();
    a.clone()
        .read(ReadRequest::at_level(0, 0, 0, 4, 4))
        .unwrap();
    assert_eq!(a.stats().reads, 3);
    assert_eq!(again.stats(), SlideStats::default());
    assert_eq!(engine.stats().pinned_slide_ids, 2);
    drop((a, b, again));
    let closed = engine.stats();
    assert_eq!((closed.pinned_slide_ids, closed.retained_slide_ids), (0, 2));
    assert_eq!(closed.reads.latency.count(), 5);
}

/// A local slide's async read runs whole on a lane (the PackBits slide), or on the
/// caller (the uncompressed one). Dropped after its first poll, it is dropped on its
/// lane too: once its lane task has ended no claim stays open, and the next read reads.
#[test]
fn a_dropped_local_async_read_leaves_no_claim() {
    use std::{
        sync::atomic::{Ordering, fence},
        time::{Duration, Instant},
    };

    use crate::core::source::CacheClass;

    let dir = TempDir::new("dropped-lane");
    for path in write_caller_and_lane_slides(&dir) {
        let engine = engine();
        let slide = engine.open(&path).unwrap();
        let handles = slide.handles();
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        for _ in 0..50 {
            let mut read =
                Box::pin(slide.read_async(crate::ReadRequest::at_level(0, 0, 0, 40, 24)));
            let _ = read.as_mut().poll(&mut cx);
            drop(read);
            engine.clear();
        }
        // A dropped lane read's task may not have claimed anything yet: no claim open now
        // proves nothing. Each task holds a handle of the slide until it ends, its claims
        // resolved by then; the deadline only keeps a hang from stalling the suite.
        let deadline = Instant::now() + Duration::from_secs(60);
        while slide.handles() > handles {
            assert!(
                Instant::now() < deadline,
                "a dropped read's lane task never ends: {}",
                path.display()
            );
            std::thread::yield_now();
        }
        // the count was read relaxed: see what the tasks did before their handles dropped
        fence(Ordering::Acquire);
        let claimed = engine.core().cache(CacheClass::Chunks).claimed();
        assert_eq!(claimed, 0, "{}", path.display());
        let got =
            block_on(slide.read_async(crate::ReadRequest::at_level(0, 0, 0, 40, 24))).unwrap();
        assert_eq!(got.into_bytes(), expected(0, 0, 40, 24, false));
    }
}

/// Holds the one local-I/O thread of `engine` until the sender given back is dropped.
fn hold_lane(engine: &Engine) -> std::sync::mpsc::Sender<()> {
    let (hold, held) = std::sync::mpsc::channel();
    let (entered, on_lane) = std::sync::mpsc::channel();
    engine.core().spawn_on(
        true,
        Box::pin(async move {
            entered.send(()).unwrap();
            let _ = held.recv();
        }),
    );
    on_lane.recv().unwrap();
    hold
}

/// Async reads of a local slide dropped while they wait for their lane decode nothing once it
/// is free: the reads still wanted do not wait for them.
#[test]
fn local_async_reads_dropped_before_their_turn_decode_nothing() {
    use std::time::{Duration, Instant};

    let dir = TempDir::new("dropped-queued");
    let [_, packed] = write_caller_and_lane_slides(&dir);
    let engine = Engine::builder().threads(1).build().unwrap();
    let slide = engine.open(&packed).unwrap();
    let handles = slide.handles();
    let hold = hold_lane(&engine);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    for _ in 0..8 {
        let mut read = Box::pin(slide.read_async(crate::ReadRequest::at_level(0, 0, 0, 40, 24)));
        assert!(read.as_mut().poll(&mut cx).is_pending());
    }
    assert_eq!(slide.handles(), handles + 8, "one lane task a read");
    drop(hold);
    let deadline = Instant::now() + Duration::from_secs(60);
    while slide.handles() > handles {
        assert!(
            Instant::now() < deadline,
            "a dropped read's task never ends"
        );
        std::thread::yield_now();
    }
    assert_eq!(engine.stats().pool.decode.count(), 0);
    let got = block_on(slide.read_async(crate::ReadRequest::at_level(0, 0, 0, 40, 24))).unwrap();
    assert_eq!(got.into_bytes(), expected(0, 0, 40, 24, false));
}

/// `has_data_of_async` of a local slide reads its tables on a local-I/O thread, not on the
/// caller's executor: with that thread held, it waits.
#[test]
fn has_data_of_async_runs_on_the_lane() {
    let dir = TempDir::new("has-data-lane");
    let path = write_slide(&dir, false);
    let engine = Engine::builder().threads(1).build().unwrap();
    let slide = engine.open(&path).unwrap();
    let hold = hold_lane(&engine);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    let mut asked =
        Box::pin(slide.has_data_of_async(crate::ReadRequest::at_level(0, 0, 0, 40, 24)));
    assert!(
        asked.as_mut().poll(&mut cx).is_pending(),
        "answered on the caller's thread"
    );
    drop(hold);
    assert!(block_on(asked).unwrap());
}

/// An async read on the caller's executor (small, uncompressed, local) waiting on
/// another read's claim is pending, not blocked. Dropped there, it leaves no claim open: its own
/// claims are abandoned, a read waiting on the other claim claims again once that one is
/// abandoned too, and reads the right pixels.
#[test]
fn a_dropped_caller_read_waiting_on_a_claim_leaves_no_claim() {
    use crate::core::{
        cache::Claimed,
        chunk::{ChunkKey, ChunkKind},
        source::CacheClass,
    };

    let dir = TempDir::new("dropped-caller");
    let path = write_slide(&dir, false);
    let engine = engine();
    let slide = engine.open(&path).unwrap();
    let chunks = engine.core().cache(CacheClass::Chunks);
    let key = ChunkKey {
        slide: slide.state().id,
        image: 0,
        level: 0,
        kind: ChunkKind::Pixels { reduce: 0 },
        index: 0,
    };
    let Claimed::Mine(other) = chunks.claim(key) else {
        panic!("the cache starts empty");
    };
    let r = || crate::ReadRequest::at_level(0, 0, 0, 40, 24);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    drop(slide.read_async(r()));
    assert_eq!(slide.stats(), crate::SlideStats::default());
    let mut read = Box::pin(slide.read_async(r()));
    assert!(
        read.as_mut().poll(&mut cx).is_pending(),
        "the read waits on the other claim"
    );
    drop(read);
    assert_eq!(slide.stats().cancelled, 1);
    assert_eq!(engine.stats().reads.cancelled, 1);
    assert_eq!(
        chunks.claimed(),
        1,
        "the dropped read abandoned its own claims: only the other one is open"
    );
    // a blocking read waits on the same claim, and claims again once it is abandoned
    let waiting = {
        let slide = slide.clone();
        std::thread::spawn(move || slide.read(r()).map(super::request::Image::into_bytes))
    };
    std::thread::sleep(std::time::Duration::from_millis(50));
    drop(other);
    let got = waiting.join().unwrap().unwrap();
    assert_eq!(got, expected(0, 0, 40, 24, false));
    assert_eq!(chunks.claimed(), 0, "a claim stays open");
    let again = block_on(slide.read_async(r())).unwrap();
    assert_eq!(again.into_bytes(), expected(0, 0, 40, 24, false));
}

/// `Engine::clear` empties the tile cache: the same read is produced again (misses), with the
/// same pixels, and a slide opened before it still reads.
#[test]
fn a_cleared_engine_reads_cold() {
    let dir = TempDir::new("clear");
    let path = write_slide(&dir, false);
    let engine = engine();
    let slide = engine.open(&path).unwrap();
    let r = || crate::ReadRequest::at_level(0, 0, 0, 40, 24);
    let first = slide.read(r()).unwrap();
    let warm_misses = {
        slide.read(r()).unwrap();
        engine.stats().tiles.misses
    };
    assert!(engine.stats().tiles.entries > 0);
    engine.clear();
    let s = engine.stats().tiles;
    assert_eq!((s.entries, s.bytes), (0, 0));
    let again = slide.read(r()).unwrap();
    assert_eq!(again.as_bytes(), first.as_bytes());
    assert!(
        engine.stats().tiles.misses > warm_misses,
        "a cleared engine decodes again"
    );
}

/// "every cache": `Engine::clear` also empties the metadata cache (its entries, its
/// byte count and the bytes it attributes to each slide) and the derived cache, so a cold pass
/// after it parses the tables again.
#[test]
fn a_cleared_engine_empties_every_cache() {
    use crate::core::{
        buf::PoolBuf,
        cache::Claimed,
        chunk::{Chunk, ChunkKey, ChunkKind},
        geom::Size,
        pixel::SampleLayout,
        source::CacheClass,
    };

    let engine = engine();
    let slide = engine
        .open(Location::Blob(Arc::new(MemBlob::new(slide_bytes(false)))))
        .unwrap();
    let id = slide.state().id;
    let r = || crate::ReadRequest::at_level(0, 0, 0, 40, 24);
    let first = slide.read(r()).unwrap();
    let parsed = engine.core().stats().metadata.bytes;
    assert!(parsed > 0, "the read keeps its parsed tile table");
    assert_eq!(engine.core().meta().slide_bytes(id), parsed);
    // no tiled TIFF format composes a level: a piece is put in the derived cache by hand
    let key = ChunkKey {
        slide: id,
        image: 0,
        level: 1,
        kind: ChunkKind::Derived { variant: 0 },
        index: 0,
    };
    let Claimed::Mine(claim) = engine.core().cache(CacheClass::Derived).claim(key) else {
        panic!("the derived cache starts empty");
    };
    claim
        .publish(Ok(Chunk::U8 {
            size: Size { w: 2, h: 2 },
            layout: SampleLayout::RGB8,
            data: PoolBuf::detached(vec![1; 12]),
        }))
        .unwrap();
    assert_eq!(engine.core().stats().derived.entries, 1);

    let before = engine.stats();
    engine.clear();
    let after = engine.stats();
    assert_eq!(after.reads, before.reads);
    assert_eq!(after.tiles.misses, before.tiles.misses);
    assert_eq!(after.peak_pixel_bytes, before.peak_pixel_bytes);
    assert!(after.peak_pixel_bytes >= before.pixel_bytes);
    let s = engine.core().stats();
    assert_eq!((s.chunks.entries, s.chunks.bytes), (0, 0), "tiles");
    assert_eq!(
        (s.derived.entries, s.derived.bytes),
        (0, 0),
        "composed pieces"
    );
    assert_eq!(s.metadata.bytes, 0, "the metadata cache's byte count");
    assert_eq!(
        engine.core().meta().slide_bytes(id),
        0,
        "the slide's table bytes"
    );
    assert!(
        engine.core().cache(CacheClass::Derived).get(&key).is_none(),
        "a composed piece outlived the clear"
    );

    // the table is parsed again and counted once: entries and count were both dropped
    let again = slide.read(r()).unwrap();
    assert_eq!(again.as_bytes(), first.as_bytes());
    assert_eq!(engine.core().stats().metadata.bytes, parsed);
    assert_eq!(engine.core().meta().slide_bytes(id), parsed);
}

/// RGBA: alpha 255 where the slide has data, 0 where it has none (outside, or a missing tile).
#[test]
fn rgba_is_transparent_where_there_is_no_data() {
    let dir = TempDir::new("rgba");
    let slide = engine().open(write_slide(&dir, true)).unwrap();
    let got = slide
        .read(crate::ReadRequest::at_level(0, 30, 10, 20, 4).with_format(PixelFormat::Rgba8))
        .unwrap();
    assert_eq!(got.format(), PixelFormat::Rgba8);
    let px = got.as_bytes();
    // x 30..40 rows 10..14: tile 2 (held) above row 16; x 40.. outside
    for (i, p) in px.chunks(4).enumerate() {
        let x = 30 + (i % 20) as i64;
        let want_alpha = if x < 40 { 255 } else { 0 };
        assert_eq!(p[3], want_alpha, "pixel {i}");
    }
    // the missing tile 4 (x 16..32, y 16..24) reads as background in RGB
    let got = slide
        .read(crate::ReadRequest::at_level(0, 16, 16, 16, 8))
        .unwrap();
    assert!(got.as_bytes().iter().all(|&b| b == 255));
}

/// Data regions: the groups of tiles held, clipped to the level; kept after the first call.
/// The ICC profile is the tag's bytes.
#[test]
fn regions_and_profile() {
    let dir = TempDir::new("regions");
    let slide = engine().open(write_slide(&dir, true)).unwrap();
    let r = |x, y, width, height| Region {
        x,
        y,
        width,
        height,
    };
    let want = [r(0, 0, 40, 24)];
    // tiles 0,1,2,3,5 held: one group touching by edges, its box the whole level
    assert_eq!(slide.data_regions(0).unwrap(), want);
    assert_eq!(slide.data_regions(0).unwrap(), want);
    assert_eq!(slide.icc_profile().unwrap().unwrap().as_ref(), [9, 8, 7]);
    let e = slide.data_regions(1).unwrap_err();
    assert!(matches!(
        e,
        Error::InvalidRequest(InvalidRequest::Level {
            level: 1,
            levels: 1
        })
    ));
}

/// A generic TIFF of `n` tiled levels: level `i` is `16 * (n - i)` x 16 pixels in tiles of 16.
fn levels_bytes(n: u32) -> Vec<u8> {
    let dirs: Vec<testutil::Dir> = (0..n)
        .map(|i| testutil::tiled_rgb(16 * (n - i), 16, 16, 16, vec![TB; (n - i) as usize]))
        .collect();
    testutil::build(&dirs, &vec![0; TB as usize * n as usize]).0
}

/// A slide has at most 64 levels: 64 open, 65 are refused.
#[test]
fn more_than_64_levels_are_refused() {
    let open = |n| {
        let blob: Arc<dyn Blob> = Arc::new(MemBlob::new(levels_bytes(n)));
        engine().open(Location::Blob(blob))
    };
    let slide = open(64).unwrap();
    assert_eq!(slide.levels().len(), 64);
    assert_eq!(slide.levels()[63].width, 16);
    for n in [65, 70] {
        let Err(e) = open(n) else {
            panic!("{n} levels opened");
        };
        assert!(
            matches!(e, Error::Corrupt(_)) && e.to_string().contains("more than 64 levels"),
            "{e}"
        );
    }
}

/// A `cols` x `rows` level of 1 x 1 tiles in a checkerboard: every tile held is a group of its
/// own (groups touch by an edge, not a corner).
fn checkerboard_bytes(cols: u32, rows: u32) -> Vec<u8> {
    let n = cols * rows;
    let held = |i: u32| (i % cols + i / cols).is_multiple_of(2);
    let dir = vec![
        (tag::IMAGE_WIDTH, V::Long(vec![cols])),
        (tag::IMAGE_LENGTH, V::Long(vec![rows])),
        (tag::BITS_PER_SAMPLE, V::Short(vec![8, 8, 8])),
        (tag::COMPRESSION, V::Short(vec![1])),
        (tag::PHOTOMETRIC, V::Short(vec![2])),
        (tag::SAMPLES_PER_PIXEL, V::Short(vec![3])),
        (tag::TILE_WIDTH, V::Short(vec![1])),
        (tag::TILE_LENGTH, V::Short(vec![1])),
        (
            tag::TILE_OFFSETS,
            V::AtOr0((0..n).map(|i| held(i).then_some(0)).collect()),
        ),
        (tag::TILE_BYTE_COUNTS, V::Long(vec![3; n as usize])),
    ];
    testutil::build(&[dir], &[1, 2, 3]).0
}

/// Up to 65,536 data regions are given one by one; past that, the box around them.
#[test]
fn data_regions_past_65536_are_one_box() {
    let regions = |cols, rows| {
        let blob: Arc<dyn Blob> = Arc::new(MemBlob::new(checkerboard_bytes(cols, rows)));
        engine()
            .open(Location::Blob(blob))
            .unwrap()
            .data_regions(0)
            .unwrap()
    };
    // 512 x 256 tiles, half of them held: 65,536 regions of one pixel
    let r = regions(512, 256);
    assert_eq!(r.len(), 1 << 16);
    assert!(r.iter().all(|r| (r.width, r.height) == (1, 1)));
    assert_eq!((r[0].x, r[0].y), (0, 0));
    assert_eq!((r[1].x, r[1].y), (2, 0));
    // one row more: 65,792 regions, given as their box
    assert_eq!(
        regions(512, 257),
        [Region {
            x: 0,
            y: 0,
            width: 512,
            height: 257
        }]
    );
}

/// Requests that do not fit: a level or image that does not exist, a window past `read_bytes`.
#[test]
fn bad_requests_are_refused() {
    let dir = TempDir::new("bad");
    let path = write_slide(&dir, false);
    let engine = Engine::builder()
        .threads(1)
        .limits(Limits {
            read_bytes: ByteSize::bytes(1000),
            ..Limits::default()
        })
        .build()
        .unwrap();
    let slide = engine.open(&path).unwrap();
    let e = slide
        .read(crate::ReadRequest::at_level(3, 0, 0, 4, 4))
        .unwrap_err();
    assert!(matches!(
        e,
        Error::InvalidRequest(InvalidRequest::Level { level: 3, .. })
    ));
    let e = slide
        .read(crate::ReadRequest::at_level(0, 0, 0, 4, 4).with_image(1))
        .unwrap_err();
    assert!(matches!(
        e,
        Error::InvalidRequest(InvalidRequest::Image { image: 1, .. })
    ));
    let e = slide
        .read(crate::ReadRequest::at_level(0, 0, 0, 20, 20))
        .unwrap_err();
    assert!(matches!(
        e,
        Error::LimitExceeded {
            limit: Limit::ReadBytes,
            ..
        }
    ));
    assert!(
        slide
            .read(crate::ReadRequest::at_level(0, 0, 0, 18, 18))
            .is_ok()
    );
}

/// A caller's blob opens as a slide of one file; a URL needs the store; a path without a file
/// name is refused; a missing file is not found.
#[test]
fn other_locations() {
    let engine = engine();
    let blob: Arc<dyn Blob> = Arc::new(MemBlob::new(slide_bytes(false)));
    let slide = engine.open(Location::Blob(blob)).unwrap();
    let got = slide
        .read(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
        .unwrap();
    assert_eq!(got.into_bytes(), expected(0, 0, 40, 24, false));
    // a scheme no feature reads, in every build (a store's own URL would need a network)
    assert!(matches!(
        engine.open("ftp://host/slide.tif"),
        Err(Error::InvalidRequest(InvalidRequest::Location { .. }))
    ));
    assert!(matches!(
        engine.open("/"),
        Err(Error::InvalidRequest(InvalidRequest::Location { .. }))
    ));
    let dir = TempDir::new("missing");
    assert!(matches!(
        engine.open(dir.join("none.tif")),
        Err(Error::NotFound { .. })
    ));
}

/// A slide's own path may be a symbolic link.
#[cfg(unix)]
#[test]
fn a_slide_opens_through_a_link() {
    let dir = TempDir::new("link");
    let path = write_slide(&dir, false);
    let link = dir.join("link.tif");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(engine().open(&link).is_ok());
}

/// Two opens of one file are one slide content: one id, so one set of cached tiles.
#[test]
fn one_file_opened_twice_has_one_id() {
    let dir = TempDir::new("twice");
    let path = write_slide(&dir, false);
    let other = dir.join("other.tif");
    std::fs::write(&other, slide_bytes(true)).unwrap();
    let engine = engine();
    let a = engine.open(&path).unwrap();
    let b = block_on(engine.open_async(&path)).unwrap();
    let c = engine.open(&other).unwrap();
    assert_eq!(a.state().id, b.state().id);
    assert_ne!(a.state().id, c.state().id);
}

/// Every path to one file names one slide: a symbolic link, a hard link and a path with `..`
/// in it get the id of the file's own path (the place is the file's device and inode).
#[cfg(unix)]
#[test]
fn paths_to_one_file_have_one_id() {
    let dir = TempDir::new("paths");
    let path = write_slide(&dir, false);
    let sym = dir.join("sym.tif");
    std::os::unix::fs::symlink(&path, &sym).unwrap();
    let hard = dir.join("hard.tif");
    std::fs::hard_link(&path, &hard).unwrap();
    let sub = dir.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let dotted = sub.join("..").join(path.file_name().unwrap());
    let engine = engine();
    let id = engine.open(&path).unwrap().state().id;
    for p in [&sym, &hard, &dotted] {
        assert_eq!(engine.open(p).unwrap().state().id, id, "{}", p.display());
    }
}

/// The driver is part of a slide's identity. One file with two names, each told by its name to
/// another driver (as VSI and MRXS are), is two slides: two ids, no shared tiles. A hard link
/// opened by the same driver is still one slide.
#[cfg(unix)]
#[test]
fn one_file_opened_by_two_drivers_has_two_ids() {
    let dir = TempDir::new("drivers");
    let path = write_slide(&dir, false);
    let alt = dir.join("slide.alt");
    std::fs::hard_link(&path, &alt).unwrap();
    let hard = dir.join("hard.tif");
    std::fs::hard_link(&path, &hard).unwrap();
    let engine = engine();
    let open = |p: &Path| {
        block_on(engine.open_by(
            Location::Path(p.to_path_buf()),
            crate::formats::by_name_first(),
        ))
        .unwrap()
    };
    let (a, b, c) = (open(&path), open(&alt), open(&hard));
    assert_eq!(a.state().desc.identity.driver, "generic-tiff");
    assert_eq!(b.state().desc.identity.driver, "by-name");
    assert_eq!(
        a.state().desc.identity.location,
        b.state().desc.identity.location,
        "one place"
    );
    assert_ne!(a.state().id, b.state().id, "two drivers");
    assert_eq!(a.state().id, c.state().id, "a hard link, one driver");
    let r = || crate::ReadRequest::at_level(0, 0, 0, 40, 24);
    assert_eq!(
        a.read(r()).unwrap().into_bytes(),
        expected(0, 0, 40, 24, false)
    );
    let misses = engine.stats().tiles.misses;
    assert_eq!(
        b.read(r()).unwrap().into_bytes(),
        expected(0, 0, 40, 24, false)
    );
    assert!(
        engine.stats().tiles.misses > misses,
        "the second driver's slide read none of the first one's tiles"
    );
}

/// An id stays interned while a slide of it lives, then is kept among the recently closed
/// contents (a reopen finds its tiles), then is released when newer contents push it out: a
/// reopen then gets a fresh id. The registry holds the open contents and at most the kept
/// number of closed ones.
#[test]
fn ids_are_released_when_their_last_slide_drops() {
    let dir = TempDir::new("released");
    let a_path = write_slide(&dir, false);
    let b_path = dir.join("b.tif");
    std::fs::write(&b_path, slide_bytes(true)).unwrap();
    let engine = engine();
    engine.ids().lock().unwrap().set_keep(1);
    let a1 = engine.open(&a_path).unwrap();
    let a2 = engine.open(&a_path).unwrap();
    let id = a1.state().id;
    drop(a1);
    let b = engine.open(&b_path).unwrap();
    drop(b);
    // a is still pinned by a2: b, closed, is the one kept
    assert_eq!(engine.ids().lock().unwrap().len(), 2);
    assert_eq!(engine.open(&a_path).unwrap().state().id, id, "pinned");
    drop(a2);
    // a closed last: kept; b pushed out
    assert_eq!(engine.ids().lock().unwrap().len(), 1);
    let a3 = engine.open(&a_path).unwrap();
    assert_eq!(a3.state().id, id, "kept after close");
    drop(a3);
    let b = engine.open(&b_path).unwrap();
    drop(b);
    assert_eq!(engine.ids().lock().unwrap().len(), 1, "a released");
    let a4 = engine.open(&a_path).unwrap();
    assert_ne!(a4.state().id, id, "released: a fresh id");
    assert_eq!(
        a4.read(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
            .unwrap()
            .into_bytes(),
        expected(0, 0, 40, 24, false)
    );
    drop(a4);
    // clones of one slide hold one pin
    let a5 = engine.open(&a_path).unwrap();
    let a6 = a5.clone();
    drop(a5);
    assert_eq!(engine.open(&a_path).unwrap().state().id, a6.state().id);
}

/// A file replaced at its path, by a new file renamed over it (new inode) or
/// rewritten in place (same inode), is another slide and reads its own pixels, not the tiles
/// cached for the file before it.
#[cfg(unix)]
#[test]
fn a_replaced_file_is_another_slide() {
    let dir = TempDir::new("replaced");
    let path = write_slide(&dir, false);
    let engine = engine();
    let r = || crate::ReadRequest::at_level(0, 0, 0, 40, 24);
    let a = engine.open(&path).unwrap();
    assert_eq!(
        a.read(r()).unwrap().into_bytes(),
        expected(0, 0, 40, 24, false)
    );
    let id_a = a.state().id;
    drop(a);
    let next = dir.join("next.tif");
    std::fs::write(&next, slide_bytes(true)).unwrap();
    std::fs::rename(&next, &path).unwrap();
    let b = engine.open(&path).unwrap();
    assert_ne!(b.state().id, id_a, "renamed over");
    assert_eq!(
        b.read(r()).unwrap().into_bytes(),
        expected(0, 0, 40, 24, true)
    );
    let id_b = b.state().id;
    drop(b);
    std::fs::write(&path, slide_bytes(false)).unwrap();
    let c = engine.open(&path).unwrap();
    assert_ne!(c.state().id, id_b, "rewritten in place");
    assert_eq!(
        c.read(r()).unwrap().into_bytes(),
        expected(0, 0, 40, 24, false)
    );
}

/// A local place is the first file's device and inode; with no inode (`0`, some file systems)
/// or no version, the canonical path, so two such files are still two places.
#[test]
fn a_local_place_without_an_inode_is_its_path() {
    use super::engine::local_place;
    let local = |dev, ino| {
        Some(Version::Local {
            dev,
            ino,
            len: 10,
            mtime: 1,
            ctime: 1,
        })
    };
    assert_eq!(local_place(&[local(3, 7), None], "a".into()), "file-id:3:7");
    assert_ne!(
        local_place(&[local(3, 7)], "a".into()),
        local_place(&[local(4, 7)], "a".into())
    );
    let dir = TempDir::new("place");
    let (a, b) = (dir.join("a.tif"), dir.join("b.tif"));
    std::fs::write(&a, b"a").unwrap();
    std::fs::write(&b, b"b").unwrap();
    for versions in [vec![local(3, 0)], vec![None], Vec::new()] {
        let (pa, pb) = (
            local_place(&versions, a.clone()),
            local_place(&versions, b.clone()),
        );
        assert!(pa.starts_with("file://") && pa.ends_with("a.tif"), "{pa}");
        assert_ne!(pa, pb);
    }
}

/// What crosses threads does.
#[test]
fn handles_and_futures_cross_threads() {
    fn send_sync<T: Send + Sync + Clone>() {}
    fn send<T: Send>(_: &T) {}
    send_sync::<Engine>();
    send_sync::<Slide>();
    let dir = TempDir::new("send");
    let path = write_slide(&dir, false);
    let engine = engine();
    send(&engine.open_async(&path));
    let slide = engine.open(&path).unwrap();
    send(&slide.read_async(crate::ReadRequest::at_level(0, 0, 0, 4, 4)));
}

/// A blob of the caller's that answers nothing at once: every read awaits its `get`. Armed,
/// a `get` waits until the gate opens.
struct Gate {
    bytes: MemBlob,
    armed: std::sync::atomic::AtomicBool,
    open: Arc<std::sync::Mutex<(bool, Vec<std::task::Waker>)>>,
    /// The threads that asked for bytes.
    asked_on: std::sync::Mutex<Vec<std::thread::ThreadId>>,
}

impl Gate {
    fn new(bytes: Vec<u8>) -> Arc<Gate> {
        Arc::new(Gate {
            bytes: MemBlob::new(bytes),
            armed: std::sync::atomic::AtomicBool::new(false),
            open: Arc::new(std::sync::Mutex::new((false, Vec::new()))),
            asked_on: std::sync::Mutex::default(),
        })
    }

    fn release(&self) {
        let wakers = {
            let mut g = self.open.lock().unwrap();
            g.0 = true;
            std::mem::take(&mut g.1)
        };
        wakers.into_iter().for_each(std::task::Waker::wake);
    }
}

impl Blob for Gate {
    fn len(&self) -> u64 {
        self.bytes.len()
    }

    fn version(&self) -> Option<Version> {
        None
    }

    fn try_get(&self, _: std::ops::Range<u64>) -> Option<bytes::Bytes> {
        None
    }

    fn get<'a>(
        &'a self,
        ranges: &'a [std::ops::Range<u64>],
        why: crate::core::io::Access,
    ) -> crate::core::io::BoxFut<'a, crate::core::error::Result<Vec<bytes::Bytes>>> {
        let armed = self.armed.load(std::sync::atomic::Ordering::SeqCst);
        let open = Arc::clone(&self.open);
        self.asked_on
            .lock()
            .unwrap()
            .push(std::thread::current().id());
        Box::pin(async move {
            if armed {
                std::future::poll_fn(|cx| {
                    let mut g = open.lock().unwrap();
                    if g.0 {
                        return std::task::Poll::Ready(());
                    }
                    g.1.push(cx.waker().clone());
                    std::task::Poll::Pending
                })
                .await;
            }
            self.bytes.get(ranges, why).await
        })
    }
}

/// The last reference to an engine's core, released by a producer that was still
/// fetching when the caller dropped its read, its slide and its engine. The producer ends with
/// its read, though the bytes it waits for never come, and the core goes with it.
#[test]
fn the_last_reference_released_by_a_producer_task() {
    use crate::core::io::MemDir;

    let gate = Gate::new(slide_bytes(false));
    let mut dir = MemDir::new();
    dir.insert("slide.tif", Arc::clone(&gate) as Arc<dyn Blob>)
        .unwrap();
    let engine = engine();
    let slide = engine
        .open(Location::Dir(Arc::new(dir), "slide.tif".into()))
        .unwrap();
    let watch = engine.core().watch();
    gate.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut read = Box::pin(slide.read_async(crate::ReadRequest::at_level(0, 0, 0, 40, 24)));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    // the first poll starts the producer, which waits at the gate for the tile table
    assert!(read.as_mut().poll(&mut cx).is_pending());
    // it is fetching once it waits at the gate
    for _ in 0..500 {
        if !gate.open.lock().unwrap().1.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        !gate.open.lock().unwrap().1.is_empty(),
        "the producer fetches"
    );
    drop(read);
    drop(slide);
    drop(engine);
    for _ in 0..500 {
        if !watch.alive() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("the core outlived its producer");
}

/// A call of a slide whose reads only await, polled once and then kept: the engine drives it, so
/// the read that needs the table it asked for does not wait for its caller.
#[test]
fn a_call_that_is_not_polled_blocks_no_read() {
    let gate = Gate::new(slide_bytes(false));
    let slide = engine()
        .open(Location::Blob(Arc::clone(&gate) as Arc<dyn Blob>))
        .unwrap();
    gate.armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut kept = Box::pin(slide.data_regions_async(0));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(kept.as_mut().poll(&mut cx).is_pending());
    gate.release();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = slide.clone();
    std::thread::spawn(move || {
        let r = crate::ReadRequest::at_level(0, 0, 0, 40, 24);
        tx.send(block_on(reader.read_async(r))).ok();
    });
    rx.recv_timeout(std::time::Duration::from_secs(20))
        .expect("the read waits for a call nobody polls")
        .unwrap();
    assert!(!block_on(kept).unwrap().is_empty());
}

/// An open whose reads only await runs on the engine's threads, not in its caller's polls, and
/// stops when the caller drops it.
#[test]
fn an_open_is_driven_by_the_engine_and_ends_with_its_caller() {
    let engine = engine();
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    let mut started = |gate: &Arc<Gate>| {
        gate.armed.store(true, std::sync::atomic::Ordering::SeqCst);
        let blob = Location::Blob(Arc::clone(gate) as Arc<dyn Blob>);
        let engine = engine.clone();
        let mut open = Box::pin(async move { engine.open_async(blob).await });
        assert!(open.as_mut().poll(&mut cx).is_pending());
        open
    };
    let until = |done: &mut dyn FnMut() -> bool| {
        for _ in 0..2000 {
            if done() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        false
    };

    let gate = Gate::new(slide_bytes(false));
    let mut open = started(&gate);
    gate.release();
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    let ready = until(&mut || open.as_mut().poll(&mut cx).is_ready());
    assert!(ready, "the open ends");
    let asked_on = gate.asked_on.lock().unwrap();
    assert!(!asked_on.is_empty());
    assert!(!asked_on.contains(&std::thread::current().id()));
    drop(asked_on);

    let gate = Gate::new(slide_bytes(false));
    let open = started(&gate);
    drop(open);
    // the task held the blob
    assert!(
        until(&mut || Arc::strong_count(&gate) == 1),
        "the open goes on without its caller"
    );
}

#[cfg(feature = "object-store")]
mod runtimes {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::{Duration, Instant},
    };

    use bytes::Bytes;

    use super::{Counting, engine, expected, slide_bytes};
    use crate::{
        api::Location,
        core::{
            error::Result,
            io::{Access, Blob, BoxFut, MemBlob, MemDir, Version},
            task::block_on,
        },
    };

    /// A local file on a slow disk: each read blocks its thread.
    struct Slow(MemBlob);

    /// How long one read of [`Slow`] blocks.
    const SLOW: Duration = Duration::from_millis(100);

    impl Blob for Slow {
        fn len(&self) -> u64 {
            self.0.len()
        }

        fn version(&self) -> Option<Version> {
            None
        }

        fn try_get(&self, _: std::ops::Range<u64>) -> Option<Bytes> {
            None
        }

        fn get<'a>(
            &'a self,
            ranges: &'a [std::ops::Range<u64>],
            why: Access,
        ) -> BoxFut<'a, Result<Vec<Bytes>>> {
            std::thread::sleep(SLOW);
            self.0.get(ranges, why)
        }
    }

    /// An async read of a local slide over a slow disk, on a runtime of one thread, leaves that
    /// thread free (a codec other than uncompressed samples): a timer of the same runtime keeps
    /// firing while it reads.
    #[test]
    fn async_local_read_never_blocks_caller() {
        // PackBits: a small window of uncompressed samples is read on the caller
        let mut dir = MemDir::new();
        dir.insert(
            "slide.tif",
            Arc::new(Slow(MemBlob::new(super::packed_slide_bytes()))),
        )
        .unwrap();
        let engine = engine();
        let slide = block_on(engine.open_as_local(Arc::new(dir), "slide.tif")).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let ticks = Arc::new(AtomicUsize::new(0));
            let t = Arc::clone(&ticks);
            let ticker = tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    t.fetch_add(1, Ordering::Relaxed);
                }
            });
            let start = Instant::now();
            let before = ticks.load(Ordering::Relaxed);
            let img = slide
                .read_async(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
                .await
                .unwrap();
            let took = start.elapsed();
            let during = ticks.load(Ordering::Relaxed) - before;
            ticker.abort();
            assert_eq!(img.into_bytes(), expected(0, 0, 40, 24, false));
            // the table and the tiles: two slow reads at least
            assert!(took >= SLOW * 2, "{took:?}");
            // a timer of 5 ms fired through the read, not only after it
            assert!(during >= 10, "{during} ticks in {took:?}");
        });
    }

    /// The engine's store counters: none before a store slide, GETs for an open and a cold
    /// read, none for the same read warm.
    #[test]
    fn store_requests_are_counted() {
        use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path};

        let engine = engine();
        assert_eq!(engine.stats().store, None);
        let mem = Arc::new(InMemory::new());
        block_on(mem.put(&Path::from("s/slide.tif"), slide_bytes(false).into())).unwrap();
        let store: Arc<dyn ObjectStore> = mem;
        engine.remotes().with_client("mem://c", store).unwrap();
        let slide = engine
            .open(Location::Url("mem://c/s/slide.tif".into()))
            .unwrap();
        let opened = engine.stats().store.unwrap().requests;
        assert!(opened >= 1, "{opened}");
        slide
            .read(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
            .unwrap();
        let cold = engine.stats().store.unwrap().requests;
        slide
            .read(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
            .unwrap();
        let warm = engine.stats().store.unwrap().requests;
        assert!(cold >= opened, "{opened} {cold}");
        assert_eq!(warm, cold);
    }

    /// A store slide of uncompressed samples is never read on the caller as a small
    /// local one is: its cold `read_async` spawns its producer and takes no local-I/O lane.
    #[test]
    fn a_store_read_of_uncompressed_samples_is_a_task() {
        use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path};

        let counting = Counting::new();
        let engine = crate::api::Engine::builder()
            .threads(2)
            .spawner(counting.clone())
            .build()
            .unwrap();
        let mem = Arc::new(InMemory::new());
        block_on(mem.put(&Path::from("s/slide.tif"), slide_bytes(false).into())).unwrap();
        let store: Arc<dyn ObjectStore> = mem;
        engine.remotes().with_client("mem://c", store).unwrap();
        let slide = engine
            .open(Location::Url("mem://c/s/slide.tif".into()))
            .unwrap();
        let plain = counting.awaiting();
        let blocking = counting.blocking();
        let img =
            block_on(slide.read_async(crate::ReadRequest::at_level(0, 0, 0, 40, 24))).unwrap();
        assert_eq!(img.into_bytes(), expected(0, 0, 40, 24, false));
        assert!(counting.awaiting() > plain, "a producer task");
        assert_eq!(counting.blocking(), blocking, "no local-I/O lane");
    }

    /// `Engine::clear` empties the store's blocks and keeps its client: the same read fetches
    /// again, through the client the engine already has.
    #[test]
    fn a_cleared_store_fetches_again() {
        use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path};

        let engine = engine();
        let mem = Arc::new(InMemory::new());
        block_on(mem.put(&Path::from("s/slide.tif"), slide_bytes(false).into())).unwrap();
        let store: Arc<dyn ObjectStore> = mem;
        engine.remotes().with_client("mem://c", store).unwrap();
        let slide = engine
            .open(Location::Url("mem://c/s/slide.tif".into()))
            .unwrap();
        let first = slide
            .read(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
            .unwrap();
        let cold = engine.stats().store.unwrap().requests;
        engine.clear();
        assert_eq!(engine.stats().store.unwrap().block_cache_bytes, 0);
        let again = slide
            .read(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
            .unwrap();
        assert_eq!(again.as_bytes(), first.as_bytes());
        assert!(engine.stats().store.unwrap().requests > cold);
    }

    /// A URL names a place. Two opens of one versioned object (the store's strong
    /// ETag) share one slide id, so the second open reads the first one's tiles; another object
    /// of the same store is another slide.
    #[test]
    fn two_opens_of_one_versioned_url_share_tiles() {
        use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path};

        let engine = engine();
        let mem = Arc::new(InMemory::new());
        block_on(mem.put(&Path::from("s/slide.tif"), slide_bytes(false).into())).unwrap();
        block_on(mem.put(&Path::from("s/other.tif"), slide_bytes(true).into())).unwrap();
        let store: Arc<dyn ObjectStore> = mem;
        engine.remotes().with_client("mem://v", store).unwrap();
        let url = || Location::Url("mem://v/s/slide.tif".into());
        let region = || crate::ReadRequest::at_level(0, 0, 0, 40, 24);
        let a = engine.open(url()).unwrap();
        assert_eq!(
            a.read(region()).unwrap().into_bytes(),
            expected(0, 0, 40, 24, false)
        );
        let b = engine.open(url()).unwrap();
        assert_eq!(a.state().id, b.state().id, "one object, one id");
        let cold = engine.stats().tiles;
        assert_eq!(
            b.read(region()).unwrap().into_bytes(),
            expected(0, 0, 40, 24, false)
        );
        let warm = engine.stats().tiles;
        assert_eq!(
            warm.misses, cold.misses,
            "the second open decoded again: {cold:?} then {warm:?}"
        );
        assert!(warm.hits > cold.hits, "{cold:?} then {warm:?}");
        let other = engine
            .open(Location::Url("mem://v/s/other.tif".into()))
            .unwrap();
        assert_ne!(other.state().id, a.state().id);
        assert_eq!(
            other.read(region()).unwrap().into_bytes(),
            expected(0, 0, 40, 24, true)
        );
    }

    /// The last slide of an engine with a store runtime, dropped inside a task of
    /// the caller's runtime: the engine's runtime shuts down without a panic.
    #[test]
    fn the_last_slide_dropped_inside_a_tokio_task() {
        use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path};

        let engine = engine();
        let mem = Arc::new(InMemory::new());
        block_on(mem.put(&Path::from("s/slide.tif"), slide_bytes(false).into())).unwrap();
        let store: Arc<dyn ObjectStore> = mem;
        engine.remotes().with_client("mem://b", store).unwrap();
        let slide = engine
            .open(Location::Url("mem://b/s/slide.tif".into()))
            .unwrap();
        assert!(
            slide
                .read(crate::ReadRequest::at_level(0, 0, 0, 8, 8))
                .is_ok()
        );
        drop(engine);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .build()
            .unwrap();
        let done = rt.block_on(async move {
            tokio::spawn(async move {
                // the read awaited here, then the last handle dropped in this task
                let img = slide
                    .read_async(crate::ReadRequest::at_level(0, 8, 8, 8, 8))
                    .await;
                drop(slide);
                img.map(|i| i.width())
            })
            .await
        });
        assert_eq!(done.expect("the task did not panic").unwrap(), 8);
    }

    /// The threads of this process named `lamelle-io` (the engines' I/O runtimes). nextest runs
    /// each test in a process of its own: the count is this test's.
    #[cfg(target_os = "linux")]
    fn io_threads() -> usize {
        std::fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok())
            .filter(|name| name.trim_end() == "lamelle-io")
            .count()
    }

    /// "every thread ends": the threads of the engine's I/O runtime end once the
    /// engine and its slides are dropped. Polled within a bound,
    /// not slept on.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_io_runtime_threads_end_with_the_engine() {
        use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path};

        assert_eq!(io_threads(), 0, "a runtime of another test");
        let engine = engine();
        let mem = Arc::new(InMemory::new());
        block_on(mem.put(&Path::from("s/slide.tif"), slide_bytes(false).into())).unwrap();
        let store: Arc<dyn ObjectStore> = mem;
        engine.remotes().with_client("mem://t", store).unwrap();
        let slide = engine
            .open(Location::Url("mem://t/s/slide.tif".into()))
            .unwrap();
        assert!(
            slide
                .read(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
                .is_ok()
        );
        assert!(io_threads() >= 1, "the runtime runs on threads of its own");
        drop(slide);
        drop(engine);
        let deadline = Instant::now() + Duration::from_secs(10);
        while io_threads() > 0 {
            assert!(
                Instant::now() < deadline,
                "{} I/O threads still run 10 s after the engine dropped",
                io_threads()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// a caller's blob that panics in `get` on a producer must not wedge the
/// engine: a later async read of another slide must still finish.
#[test]
fn a_panicking_blob_does_not_wedge_the_engine() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Boom {
        bytes: MemBlob,
        armed: AtomicBool,
    }
    impl Blob for Boom {
        fn len(&self) -> u64 {
            self.bytes.len()
        }
        fn version(&self) -> Option<Version> {
            None
        }
        fn try_get(&self, _: std::ops::Range<u64>) -> Option<bytes::Bytes> {
            None
        }
        fn get<'a>(
            &'a self,
            ranges: &'a [std::ops::Range<u64>],
            why: crate::core::io::Access,
        ) -> crate::core::io::BoxFut<'a, crate::core::error::Result<Vec<bytes::Bytes>>> {
            assert!(!self.armed.load(Ordering::SeqCst), "a buggy user blob");
            self.bytes.get(ranges, why)
        }
    }
    let engine = engine();
    let boom = Arc::new(Boom {
        bytes: MemBlob::new(slide_bytes(false)),
        armed: AtomicBool::new(false),
    });
    let a = engine
        .open(Location::Blob(Arc::clone(&boom) as Arc<dyn Blob>))
        .unwrap();
    let b = engine
        .open(Location::Blob(Arc::new(MemBlob::new(slide_bytes(true)))))
        .unwrap();
    boom.armed.store(true, Ordering::SeqCst);
    let first = block_on(a.read_async(crate::ReadRequest::at_level(0, 0, 0, 40, 24)));
    assert!(first.is_err(), "the blob panicked");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ =
            tx.send(block_on(b.read_async(crate::ReadRequest::at_level(0, 0, 0, 40, 24))).is_ok());
    });
    let got = rx.recv_timeout(std::time::Duration::from_secs(10));
    assert_eq!(got, Ok(true), "the second read never finished");
}

/// A defect met by an async read on a lane is reported as one, not as a read the caller dropped.
#[test]
fn a_panic_on_a_lane_is_an_internal_error() {
    let engine = engine();
    let slide = engine
        .open(Location::Blob(Arc::new(MemBlob::new(slide_bytes(false)))))
        .unwrap();
    let e = block_on(slide.lane_read::<(), _>(|_| async { panic!("boom") })).unwrap_err();
    assert_eq!(e.kind(), crate::ErrorKind::Internal, "{e}");
    assert!(e.to_string().contains("boom"), "{e}");
    // the lane goes on
    block_on(slide.read_async(crate::ReadRequest::at_level(0, 0, 0, 40, 24))).unwrap();
}

/// A panic on the task that takes the images of a stream is the error of its request: the others
/// are read, and the stream goes to its end.
#[test]
fn a_panic_in_a_stream_is_the_error_of_its_request() {
    use crate::{
        Order, ReadRequest,
        core::{
            chunk::Chunk,
            geom::Rect,
            plan::{PlanError, Tables},
            source::{DecodeCx, DerivedKey, Input, Layout, Synthesize},
        },
        formats::{self, LazyFiles},
    };

    /// A level of nothing but background, whose window at x = 16 cannot be planned.
    struct Boom;
    impl Synthesize for Boom {
        fn pieces(&self, rect: Rect, _: &mut Vec<Rect>) {
            assert!(rect.x != 16, "boom");
        }
        fn key(&self, _: Rect) -> DerivedKey {
            DerivedKey::Uncached
        }
        fn inputs(&self, _: Rect, _: &Tables<'_>) -> Result<Vec<Input>, PlanError> {
            Ok(Vec::new())
        }
        fn compose(
            &self,
            _: Rect,
            _: &[Arc<Chunk>],
            _: &DecodeCx<'_>,
        ) -> crate::core::error::Result<Chunk> {
            Ok(Chunk::Absent)
        }
    }
    let engine = engine();
    let mut dir = MemDir::new();
    dir.insert("slide.tif", Arc::new(MemBlob::new(slide_bytes(false))))
        .unwrap();
    let dir: Arc<dyn Dir> = Arc::new(dir);
    let mut desc = block_on(formats::open_in(
        formats::drivers(),
        dir.as_ref(),
        LazyFiles::NowOrOnRead(Arc::clone(&dir)),
        "slide.tif",
        engine.core().limits(),
        &formats::FormatOptions::default(),
    ))
    .unwrap();
    desc.images[0].levels[0].layout = Layout::Derived(Arc::new(Boom));
    let slide = engine
        .adopt(desc, false, Ahead::default(), false, None)
        .unwrap();
    for order in [Order::Unordered, Order::Ordered] {
        let list = (0..4).map(|n| ReadRequest::at_level(0, n * 8, 0, 8, 8));
        let mut reads = slide.read_stream(list, order);
        let mut all: Vec<_> = std::iter::from_fn(|| reads.next_blocking()).collect();
        all.sort_by_key(|read| read.index);
        let read: Vec<bool> = all.iter().map(|read| read.image.is_ok()).collect();
        assert_eq!(read, [true, true, false, true], "{order:?}");
        let e = all[2].image.as_ref().unwrap_err();
        assert_eq!(e.kind(), crate::ErrorKind::Internal, "{e}");
        assert!(e.to_string().contains("boom"), "{e}");
    }
}

/// two different blobs of the caller's (no version) are two slides: the
/// second must not read the first one's cached tiles.
#[test]
fn two_unversioned_blobs_do_not_share_tiles() {
    let engine = engine();
    let full = engine
        .open(Location::Blob(Arc::new(MemBlob::new(slide_bytes(false)))))
        .unwrap();
    // warm the cache with the full slide, tile 4 included
    let got = full
        .read(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
        .unwrap();
    assert_eq!(got.into_bytes(), expected(0, 0, 40, 24, false));
    let sparse = engine
        .open(Location::Blob(Arc::new(MemBlob::new(slide_bytes(true)))))
        .unwrap();
    let got = sparse
        .read(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
        .unwrap();
    assert_eq!(
        got.into_bytes(),
        expected(0, 0, 40, 24, true),
        "the sparse slide read the full slide's cached tile 4"
    );
}

/// two local files of one name in two directories, same length and same
/// modification time (a copy that keeps times, an archive), different pixels.
#[test]
fn same_name_same_mtime_in_two_dirs_do_not_share_tiles() {
    let a = TempDir::new("same-a");
    let b = TempDir::new("same-b");
    let pa = write_slide(&a, false);
    let pb = b.join("slide.tif");
    let mut bytes = slide_bytes(false);
    // the first pixels of tile 0, the first bytes after the directory: same length, other pixels
    let n = bytes.len() - 6 * TB as usize;
    for x in &mut bytes[n..n + 30] {
        *x = x.wrapping_add(1);
    }
    std::fs::write(&pb, &bytes).unwrap();
    let t = std::fs::metadata(&pa).unwrap().modified().unwrap();
    std::fs::File::options()
        .write(true)
        .open(&pb)
        .unwrap()
        .set_modified(t)
        .unwrap();
    let engine = engine();
    let sa = engine.open(&pa).unwrap();
    let sb = engine.open(&pb).unwrap();
    let ra = sa
        .read(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
        .unwrap()
        .into_bytes();
    let rb = sb
        .read(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
        .unwrap()
        .into_bytes();
    assert_ne!(ra, rb, "two different files read the same pixels");
}

/// A caller's directory whose file changes between two opens, with no version to tell: the
/// second open reads the new file, not the first one's cached tiles.
#[test]
fn an_unversioned_file_changed_in_place_is_read_again() {
    use crate::core::io::{BoxFut, Dir, Entry};

    struct Swap(std::sync::Mutex<Arc<dyn Blob>>);
    impl Dir for Swap {
        fn open<'a>(&'a self, _: &'a str) -> BoxFut<'a, crate::core::error::Result<Arc<dyn Blob>>> {
            let b = Arc::clone(&self.0.lock().unwrap());
            Box::pin(std::future::ready(Ok(b)))
        }
        fn list<'a>(
            &'a self,
            _: &'a str,
            _: usize,
        ) -> BoxFut<'a, crate::core::error::Result<Vec<Entry>>> {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }
        fn is_dir<'a>(&'a self, _: &'a str) -> BoxFut<'a, crate::core::error::Result<bool>> {
            Box::pin(std::future::ready(Ok(false)))
        }
    }
    let swap = Arc::new(Swap(std::sync::Mutex::new(Arc::new(MemBlob::new(
        slide_bytes(false),
    )))));
    let dir: Arc<dyn Dir> = Arc::clone(&swap) as Arc<dyn Dir>;
    let engine = engine();
    let full = engine
        .open(Location::Dir(Arc::clone(&dir), "slide.tif".into()))
        .unwrap();
    assert_eq!(
        full.read(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
            .unwrap()
            .into_bytes(),
        expected(0, 0, 40, 24, false)
    );
    *swap.0.lock().unwrap() = Arc::new(MemBlob::new(slide_bytes(true)));
    let sparse = engine.open(Location::Dir(dir, "slide.tif".into())).unwrap();
    assert_eq!(
        sparse
            .read(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
            .unwrap()
            .into_bytes(),
        expected(0, 0, 40, 24, true)
    );
}

/// A local path is opened and produced on the engine's local-I/O lane (futures that
/// may block their thread); a caller's blob on the lane of futures that only await.
#[test]
fn local_paths_use_the_local_lane() {
    let counting = Counting::new();
    let engine = Engine::builder()
        .threads(2)
        .spawner(counting.clone())
        .build()
        .unwrap();
    let counts = || (counting.awaiting(), counting.blocking());
    let dir = TempDir::new("lanes");
    // PackBits: a small window of uncompressed samples is read on the caller
    let path = dir.join("packed.tif");
    std::fs::write(&path, packed_slide_bytes()).unwrap();
    let slide = block_on(engine.open_async(&path)).unwrap();
    assert_eq!(counts(), (0, 1), "the open of a local path");
    block_on(slide.read_async(crate::ReadRequest::at_level(0, 0, 0, 40, 24))).unwrap();
    let (plain, blocking) = counts();
    assert_eq!(plain, 0, "a local slide's producer");
    assert!(blocking >= 2, "{blocking}");
    let blob = engine
        .open(Location::Blob(Arc::new(MemBlob::new(slide_bytes(true)))))
        .unwrap();
    block_on(blob.read_async(crate::ReadRequest::at_level(0, 0, 0, 40, 24))).unwrap();
    assert!(counts().0 >= 1, "a caller's blob's producer");
    assert_eq!(counts().1, blocking);
}

/// An async read of a local slide whose window is small and whose chunks are all cached
/// (or that has none) is painted on the caller, with no lane task; a cold read, and a window
/// past `CACHED_PAINT_BYTES` even when cached, go to a lane. The pixels are the blocking read's.
#[test]
fn a_cached_local_async_read_takes_no_lane() {
    let counting = Counting::new();
    let engine = Engine::builder()
        .threads(2)
        .spawner(counting.clone())
        .build()
        .unwrap();
    let lane_tasks = || counting.blocking();
    let dir = TempDir::new("cached-async");
    // PackBits: a cold small window of uncompressed samples would take no lane either
    let path = dir.join("packed.tif");
    std::fs::write(&path, packed_slide_bytes()).unwrap();
    let slide = engine.open(&path).unwrap();
    let r = || crate::ReadRequest::at_level(0, 0, 0, 40, 24);
    let want = expected(0, 0, 40, 24, false);
    let before = lane_tasks();
    let cold = block_on(slide.read_async(r())).unwrap();
    assert_eq!(cold.into_bytes(), want);
    let after_cold = lane_tasks();
    assert!(after_cold > before, "a cold read runs on a lane");
    let warm = block_on(slide.read_async(r())).unwrap();
    assert_eq!(warm.into_bytes(), want);
    assert_eq!(lane_tasks(), after_cold, "a cached read takes no lane");
    // a window with no stored chunk under it: its background, here
    let past = crate::ReadRequest::at_level(0, 64, 64, 16, 16);
    let bg = block_on(slide.read_async(past)).unwrap();
    assert_eq!(bg.into_bytes(), slide.read(past).unwrap().into_bytes());
    assert_eq!(lane_tasks(), after_cold, "an empty window takes no lane");
    // 600 x 600 RGB is past 1 MiB: a lane, cached or not
    let big = crate::ReadRequest::at_level(0, 0, 0, 600, 600);
    let want_big = slide.read(big).unwrap().into_bytes();
    for _ in 0..2 {
        let n = lane_tasks();
        let got = block_on(slide.read_async(big)).unwrap();
        assert_eq!(got.into_bytes(), want_big);
        assert_eq!(lane_tasks(), n + 1, "a large window runs on a lane");
    }
    engine.clear();
    let n = lane_tasks();
    let again = block_on(slide.read_async(r())).unwrap();
    assert_eq!(again.into_bytes(), want);
    assert!(
        lane_tasks() > n,
        "a cleared cache sends the read to a lane again"
    );
}

/// A cold `read_async` of a local slide in a window of at most 512 x 512 uncompressed
/// samples is read on the caller, with no lane task; another codec (PackBits here: JPEG, LZW,
/// deflate and JPEG 2000 alike), a larger window, a file read without a map, a level of chunks
/// over the heavy size (one large strip) and a slide not on a local path (a caller's blob, as a
/// store's) do not. The pixels are the blocking read's.
#[test]
fn only_small_uncompressed_local_reads_skip_the_lane() {
    use crate::local::LocalOptions;

    let counting = Counting::new();
    // files mapped on 32-bit targets too, where the default is off
    let engine = Engine::builder()
        .threads(2)
        .spawner(counting.clone())
        .local(LocalOptions::default().mmap(true))
        .build()
        .unwrap();
    let lane_tasks = || counting.blocking();
    let plain_tasks = || counting.awaiting();
    let dir = TempDir::new("caller-async");
    let r = || crate::ReadRequest::at_level(0, 0, 0, 40, 24);
    let want = expected(0, 0, 40, 24, false);
    // uncompressed samples, cold: on the caller
    let raw = engine.open(write_slide(&dir, false)).unwrap();
    let n = lane_tasks();
    assert_eq!(block_on(raw.read_async(r())).unwrap().into_bytes(), want);
    assert_eq!(lane_tasks(), n, "a small uncompressed window takes no lane");
    // past 512 x 512 pixels: a lane
    engine.clear();
    let big = crate::ReadRequest::at_level(0, 0, 0, 600, 600);
    let want_big = raw.read(big).unwrap().into_bytes();
    engine.clear();
    let n = lane_tasks();
    assert_eq!(
        block_on(raw.read_async(big)).unwrap().into_bytes(),
        want_big
    );
    assert_eq!(lane_tasks(), n + 1, "a large window runs on a lane");
    // another codec, cold: a lane
    let path = dir.join("packed.tif");
    std::fs::write(&path, packed_slide_bytes()).unwrap();
    let packed = engine.open(&path).unwrap();
    let n = lane_tasks();
    assert_eq!(block_on(packed.read_async(r())).unwrap().into_bytes(), want);
    assert_eq!(lane_tasks(), n + 1, "a PackBits window runs on a lane");
    // the same uncompressed file read without a map: its reads are positional, on a lane
    let unmapped = engine
        .open_with(
            dir.join("slide.tif"),
            super::OpenOptions::default().with_mmap(false),
        )
        .unwrap();
    engine.clear();
    let n = lane_tasks();
    assert_eq!(
        block_on(unmapped.read_async(r())).unwrap().into_bytes(),
        want
    );
    assert_eq!(lane_tasks(), n + 1, "an unmapped file is read on a lane");
    // one uncompressed strip of 600 x 512 pixels, over the heavy size: a small window of it
    // copies the whole strip, on a lane
    let (sw, sh) = (600u32, 512u32);
    let strip: Vec<u8> = (0..sw * sh * 3).map(|i| sample(0, i)).collect();
    let strip_dir = vec![
        (tag::IMAGE_WIDTH, V::Long(vec![sw])),
        (tag::IMAGE_LENGTH, V::Long(vec![sh])),
        (tag::BITS_PER_SAMPLE, V::Short(vec![8, 8, 8])),
        (tag::COMPRESSION, V::Short(vec![1])),
        (tag::PHOTOMETRIC, V::Short(vec![2])),
        (tag::SAMPLES_PER_PIXEL, V::Short(vec![3])),
        (tag::ROWS_PER_STRIP, V::Long(vec![sh])),
        (tag::STRIP_OFFSETS, V::At(vec![0])),
        (tag::STRIP_BYTE_COUNTS, V::Long(vec![sw * sh * 3])),
    ];
    let strip_path = dir.join("strip.tif");
    std::fs::write(&strip_path, testutil::build(&[strip_dir], &strip).0).unwrap();
    let strips = engine.open(&strip_path).unwrap();
    let want_strip = strips.read(r()).unwrap().into_bytes();
    engine.clear();
    let n = lane_tasks();
    assert_eq!(
        block_on(strips.read_async(r())).unwrap().into_bytes(),
        want_strip
    );
    assert_eq!(
        lane_tasks(),
        n + 1,
        "a window of a heavy strip runs on a lane"
    );
    // not a local path: its producer is spawned, as a store slide's, never read here
    let blob = engine
        .open(Location::Blob(Arc::new(MemBlob::new(slide_bytes(false)))))
        .unwrap();
    let (n, p) = (lane_tasks(), plain_tasks());
    assert_eq!(block_on(blob.read_async(r())).unwrap().into_bytes(), want);
    assert_eq!(lane_tasks(), n);
    assert!(plain_tasks() > p, "a caller's blob's producer is a task");
}

/// An engine that shares the machine has its part of the caches and threads: an eighth of each
/// cache at least, and one thread.
#[test]
fn engines_that_share_a_machine_divide_the_settings() {
    for (engines, part) in [(0, 1), (1, 1), (4, 4), (8, 8), (9, 8), (64, 8)] {
        let engine = Engine::builder()
            .tile_cache(800 << 20)
            .metadata_cache(400 << 20)
            .deepzoom_cache(80 << 20)
            .threads(16)
            .one_of(engines)
            .build()
            .unwrap();
        let s = engine.stats();
        assert_eq!(
            (s.tiles.budget, s.metadata.budget, s.deepzoom.budget),
            ((800 << 20) / part, (400 << 20) / part, (80 << 20) / part),
            "{engines} engines"
        );
        assert_eq!(s.pool.threads, (16 / engines.max(1)).max(1));
        let store = StoreOptions::default()
            .block_cache_bytes(ByteSize::mib(800))
            .one_of(engines);
        assert_eq!(store.block_cache_bytes.as_bytes(), (800 << 20) / part);
    }
}

/// The band of a read follows the tile cache, within its bounds; a benchmark's switches are taken
/// as they are.
#[test]
fn bands_are_half_the_tile_cache() {
    let band = |b: crate::EngineBuilder| b.threads(1).build().unwrap().core().tuning().band_bytes;
    let cache = |bytes| band(Engine::builder().tile_cache(bytes));
    assert_eq!(cache(0), 16 << 20);
    assert_eq!(cache(100 << 20), 50 << 20);
    assert_eq!(cache(4 << 30), 128 << 20);
    let tuning = Tuning {
        band_bytes: 1,
        ..Tuning::default()
    };
    assert_eq!(band(Engine::builder().tuning(tuning)), 1);
}

/// `Engine::stats().tiles` is the decoded tiles' cache: empty with its budget before a read,
/// misses and entries after a cold read, hits and no new miss after the same read warm.
#[test]
fn tile_stats_count_the_reads() {
    let engine = engine();
    let before = engine.stats().tiles;
    // half as much on 32-bit targets, where every cache shares 4 GiB of address space
    let default = if cfg!(target_pointer_width = "32") {
        128 << 20
    } else {
        256 << 20
    };
    assert_eq!(before.budget, default, "the default tile cache");
    assert_eq!(
        (before.entries, before.bytes, before.hits, before.misses),
        (0, 0, 0, 0)
    );
    let slide = engine
        .open(Location::Blob(Arc::new(MemBlob::new(slide_bytes(false)))))
        .unwrap();
    slide
        .read(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
        .unwrap();
    let cold = engine.stats().tiles;
    assert!(cold.misses >= 6, "6 tiles decoded: {cold:?}");
    assert_eq!(cold.entries, 6, "{cold:?}");
    // six RGB tiles of 16 x 16 at least
    assert!(cold.bytes >= 6 * u64::from(TB), "{cold:?}");
    slide
        .read(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
        .unwrap();
    let warm = engine.stats().tiles;
    assert!(warm.hits > cold.hits, "{cold:?} then {warm:?}");
    assert_eq!(warm.misses, cold.misses, "{cold:?} then {warm:?}");
    assert_eq!(warm.entries, cold.entries);
}

/// An ICC profile out of line larger than `Limits::tag_bytes` is refused when read, as a
/// tag read refuses it.
#[test]
fn an_icc_profile_past_tag_bytes_is_refused() {
    let icc: Vec<u8> = (0..100).collect();
    let d = testutil::tiled_rgb(16, 16, 16, 16, vec![TB]);
    let mut d: Vec<_> = d
        .into_iter()
        .filter(|(t, _)| *t != tag::ICC_PROFILE)
        .collect();
    d.push((tag::ICC_PROFILE, V::Raw(7, 100, icc.clone())));
    let bytes = testutil::build(&[d], &vec![0u8; TB as usize]).0;
    let small = Engine::builder()
        .threads(1)
        .limits(Limits {
            tag_bytes: ByteSize::bytes(99),
            ..Limits::default()
        })
        .build()
        .unwrap();
    let slide = small
        .open(Location::Blob(Arc::new(MemBlob::new(bytes.clone()))))
        .unwrap();
    assert!(matches!(
        slide.icc_profile(),
        Err(Error::LimitExceeded {
            limit: Limit::TagBytes,
            ..
        })
    ));
    let slide = engine()
        .open(Location::Blob(Arc::new(MemBlob::new(bytes))))
        .unwrap();
    assert_eq!(
        slide.icc_profile().unwrap().unwrap().as_ref(),
        icc.as_slice()
    );
}

/// A caller's blob names no place: its address is reused once it is dropped, so another blob
/// with the same version tag must not get the first one's slide id and cached tiles.
#[test]
fn a_reused_blob_address_is_another_slide() {
    let engine = engine();
    let tag = || Version::Tag("generation-1".into());
    let full: Arc<dyn Blob> = Arc::new(MemBlob::new(slide_bytes(false)).with_version(tag()));
    let slide = engine.open(Location::Blob(full)).unwrap();
    assert_eq!(
        slide
            .read(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
            .unwrap()
            .into_bytes(),
        expected(0, 0, 40, 24, false)
    );
    drop(slide);
    let sparse: Arc<dyn Blob> = Arc::new(MemBlob::new(slide_bytes(true)).with_version(tag()));
    let slide = engine.open(Location::Blob(sparse)).unwrap();
    assert_eq!(
        slide
            .read(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
            .unwrap()
            .into_bytes(),
        expected(0, 0, 40, 24, true),
    );
}

/// Each open of a caller's blob or directory is a slide of its own, even with a version and
/// while the first is alive: nothing tells the engine the two hold one content.
#[test]
fn opens_of_a_callers_blob_or_directory_share_no_tiles() {
    let engine = engine();
    let blob: Arc<dyn Blob> =
        Arc::new(MemBlob::new(slide_bytes(false)).with_version(Version::Tag("same".into())));
    let mut dir = MemDir::new();
    dir.insert("s.tif", Arc::clone(&blob)).unwrap();
    let dir: Arc<dyn Dir> = Arc::new(dir);
    let opens = [
        engine.open(Location::Blob(Arc::clone(&blob))).unwrap(),
        engine.open(Location::Blob(blob)).unwrap(),
        engine
            .open(Location::Dir(Arc::clone(&dir), "s.tif".into()))
            .unwrap(),
        engine.open(Location::Dir(dir, "s.tif".into())).unwrap(),
    ];
    for s in &opens {
        let before = engine.stats().tiles.misses;
        s.read(crate::ReadRequest::at_level(0, 0, 0, 40, 24))
            .unwrap();
        assert!(
            engine.stats().tiles.misses > before,
            "a read of a new open hit another open's tiles"
        );
    }
}

/// A 64 x 48 generic TIFF of 16-pixel tiles and its 32 x 24 half, pixel (x, y) of level `l` =
/// `px(x << l, y << l)`.
fn two_level_file(dir: &Path) -> PathBuf {
    use lamelle_testkit::tiff::{W, px};
    let mut w = W::classic();
    let e0 = w.rgb_tiled(64, 48, 16, px);
    let e1 = w.rgb_tiled(32, 24, 16, |x, y| px(2 * x, 2 * y));
    let d = [w.ifd(&e0), w.ifd(&e1)];
    w.chain(&d);
    let path = dir.join("two.tif");
    std::fs::write(&path, w.finish()).unwrap();
    path
}

/// A caller's buffer of `w` x `h` RGB pixels.
struct Buf {
    w: u32,
    h: u32,
    format: PixelFormat,
    data: Vec<u8>,
}

impl crate::Sink for Buf {
    fn layout(&self) -> crate::OutLayout {
        crate::OutLayout::new(
            self.format,
            self.w,
            self.h,
            self.w as usize * self.format.bytes_per_pixel(),
        )
    }

    fn rows(&mut self, y: u32, n: u32) -> &mut [u8] {
        let stride = self.w as usize * self.format.bytes_per_pixel();
        &mut self.data[y as usize * stride..(y + n) as usize * stride]
    }
}

fn buf(w: u32, h: u32, format: PixelFormat) -> Buf {
    Buf {
        w,
        h,
        format,
        data: vec![7; w as usize * h as usize * format.bytes_per_pixel()],
    }
}

/// `read_into` and `read_into_async` write what `read` returns into the caller's memory, for
/// windows inside and across the edges, RGB and RGBA; a buffer of another size or format is
/// refused.
#[test]
fn read_into_writes_what_read_returns() {
    let dir = TempDir::new("into");
    let path = two_level_file(&dir);
    let slide = engine().open(&path).unwrap();
    for format in [PixelFormat::Rgb8, PixelFormat::Rgba8] {
        for (level, x, y, w, h) in [(0, 0, 0, 64, 48), (0, -5, 40, 30, 20), (1, 20, 10, 20, 20)] {
            let r = || crate::ReadRequest::at_level(level, x, y, w, h).with_format(format);
            let want = slide.read(r()).unwrap().into_bytes();
            let mut b = buf(w, h, format);
            slide.read_into(r(), &mut b).unwrap();
            assert_eq!(b.data, want, "{format:?} blocking {level} {x},{y}");
            let mut b = buf(w, h, format);
            block_on(slide.read_into_async(r(), &mut b)).unwrap();
            assert_eq!(b.data, want, "{format:?} async {level} {x},{y}");
        }
    }
    // as many bytes as the window, in another shape
    let mut turned = buf(4, 16, PixelFormat::Rgb8);
    assert!(matches!(
        slide.read_into(crate::ReadRequest::at_level(0, 0, 0, 16, 4), &mut turned),
        Err(Error::InvalidRequest(InvalidRequest::BufferShape {
            expected: (16, 4),
            actual: (4, 16),
        }))
    ));
    let mut rgba = buf(8, 8, PixelFormat::Rgba8);
    assert!(matches!(
        slide.read_into(crate::ReadRequest::at_level(0, 0, 0, 8, 8), &mut rgba),
        Err(Error::InvalidRequest(InvalidRequest::BufferFormat {
            expected: PixelFormat::Rgb8,
            actual: PixelFormat::Rgba8,
        }))
    ));
}

/// A window past the read limit is a wrong request on every target, also when its bytes do not
/// fit a 32-bit address space: the file is not at fault.
#[test]
fn a_window_past_4_gib_is_refused_by_the_read_limit() {
    let dir = TempDir::new("past-4-gib");
    let path = two_level_file(&dir);
    let slide = engine().open(&path).unwrap();
    let r = crate::ReadRequest::at_level(0, 0, 0, 40_000, 40_000);
    for got in [slide.read(r), block_on(slide.read_async(r))] {
        let e = got.unwrap_err();
        assert!(
            matches!(
                e.root(),
                Error::LimitExceeded {
                    limit: Limit::ReadBytes,
                    value: 4_800_000_000,
                    ..
                }
            ),
            "{e:?}"
        );
        assert_eq!(e.kind(), crate::ErrorKind::Caller);
    }
}

/// A grid compares equal to itself, and its columns and rows index it without a conversion.
#[test]
fn a_tile_grid_takes_its_own_columns_and_rows() {
    let dir = TempDir::new("grid-index");
    let path = two_level_file(&dir);
    let slide = engine().open(&path).unwrap();
    let grid = slide.tiles(0).unwrap();
    assert_eq!(Some(grid), slide.tiles(0));
    assert_ne!(Some(grid), slide.tiles(1));
    let indexes: Vec<u64> = (0..grid.rows())
        .flat_map(|row| (0..grid.cols()).map(move |col| (col, row)))
        .map(|(col, row)| grid.index(col, row).unwrap())
        .collect();
    assert_eq!(indexes, (0..grid.cols() * grid.rows()).collect::<Vec<_>>());
    // a column past 32 bits is outside the grid, not one of its first columns
    assert_eq!(grid.rect(1 << 32, 0), None);
    assert_eq!(grid.valid_size(0, 1 << 32), None);
}

/// `crate::ReadRequest::level0` takes the origin in level-0 pixels and divides it by the level's
/// downsample, rounded down for negative origins too; the size stays in the level's pixels.
/// `has_data_of` places its window at the same pixel.
#[test]
fn level0_origins_are_divided_by_the_downsample() {
    let dir = TempDir::new("level0");
    let path = two_level_file(&dir);
    let slide = engine().open(&path).unwrap();
    for (x0, y0, x, y) in [
        (10, 7, 5, 3),
        (11, 9, 5, 4),
        (-1, -2, -1, -1),
        (-3, -4, -2, -2),
        (0, 0, 0, 0),
    ] {
        assert_eq!(
            slide
                .read(crate::ReadRequest::at_level0(1, x0, y0, 9, 5))
                .unwrap(),
            slide
                .read(crate::ReadRequest::at_level(1, x, y, 9, 5))
                .unwrap(),
            "{x0},{y0}"
        );
    }
    assert_eq!(
        slide
            .read(crate::ReadRequest::at_level0(0, 13, 4, 9, 5))
            .unwrap(),
        slide
            .read(crate::ReadRequest::at_level(0, 13, 4, 9, 5))
            .unwrap()
    );
    assert!(
        slide
            .read(crate::ReadRequest::at_level0(2, 0, 0, 1, 1))
            .is_err()
    );
}

/// `open_with`: limits of one slide are the engine's lowered, never raised (a read past the
/// lower `read_bytes` is refused on that slide only, an open past a lower `open_requests`
/// fails); a limit of 0 is refused; map on and off read the same pixels.
#[test]
fn open_options_tighten_limits_and_choose_the_map() {
    let dir = TempDir::new("options");
    let path = two_level_file(&dir);
    let engine = engine();
    let small = Limits {
        read_bytes: ByteSize::bytes(100),
        ..Limits::default()
    };
    let tight = engine
        .open_with(&path, super::OpenOptions::default().with_limits(small))
        .unwrap();
    let plain = engine.open(&path).unwrap();
    assert!(matches!(
        tight.read(crate::ReadRequest::at_level(0, 0, 0, 10, 10)),
        Err(Error::LimitExceeded {
            limit: Limit::ReadBytes,
            ..
        })
    ));
    assert!(
        tight
            .read(crate::ReadRequest::at_level(0, 0, 0, 5, 5))
            .is_ok()
    );
    assert!(
        plain
            .read(crate::ReadRequest::at_level(0, 0, 0, 10, 10))
            .is_ok()
    );
    // raising a limit past the engine's keeps the engine's
    let low = Engine::builder().threads(2).limits(small).build().unwrap();
    let raised = low
        .open_with(
            &path,
            super::OpenOptions::default().with_limits(Limits::default()),
        )
        .unwrap();
    assert!(
        raised
            .read(crate::ReadRequest::at_level(0, 0, 0, 10, 10))
            .is_err()
    );
    let one = Limits {
        open_requests: 1,
        ..Limits::default()
    };
    // a local file costs requests only when it is not mapped
    assert!(
        engine
            .open_with(
                &path,
                super::OpenOptions::default()
                    .with_limits(one)
                    .with_mmap(false)
            )
            .is_err()
    );
    let zero = Limits {
        read_bytes: ByteSize::ZERO,
        ..Limits::default()
    };
    assert!(
        engine
            .open_with(&path, super::OpenOptions::default().with_limits(zero))
            .is_err()
    );
    let unmapped = engine
        .open_with(&path, super::OpenOptions::default().with_mmap(false))
        .unwrap();
    let mapped = engine
        .open_with(&path, super::OpenOptions::default().with_mmap(true))
        .unwrap();
    let r = || crate::ReadRequest::at_level(1, -3, 2, 40, 30);
    assert_eq!(unmapped.read(r()).unwrap(), mapped.read(r()).unwrap());
    assert_eq!(
        block_on(
            unmapped
                .engine()
                .open_with_async(&path, super::OpenOptions::default())
        )
        .unwrap()
        .read(r())
        .unwrap(),
        plain.read(r()).unwrap()
    );
}

/// One place opened and dropped on 8 threads at once. While a handle stays
/// open every open gets its id; with nothing kept after close, two slides of the content alive
/// at once still share one id, whatever the interleaving of opens and drops.
#[test]
fn concurrent_opens_and_drops_of_one_place() {
    let dir = TempDir::new("concurrent-opens");
    let path = write_slide(&dir, false);
    let engine = engine();
    let keep = engine.open(&path).unwrap();
    let id = keep.state().id;
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                for _ in 0..200 {
                    let sl = engine.open(&path).unwrap();
                    assert_eq!(sl.state().id, id);
                }
            });
        }
    });
    assert_eq!(engine.ids().lock().unwrap().len(), 1);
    drop(keep);
    engine.ids().lock().unwrap().set_keep(0);
    let seen = std::sync::Mutex::new(std::collections::HashSet::new());
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                for _ in 0..200 {
                    let a = engine.open(&path).unwrap();
                    let b = engine.open(&path).unwrap();
                    assert_eq!(a.state().id, b.state().id, "two live slides, one content");
                    seen.lock().unwrap().insert(a.state().id);
                }
            });
        }
    });
    assert_eq!(engine.ids().lock().unwrap().len(), 0, "nothing kept");
    assert!(
        seen.lock().unwrap().len() > 1,
        "ids were released and minted again"
    );
}

/// A content reopened while it is kept among the closed ones is
/// pinned again, and closing other contents must not push out its entry while it lives: a third
/// open gets the id of the slide still open.
#[test]
fn a_reopened_kept_content_stays_pinned() {
    let dir = TempDir::new("reopened-kept");
    let a_path = write_slide(&dir, false);
    let b_path = dir.join("b.tif");
    std::fs::write(&b_path, slide_bytes(true)).unwrap();
    let engine = engine();
    engine.ids().lock().unwrap().set_keep(1);
    let a1 = engine.open(&a_path).unwrap();
    let id = a1.state().id;
    drop(a1);
    let a2 = engine.open(&a_path).unwrap();
    assert_eq!(a2.state().id, id, "kept");
    for _ in 0..3 {
        drop(engine.open(&b_path).unwrap());
    }
    assert_eq!(
        engine.open(&a_path).unwrap().state().id,
        id,
        "a is open: one id"
    );
    drop(a2);
}

/// The limits an open sets hold for the decodes of its reads, on the
/// pool and on the caller's thread, not only for planning: a JPEG 2000 slide opened with a
/// decoder budget below its tiles' fails to read, blocking and async, while a plain open of
/// the same file reads. And its ICC profile is read within its own `tag_bytes`.
#[test]
fn an_opens_limits_hold_for_its_decodes_and_its_icc() {
    let s = lamelle_testkit::corpus::synthetic()
        .into_iter()
        .find(|s| s.name == "tiff-aperio-j2k-ycc")
        .unwrap();
    let dir = TempDir::new("own-limits-j2k");
    let path = s.write_to(&dir).unwrap();
    let engine = engine();
    let tight = super::OpenOptions::default().with_limits(Limits {
        j2k_decoder_bytes: ByteSize::bytes(1000),
        ..Limits::default()
    });
    let r = || crate::ReadRequest::at_level(0, 0, 0, 64, 64);
    let small = engine.open_with(&path, tight).unwrap();
    for got in [small.read(r()), block_on(small.read_async(r()))] {
        let e = got.unwrap_err();
        assert!(e.to_string().contains("decoder budget"), "{e}");
    }
    let plain = engine.open(&path).unwrap();
    assert!(plain.read(r()).is_ok());
    assert!(block_on(plain.read_async(r())).is_ok());

    // a 2 KiB ICC profile out of line, past an open's `tag_bytes` of 1 KiB
    let mut w = lamelle_testkit::tiff::W::classic();
    let icc = vec![7u8; 2048];
    let at = w.blob(&icc);
    let e = lamelle_testkit::tiff::with(
        w.rgb_tiled(32, 32, 16, lamelle_testkit::tiff::px),
        lamelle_testkit::tiff::W::raw(34675, 7, 2048, at),
    );
    let d = w.ifd(&e);
    w.set_first(d);
    let (p, _dir) = lamelle_testkit::tiff::write("icc.tif", &w.finish());
    let plain = engine.open(&p).unwrap();
    assert_eq!(plain.icc_profile().unwrap().unwrap().len(), 2048);
    let small = engine
        .open_with(
            &p,
            super::OpenOptions::default().with_limits(Limits {
                tag_bytes: ByteSize::kib(1),
                ..Limits::default()
            }),
        )
        .unwrap();
    assert!(matches!(
        small.icc_profile(),
        Err(Error::LimitExceeded {
            limit: Limit::TagBytes,
            ..
        })
    ));
}

/// Metadata, Deep Zoom and the pool are part of the one stats call.
#[test]
fn stats_name_the_metadata_deepzoom_and_pool() {
    let engine = engine();
    let s = engine.stats();
    assert!(s.tiles.budget > 0);
    assert!(s.metadata.budget > 0 && s.deepzoom.budget > 0);
    assert!(s.pool.threads >= 1);
    assert_eq!((s.pool.reads, s.pool.queued), (0, 0));
    assert!(s.store.is_none());
    let dir = TempDir::new("stats");
    let slide = engine.open(write_slide(&dir, false)).unwrap();
    slide
        .read(crate::ReadRequest::at_level(0, 0, 0, 16, 16))
        .unwrap();
    let s = engine.stats();
    // the tile cache and the Deep Zoom cache are two caches: a read fills the first only
    assert!(s.tiles.bytes > 0);
    assert_eq!(s.deepzoom.bytes, 0);
    let wide = Engine::builder()
        .tile_cache(1 << 30)
        .build()
        .unwrap()
        .stats();
    assert_eq!(wide.tiles.budget, 1 << 30);
    assert_ne!(wide.deepzoom.budget, wide.tiles.budget);
    assert!(s.metadata.bytes > 0, "the tile table is kept");
    assert!(s.metadata.hits + s.metadata.misses > 0);
    assert_eq!(slide.images().len(), 1);
    assert_eq!(slide.images()[0].levels[0].width, slide.levels()[0].width);
}

#[test]
fn as_u16_round_trips() {
    let image = super::request::Image::packed(1, 1, PixelFormat::Gray16, vec![0x34, 0x12]);
    let samples = image.as_u16().unwrap();
    assert_eq!(samples, vec![u16::from_ne_bytes([0x34, 0x12])]);
    let rgb = super::request::Image::packed(1, 1, PixelFormat::Rgb8, vec![1, 2, 3]);
    assert!(rgb.as_u16().is_none());
}

/// Parsed tables shared between engines through a page (a browser's workers), through real
/// opens and reads: one object of a back-end at a URL with a strong entity tag.
mod shared_between_engines {
    use std::{collections::HashMap, ops::Range, sync::Mutex};

    use bytes::Bytes;
    use lamelle_testkit::dicom::{Dcm, RLE};

    use super::*;
    use crate::{
        core::{
            error::Result,
            io::{BoxFut, Entry},
            plan::SharedTables,
        },
        store::{Backend, ObjectMeta, Opened},
    };

    /// The page: the tables given, how many, and how many asks it answered.
    #[derive(Default)]
    struct Page {
        tables: Mutex<HashMap<String, Bytes>>,
        given: Mutex<usize>,
        taken: Mutex<usize>,
    }

    impl SharedTables for Page {
        fn get(&self, key: &str) -> Option<Bytes> {
            let got = self.tables.lock().unwrap().get(key).cloned();
            *self.taken.lock().unwrap() += usize::from(got.is_some());
            got
        }

        fn give(&self, key: &str, bytes: Bytes) {
            *self.given.lock().unwrap() += 1;
            self.tables.lock().unwrap().insert(key.to_string(), bytes);
        }
    }

    /// `a.dcm` at `http://h/a.dcm`, with a strong entity tag.
    struct AtUrl(Bytes);

    impl AtUrl {
        fn meta(&self, key: &str) -> Result<ObjectMeta> {
            if key != "a.dcm" {
                return Err(Error::not_found(key));
            }
            let len = self.0.len() as u64;
            Ok(ObjectMeta {
                len,
                version: Some(Version::Object {
                    etag: Arc::from("\"e1\""),
                    len,
                }),
            })
        }
    }

    impl Backend for AtUrl {
        fn head<'a>(&'a self, key: &'a str) -> BoxFut<'a, Result<ObjectMeta>> {
            Box::pin(async move { self.meta(key) })
        }

        fn open<'a>(
            &'a self,
            key: &'a str,
            first: u64,
            unless: Option<&'a Version>,
        ) -> BoxFut<'a, Result<Opened>> {
            Box::pin(async move {
                let meta = self.meta(key)?;
                if unless.is_some() && unless == meta.version.as_ref() {
                    return Ok(Opened::Unchanged);
                }
                let end = usize::try_from(first.min(meta.len)).unwrap();
                Ok(Opened::Fresh {
                    meta,
                    first: self.0.slice(..end),
                })
            })
        }

        fn get_ranges<'a>(
            &'a self,
            key: &'a str,
            _version: Option<&'a Version>,
            ranges: &'a [Range<u64>],
        ) -> BoxFut<'a, Result<Vec<Bytes>>> {
            Box::pin(async move {
                self.meta(key)?;
                Ok(ranges
                    .iter()
                    .map(|r| {
                        let (a, b) = (usize::try_from(r.start), usize::try_from(r.end));
                        self.0.slice(a.unwrap()..b.unwrap())
                    })
                    .collect())
            })
        }

        fn list<'a>(&'a self, _prefix: &'a str, _max: usize) -> BoxFut<'a, Result<Vec<Entry>>> {
            Box::pin(async move {
                Ok(vec![Entry {
                    path: "a.dcm".into(),
                    len: self.0.len() as u64,
                    is_dir: false,
                }])
            })
        }

        fn place(&self, key: &str) -> Option<String> {
            Some(format!("http://h/{key}"))
        }
    }

    /// A DICOM file without an offset table: its frame index is walked over the pixel data
    /// once, by the first engine; the second engine on the page decodes it from the page.
    #[test]
    fn a_frame_index_one_engine_walked_is_taken_by_another() {
        let page = Arc::new(Page::default());
        let file = Bytes::from(Dcm::new(RLE).bytes());
        let read = || {
            let shared: Arc<dyn SharedTables> = page.clone();
            let engine = Engine::builder().shared_tables(shared).build().unwrap();
            let dir = engine
                .backend_dir(Arc::new(AtUrl(file.clone())), "")
                .unwrap();
            let slide = engine.open(Location::Dir(dir, "a.dcm".into())).unwrap();
            slide
                .read(crate::ReadRequest::at_level(0, 0, 0, 8, 8))
                .unwrap()
                .into_bytes()
        };
        let first = read();
        assert_eq!(
            *page.given.lock().unwrap(),
            1,
            "the first engine gave its index"
        );
        assert_eq!(*page.taken.lock().unwrap(), 0);
        assert_eq!(read(), first);
        assert_eq!(*page.given.lock().unwrap(), 1, "the second built none");
        assert_eq!(*page.taken.lock().unwrap(), 1, "it took the first one's");
    }
}

/// Many threads read one local slide (more than the lanes), blocking
/// and async (on a lane: the PackBits slide; on the caller: the uncompressed one), some
/// async reads dropped after one poll, the cache cleared now and then. Every
/// read that is not dropped ends with the right pixels (a dropped `Lane` owner made waiters fail
/// `Cancelled`), and no claim stays open.
#[test]
fn lane_reads_under_drops_and_clears() {
    let dir = TempDir::new("lane-stress");
    for path in write_caller_and_lane_slides(&dir) {
        reads_under_drops_and_clears(&path);
    }
}

/// [`lane_reads_under_drops_and_clears`] on the slide at `path`.
fn reads_under_drops_and_clears(path: &Path) {
    use crate::core::{source::CacheClass, test_rng::Rng};
    use std::sync::mpsc;
    let engine = engine();
    let slide = engine.open(path).unwrap();
    let (tx, rx) = mpsc::channel();
    let threads = 16;
    for t in 0..threads {
        let (slide, engine, tx) = (slide.clone(), engine.clone(), tx.clone());
        std::thread::spawn(move || {
            let mut rng = Rng::new(100 + t);
            let mut bad = Vec::new();
            for _ in 0..400 {
                let x = rng.range_i64(-4, 36);
                let y = rng.range_i64(-4, 20);
                let w = 1 + u32::try_from(rng.below(40)).unwrap();
                let h = 1 + u32::try_from(rng.below(24)).unwrap();
                let r = crate::ReadRequest::at_level(0, x, y, w, h);
                match rng.below(4) {
                    0 => {
                        let mut read = Box::pin(slide.read_async(r));
                        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                        let _ = read.as_mut().poll(&mut cx);
                        drop(read);
                    }
                    1 => match slide.read(r) {
                        Ok(img) if img.as_bytes() == expected(x, y, w, h, false) => {}
                        Ok(_) => bad.push("blocking: wrong pixels".to_string()),
                        Err(e) => bad.push(format!("blocking: {e:?}")),
                    },
                    _ => match block_on(slide.read_async(r)) {
                        Ok(img) if img.as_bytes() == expected(x, y, w, h, false) => {}
                        Ok(_) => bad.push("async: wrong pixels".to_string()),
                        Err(e) => bad.push(format!("async: {e:?}")),
                    },
                }
                if rng.below(8) == 0 {
                    engine.clear();
                }
            }
            tx.send(bad).ok();
        });
    }
    drop(tx);
    let mut bad = Vec::new();
    for _ in 0..threads {
        bad.extend(
            rx.recv_timeout(std::time::Duration::from_secs(120))
                .expect("a reader hung"),
        );
    }
    // A dropped read goes on on its lane until it sees its flag, and may claim meanwhile:
    // every claim must end, and stay ended, once those tasks have.
    let claimed = || engine.core().cache(CacheClass::Chunks).claimed();
    let mut quiet = 0;
    for _ in 0..1000 {
        quiet = if claimed() == 0 { quiet + 1 } else { 0 };
        if quiet == 50 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        bad.is_empty(),
        "{} reads failed: {:?}",
        bad.len(),
        &bad[..bad.len().min(5)]
    );
    assert_eq!(quiet, 50, "a claim stays open after every read ended");
}
