//! Deep Zoom overview tiles and thumbnails of a slide without reduced levels (feature
//! `deepzoom`): without composed levels, refused past `Limits::read_bytes` before any large
//! allocation; with them, every read within it, no allocation larger than it, the live heap
//! within the caches' budgets and a few blocks, and the blocks apart from the tile cache.
//! Its own test binary: it counts every allocation, a process a test (cargo-nextest).

use std::{
    alloc::{GlobalAlloc, Layout, System},
    io::Write,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

use lamelle::{
    ByteSize, DeepZoomOptions, Engine, Error, ReadRequest,
    blocking::{DeepZoom, Slide},
    config::Limits,
};
use lamelle_testkit::slides::{TempDir, tiled_tiff};

/// The system allocator, counting live bytes, their peak and the largest allocation.
struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static LARGEST: AtomicUsize = AtomicUsize::new(0);

// Other tests may allocate concurrently under cargo test.
thread_local! {
    static ALLOCATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn added(n: usize) {
    ALLOCATIONS.set(ALLOCATIONS.get().wrapping_add(1));
    let live = LIVE.fetch_add(n, Relaxed) + n;
    PEAK.fetch_max(live, Relaxed);
    LARGEST.fetch_max(n, Relaxed);
}

#[allow(unsafe_code)]
// SAFETY: every call is forwarded to `System` with the caller's arguments; the counters do not
// touch the memory
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        // SAFETY: the caller's layout, as `GlobalAlloc::alloc` requires of it
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            added(l.size());
        }
        p
    }

    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        // SAFETY: the caller's layout, as `GlobalAlloc::alloc_zeroed` requires of it
        let p = unsafe { System.alloc_zeroed(l) };
        if !p.is_null() {
            added(l.size());
        }
        p
    }

    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: `p` was allocated by `System` (every allocation goes through it) with `l`
        unsafe { System.dealloc(p, l) };
        LIVE.fetch_sub(l.size(), Relaxed);
    }

    unsafe fn realloc(&self, p: *mut u8, l: Layout, size: usize) -> *mut u8 {
        // SAFETY: `p` was allocated by `System` with `l`; `size` is the caller's, as
        // `GlobalAlloc::realloc` requires of it
        let q = unsafe { System.realloc(p, l, size) };
        if !q.is_null() {
            LIVE.fetch_sub(l.size(), Relaxed);
            added(size);
        }
        q
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn named_requests_are_built_without_heap_allocation() {
    use std::hint::black_box;

    let before = ALLOCATIONS.get();
    let _ = black_box(
        ReadRequest::builder()
            .level(black_box(2))
            .location_level0(-3, 10)
            .size(512, 512)
            .pixel_format(lamelle::PixelFormat::Rgba8)
            .image(1)
            .reduce(1)
            .build(),
    );
    assert_eq!(ALLOCATIONS.get(), before);
}

const MAX_REGION: u64 = 4 << 20;
const CACHE: u64 = 32 << 20;
const BLOCKS: u64 = 8 << 20;

/// A single-level `side` x `side` slide in 256 px deflate tiles, one colour per 4 x 4 tiles
/// (4096 px: 48 MiB of pixels, 12 times the read limit).
#[allow(
    clippy::cast_possible_truncation,
    reason = "colour steps of a few tiles"
)]
fn single_level(name: &str, side: u32) -> (PathBuf, TempDir) {
    let t = 256u32;
    // 64 compressed tiles, reused
    let packed: Vec<Vec<u8>> = (0..64u32)
        .map(|k| {
            let rgb = [(k % 8) as u8 * 30, (k / 8) as u8 * 30, 200];
            let raw = rgb.repeat((t * t) as usize);
            let mut z = flate2::write::ZlibEncoder::new(Vec::new(), Default::default());
            z.write_all(&raw).unwrap();
            z.finish().unwrap()
        })
        .collect();
    let bytes = tiled_tiff(side, side, t, &[(259, 3, 1, 8)], |c, r| {
        packed[((r / 4 * 8 + c / 4) % 64) as usize].clone()
    });
    let dir = TempDir::new(name);
    let p = dir.0.join("single.tif");
    std::fs::write(&p, bytes).unwrap();
    (p, dir)
}

