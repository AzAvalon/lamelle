//! The rest of the executor tests.

use std::{
    ops::Range,
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
};

use bytes::Bytes;
use smallvec::smallvec;

use super::{
    Mode, ReadJob,
    checks::{CountSpawn, Window, core_of, grid_slide, pixel, state},
    read, read_owned, whole,
};
use crate::core::{
    error::{Error, Limit, Result},
    geom::{Extent, Rect, Size},
    io::{Access, Advice, Blob, BoxFut, Version},
    limits::Limits,
    owner::{Core, CoreParts},
    pixel::PixelFormat,
    plan::{PlanError, Tables},
    size::ByteSize,
    source::{BlobId, ChunkIndex, Decoders, Layout, Loc},
    task::block_on,
    test_rng::Rng,
    tuning::Tuning,
};

fn read_rgb(core: &Core, slide: &Arc<super::SlideState>, rect: Rect, mode: Mode) -> Vec<u8> {
    let mut window = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
    let job = ReadJob {
        slide,
        image: 0,
        level: 0,
        rect,
        reduce: 0,
        cache: true,
    };
    block_on(read(core, job, &mut window, mode)).unwrap();
    window.buf
}

#[test]
fn outside_is_background() {
    let (desc, dec) = grid_slide(2, 2, 8);
    let spawn = CountSpawn::new();
    let core = core_of(dec as Arc<dyn Decoders>, Arc::clone(&spawn));
    let slide = state(desc);
    let outside = read_rgb(&core, &slide, Rect::new(40, 40, 3, 2), Mode::Caller);
    assert!(outside.chunks(3).all(|p| p == [9, 8, 7]));
    let mut rgba = Window::new(PixelFormat::Rgba8, 3, 2);
    let job = ReadJob {
        slide: &slide,
        image: 0,
        level: 0,
        rect: Rect::new(-20, -20, 3, 2),
        reduce: 0,
        cache: true,
    };
    block_on(read(&core, job, &mut rgba, Mode::Caller)).unwrap();
    assert!(rgba.buf.chunks(4).all(|p| p == [0, 0, 0, 0]));
    let edge = read_rgb(&core, &slide, Rect::new(-1, 0, 2, 1), Mode::Caller);
    assert_eq!(&edge[0..3], &[9, 8, 7]);
    assert_eq!(&edge[3..6], &pixel(0, 0, 0));
    spawn.join();
}

#[test]
fn single_flight() {
    let (desc, dec) = grid_slide(1, 1, 4);
    let spawn = CountSpawn::new();
    let core = core_of(Arc::clone(&dec) as Arc<dyn Decoders>, Arc::clone(&spawn));
    let slide = state(desc);
    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let core = core.clone();
        let slide = Arc::clone(&slide);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            read_rgb(&core, &slide, Rect::new(0, 0, 4, 4), Mode::Caller)
        }));
    }
    for handle in handles {
        let buf = handle.join().unwrap();
        assert_eq!(&buf[0..3], &pixel(0, 0, 0));
    }
    assert_eq!(dec.calls.load(Ordering::SeqCst), 1);
    spawn.join();
}

#[test]
fn local_warm_read_spawns_nothing() {
    let (desc, dec) = grid_slide(1, 1, 8);
    let spawn = CountSpawn::new();
    let core = core_of(Arc::clone(&dec) as _, Arc::clone(&spawn));
    let slide = state(desc);
    let rect = Rect::new(0, 0, 4, 4);
    let _ = read_rgb(&core, &slide, rect, Mode::Caller);
    let calls = dec.calls.load(Ordering::SeqCst);
    let spawned = spawn.n.load(Ordering::SeqCst);
    let _ = read_rgb(&core, &slide, rect, Mode::Caller);
    assert_eq!(dec.calls.load(Ordering::SeqCst), calls);
    assert_eq!(spawn.n.load(Ordering::SeqCst), spawned);
    spawn.join();
}

/// A grid index that panics once armed: a read that asks it anything then fails.
struct ArmedIndex {
    armed: AtomicBool,
    calls: AtomicUsize,
    tile: u32,
}