/// Every tile of the levels `pick` keeps.
fn every_tile(dz: &DeepZoom, pick: impl Fn(usize) -> bool) -> lamelle::Result<usize> {
    let mut tiles = 0;
    for z in (0..dz.level_count()).filter(|&z| pick(z)) {
        let (cols, rows) = dz.level_tiles()[z];
        for row in 0..rows {
            for col in 0..cols {
                let t = dz.tile(z, col, row)?;
                let r = dz.tile_region(z, col, row)?;
                assert_eq!((t.width(), t.height()), (r.tile_width, r.tile_height));
                tiles += 1;
            }
        }
    }
    Ok(tiles)
}

/// The default limits, reads within [`MAX_REGION`].
fn limits() -> Limits {
    let mut l = Limits::default();
    l.read_bytes = ByteSize::bytes(MAX_REGION);
    l
}

/// The engine of every test: cargo-nextest runs each test in a process of its own, whose
/// counters see every thread.
fn engine() -> Engine {
    Engine::builder()
        .limits(limits())
        .tile_cache(ByteSize::bytes(CACHE))
        .deepzoom_cache(ByteSize::bytes(BLOCKS))
        .build()
        .unwrap()
}

/// `got` failed on the read limit.
fn over_the_limit<T>(got: &lamelle::Result<T>) -> bool {
    matches!(got, Err(Error::LimitExceeded { .. }))
}

/// Composed blocks go to their cache, built on the first composed read: never into the tile
/// cache (no insert, no eviction: its weight does not move while the native tiles are there).
#[test]
fn blocks_stay_out_of_the_tile_cache() {
    let engine = engine();
    let block_cache_usage = || engine.stats().deepzoom.bytes;
    let cache_usage = || engine.stats().tiles.bytes;
    let (p, _dir) = single_level("dz-isolation", 1024);
    let s = engine.open_blocking(&p).unwrap();
    let off = DeepZoom::new(&s, DeepZoomOptions::builder().tile_size(254).build()).unwrap();
    let on = DeepZoom::new(
        &s,
        DeepZoomOptions::builder()
            .tile_size(254)
            .composed_levels(true)
            .build(),
    )
    .unwrap();
    assert!(every_tile(&off, |_| true).unwrap() > 10);
    assert!((0..off.level_count()).all(|z| !off.composed(z)));
    assert_eq!(block_cache_usage(), 0, "no block without composed levels");
    // the native tiles cached (3 MiB): every read below hits them
    s.read(
        ReadRequest::builder()
            .location(0, 0)
            .level(0)
            .size(1024, 1024)
            .build(),
    )
    .unwrap();
    let tiles = cache_usage();
    assert!(tiles >= 3 << 20, "{tiles}");
    let composed = every_tile(&on, |z| on.composed(z)).unwrap();
    assert!(composed >= 8, "{composed} composed tiles");
    on.thumbnail(300, 300).unwrap();
    every_tile(&on, |_| true).unwrap();
    assert_eq!(cache_usage(), tiles, "blocks went to the tile cache");
    let blocks = block_cache_usage();
    assert!(blocks > 0 && blocks <= BLOCKS, "{blocks}");
    // the same blocks for a reopened slide and another tile size
    let again: Slide = engine.open_blocking(&p).unwrap();
    let other = DeepZoom::new(
        &again,
        DeepZoomOptions::builder()
            .composed_levels(true)
            .tile_size(512)
            .build(),
    )
    .unwrap();
    every_tile(&other, |z| other.composed(z)).unwrap();
    assert_eq!(
        block_cache_usage(),
        blocks,
        "blocks shared, none made again"
    );
    assert_eq!(cache_usage(), tiles);
}