impl ChunkIndex for ArmedIndex {
    fn locate_many(
        &self,
        chunks: &[u64],
        _: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        assert!(
            !self.armed.load(Ordering::SeqCst),
            "a warm read located chunks {chunks:?}"
        );
        self.calls.fetch_add(1, Ordering::SeqCst);
        out.extend(chunks.iter().map(|&c| {
            Some(Loc {
                blob: BlobId(0),
                ranges: smallvec![c..c + 1],
                codec: 0,
                size: Size {
                    w: self.tile,
                    h: self.tile,
                },
            })
        }));
        Ok(())
    }
}

/// A blob that panics once armed, whatever is asked: `Tables::bytes` reaches it through
/// `try_get`, a fetch through `get`.
struct ArmedBlob {
    armed: AtomicBool,
    bytes: Bytes,
}

impl ArmedBlob {
    fn check(&self, what: &str) {
        assert!(
            !self.armed.load(Ordering::SeqCst),
            "a warm read called {what}"
        );
    }
}

impl Blob for ArmedBlob {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn version(&self) -> Option<Version> {
        None
    }

    fn try_get(&self, range: Range<u64>) -> Option<Bytes> {
        self.check("try_get");
        Some(self.bytes.slice(range.start as usize..range.end as usize))
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        self.check("get");
        let out = ranges
            .iter()
            .map(|r| self.bytes.slice(r.start as usize..r.end as usize))
            .collect();
        Box::pin(std::future::ready(Ok(out)))
    }

    fn advise(&self, _: Advice) {
        self.check("advise");
    }
}

/// A core whose bands hold `band` decoded bytes.
fn banded(dec: Arc<dyn Decoders>, spawn: Arc<CountSpawn>, band: u64) -> Core {
    Core::new(CoreParts {
        limits: Limits::default(),
        chunk_cache: 32 << 20,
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

/// A read whose chunks are all cached calls neither `locate_many` nor
/// `Tables::bytes`. After a cold read, the index and the blob are armed to panic, and the same
/// window and a window inside it are read again: one band and four bands, both modes.
#[test]
fn warm_read_resolves_nothing() {
    for band in [Tuning::default().band_bytes, 4 * 8 * 8 * 3] {
        for mode in [Mode::Caller, Mode::Pool] {
            let (mut desc, dec) = grid_slide(4, 4, 8);
            let index = Arc::new(ArmedIndex {
                armed: AtomicBool::new(false),
                calls: AtomicUsize::new(0),
                tile: 8,
            });
            let blob = Arc::new(ArmedBlob {
                armed: AtomicBool::new(false),
                bytes: Bytes::from(vec![7u8; 32]),
            });
            let Layout::Grid { index: slot, .. } = &mut desc.images[0].levels[0].layout else {
                panic!("a grid");
            };
            *slot = Arc::clone(&index) as Arc<dyn ChunkIndex>;
            desc.blobs = vec![Arc::clone(&blob) as Arc<dyn Blob>];
            let spawn = CountSpawn::new();
            let core = banded(dec, Arc::clone(&spawn), band);
            let slide = state(desc);
            let rect = Rect::new(0, 0, 32, 32);
            let cold = read_rgb(&core, &slide, rect, mode);
            spawn.join();
            assert!(
                index.calls.load(Ordering::SeqCst) > 0,
                "the cold read locates"
            );
            index.armed.store(true, Ordering::SeqCst);
            blob.armed.store(true, Ordering::SeqCst);
            let warm = read_rgb(&core, &slide, rect, mode);
            assert_eq!(warm, cold, "band {band}, {mode:?}");
            let inner = read_rgb(&core, &slide, Rect::new(3, 5, 20, 17), mode);
            spawn.join();
            assert_eq!(&inner[0..3], &pixel(0, 3, 5), "band {band}, {mode:?}");
        }
    }
}

/// A reference reduced plan of a TIFF level, written apart from the engine's: the grid of
/// reduced tiles, the span and paint op of each, and their clip. DICOM's `plan_reduced` rounds
/// the same way.
mod reference {
    use std::ops::Range;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct Grid {
        pub(super) width: u64,
        pub(super) height: u64,
        pub(super) tile_w: u32,
        pub(super) tile_h: u32,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct PaintOp {
        pub(super) tile: usize,
        pub(super) x: i64,
        pub(super) y: i64,
        pub(super) w: u32,
        pub(super) h: u32,
        pub(super) sx: u32,
        pub(super) sy: u32,
    }

    impl Grid {
        fn cols(&self) -> u64 {
            self.width.div_ceil(u64::from(self.tile_w))
        }

        fn span(&self, x: i64, y: i64, w: u32, h: u32) -> (Range<u64>, Range<u64>) {
            let x0 = x.max(0);
            let y0 = y.max(0);
            let x1 = (x + i64::from(w)).min(self.width as i64);
            let y1 = (y + i64::from(h)).min(self.height as i64);
            let (tw, th) = (i64::from(self.tile_w), i64::from(self.tile_h));
            if x0 >= x1 || y0 >= y1 {
                (0..0, 0..0)
            } else {
                (
                    (x0 / tw) as u64..((x1 - 1) / tw + 1) as u64,
                    (y0 / th) as u64..((y1 - 1) / th + 1) as u64,
                )
            }
        }

        fn paint_op(&self, tile: usize, col: u64, row: u64) -> PaintOp {
            let (tx, ty) = (col * u64::from(self.tile_w), row * u64::from(self.tile_h));
            let w = u64::from(self.tile_w).min(self.width - tx) as u32;
            let h = u64::from(self.tile_h).min(self.height - ty) as u32;
            PaintOp {
                tile,
                x: tx as i64,
                y: ty as i64,
                w,
                h,
                sx: 0,
                sy: 0,
            }
        }
    }

    pub(super) fn reduced_grid(full: Grid, shift: u32) -> Option<Grid> {
        let d = 1u32
            .checked_shl(shift)
            .filter(|_| (1..=3).contains(&shift))?;
        (full.tile_w.is_multiple_of(d) && full.tile_h.is_multiple_of(d)).then(|| Grid {
            width: full.width.div_ceil(u64::from(d)),
            height: full.height.div_ceil(u64::from(d)),
            tile_w: full.tile_w / d,
            tile_h: full.tile_h / d,
        })
    }

    /// The tile index and the paint of every tile the window touches, in plan order.
    pub(super) fn plan_reduced(
        full: Grid,
        shift: u32,
        x: i64,
        y: i64,
        w: u32,
        h: u32,
    ) -> Vec<(u64, PaintOp)> {
        let Some(grid) = reduced_grid(full, shift) else {
            return Vec::new();
        };
        let cols = grid.cols();
        let (cs, rs) = grid.span(x, y, w, h);
        let mut out = Vec::new();
        for row in rs {
            for col in cs.clone() {
                let index = row * cols + col;
                out.push((index, grid.paint_op(out.len(), col, row)));
            }
        }
        out
    }

    /// `Plan::paint`: the part of `p` a decoded tile of `tw` x `th` pixels covers.
    pub(super) fn clip(p: PaintOp, tw: u32, th: u32) -> Option<(u32, u32)> {
        if tw == 0 || p.sx >= tw || p.sy >= th {
            return None;
        }
        Some((p.w.min(tw - p.sx), p.h.min(th - p.sy)))
    }
}

/// The window `rect` of a reduced level as the reference plan paints it: chunk `index` decoded
/// at 1/2^`shift` is `tile >> shift` pixels square, as `Pattern` decodes it.
fn reference_reduced_window(extent: Extent, tile: u32, shift: u8, rect: Rect) -> Vec<u8> {
    let full = reference::Grid {
        width: extent.w,
        height: extent.h,
        tile_w: tile,
        tile_h: tile,
    };
    let mut buf = [9u8, 8, 7].repeat(rect.w as usize * rect.h as usize);
    let side = tile >> shift;
    for (index, p) in
        reference::plan_reduced(full, u32::from(shift), rect.x, rect.y, rect.w, rect.h)
    {
        let Some((w, h)) = reference::clip(p, side, side) else {
            continue;
        };
        for dy in 0..h {
            for dx in 0..w {
                let (lx, ly) = (p.x + i64::from(dx), p.y + i64::from(dy));
                let (ox, oy) = (lx - rect.x, ly - rect.y);
                if ox < 0 || oy < 0 || ox >= i64::from(rect.w) || oy >= i64::from(rect.h) {
                    continue;
                }
                let at = (oy as usize * rect.w as usize + ox as usize) * 3;
                buf[at..at + 3].copy_from_slice(&pixel(index, p.sx + dx, p.sy + dy));
            }
        }
    }
    buf
}

/// The reference reduced plan for one TIFF level, recorded: a 100 x 80 level of
/// 64 px tiles at 1/8 is 13 x 10 pixels of 8 px tiles, and the last column and row are cut.
#[test]
fn recorded_reduced_plan_vectors() {
    let full = reference::Grid {
        width: 100,
        height: 80,
        tile_w: 64,
        tile_h: 64,
    };
    assert_eq!(
        reference::reduced_grid(full, 3),
        Some(reference::Grid {
            width: 13,
            height: 10,
            tile_w: 8,
            tile_h: 8,
        })
    );
    let op = |tile, x, y, w, h| reference::PaintOp {
        tile,
        x,
        y,
        w,
        h,
        sx: 0,
        sy: 0,
    };
    assert_eq!(
        reference::plan_reduced(full, 3, 0, 0, 13, 10),
        vec![
            (0, op(0, 0, 0, 8, 8)),
            (1, op(1, 8, 0, 5, 8)),
            (2, op(2, 0, 8, 8, 2)),
            (3, op(3, 8, 8, 5, 2)),
        ]
    );
    assert_eq!(
        reference::plan_reduced(full, 1, 40, 30, 20, 5),
        vec![(1, op(0, 32, 0, 18, 32)), (3, op(1, 32, 32, 18, 8))]
    );
    assert_eq!(reference::plan_reduced(full, 2, 25, 0, 4, 4), Vec::new());
    assert_eq!(reference::reduced_grid(full, 4), None);
}

/// Reduced reads, every pixel against the reference `plan_reduced`
/// rounding: levels whose sizes do not divide by 2^shift, shifts 1 to 3, the whole level and
/// random windows across its edges, both modes.
#[test]
fn reduced_read_matches_the_reference_rounding() {
    let mut rng = Rng::new(11);
    for (w, h) in [(100, 80), (37, 23), (64, 64), (17, 130), (1, 1), (129, 7)] {
        let extent = Extent { w, h };
        let tile = 16u32;
        let (mut desc, dec) = grid_slide(
            w.div_ceil(u64::from(tile)) as u32,
            h.div_ceil(u64::from(tile)) as u32,
            tile,
        );
        let level = &mut desc.images[0].levels[0];
        level.extent = extent;
        let Layout::Grid { grid, .. } = &mut level.layout else {
            panic!("a grid");
        };
        grid.extent = extent;
        grid.clipped_edge = false;
        let spawn = CountSpawn::new();
        let core = core_of(dec as Arc<dyn Decoders>, Arc::clone(&spawn));
        let slide = state(desc);
        for shift in 1..=3u8 {
            let (rw, rh) = (w.div_ceil(1 << shift) as i64, h.div_ceil(1 << shift) as i64);
            let mut rects = vec![Rect::new(0, 0, rw as u32, rh as u32)];
            for _ in 0..6 {
                rects.push(Rect {
                    x: rng.range_i64(-6, rw + 2),
                    y: rng.range_i64(-6, rh + 2),
                    w: 1 + rng.below(rw as u64 + 8) as u32,
                    h: 1 + rng.below(rh as u64 + 8) as u32,
                });
            }
            for rect in rects {
                let want = reference_reduced_window(extent, tile, shift, rect);
                for mode in [Mode::Caller, Mode::Pool] {
                    let mut window = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
                    let job = ReadJob {
                        slide: &slide,
                        image: 0,
                        level: 0,
                        rect,
                        reduce: shift,
                        cache: true,
                    };
                    block_on(read(&core, job, &mut window, mode)).unwrap();
                    assert!(
                        window.buf == want,
                        "{w} x {h} at 1/{}, window {rect:?}, {mode:?}",
                        1 << shift
                    );
                }
            }
        }
        spawn.join();
    }
}

/// Invariant I4, the half a unit test can compile: `DecodePool::submit` takes a `DecodeJob`
/// and nothing else. The compile-fail half, a closure handed to `submit`, is a `compile_fail`
/// doctest compiled against the library (`PoolRunsOnlyJobs` in `exec/pool.rs`), run by
/// `cargo test --doc --features testing`.
#[test]
fn pool_runs_only_jobs() {
    let submit: fn(&super::DecodePool, super::DecodeJob) -> super::Ticket =
        super::DecodePool::submit;
    let _ = submit;
}

/// The owned output: the same pixels as a read into a sink, in every format the
/// grid paints, across edges, outside the level and inside, in both modes; past the
/// read limit it fails before allocating.
#[test]
fn owned_reads_match_sink_reads() {
    // one band, then a band per chunk row: the owned window is appended band by band
    for band in [Tuning::default().band_bytes, 1] {
        owned_reads_match_sink_reads_in_bands(band);
    }
}

fn owned_reads_match_sink_reads_in_bands(band: u64) {
    let (desc, dec) = grid_slide(3, 2, 8);
    let spawn = CountSpawn::new();
    let core = banded(dec as Arc<dyn Decoders>, Arc::clone(&spawn), band);
    let slide = state(desc);
    for format in [PixelFormat::Rgb8, PixelFormat::Rgba8, PixelFormat::Bgra8] {
        for rect in [
            Rect::new(0, 0, 24, 16),
            Rect::new(-5, -3, 12, 9),
            Rect::new(20, 10, 9, 9),
            Rect::new(100, 100, 4, 4),
            Rect::new(7, 7, 2, 2),
        ] {
            for mode in [Mode::Caller, Mode::Pool] {
                let job = || ReadJob {
                    slide: &slide,
                    image: 0,
                    level: 0,
                    rect,
                    reduce: 0,
                    cache: true,
                };
                let mut window = Window::new(format, rect.w, rect.h);
                block_on(read(&core, job(), &mut window, mode)).unwrap();
                let owned = block_on(read_owned(&core, job(), format, mode)).unwrap();
                assert_eq!(owned, window.buf, "{format:?} {rect:?} band {band}");
            }
        }
    }
    let job = ReadJob {
        slide: &slide,
        image: 0,
        level: 0,
        rect: Rect::new(0, 0, u32::MAX, u32::MAX),
        reduce: 0,
        cache: true,
    };
    let e = block_on(read_owned(&core, job, PixelFormat::Rgb8, Mode::Caller)).unwrap_err();
    // a 32-bit target refuses its size first: wider than its address space
    assert!(
        matches!(
            e,
            Error::LimitExceeded {
                limit: Limit::ReadBytes | Limit::AddressSpace,
                ..
            }
        ),
        "{e}"
    );
    spawn.join();
}

/// `whole` (an associated image): the same chunk in both modes, and a location a read would
/// refuse refused before any fetch.
#[test]
fn whole_chunks_are_checked_and_decoded_in_both_modes() {
    let (desc, dec) = grid_slide(1, 1, 8);
    let spawn = CountSpawn::new();
    let core = core_of(dec as Arc<dyn Decoders>, Arc::clone(&spawn));
    let slide = state(desc);
    let src = &slide.desc.images[0].levels[0];
    let (Ok(a), Ok(b)) = (
        block_on(whole(&core, &slide, src, Mode::Caller)),
        block_on(whole(&core, &slide, src, Mode::Pool)),
    ) else {
        panic!("the chunk reads");
    };
    let bytes = |c: &crate::core::chunk::Chunk| match c {
        crate::core::chunk::Chunk::U8 { data, .. } => data.to_vec(),
        _ => Vec::new(),
    };
    assert!(!bytes(&a).is_empty());
    assert_eq!(bytes(&a), bytes(&b));
    let (mut far, dec) = grid_slide(1, 1, 8);
    let Layout::Grid { grid, .. } = &far.images[0].levels[0].layout else {
        panic!("a grid");
    };
    let grid = *grid;
    far.images[0].levels[0].layout = Layout::Grid {
        grid,
        index: Arc::new(super::checks::Fixed {
            locs: vec![Some(Loc {
                blob: BlobId(0),
                ranges: smallvec![0..1],
                codec: 5,
                size: Size { w: 8, h: 8 },
            })],
        }),
    };
    let core = core_of(dec as Arc<dyn Decoders>, Arc::clone(&spawn));
    let slide = state(far);
    let Err(e) = block_on(whole(
        &core,
        &slide,
        &slide.desc.images[0].levels[0],
        Mode::Caller,
    )) else {
        panic!("a chunk outside its blob was read");
    };
    // `check_loc`'s refusal, before any fetch
    assert!(e.to_string().contains("codec 5 of a chunk"), "{e}");
    spawn.join();
}

/// `whole` over several chunks (an associated image in strips or tiles): each chunk painted at
/// its place, clipped to the image, white where the file holds no chunk; the same in both
/// modes. Past 2^28 pixels it is refused before anything is allocated.
#[test]
fn whole_paints_every_chunk_of_the_image() {
    let (mut desc, dec) = grid_slide(3, 2, 8);
    let Layout::Grid { grid, .. } = &desc.images[0].levels[0].layout else {
        panic!("a grid");
    };
    let mut grid = *grid;
    // 20 x 12: the last column and row of chunks cut; chunk 4 not stored
    grid.extent = Extent { w: 20, h: 12 };
    grid.clipped_edge = false;
    let locs = (0..6u64)
        .map(|i| {
            (i != 4).then(|| Loc {
                blob: BlobId(0),
                ranges: smallvec![i..i + 1],
                codec: 0,
                size: Size { w: 8, h: 8 },
            })
        })
        .collect();
    let level = &mut desc.images[0].levels[0];
    level.extent = grid.extent;
    level.layout = Layout::Grid {
        grid,
        index: Arc::new(super::checks::Fixed { locs }),
    };
    let spawn = CountSpawn::new();
    let core = core_of(dec as Arc<dyn Decoders>, Arc::clone(&spawn));
    let slide = state(desc);
    let src = &slide.desc.images[0].levels[0];
    for mode in [Mode::Caller, Mode::Pool] {
        let Ok(got) = block_on(whole(&core, &slide, src, mode)) else {
            panic!("{mode:?}: the image reads");
        };
        let crate::core::chunk::Chunk::U8 { size, data, .. } = &got else {
            panic!("pixels");
        };
        assert_eq!(*size, Size { w: 20, h: 12 });
        for y in 0..12u32 {
            for x in 0..20u32 {
                let i = u64::from((y / 8) * 3 + x / 8);
                let want = if i == 4 {
                    [255; 3]
                } else {
                    pixel(i, x % 8, y % 8)
                };
                let at = ((y * 20 + x) * 3) as usize;
                assert_eq!(data[at..at + 3], want, "{mode:?} at {x},{y}");
            }
        }
    }
    let (mut huge, dec) = grid_slide(2, 1, 8);
    huge.images[0].levels[0].extent = Extent {
        w: 1 << 15,
        h: 1 << 15,
    };
    let core = core_of(dec as Arc<dyn Decoders>, Arc::clone(&spawn));
    let slide = state(huge);
    let Err(e) = block_on(whole(
        &core,
        &slide,
        &slide.desc.images[0].levels[0],
        Mode::Caller,
    )) else {
        panic!("2^30 pixels read");
    };
    assert!(
        e.to_string().contains("associated image of 32768x32768"),
        "{e}"
    );
    spawn.join();
}

/// `whole` paints each chunk of an associated image as it is decoded,
/// one decoded chunk held at a time, not the whole grid (2 to 5 times less
/// peak memory). And the image itself is checked against `Limits::image_bytes` before anything is
/// decoded or allocated.
#[test]
fn whole_holds_one_chunk_at_a_time_within_image_bytes() {
    let make = || {
        let (mut desc, dec) = grid_slide(3, 2, 8);
        let Layout::Grid { grid, .. } = &desc.images[0].levels[0].layout else {
            panic!("a grid");
        };
        let grid = *grid;
        let locs = (0..6u64)
            .map(|i| {
                Some(Loc {
                    blob: BlobId(0),
                    ranges: smallvec![i..i + 1],
                    codec: 0,
                    size: Size { w: 8, h: 8 },
                })
            })
            .collect();
        let level = &mut desc.images[0].levels[0];
        level.extent = grid.extent;
        level.layout = Layout::Grid {
            grid,
            index: Arc::new(super::checks::Fixed { locs }),
        };
        (desc, dec)
    };
    let (desc, dec) = make();
    let calls = Arc::clone(&dec);
    let spawn = CountSpawn::new();
    let core = core_of(dec as Arc<dyn Decoders>, Arc::clone(&spawn));
    let slide = state(desc);
    let src = &slide.desc.images[0].levels[0];
    for mode in [Mode::Caller, Mode::Pool] {
        let before = core.bufs().live_and_peak().0;
        assert!(
            block_on(whole(&core, &slide, src, mode)).is_ok(),
            "{mode:?}"
        );
        let (_, peak) = core.bufs().live_and_peak();
        // one 8 x 8 RGB chunk is 192 bytes (its buffer may round up); six held were 1152
        assert!(
            peak - before < 2 * 192 + 64,
            "{mode:?}: {peak} bytes of chunks held"
        );
    }
    // 24 x 16 RGB = 1152 bytes: one byte less refuses the image before a decode
    let tight = Arc::new(super::SlideState {
        limits: Some(Arc::new(Limits {
            image_bytes: ByteSize::bytes(1151),
            ..Limits::default()
        })),
        desc: Arc::new(make().0),
        id: crate::core::chunk::SlideId(2),
        blocking_io: true,
        extra: std::sync::RwLock::default(),
        ahead: Default::default(),
    });
    let decodes = calls.calls.load(Ordering::SeqCst);
    let got = block_on(whole(
        &core,
        &tight,
        &tight.desc.images[0].levels[0],
        Mode::Caller,
    ));
    assert!(
        matches!(
            got,
            Err(Error::LimitExceeded {
                limit: Limit::ImageBytes,
                ..
            })
        ),
        "{:?}",
        got.err()
    );
    assert_eq!(
        calls.calls.load(Ordering::SeqCst),
        decodes,
        "nothing decoded"
    );
}

/// A [`Pattern`](super::checks::Pattern) decoder that writes down the `decode_pixels` each
/// decode ran under.
struct SeesLimits {
    inner: super::checks::Pattern,
    seen: std::sync::Mutex<Vec<u64>>,
}

impl SeesLimits {
    fn new() -> Arc<SeesLimits> {
        Arc::new(SeesLimits {
            inner: super::checks::Pattern {
                calls: AtomicUsize::new(0),
            },
            seen: std::sync::Mutex::new(Vec::new()),
        })
    }

    fn take(&self) -> Vec<u64> {
        std::mem::take(&mut *self.seen.lock().unwrap())
    }
}

impl Decoders for SeesLimits {
    fn probe(
        &self,
        codec: &crate::core::source::Codec,
        parts: &[Bytes],
    ) -> Result<crate::core::source::FrameInfo> {
        self.inner.probe(codec, parts)
    }

    fn decode(
        &self,
        codec: &crate::core::source::Codec,
        parts: &[Bytes],
        req: &crate::core::source::DecodeReq,
        cx: &crate::core::source::DecodeCx<'_>,
    ) -> Result<crate::core::chunk::Chunk> {
        self.seen.lock().unwrap().push(cx.limits.decode_pixels);
        self.inner.decode(codec, parts, req, cx)
    }

    fn can_reduce(&self, codec: &crate::core::source::Codec, shift: u8) -> bool {
        self.inner.can_reduce(codec, shift)
    }

    fn heavy_pixels(&self, codec: &crate::core::source::Codec) -> u64 {
        self.inner.heavy_pixels(codec)
    }

    fn name(&self, codec: &crate::core::source::Codec) -> crate::core::error::CodecName {
        self.inner.name(codec)
    }
}

/// A slide whose own limits differ from the engine's in `decode_pixels`.
fn own_limits(desc: crate::core::source::SlideDesc, decode_pixels: u64) -> Arc<super::SlideState> {
    Arc::new(super::SlideState {
        limits: Some(Arc::new(Limits {
            decode_pixels,
            ..Limits::default()
        })),
        desc: Arc::new(desc),
        id: crate::core::chunk::SlideId(3),
        blocking_io: true,
        extra: std::sync::RwLock::default(),
        ahead: Default::default(),
    })
}

/// Every chunk of an associated image is decoded under the
/// slide's own limits, on the pool (`read_associated_async`) as on the caller's thread: one
/// chunk the image's size and several.
#[rstest::rstest]
fn whole_decodes_under_the_slides_limits(#[values(1, 3)] cols: u32) {
    let own = Limits::default().decode_pixels - 7;
    let dec = SeesLimits::new();
    let spawn = CountSpawn::new();
    let core = core_of(Arc::clone(&dec) as Arc<dyn Decoders>, Arc::clone(&spawn));
    let (desc, _) = grid_slide(cols, 1, 8);
    let slide = own_limits(desc, own);
    let src = &slide.desc.images[0].levels[0];
    for mode in [Mode::Caller, Mode::Pool] {
        assert!(
            block_on(whole(&core, &slide, src, mode)).is_ok(),
            "{mode:?}"
        );
        assert_eq!(dec.take(), vec![own; cols as usize], "{mode:?}");
    }
    spawn.join();
}

/// An associated image of one chunk larger than the image (a strip or
/// tile padded past its edge) is decoded once and cut to the image's size; one chunk of the
/// image's size is returned as decoded, decoded once. A chunk that matches the image on one
/// side only (a strip whose rows pass the image's last row) is cut too.
#[rstest::rstest]
#[case::padded(5, 6)]
#[case::taller(8, 6)]
#[case::wider(5, 8)]
#[case::exact(8, 8)]
fn whole_of_one_chunk_decodes_it_once(#[case] w: u32, #[case] h: u32) {
    let (mut desc, dec) = grid_slide(1, 1, 8);
    let level = &mut desc.images[0].levels[0];
    let Layout::Grid { grid, .. } = &mut level.layout else {
        panic!("a grid");
    };
    grid.extent = Extent {
        w: u64::from(w),
        h: u64::from(h),
    };
    level.extent = grid.extent;
    let spawn = CountSpawn::new();
    let core = core_of(Arc::clone(&dec) as Arc<dyn Decoders>, Arc::clone(&spawn));
    let slide = state(desc);
    let src = &slide.desc.images[0].levels[0];
    for (n, mode) in [Mode::Caller, Mode::Pool].into_iter().enumerate() {
        let Ok(crate::core::chunk::Chunk::U8 { size, data, .. }) =
            block_on(whole(&core, &slide, src, mode))
        else {
            panic!("{mode:?}: the image reads");
        };
        assert_eq!(size, Size { w, h }, "{mode:?}");
        assert_eq!(
            dec.calls.load(Ordering::SeqCst),
            n + 1,
            "{mode:?}: one decode"
        );
        for y in 0..h {
            for x in 0..w {
                let at = ((y * w + x) * 3) as usize;
                assert_eq!(data[at..at + 3], pixel(0, x, y), "{mode:?} at {x},{y}");
            }
        }
    }
    spawn.join();
}