/// Without composed levels, the overview tiles and thumbnails of a slide without small levels
/// read its whole base level: past the region limit they fail, before allocating it.
#[test]
fn direct_reads_are_refused_not_allocated() {
    let engine = engine();
    let (p, _dir) = single_level("dz-direct", 4096);
    let s = engine.open_blocking(&p).unwrap();
    assert_eq!(s.levels().len(), 1);
    assert!(over_the_limit(
        &s.read(
            ReadRequest::builder()
                .location(0, 0)
                .level(0)
                .size(4096, 4096)
                .build()
        )
    ));
    let off = DeepZoom::new(
        &s,
        DeepZoomOptions::builder().tile_size(254).overlap(1).build(),
    )
    .unwrap();
    let r = off.tile_region(0, 0, 0).unwrap();
    assert_eq!((r.width, r.height), (4096, 4096));
    LARGEST.store(0, Relaxed);
    let mut refused = 0;
    for z in 0..off.level_count() {
        assert!(!off.composed(z));
        match off.tile(z, 0, 0) {
            Ok(_) => {}
            Err(Error::LimitExceeded { .. }) => refused += 1,
            Err(e) => panic!("level {z}: {e}"),
        }
    }
    // 8 or more native pixels per pixel (levels 0 to 9 of 13): a first tile of 2040 px a side
    // and more, over the limit; the 3 finest are read
    assert_eq!(refused, 10, "levels refused");
    for (w, h) in [(1024, 1024), (64, 64), (1, 1)] {
        assert!(over_the_limit(&off.thumbnail(w, h)));
        assert!(over_the_limit(&s.thumbnail(w, h)));
    }
    let largest = LARGEST.load(Relaxed);
    assert!(largest as u64 <= MAX_REGION, "largest allocation {largest}");
    assert_eq!(engine.stats().deepzoom.misses, 0, "no block made");
}

/// With composed levels, the same slide's overview tiles and thumbnails in bounded memory:
/// every read within the limit, no allocation larger than it, the live heap within the caches'
/// budgets and a few blocks.
#[test]
#[allow(clippy::cast_precision_loss, reason = "sizes in MiB for a message")]
fn composed_reads_are_bounded() {
    let engine = engine();
    let block_cache_usage = || engine.stats().deepzoom.bytes;
    let (p, _dir) = single_level("dz-bounded", 4096);
    let s = engine.open_blocking(&p).unwrap();
    let options = |tile_size, overlap| {
        DeepZoomOptions::builder()
            .tile_size(tile_size)
            .overlap(overlap)
            .composed_levels(true)
            .build()
    };
    let dz = DeepZoom::new(&s, options(254, 1)).unwrap();
    let r = dz.tile_region(0, 0, 0).unwrap();
    assert_eq!((r.width, r.height), (4096, 4096));

    let base = LIVE.load(Relaxed);
    PEAK.store(base, Relaxed);
    LARGEST.store(0, Relaxed);
    let tiles = every_tile(&dz, |z| dz.composed(z)).unwrap();
    assert!(tiles > 30, "{tiles} overview tiles");
    let t = dz.thumbnail(1024, 1024).unwrap();
    assert_eq!((t.width(), t.height()), (1024, 1024));
    // the top-left pixel: the colour of the top-left tiles
    assert_eq!(&t.as_bytes()[..3], &[0, 0, 200]);
    let peak = PEAK.load(Relaxed) - base;
    let largest = LARGEST.load(Relaxed);
    eprintln!(
        "{tiles} overview tiles and a thumbnail: peak {:.1} MiB over the start, largest \
         allocation {:.2} MiB, blocks {:.1} MiB",
        peak as f64 / f64::from(1 << 20),
        largest as f64 / f64::from(1 << 20),
        block_cache_usage() as f64 / f64::from(1 << 20)
    );
    assert!(largest as u64 <= MAX_REGION, "largest allocation {largest}");
    assert!((peak as u64) < CACHE + BLOCKS + (32 << 20), "peak {peak}");
    assert!(block_cache_usage() <= BLOCKS);

    // what does not fit is refused, not allocated: a thumbnail above the budget, the level a
    // large one is resized from (the full resolution here)
    for (w, h) in [
        (u32::MAX, u32::MAX),
        (8192, 8192),
        (4097, 4096),
        (4096, 4096),
    ] {
        assert!(over_the_limit(&dz.thumbnail(w, h)), "{w}x{h}");
    }
    // a tile as large as its whole composed level: its blocks, never a larger read
    let huge = DeepZoom::new(&s, options(4096, 0)).unwrap();
    let z = (0..huge.level_count())
        .rev()
        .find(|&z| huge.composed(z))
        .unwrap();
    let t = huge.tile(z, 0, 0).unwrap();
    assert_eq!((t.width(), t.height()), (1024, 1024));
    assert!(LARGEST.load(Relaxed) as u64 <= MAX_REGION);
}
