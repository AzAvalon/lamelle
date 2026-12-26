//! The executor tests that need no engine. Layouts are generated patterns: a pixel names the
//! chunk and the source position it came from.

use std::{
    collections::BTreeMap,
    ops::Range,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    task::{Context, Poll, Waker},
    thread,
    time::{Duration, Instant},
};

use bytes::Bytes;
use smallvec::smallvec;

use super::{
    Mode, OutLayout, ReadJob, Sink, SlideState, chunk,
    meter::Budget,
    prepare::{Gate, Going},
    read, whole,
    window::prepare_window,
};
use crate::core::{
    chunk::{Chunk, SlideId},
    error::{CodecName, Error, InvalidRequest, Result},
    geom::{Extent, Grid, Point, Rect, Size},
    io::{Access, Blob, BoxFut, Version},
    limits::Limits,
    owner::{Core, CoreParts},
    pixel::{PixelFormat, SampleLayout},
    source::{
        BlobId, CacheClass, ChunkIndex, Codec, Container, DecodeCx, DecodeReq, Decoders, FrameInfo,
        ImageDesc, Layout, LevelSource, Loc, Metadata, Missing, Plane, RawLayout, SlideDesc,
        SlideIdentity,
    },
    task::{Spawn, block_on},
    test_rng::Rng,
    tuning::{RegionDecode, Tuning},
};

pub(super) struct CountSpawn {
    pub(super) n: AtomicUsize,
    joins: Mutex<Vec<thread::JoinHandle<()>>>,
}

impl CountSpawn {
    pub(super) fn new() -> Arc<CountSpawn> {
        Arc::new(CountSpawn {
            n: AtomicUsize::new(0),
            joins: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn join(&self) {
        for handle in self.joins.lock().unwrap().drain(..) {
            handle.join().ok();
        }
    }
}

impl Spawn for CountSpawn {
    fn spawn(&self, fut: BoxFut<'static, ()>) {
        self.n.fetch_add(1, Ordering::SeqCst);
        self.joins.lock().unwrap().push(thread::spawn(move || {
            block_on(fut);
        }));
    }

    fn spawn_blocking(&self, fut: BoxFut<'static, ()>) {
        self.spawn(fut);
    }
}

/// Keeps every spawned future, unpolled, for the test to drive.
pub(super) struct Queue(Mutex<Vec<BoxFut<'static, ()>>>);

impl Queue {
    pub(super) fn new() -> Arc<Queue> {
        Arc::new(Queue(Mutex::new(Vec::new())))
    }

    /// The future spawned last.
    pub(super) fn take(&self) -> BoxFut<'static, ()> {
        self.0.lock().unwrap().pop().expect("a spawned producer")
    }
}

impl Spawn for Queue {
    fn spawn(&self, fut: BoxFut<'static, ()>) {
        self.0.lock().unwrap().push(fut);
    }

    fn spawn_blocking(&self, fut: BoxFut<'static, ()>) {
        self.spawn(fut);
    }
}

pub(super) struct Pattern {
    pub(super) calls: AtomicUsize,
}

impl Decoders for Pattern {
    fn probe(&self, _: &Codec, _: &[Bytes]) -> Result<FrameInfo> {
        panic!("probe");
    }

    fn decode(&self, _: &Codec, _: &[Bytes], req: &DecodeReq, cx: &DecodeCx<'_>) -> Result<Chunk> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let d = 1u32 << req.reduce.min(3);
        let w = (req.expect.w / d).max(1);
        let h = (req.expect.h / d).max(1);
        let mut data = Vec::with_capacity((w as usize) * (h as usize) * 3);
        for y in 0..h {
            for x in 0..w {
                let px = pixel(req.at.index, x, y);
                data.extend_from_slice(&px);
            }
        }
        Ok(Chunk::U8 {
            size: Size { w, h },
            layout: SampleLayout::RGB8,
            data: cx.bufs.pixels_from(&data),
        })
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

pub(super) fn pixel(index: u64, x: u32, y: u32) -> [u8; 3] {
    [
        (index as u8).wrapping_mul(3).wrapping_add(1),
        (x as u8).wrapping_mul(5).wrapping_add(2),
        (y as u8).wrapping_mul(7).wrapping_add(3),
    ]
}

pub(super) struct Fixed {
    pub(super) locs: Vec<Option<Loc>>,
}

impl ChunkIndex for Fixed {
    fn locate_many(
        &self,
        chunks: &[u64],
        _: &crate::core::plan::Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), crate::core::plan::PlanError> {
        for &chunk in chunks {
            out.push(self.locs.get(chunk as usize).cloned().unwrap_or(None));
        }
        Ok(())
    }
}

struct Mem {
    bytes: Bytes,
    gets: AtomicUsize,
}

impl Mem {
    fn new(n: usize) -> Mem {
        Mem {
            bytes: Bytes::from(vec![7u8; n]),
            gets: AtomicUsize::new(0),
        }
    }
}

impl Blob for Mem {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn version(&self) -> Option<Version> {
        None
    }

    fn try_get(&self, range: Range<u64>) -> Option<Bytes> {
        let start = usize::try_from(range.start).ok()?;
        let end = usize::try_from(range.end).ok()?;
        (start <= end && end <= self.bytes.len()).then(|| self.bytes.slice(start..end))
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        let out: Result<Vec<_>> = ranges
            .iter()
            .map(|r| {
                self.try_get(r.clone()).ok_or_else(|| {
                    crate::core::error::corrupt(
                        crate::core::error::CorruptKind::OutOfRange,
                        "range",
                    )
                })
            })
            .collect();
        Box::pin(std::future::ready(out))
    }
}

pub(super) struct Window {
    format: PixelFormat,
    size: Size,
    pub(super) buf: Vec<u8>,
}

impl Window {
    pub(super) fn new(format: PixelFormat, w: u32, h: u32) -> Window {
        let size = Size { w, h };
        Window {
            format,
            size,
            buf: vec![0; (w as usize) * (h as usize) * format.bytes_per_pixel()],
        }
    }
}

impl Sink for Window {
    fn layout(&self) -> OutLayout {
        OutLayout {
            format: self.format,
            size: self.size,
            stride: self.size.w as usize * self.format.bytes_per_pixel(),
        }
    }

    fn rows(&mut self, y: u32, n: u32) -> &mut [u8] {
        let stride = self.layout().stride;
        let start = stride * y as usize;
        let end = stride * (y + n) as usize;
        &mut self.buf[start..end]
    }
}

pub(super) fn grid_slide(cols: u32, rows: u32, tile: u32) -> (SlideDesc, Arc<Pattern>) {
    let dec = Arc::new(Pattern {
        calls: AtomicUsize::new(0),
    });
    let n = (cols * rows) as usize;
    let locs = (0..n)
        .map(|i| {
            Some(Loc {
                blob: BlobId(0),
                ranges: smallvec![(i as u64)..(i as u64 + 1)],
                codec: 0,
                size: Size { w: tile, h: tile },
            })
        })
        .collect();
    let grid = Grid {
        extent: Extent {
            w: u64::from(cols * tile),
            h: u64::from(rows * tile),
        },
        tile: Size { w: tile, h: tile },
        origin: Point::default(),
        clipped_edge: true,
    };
    let desc = SlideDesc {
        identity: SlideIdentity {
            driver: "test",
            location: "mem".into(),
            versions: vec![None],
            limits: None,
        },
        meta: Metadata {
            container: Container::Tiff,
            vendor: None,
            flavor: "test",
            mpp: None,
            objective_power: None,
            bounds: None,
            background: [9, 8, 7],
        },
        properties: BTreeMap::new(),
        images: vec![ImageDesc {
            plane: Plane::default(),
            layout: SampleLayout::RGB8,
            background: [9, 8, 7],
            levels: vec![LevelSource {
                extent: grid.extent,
                downsample: 1.0,
                tile_hint: grid.tile,
                layout: Layout::Grid {
                    grid,
                    index: Arc::new(Fixed { locs }),
                },
                codecs: smallvec![Codec::Raw(RawLayout::Bgr { wide: false })],
                missing: Missing::Background,
                access: Access::Tiles,
                regions: None,
            }],
        }],
        associated: Vec::new(),
        icc: None,
        blobs: vec![Arc::new(Mem::new(n + 8))],
        profile: crate::core::io::ProfileId(0),
    };
    (desc, dec)
}

pub(super) fn core_of(dec: Arc<dyn Decoders>, spawn: Arc<CountSpawn>) -> Core {
    Core::new(CoreParts {
        limits: Limits::default(),
        chunk_cache: 32 << 20,
        metadata_cache: 1 << 20,
        derived_cache: 1 << 20,
        threads: 2,
        decoders: dec,
        spawner: spawn,
        tuning: Tuning::default(),
    })
    .unwrap()
}

pub(super) fn state(desc: SlideDesc) -> Arc<SlideState> {
    Arc::new(SlideState {
        limits: None,
        desc: Arc::new(desc),
        id: SlideId(1),
        blocking_io: true,
        extra: std::sync::RwLock::default(),
        ahead: Default::default(),
    })
}

/// The pixel a naive per-pixel reference gives level pixel (`x`, `y`) of `grid`: the pixel of
/// the chunk whose cell holds it, as `Pattern` decodes it, or `None` for no data (outside the
/// level, or before the grid's origin).
fn reference(grid: &Grid, x: i64, y: i64) -> Option<[u8; 3]> {
    if x < 0 || y < 0 || x as u64 >= grid.extent.w || y as u64 >= grid.extent.h {
        return None;
    }
    let (tw, th) = (i64::from(grid.tile.w), i64::from(grid.tile.h));
    let (col, row) = (
        (x - grid.origin.x).div_euclid(tw),
        (y - grid.origin.y).div_euclid(th),
    );
    if col < 0 || row < 0 {
        return None;
    }
    let index = row as u64 * grid.cols() + col as u64;
    let (sx, sy) = (x - grid.origin.x - col * tw, y - grid.origin.y - row * th);
    Some(pixel(index, sx as u32, sy as u32))
}

/// A property test: any window over any grid reads what the per-pixel reference
/// says. Grids of random extents, chunk sizes, origins and edge rules (at most 256 chunks, so
/// that every chunk paints a different pattern); windows across every edge, inside, outside;
/// one band or a band per chunk row; `Rgb8` and `Rgba8` (alpha 255 on data, 0 elsewhere); both
/// modes.
#[test]
fn grid_read_matches_reference() {
    let mut rng = Rng::new(7);
    for case in 0..60 {
        let tile = Size {
            w: 3 + rng.below(10) as u32,
            h: 3 + rng.below(10) as u32,
        };
        let grid = Grid {
            extent: Extent {
                w: 1 + rng.below(40),
                h: 1 + rng.below(40),
            },
            tile,
            origin: Point {
                x: rng.range_i64(1 - i64::from(tile.w), i64::from(tile.w) - 1),
                y: rng.range_i64(1 - i64::from(tile.h), i64::from(tile.h) - 1),
            },
            clipped_edge: rng.below(2) == 0,
        };
        let n = grid.chunks().unwrap();
        let locs = (0..n)
            .map(|i| {
                Some(Loc {
                    blob: BlobId(0),
                    ranges: smallvec![i..i + 1],
                    codec: 0,
                    size: grid.stored_size(i).unwrap(),
                })
            })
            .collect();
        let (mut desc, dec) = grid_slide(1, 1, 8);
        let level = &mut desc.images[0].levels[0];
        level.extent = grid.extent;
        level.tile_hint = tile;
        level.layout = Layout::Grid {
            grid,
            index: Arc::new(Fixed { locs }),
        };
        desc.blobs = vec![Arc::new(Mem::new(n as usize + 8))];
        let band = if rng.below(2) == 0 {
            Tuning::default().band_bytes
        } else {
            1
        };
        let spawn = CountSpawn::new();
        let core = Core::new(CoreParts {
            limits: Limits::default(),
            chunk_cache: if rng.below(2) == 0 { 32 << 20 } else { 0 },
            metadata_cache: 1 << 20,
            derived_cache: 1 << 20,
            threads: 2,
            decoders: dec,
            spawner: spawn.clone(),
            tuning: Tuning {
                band_bytes: band,
                ..Tuning::default()
            },
        })
        .unwrap();
        let slide = state(desc);
        for _ in 0..6 {
            let (w, h) = (grid.extent.w as i64, grid.extent.h as i64);
            let rect = Rect {
                x: rng.range_i64(-8, w + 4),
                y: rng.range_i64(-8, h + 4),
                w: 1 + rng.below(w as u64 + 12) as u32,
                h: 1 + rng.below(h as u64 + 12) as u32,
            };
            let format = rng.pick(&[PixelFormat::Rgb8, PixelFormat::Rgba8]);
            let bpp = format.bytes_per_pixel();
            for mode in [Mode::Caller, Mode::Pool, Mode::Lane, Mode::Here] {
                let mut window = Window::new(format, rect.w, rect.h);
                let job = ReadJob {
                    slide: &slide,
                    image: 0,
                    level: 0,
                    rect,
                    reduce: 0,
                    cache: true,
                };
                block_on(read(&core, job, &mut window, mode)).unwrap();
                for y in 0..rect.h {
                    for x in 0..rect.w {
                        let (lx, ly) = (rect.x + i64::from(x), rect.y + i64::from(y));
                        let want = match (reference(&grid, lx, ly), format) {
                            (Some(p), PixelFormat::Rgb8) => p.to_vec(),
                            (Some(p), _) => vec![p[0], p[1], p[2], 255],
                            (None, PixelFormat::Rgb8) => vec![9, 8, 7],
                            (None, _) => vec![0, 0, 0, 0],
                        };
                        let at = (y as usize * rect.w as usize + x as usize) * bpp;
                        assert_eq!(
                            &window.buf[at..at + bpp],
                            &want[..],
                            "case {case}: pixel {lx},{ly} of {rect:?} over {grid:?}, {mode:?}"
                        );
                    }
                }
            }
        }
        spawn.join();
    }
    let _ = chunk;
}

/// Decodes every chunk as 16-bit grey, sample `index * 1000 + y * w + x`.
struct Gray16;

impl Decoders for Gray16 {
    fn probe(&self, _: &Codec, _: &[Bytes]) -> Result<FrameInfo> {
        panic!("probe");
    }

    fn decode(&self, _: &Codec, _: &[Bytes], req: &DecodeReq, _: &DecodeCx<'_>) -> Result<Chunk> {
        let (w, h) = (req.expect.w, req.expect.h);
        let data = (0..w * h)
            .map(|i| u16::try_from(req.at.index * 1000 + u64::from(i)).unwrap())
            .collect();
        Ok(Chunk::U16 {
            size: Size { w, h },
            layout: SampleLayout::GRAY16,
            data: crate::core::buf::PoolBuf::detached(data),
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

/// An associated image of several chunks whose samples it cannot hold is refused, not returned
/// with those chunks left white.
#[test]
fn a_whole_image_of_16_bit_chunks_is_refused() {
    let (desc, _) = grid_slide(2, 1, 8);
    let spawn = CountSpawn::new();
    let core = core_of(Arc::new(Gray16), Arc::clone(&spawn));
    let slide = state(desc);
    let src = &slide.desc.images[0].levels[0];
    for mode in [Mode::Caller, Mode::Pool] {
        assert!(
            matches!(
                block_on(whole(&core, &slide, src, mode)),
                Err(Error::InvalidRequest(InvalidRequest::Format { .. }))
            ),
            "{mode:?}: the image is returned"
        );
    }
    spawn.join();
}

/// Fix 1: `read_owned_cached` caps the window's bytes, but a 16-bit chunk is
/// converted whole before it paints. A small window whose cached chunks are 16-bit is not
/// painted on the caller (`None`); the same window of 8-bit chunks is, with the read's pixels.
#[test]
fn a_cached_16_bit_window_is_not_painted_on_the_caller() {
    use super::read::read_owned_cached;
    use crate::core::source::CacheClass;

    let rect = Rect::new(3, 3, 8, 8);
    for wide in [false, true] {
        let (mut desc, pattern) = grid_slide(2, 2, 8);
        let (dec, format): (Arc<dyn Decoders>, _) = if wide {
            desc.images[0].layout = SampleLayout::GRAY16;
            (Arc::new(Gray16), PixelFormat::Gray16)
        } else {
            (pattern, PixelFormat::Rgb8)
        };
        let spawn = CountSpawn::new();
        let core = core_of(dec, spawn.clone());
        let slide = state(desc);
        let job = || ReadJob {
            slide: &slide,
            image: 0,
            level: 0,
            rect,
            reduce: 0,
            cache: true,
        };
        assert_eq!(
            read_owned_cached(&core, job(), format).unwrap(),
            None,
            "cold"
        );
        let mut window = Window::new(format, rect.w, rect.h);
        block_on(read(&core, job(), &mut window, Mode::Caller)).unwrap();
        assert_eq!(core.cache(CacheClass::Chunks).stats().entries, 4, "{wide}");
        let warm = read_owned_cached(&core, job(), format).unwrap();
        if wide {
            assert_eq!(warm, None, "16-bit chunks: the lane");
        } else {
            assert_eq!(warm, Some(window.buf), "8-bit chunks: painted here");
        }
        spawn.join();
    }
}

/// `Pattern` for a codec that decodes regions: a part asked for is the part of the whole
/// decode, each pixel as it has it. It counts whole decodes, and keeps the parts it was asked
/// and the chunks it decoded, in order.
/// `Codec::Png` stands for a codec of no region decode: a part of one is refused, as
/// `CodecSet` refuses it.
struct PartPattern {
    whole: AtomicUsize,
    parts: Mutex<Vec<Rect>>,
    order: Mutex<Vec<u64>>,
}

impl PartPattern {
    fn new() -> Arc<PartPattern> {
        Arc::new(PartPattern {
            whole: AtomicUsize::new(0),
            parts: Mutex::new(Vec::new()),
            order: Mutex::new(Vec::new()),
        })
    }
}

impl Decoders for PartPattern {
    fn probe(&self, _: &Codec, _: &[Bytes]) -> Result<FrameInfo> {
        panic!("probe");
    }

    fn decode(
        &self,
        codec: &Codec,
        _: &[Bytes],
        req: &DecodeReq,
        cx: &DecodeCx<'_>,
    ) -> Result<Chunk> {
        if req.region.is_some() && !self.decodes_regions(codec) {
            return Err(crate::core::error::corrupt(
                crate::core::error::CorruptKind::Inconsistent,
                "a part of a chunk of no region decode",
            ));
        }
        self.order.lock().unwrap().push(req.at.index);
        let d = 1u32 << req.reduce.min(3);
        let (w, h) = ((req.expect.w / d).max(1), (req.expect.h / d).max(1));
        // the region cut to the picture
        let (x0, y0, x1, y1) = match req.region {
            None => {
                self.whole.fetch_add(1, Ordering::SeqCst);
                (0, 0, w, h)
            }
            Some(r) => {
                self.parts.lock().unwrap().push(r);
                let cut = |a: i64, len: u32, size: u32| {
                    let a0 = a.clamp(0, i64::from(size));
                    let a1 = (a + i64::from(len)).clamp(a0, i64::from(size));
                    (a0 as u32, a1 as u32)
                };
                let (x0, x1) = cut(r.x, r.w, w);
                let (y0, y1) = cut(r.y, r.h, h);
                (x0, y0, x1, y1)
            }
        };
        let mut data = Vec::new();
        for y in y0..y1 {
            for x in x0..x1 {
                data.extend_from_slice(&pixel(req.at.index, x, y));
            }
        }
        Ok(Chunk::U8 {
            size: Size {
                w: x1 - x0,
                h: y1 - y0,
            },
            layout: SampleLayout::RGB8,
            data: cx.bufs.pixels_from(&data),
        })
    }

    fn can_reduce(&self, _: &Codec, shift: u8) -> bool {
        shift <= 3
    }

    fn heavy_pixels(&self, _: &Codec) -> u64 {
        u64::MAX
    }

    fn name(&self, _: &Codec) -> CodecName {
        CodecName::J2k
    }

    fn decodes_regions(&self, codec: &Codec) -> bool {
        !matches!(codec, Codec::Png)
    }
}

/// A core over `dec` whose reads decode parts of chunks as `region_decode` says.
fn part_core(dec: Arc<dyn Decoders>, spawn: Arc<CountSpawn>, region_decode: RegionDecode) -> Core {
    Core::new(CoreParts {
        limits: Limits::default(),
        chunk_cache: 64 << 20,
        metadata_cache: 1 << 20,
        derived_cache: 1 << 20,
        threads: 2,
        decoders: dec,
        spawner: spawn,
        tuning: Tuning {
            region_decode,
            ..Tuning::default()
        },
    })
    .unwrap()
}

/// A chunk is decoded in part once: [`Core::first_part`] stays false for it while more than
/// half of [`PART_KEYS`](crate::core::owner::PART_KEYS) other chunks are asked after it, and
/// forgets it in the end.
#[test]
fn first_part_forgets_a_chunk_late_and_alone() {
    use crate::core::{
        chunk::{ChunkKey, ChunkKind},
        owner::PART_KEYS,
    };
    let core = part_core(PartPattern::new(), CountSpawn::new(), RegionDecode::Large);
    let key = |index: usize| ChunkKey {
        slide: SlideId(1),
        image: 0,
        level: 0,
        kind: ChunkKind::Pixels { reduce: 0 },
        index: u64::try_from(index).unwrap(),
    };
    assert!(core.first_part(key(0)));
    assert!(!core.first_part(key(0)));
    for index in 1..=PART_KEYS / 2 + 1 {
        assert!(core.first_part(key(index)));
    }
    assert!(!core.first_part(key(0)), "a recent chunk is not forgotten");
    assert!(!core.first_part(key(1)), "nor the ones after it");
    for index in PART_KEYS / 2 + 2..=PART_KEYS + 1 {
        assert!(core.first_part(key(index)));
    }
    assert!(core.first_part(key(0)), "forgotten in the end");
}

/// A property test: a read that decodes the parts of its chunks it paints reads the pixels of
/// the read that decodes them whole, over random grids (chunks of 3 to 40 pixels a side, origins
/// off the level's corner, clipped or padded edges), windows across every edge, at 1/1 to 1/8,
/// in every mode, one band or a band a chunk row. Under `Always`, every chunk the window paints
/// in part is decoded in part, and nothing a part decode gives is cached.
#[test]
fn part_decodes_read_the_whole_decodes_pixels() {
    let mut rng = Rng::new(11);
    let mut parts_seen = 0;
    for case in 0..40 {
        let tile = Size {
            w: 3 + rng.below(38) as u32,
            h: 3 + rng.below(38) as u32,
        };
        let grid = Grid {
            extent: Extent {
                w: 1 + rng.below(120),
                h: 1 + rng.below(120),
            },
            tile,
            origin: Point {
                x: rng.range_i64(1 - i64::from(tile.w), 0),
                y: rng.range_i64(1 - i64::from(tile.h), 0),
            },
            clipped_edge: rng.below(2) == 0,
        };
        let n = grid.chunks().unwrap();
        let locs: Vec<Option<Loc>> = (0..n)
            .map(|i| {
                Some(Loc {
                    blob: BlobId(0),
                    ranges: smallvec![i..i + 1],
                    codec: 0,
                    size: grid.stored_size(i).unwrap(),
                })
            })
            .collect();
        let (mut desc, _) = grid_slide(1, 1, 8);
        let level = &mut desc.images[0].levels[0];
        level.extent = grid.extent;
        level.tile_hint = tile;
        level.layout = Layout::Grid {
            grid,
            index: Arc::new(Fixed { locs }),
        };
        desc.blobs = vec![Arc::new(Mem::new(n as usize + 8))];
        let slide = state(desc);
        let spawn = CountSpawn::new();
        let whole_dec = PartPattern::new();
        let part_dec = PartPattern::new();
        let whole = part_core(whole_dec.clone(), spawn.clone(), RegionDecode::Off);
        let part = part_core(part_dec.clone(), spawn.clone(), RegionDecode::Always);
        for _ in 0..6 {
            let reduce = rng.below(4) as u8;
            let (w, h) = (grid.extent.w as i64, grid.extent.h as i64);
            let rect = Rect {
                x: rng.range_i64(-8, (w >> reduce) + 4),
                y: rng.range_i64(-8, (h >> reduce) + 4),
                w: 1 + rng.below((w >> reduce) as u64 + 12) as u32,
                h: 1 + rng.below((h >> reduce) as u64 + 12) as u32,
            };
            for mode in [Mode::Caller, Mode::Pool, Mode::Lane, Mode::Here] {
                let job = || ReadJob {
                    slide: &slide,
                    image: 0,
                    level: 0,
                    rect,
                    reduce,
                    cache: true,
                };
                let mut want = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
                let wanted = block_on(read(&whole, job(), &mut want, mode));
                let mut got = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
                let read_ = block_on(read(&part, job(), &mut got, mode));
                assert_eq!(
                    wanted.is_ok(),
                    read_.is_ok(),
                    "case {case}: {rect:?} 1/2^{reduce}"
                );
                assert!(
                    got.buf == want.buf,
                    "case {case}: {rect:?} at 1/2^{reduce} over {grid:?}, {mode:?}"
                );
            }
        }
        assert!(
            whole_dec.parts.lock().unwrap().is_empty(),
            "Off decodes no part"
        );
        parts_seen += part_dec.parts.lock().unwrap().len();
        // a part is never cached: the cache holds whole chunks only, those the reads painted
        // whole
        assert_eq!(
            part.cache(CacheClass::Chunks).stats().misses,
            part_dec.whole.load(Ordering::SeqCst) as u64,
            "case {case}"
        );
        spawn.join();
    }
    assert!(parts_seen > 100, "{parts_seen} parts decoded");
}

/// A read near the last ones (a viewer's pan, a scan) is decoded whole and cached, as the
/// chunks around it are read next; a read far from all of them (a random access) decodes a part.
#[test]
fn reads_near_a_recent_one_decode_whole() {
    use crate::core::{
        chunk::{ChunkKey, ChunkKind},
        source::CacheClass,
    };
    let (desc, _) = grid_slide(2, 2, 1024);
    let slide = state(desc);
    let run = |core: &Core, rect: Rect| {
        let mut w = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
        let job = ReadJob {
            slide: &slide,
            image: 0,
            level: 0,
            rect,
            reduce: 0,
            cache: true,
        };
        block_on(read(core, job, &mut w, Mode::Caller)).unwrap();
    };
    let cached = |core: &Core, index| {
        let key = ChunkKey {
            slide: SlideId(1),
            image: 0,
            level: 0,
            kind: ChunkKind::Pixels { reduce: 0 },
            index,
        };
        core.cache(CacheClass::Chunks).get(&key).is_some()
    };
    let spawn = CountSpawn::new();
    let dec = PartPattern::new();
    let core = part_core(dec.clone(), spawn.clone(), RegionDecode::Large);
    // the first read of a level: a part of chunk 0
    run(&core, Rect::new(800, 200, 200, 300));
    assert_eq!(dec.parts.lock().unwrap().len(), 1);
    assert!(!cached(&core, 0));
    // the next one, beside it, in chunk 1: whole, cached
    run(&core, Rect::new(1030, 250, 200, 300));
    assert_eq!(dec.parts.lock().unwrap().len(), 1);
    assert_eq!(dec.whole.load(Ordering::SeqCst), 1);
    assert!(cached(&core, 1));
    // a read far from both: a part of chunk 3
    run(&core, Rect::new(1700, 1700, 200, 300));
    assert_eq!(dec.parts.lock().unwrap().len(), 2);
    assert!(!cached(&core, 3));
    spawn.join();
}

/// The reads the cache serves are remembered too: a scan through a cached chunk entering the
/// next one is near them, and decodes that chunk whole, once, cached; it does not decode a part
/// of it first and the whole chunk at the next read. The bands of one read are one read.
#[test]
fn reads_the_cache_serves_are_near_the_next() {
    use crate::core::{
        chunk::{ChunkKey, ChunkKind},
        source::CacheClass,
    };
    let (desc, _) = grid_slide(2, 2, 1024);
    let slide = state(desc);
    let run = |core: &Core, rect: Rect| {
        let mut w = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
        let job = ReadJob {
            slide: &slide,
            image: 0,
            level: 0,
            rect,
            reduce: 0,
            cache: true,
        };
        block_on(read(core, job, &mut w, Mode::Caller)).unwrap();
    };
    let spawn = CountSpawn::new();
    let dec = PartPattern::new();
    let core = part_core(dec.clone(), spawn.clone(), RegionDecode::Large);
    // chunk 0 whole, cached: no part asked
    run(&core, Rect::new(0, 0, 1024, 1024));
    assert_eq!(dec.whole.load(Ordering::SeqCst), 1);
    // a scan through it, from the cache, into chunk 1
    for x in [400, 600, 800] {
        run(&core, Rect::new(x, 0, 200, 200));
    }
    assert_eq!(dec.whole.load(Ordering::SeqCst), 1);
    run(&core, Rect::new(1000, 0, 200, 200));
    run(&core, Rect::new(1200, 0, 200, 200));
    assert!(dec.parts.lock().unwrap().is_empty(), "no part of chunk 1");
    assert_eq!(dec.whole.load(Ordering::SeqCst), 2, "chunk 1 decoded once");
    let key = ChunkKey {
        slide: SlideId(1),
        image: 0,
        level: 0,
        kind: ChunkKind::Pixels { reduce: 0 },
        index: 1,
    };
    assert!(core.cache(CacheClass::Chunks).get(&key).is_some());
    // the same window twice in a row (the bands of one read) is remembered once: a read far
    // from the others is far each time
    let far = (SlideId(9), 0, 0, 0);
    assert!(!core.near_recent(far, Rect::new(0, 0, 10, 10), 0));
    assert!(!core.near_recent(far, Rect::new(0, 0, 10, 10), 0));
    assert!(core.near_recent(far, Rect::new(10, 0, 10, 10), 0));
    spawn.join();
}

/// A far read is a viewer's jump when more than half of the reads the level remembers were near
/// the ones before them, and a random access when they were not. The answer follows the reads:
/// far ones in a row end the viewer, whatever they were answered. The first reads asked for are
/// near whatever they are.
#[test]
fn a_jump_among_near_reads_is_near() {
    let core = part_core(PartPattern::new(), CountSpawn::new(), RegionDecode::Large);
    let level = (SlideId(1), 0, 0, 0);
    let mut x = 0;
    // moves by `step` windows and reads there
    let mut read = |step: i64| {
        x += step * 10;
        core.near_recent(level, Rect::new(x, 0, 10, 10), 0)
    };
    assert!(!read(0), "the first read");
    assert!(read(1));
    assert!(!read(1000), "one near read of two: no viewer yet");
    assert!(read(1) && read(1) && read(1));
    assert!(read(1000), "a jump: four of the six before it were near");
    assert!(
        read(1000) && !read(1000),
        "four of seven, then four of eight"
    );
    for _ in 0..20 {
        assert!(!read(1000), "random reads");
    }
    // the bands of one read get one answer, also once the oldest window was forgotten for it
    let bands = (SlideId(3), 0, 0, 0);
    let mut x = 0;
    for n in 0..64 {
        // near reads and far ones in turns of 1 to 4, so that the answer changes often
        x += if n / (1 + n / 16) % 2 == 0 { 10 } else { 1000 };
        let [first, second] = [0, 1].map(|_| core.near_recent(bands, Rect::new(x, 0, 10, 10), 4));
        assert_eq!(first, second, "read {n}");
    }
    let first = |n: i64| core.near_recent((SlideId(2), 0, 0, 0), Rect::new(n * 1000, 0, 10, 10), 4);
    assert_eq!(
        [0, 1, 2, 3, 4, 5].map(first),
        [true, true, true, true, false, false]
    );
}

/// Past [`RECENT_LEVELS`](crate::core::owner::RECENT_LEVELS) levels, a new level forgets the
/// least recently read one only: the windows of the others stay near.
#[test]
fn a_new_level_forgets_the_least_recent_one_only() {
    use crate::core::owner::RECENT_LEVELS;
    let core = part_core(PartPattern::new(), CountSpawn::new(), RegionDecode::Large);
    let level = |n: usize| (SlideId(1), 0, u16::try_from(n).unwrap(), 0);
    for n in 0..RECENT_LEVELS {
        assert!(!core.near_recent(level(n), Rect::new(0, 0, 10, 10), 0));
    }
    // level 0 read again: level 1 is now the least recent
    assert!(core.near_recent(level(0), Rect::new(10, 0, 10, 10), 0));
    assert!(!core.near_recent(level(RECENT_LEVELS), Rect::new(0, 0, 10, 10), 0));
    assert!(
        core.near_recent(level(0), Rect::new(20, 0, 10, 10), 0),
        "level 0 kept"
    );
    assert!(
        core.near_recent(level(2), Rect::new(10, 0, 10, 10), 0),
        "level 2 kept"
    );
    assert!(
        !core.near_recent(level(1), Rect::new(10, 0, 10, 10), 0),
        "level 1 forgotten"
    );
}

/// A read at another resolution of a level is not near the windows read at the first: each is
/// in its own pixels.
#[test]
fn reads_at_another_resolution_are_not_near() {
    let (desc, _) = grid_slide(2, 2, 2048);
    let slide = state(desc);
    let run = |core: &Core, rect: Rect, reduce: u8| {
        let mut w = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
        let job = ReadJob {
            slide: &slide,
            image: 0,
            level: 0,
            rect,
            reduce,
            cache: true,
        };
        block_on(read(core, job, &mut w, Mode::Caller)).unwrap();
    };
    let spawn = CountSpawn::new();
    let dec = PartPattern::new();
    let core = part_core(dec.clone(), spawn.clone(), RegionDecode::Large);
    run(&core, Rect::new(100, 100, 200, 200), 0);
    assert_eq!(dec.parts.lock().unwrap().len(), 1);
    // the same window at 1/2: chunks of 1024 x 1024 there, far from every read at 1/2
    run(&core, Rect::new(150, 150, 200, 200), 1);
    assert_eq!(dec.parts.lock().unwrap().len(), 2);
    assert_eq!(dec.whole.load(Ordering::SeqCst), 0);
    spawn.join();
}

/// The cache and the parts: under `Large`, a read painting a quarter or less of a large chunk
/// the cache does not hold decodes that part, uncached; the next read needing the chunk decodes
/// it whole and caches it, and the reads after it paint from the cache. A chunk no read touched
/// of which the read paints more than a quarter, or a small chunk, is decoded whole; exactly a
/// quarter, in part. Under `Always`, a part is decoded each time,
/// until a read painting the whole chunk caches it: then parts paint from the cache.
#[test]
fn parts_are_decoded_once_then_chunks_whole() {
    use crate::core::{
        chunk::{ChunkKey, ChunkKind},
        source::CacheClass,
    };
    // 2 x 2 chunks of 1024 x 1024: 1 Mpx each
    let (desc, _) = grid_slide(2, 2, 1024);
    let slide = state(desc);
    let key = |index| ChunkKey {
        slide: SlideId(1),
        image: 0,
        level: 0,
        kind: ChunkKind::Pixels { reduce: 0 },
        index,
    };
    let run = |core: &Core, rect: Rect| {
        let mut w = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
        let job = ReadJob {
            slide: &slide,
            image: 0,
            level: 0,
            rect,
            reduce: 0,
            cache: true,
        };
        block_on(read(core, job, &mut w, Mode::Caller)).unwrap();
        w.buf
    };
    let spawn = CountSpawn::new();
    let dec = PartPattern::new();
    let core = part_core(dec.clone(), spawn.clone(), RegionDecode::Large);
    let small = Rect::new(100, 200, 300, 400);
    let first = run(&core, small);
    assert_eq!(*dec.parts.lock().unwrap(), [small]);
    assert_eq!(dec.whole.load(Ordering::SeqCst), 0);
    assert!(
        core.cache(CacheClass::Chunks).get(&key(0)).is_none(),
        "a part is not cached"
    );
    // the chunk again: whole, cached
    assert_eq!(run(&core, small), first);
    assert_eq!(dec.whole.load(Ordering::SeqCst), 1);
    assert!(core.cache(CacheClass::Chunks).get(&key(0)).is_some());
    // and from the cache since
    assert_eq!(run(&core, Rect::new(10, 20, 30, 40)).len(), 30 * 40 * 3);
    assert_eq!(
        (
            dec.whole.load(Ordering::SeqCst),
            dec.parts.lock().unwrap().len()
        ),
        (1, 1)
    );
    // a window over the four chunks' corners: chunk 0 from the cache, a part of each other one
    let corners = Rect::new(1000, 1000, 50, 60);
    run(&core, corners);
    assert_eq!(dec.whole.load(Ordering::SeqCst), 1);
    assert_eq!(
        dec.parts.lock().unwrap()[1..],
        [
            Rect::new(0, 1000, 26, 24),
            Rect::new(1000, 0, 24, 36),
            Rect::new(0, 0, 26, 36),
        ]
    );
    spawn.join();
    // the threshold, on chunks no read touched before: a quarter of a chunk is decoded in
    // part, a row more than a quarter whole
    for (rect, want) in [
        (Rect::new(0, 0, 512, 512), (1, 0)),
        (Rect::new(0, 0, 512, 513), (0, 1)),
        (Rect::new(1100, 0, 600, 600), (0, 1)),
    ] {
        let spawn = CountSpawn::new();
        let dec = PartPattern::new();
        let core = part_core(dec.clone(), spawn.clone(), RegionDecode::Large);
        run(&core, rect);
        let got = (
            dec.parts.lock().unwrap().len(),
            dec.whole.load(Ordering::SeqCst),
        );
        assert_eq!(got, want, "{rect:?}");
        spawn.join();
    }

    // small chunks are decoded whole under `Large`, in part each time under `Always`
    let (desc, _) = grid_slide(2, 2, 256);
    let slide = state(desc);
    let run = |core: &Core, rect: Rect| {
        let mut w = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
        let job = ReadJob {
            slide: &slide,
            image: 0,
            level: 0,
            rect,
            reduce: 0,
            cache: true,
        };
        block_on(read(core, job, &mut w, Mode::Caller)).unwrap();
    };
    for (mode, parts, whole) in [(RegionDecode::Large, 0, 1), (RegionDecode::Always, 3, 1)] {
        let spawn = CountSpawn::new();
        let dec = PartPattern::new();
        let core = part_core(dec.clone(), spawn.clone(), mode);
        for _ in 0..3 {
            run(&core, Rect::new(10, 10, 20, 20));
        }
        // a read of the whole chunk caches it: the part reads after it paint from the cache
        run(&core, Rect::new(0, 0, 256, 256));
        run(&core, Rect::new(10, 10, 20, 20));
        let got = (
            dec.parts.lock().unwrap().len(),
            dec.whole.load(Ordering::SeqCst),
        );
        assert_eq!(got, (parts, whole), "{mode:?}");
        spawn.join();
    }
}

/// A core over `dec` whose reads decode parts as `region_decode` says, in bands of
/// `band_bytes`.
fn band_core(dec: Arc<dyn Decoders>, spawn: Arc<CountSpawn>, rd: RegionDecode, band: u64) -> Core {
    Core::new(CoreParts {
        limits: Limits::default(),
        chunk_cache: 64 << 20,
        metadata_cache: 1 << 20,
        derived_cache: 1 << 20,
        threads: 2,
        decoders: dec,
        spawner: spawn,
        tuning: Tuning {
            region_decode: rd,
            band_bytes: band,
            ..Tuning::default()
        },
    })
    .unwrap()
}

/// Reads each of `rects` (at its reduction) of `slide` with `Off` and with `Always`, in every
/// mode, cached and not, in bands of `band` bytes: the same outcome and the same pixels. The
/// parts decoded.
fn parts_match(slide: &Arc<SlideState>, rects: &[(Rect, u8)], band: u64, tag: &str) -> usize {
    let spawn = CountSpawn::new();
    let wd = PartPattern::new();
    let pd = PartPattern::new();
    let whole = band_core(wd.clone(), spawn.clone(), RegionDecode::Off, band);
    let part = band_core(pd.clone(), spawn.clone(), RegionDecode::Always, band);
    for &(rect, reduce) in rects {
        for mode in [Mode::Caller, Mode::Pool, Mode::Lane, Mode::Here] {
            for cache in [true, false] {
                let job = || ReadJob {
                    slide,
                    image: 0,
                    level: 0,
                    rect,
                    reduce,
                    cache,
                };
                let mut want = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
                let a = block_on(read(&whole, job(), &mut want, mode));
                let mut got = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
                let b = block_on(read(&part, job(), &mut got, mode));
                assert_eq!(a.is_ok(), b.is_ok(), "{tag} {rect:?} {a:?} {b:?}");
                assert!(
                    got.buf == want.buf,
                    "{tag}: {rect:?} 1/2^{reduce} {mode:?} cache {cache}"
                );
            }
        }
    }
    spawn.join();
    assert!(
        wd.parts.lock().unwrap().is_empty(),
        "{tag}: Off decodes no part"
    );
    pd.parts.lock().unwrap().len()
}

/// A placed level of `items` over chunks of `sizes`, each its own codec 0 location.
fn placed_slide(
    items: Vec<crate::core::source::Placed>,
    sizes: &[Size],
    extent: Extent,
) -> Arc<SlideState> {
    use crate::core::source::SpatialIndex;
    let items: Arc<[crate::core::source::Placed]> = Arc::from(items);
    let n = sizes.len() as u64;
    let locs: Vec<Option<Loc>> = (0..n)
        .map(|i| {
            Some(Loc {
                blob: BlobId(0),
                ranges: smallvec![i..i + 1],
                codec: 0,
                size: sizes[i as usize],
            })
        })
        .collect();
    let (mut desc, _) = grid_slide(1, 1, 8);
    let level = &mut desc.images[0].levels[0];
    level.extent = extent;
    level.tile_hint = Size { w: 64, h: 64 };
    level.layout = Layout::Placed {
        spatial: SpatialIndex::new(Arc::clone(&items)),
        items,
        index: Arc::new(Fixed { locs }),
    };
    desc.blobs = vec![Arc::new(Mem::new(n as usize + 8))];
    state(desc)
}

/// A property test of placed levels (CZI's): random overlapping items, several items of a
/// chunk, sources off the chunk's corner, items larger than their chunk, windows across them;
/// a read decoding the parts it paints reads the pixels of the read decoding chunks whole. The
/// paints that start before a part (outside the window) are cut, and each part's box is the
/// chunk pixels its items show in the window.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn part_decodes_of_placed_levels_read_the_whole_decodes_pixels() {
    use crate::core::source::Placed;
    let mut rng = Rng::new(0xC21);
    let mut parts = 0;
    for case in 0..60 {
        let nchunks = 1 + rng.below(6);
        let sizes: Vec<Size> = (0..nchunks)
            .map(|_| Size {
                w: 4 + rng.below(60) as u32,
                h: 4 + rng.below(60) as u32,
            })
            .collect();
        let items: Vec<Placed> = (0..1 + rng.below(10))
            .map(|_| {
                let chunk = rng.below(nchunks);
                let s = sizes[chunk as usize];
                Placed {
                    dst: Rect::new(
                        rng.range_i64(0, 120),
                        rng.range_i64(0, 120),
                        1 + rng.below(80) as u32,
                        1 + rng.below(80) as u32,
                    ),
                    src: Point {
                        x: rng.below(u64::from(s.w)) as i64,
                        y: rng.below(u64::from(s.h)) as i64,
                    },
                    chunk,
                }
            })
            .collect();
        let slide = placed_slide(items, &sizes, Extent { w: 200, h: 200 });
        let rects: Vec<(Rect, u8)> = (0..6)
            .map(|_| {
                let r = Rect::new(
                    rng.range_i64(-10, 190),
                    rng.range_i64(-10, 190),
                    1 + rng.below(90) as u32,
                    1 + rng.below(90) as u32,
                );
                (r, 0)
            })
            .collect();
        for band in [128 << 20, 1] {
            parts += parts_match(&slide, &rects, band, &format!("placed case {case}"));
        }
    }
    assert!(parts > 50, "{parts}");
}

/// The property test of grids, further: origins past the level's corner, missing chunks (the
/// background), reads uncached, a band a chunk row.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn part_decodes_of_grids_with_holes_read_the_whole_decodes_pixels() {
    let mut rng = Rng::new(0xBEEF);
    let mut parts = 0;
    for case in 0..40 {
        let tile = Size {
            w: 8 * (1 + rng.below(6) as u32),
            h: 8 * (1 + rng.below(6) as u32),
        };
        let grid = Grid {
            extent: Extent {
                w: 1 + rng.below(150),
                h: 1 + rng.below(150),
            },
            tile,
            origin: Point {
                x: rng.range_i64(-i64::from(tile.w) + 1, 13),
                y: rng.range_i64(-i64::from(tile.h) + 1, 13),
            },
            clipped_edge: rng.below(2) == 0,
        };
        let Some(n) = grid.chunks() else { continue };
        let locs: Vec<Option<Loc>> = (0..n)
            .map(|i| {
                (rng.below(8) != 0).then(|| Loc {
                    blob: BlobId(0),
                    ranges: smallvec![i..i + 1],
                    codec: 0,
                    size: grid.stored_size(i).unwrap(),
                })
            })
            .collect();
        let (mut desc, _) = grid_slide(1, 1, 8);
        let level = &mut desc.images[0].levels[0];
        level.extent = grid.extent;
        level.tile_hint = tile;
        level.layout = Layout::Grid {
            grid,
            index: Arc::new(Fixed { locs }),
        };
        desc.blobs = vec![Arc::new(Mem::new(n as usize + 8))];
        let slide = state(desc);
        let rects: Vec<(Rect, u8)> = (0..5)
            .map(|_| {
                let reduce = rng.below(4) as u8;
                let (w, h) = (
                    grid.extent.w as i64 >> reduce,
                    grid.extent.h as i64 >> reduce,
                );
                let r = Rect::new(
                    rng.range_i64(-6, w + 3),
                    rng.range_i64(-6, h + 3),
                    1 + rng.below(w as u64 + 8) as u32,
                    1 + rng.below(h as u64 + 8) as u32,
                );
                (r, reduce)
            })
            .collect();
        for band in [128 << 20, 1] {
            parts += parts_match(&slide, &rects, band, &format!("grid case {case} {grid:?}"));
        }
    }
    assert!(parts > 50, "{parts}");
}

/// A placed item whose source starts before its chunk (a negative source, which no format
/// makes today), next to another item of the same chunk: the whole decode paints nothing of
/// it, and a read decoding parts paints the same, as it decodes that chunk whole.
#[test]
fn a_placed_source_before_its_chunk_paints_as_the_whole_decode() {
    use crate::core::source::Placed;
    let items = vec![
        Placed {
            dst: Rect::new(12, 12, 30, 30),
            src: Point { x: 0, y: 0 },
            chunk: 0,
        },
        Placed {
            dst: Rect::new(0, 0, 40, 40),
            src: Point { x: -5, y: -5 },
            chunk: 0,
        },
    ];
    let slide = placed_slide(items, &[Size { w: 40, h: 40 }], Extent { w: 64, h: 64 });
    let rects = [(Rect::new(10, 10, 5, 5), 0), (Rect::new(14, 14, 8, 8), 0)];
    assert_eq!(parts_match(&slide, &rects, 128 << 20, "negative src"), 0);
}

/// Missing cells rebuilt in a level's pixels: a solid ramp of the level's coordinates, so a
/// piece painted anywhere but its own place shows.
pub(super) struct Ramp;

impl crate::core::source::Synthesize for Ramp {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        if !rect.is_empty() {
            out.push(rect);
        }
    }

    fn key(&self, _: Rect) -> crate::core::source::DerivedKey {
        crate::core::source::DerivedKey::Uncached
    }

    fn inputs(
        &self,
        _: Rect,
        _: &crate::core::plan::Tables<'_>,
    ) -> std::result::Result<Vec<crate::core::source::Input>, crate::core::plan::PlanError> {
        Ok(Vec::new())
    }

    fn compose(&self, piece: Rect, _: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        let mut data = Vec::new();
        for y in 0..i64::from(piece.h) {
            for x in 0..i64::from(piece.w) {
                data.extend_from_slice(&pixel(200, (piece.x + x) as u32, (piece.y + y) as u32));
            }
        }
        Ok(Chunk::U8 {
            size: piece.size(),
            layout: SampleLayout::RGB8,
            data: cx.bufs.pixels_from(&data),
        })
    }
}

/// A level that rebuilds its missing cells: a read decoding parts rebuilds a missing cell
/// whole, at its place, as the read decoding chunks whole does.
#[test]
fn missing_cells_rebuilt_whole_under_part_decodes() {
    let mut rng = Rng::new(0x5EED);
    let tile = 16u32;
    let (mut desc, _) = grid_slide(4, 3, tile);
    let level = &mut desc.images[0].levels[0];
    let Layout::Grid { grid, .. } = &level.layout else {
        unreachable!()
    };
    let grid = *grid;
    let locs: Vec<Option<Loc>> = (0..12u64)
        .map(|i| {
            (i % 3 != 1).then(|| Loc {
                blob: BlobId(0),
                ranges: smallvec![i..i + 1],
                codec: 0,
                size: Size { w: tile, h: tile },
            })
        })
        .collect();
    level.layout = Layout::Grid {
        grid,
        index: Arc::new(Fixed { locs }),
    };
    level.missing = Missing::Derive(Arc::new(Ramp));
    let slide = state(desc);
    let mut rects = vec![(Rect::new(18, 3, 9, 11), 0), (Rect::new(5, 5, 50, 40), 0)];
    for _ in 0..10 {
        let r = Rect::new(
            rng.range_i64(-4, 64),
            rng.range_i64(-4, 48),
            1 + rng.below(40) as u32,
            1 + rng.below(40) as u32,
        );
        rects.push((r, 0));
    }
    assert!(parts_match(&slide, &rects, 128 << 20, "rebuilt") > 10);
}

/// A level of two codecs, one that decodes regions and one that does not (`Codec::Png` in
/// `PartPattern`): a read decoding parts decodes a chunk of the second whole, and reads the
/// pixels of the read decoding all chunks whole.
#[test]
fn a_level_of_two_codecs_decodes_the_other_codecs_chunks_whole() {
    let (mut desc, _) = grid_slide(3, 3, 16);
    let level = &mut desc.images[0].levels[0];
    let Layout::Grid { grid, .. } = &level.layout else {
        unreachable!()
    };
    let grid = *grid;
    let locs: Vec<Option<Loc>> = (0..9u64)
        .map(|i| {
            Some(Loc {
                blob: BlobId(0),
                ranges: smallvec![i..i + 1],
                codec: (i % 2) as u16,
                size: Size { w: 16, h: 16 },
            })
        })
        .collect();
    level.layout = Layout::Grid {
        grid,
        index: Arc::new(Fixed { locs }),
    };
    level.codecs = smallvec![Codec::Raw(RawLayout::Bgr { wide: false }), Codec::Png];
    let slide = state(desc);
    let rects = [
        (Rect::new(3, 4, 30, 35), 0),
        (Rect::new(17, 1, 5, 5), 0),
        (Rect::new(20, 20, 9, 9), 1),
    ];
    assert!(parts_match(&slide, &rects, 128 << 20, "two codecs") > 0);
}

/// On a level of two codecs, under `Large`, a large chunk of the codec that decodes no region
/// is claimed, decoded whole and cached by the first small read of it: the next read paints it
/// from the cache.
#[test]
fn a_large_chunk_of_no_region_decode_is_cached_the_first_time() {
    use crate::core::{
        chunk::{ChunkKey, ChunkKind},
        source::CacheClass,
    };
    let (mut desc, _) = grid_slide(2, 1, 1024);
    let level = &mut desc.images[0].levels[0];
    let Layout::Grid { grid, .. } = &level.layout else {
        unreachable!()
    };
    let grid = *grid;
    let locs: Vec<Option<Loc>> = (0..2u64)
        .map(|i| {
            Some(Loc {
                blob: BlobId(0),
                ranges: smallvec![i..i + 1],
                codec: i as u16,
                size: Size { w: 1024, h: 1024 },
            })
        })
        .collect();
    level.layout = Layout::Grid {
        grid,
        index: Arc::new(Fixed { locs }),
    };
    level.codecs = smallvec![Codec::Raw(RawLayout::Bgr { wide: false }), Codec::Png];
    let slide = state(desc);
    let spawn = CountSpawn::new();
    let dec = PartPattern::new();
    let core = part_core(dec.clone(), spawn.clone(), RegionDecode::Large);
    let rect = Rect::new(1100, 10, 40, 40);
    let reads: Vec<Vec<u8>> = (0..2)
        .map(|_| {
            let mut w = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
            let job = ReadJob {
                slide: &slide,
                image: 0,
                level: 0,
                rect,
                reduce: 0,
                cache: true,
            };
            block_on(read(&core, job, &mut w, Mode::Caller)).unwrap();
            w.buf
        })
        .collect();
    assert!(reads[0] == reads[1]);
    assert_eq!(&reads[0][..3], &pixel(1, 76, 10));
    assert_eq!(dec.whole.load(Ordering::SeqCst), 1);
    assert!(dec.parts.lock().unwrap().is_empty());
    let key = ChunkKey {
        slide: SlideId(1),
        image: 0,
        level: 0,
        kind: ChunkKind::Pixels { reduce: 0 },
        index: 1,
    };
    assert!(core.cache(CacheClass::Chunks).get(&key).is_some());
    spawn.join();
}

/// A read the cache serves whole works out no part box, whatever the tuning: the same pixels,
/// no part decoded, [`part_boxes`](super::read) not called. A read missing a chunk works them
/// out once.
#[test]
fn cached_reads_work_out_no_part() {
    let (desc, _) = grid_slide(2, 2, 1024);
    let slide = state(desc);
    let spawn = CountSpawn::new();
    let dec = PartPattern::new();
    let core = part_core(dec.clone(), spawn.clone(), RegionDecode::Always);
    let run = |rect: Rect| {
        let mut w = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
        let job = ReadJob {
            slide: &slide,
            image: 0,
            level: 0,
            rect,
            reduce: 0,
            cache: true,
        };
        block_on(read(&core, job, &mut w, Mode::Caller)).unwrap();
        w.buf
    };
    // the whole level, cached
    let all = run(Rect::new(0, 0, 2048, 2048));
    assert_eq!(dec.whole.load(Ordering::SeqCst), 4);
    let before = super::part::part_box_runs();
    for rect in [
        Rect::new(1000, 1000, 50, 60),
        Rect::new(3, 4, 5, 6),
        Rect::new(1500, 20, 100, 900),
    ] {
        let got = run(rect);
        let mut want = Vec::new();
        for y in rect.y..rect.y + i64::from(rect.h) {
            let at = (y as usize * 2048 + rect.x as usize) * 3;
            want.extend_from_slice(&all[at..at + rect.w as usize * 3]);
        }
        assert!(got == want, "{rect:?}");
    }
    assert_eq!(
        super::part::part_box_runs(),
        before,
        "a cached read works out no part"
    );
    assert!(dec.parts.lock().unwrap().is_empty());
    assert_eq!(dec.whole.load(Ordering::SeqCst), 4);
    // a chunk the cache drops: the read misses it, works the parts out once, decodes a part
    core.cache(CacheClass::Chunks).clear();
    let cold = core.stats().chunks;
    assert_eq!((cold.misses, cold.hits), (4, 6));
    run(Rect::new(1000, 1000, 50, 60));
    let bypass = core.stats().chunks;
    assert_eq!((bypass.misses, bypass.hits), (cold.misses, cold.hits));
    assert_eq!(super::part::part_box_runs(), before + 1);
    assert_eq!(dec.parts.lock().unwrap().len(), 4);
    spawn.join();
}

/// Only a read that may decode a part looks in the cache before it claims its chunks: a read of
/// a level of small chunks under `Large`, or a read near the last ones, claims them at once,
/// one cache lookup a chunk.
#[test]
fn reads_that_take_no_part_look_in_the_cache_once() {
    for (tile, rects, looks) in [
        // small chunks: never a part
        (
            256,
            [Rect::new(10, 10, 20, 20), Rect::new(300, 10, 20, 20)],
            0,
        ),
        // large chunks: the first read is far, the second near
        (
            1024,
            [Rect::new(10, 10, 20, 20), Rect::new(40, 10, 20, 20)],
            1,
        ),
    ] {
        let (desc, _) = grid_slide(2, 2, tile);
        let slide = state(desc);
        let spawn = CountSpawn::new();
        let dec = PartPattern::new();
        let core = part_core(dec.clone(), spawn.clone(), RegionDecode::Large);
        let before = super::produce::cache_hit_runs();
        for rect in rects {
            let mut w = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
            let job = ReadJob {
                slide: &slide,
                image: 0,
                level: 0,
                rect,
                reduce: 0,
                cache: true,
            };
            block_on(read(&core, job, &mut w, Mode::Caller)).unwrap();
        }
        assert_eq!(super::produce::cache_hit_runs() - before, looks, "{tile}");
        spawn.join();
    }
}

/// A read that would decode a part of a chunk another read is decoding whole now waits for
/// that decode and paints from it: no part is decoded. When the other read gives the chunk up,
/// the read decodes its part. It may hold no more than that part here, and is served either way.
#[test]
fn a_part_waits_for_the_whole_chunk_in_flight() {
    for made in [true, false] {
        a_part_beside_a_whole_chunk(made);
    }
}

fn a_part_beside_a_whole_chunk(made: bool) {
    use crate::core::{
        cache::Claimed,
        chunk::{ChunkKey, ChunkKind},
        source::CacheClass,
    };
    let (desc, _) = grid_slide(1, 1, 1024);
    let slide = state(desc);
    let spawn = CountSpawn::new();
    let dec = PartPattern::new();
    let core = part_core(dec.clone(), spawn.clone(), RegionDecode::Large);
    let key = ChunkKey {
        slide: SlideId(1),
        image: 0,
        level: 0,
        kind: ChunkKind::Pixels { reduce: 0 },
        index: 0,
    };
    let cache = core.cache(CacheClass::Chunks);
    let Claimed::Mine(claim) = cache.claim(key) else {
        panic!("the claim");
    };
    let rect = Rect::new(10, 20, 30, 40);
    let reader = {
        let (core, slide) = (core.clone(), Arc::clone(&slide));
        thread::spawn(move || {
            let job = ReadJob {
                slide: &slide,
                image: 0,
                level: 0,
                rect,
                reduce: 0,
                cache: true,
            };
            let budget = Budget {
                work: u64::MAX,
                held: rect.size().pixels(),
            };
            let got = read::read_within(&core, job, PixelFormat::Rgb8, Mode::Caller, budget);
            block_on(got).unwrap().unwrap()
        })
    };
    let start = Instant::now();
    while cache.listeners(&key) == 0 && !reader.is_finished() {
        assert!(start.elapsed().as_secs() < 30, "the read never waited");
        thread::sleep(Duration::from_millis(1));
    }
    if made {
        let mut data = Vec::new();
        for y in 0..1024 {
            for x in 0..1024 {
                data.extend_from_slice(&pixel(0, x, y));
            }
        }
        claim
            .publish(Ok(Chunk::U8 {
                size: Size { w: 1024, h: 1024 },
                layout: SampleLayout::RGB8,
                data: crate::core::buf::PoolBuf::detached(data),
            }))
            .unwrap();
    } else {
        drop(claim);
    }
    let got = reader.join().unwrap();
    let parts = usize::from(!made);
    assert_eq!(dec.parts.lock().unwrap().len(), parts, "made: {made}");
    assert_eq!(dec.whole.load(Ordering::SeqCst), 0);
    assert_eq!(&got[..3], &pixel(0, 10, 20));
    spawn.join();
}

/// A read far from the others decodes its part of a chunk. The window prepared then holds the whole
/// of each chunk, is no read of its level (the next far read is still far), and serves the reads
/// after it.
#[test]
fn a_window_prepared_after_a_part_holds_whole_chunks() {
    let slide = state(grid_slide(4, 1, 1024).0);
    let (dec, spawn) = (PartPattern::new(), CountSpawn::new());
    let core = part_core(dec.clone(), spawn.clone(), RegionDecode::Large);
    let read = |x: i64| {
        let job = ReadJob {
            slide: &slide,
            image: 0,
            level: 0,
            rect: Rect::new(x, 20, 30, 40),
            reduce: 0,
            cache: true,
        };
        let got = read::read_owned(&core, job, PixelFormat::Rgb8, Mode::Caller);
        let (chunk, x) = (x as u64 / 1024, x as u32 % 1024);
        assert_eq!(&block_on(got).unwrap()[..3], &pixel(chunk, x, 20));
        let parts = dec.parts.lock().unwrap().len();
        (parts, dec.whole.load(Ordering::SeqCst))
    };
    assert_eq!(read(10), (1, 0));
    let run = Going {
        id: 1,
        stop: std::sync::atomic::AtomicBool::new(false),
        admitted: Gate::default(),
        near: Gate::default(),
    };
    run.near.open();
    let window = ReadJob {
        slide: &slide,
        image: 0,
        level: 0,
        rect: Rect::new(0, 0, 2048, 1024),
        reduce: 0,
        cache: true,
    };
    assert!(block_on(prepare_window(&core, &window, &run)).unwrap());
    assert_eq!(read(10), (1, 2), "from the cache");
    assert_eq!(read(1500), (1, 2), "from the cache");
    assert_eq!(read(3500), (2, 2), "far from the reads: a part");
    spawn.join();
}

/// What a read finds of a tile of its window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Found {
    Free,
    Cached,
    /// Another read is making it, and does.
    Made,
    /// Another read is making it, and gives it up.
    GivenUp,
}

/// A read claims from the other end of its window when it meets a tile another read is making.
/// Whatever it finds of each of its six tiles, it decodes the free ones first, in the order of the
/// window, then those the other read gave up, each once and no other, and its pixels are right:
/// with whole tiles and with parts, for a window of whole tiles and for one that takes two rows of
/// each.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri (thousands of reads)")]
fn a_read_decodes_what_no_other_makes_whatever_it_finds() {
    use crate::core::{
        cache::Claimed,
        chunk::{ChunkKey, ChunkKind},
        source::CacheClass,
    };
    const FOUND: [Found; 4] = [Found::Free, Found::Cached, Found::Made, Found::GivenUp];
    let desc = state(grid_slide(6, 1, 4).0).desc.clone();
    let tile = |index: u64| Chunk::U8 {
        size: Size { w: 4, h: 4 },
        layout: SampleLayout::RGB8,
        data: crate::core::buf::PoolBuf::detached(
            (0..16).flat_map(|i| pixel(index, i % 4, i / 4)).collect(),
        ),
    };
    let mut cx = Context::from_waker(Waker::noop());
    for mode in [RegionDecode::Off, RegionDecode::Always] {
        let (dec, spawn) = (PartPattern::new(), CountSpawn::new());
        let core = part_core(dec.clone(), spawn.clone(), mode);
        let cache = core.cache(CacheClass::Chunks);
        for window in [Rect::new(0, 0, 24, 4), Rect::new(0, 1, 24, 2)] {
            let want: Vec<u8> = (window.y as u32..window.y as u32 + window.h)
                .flat_map(|y| (0..24).flat_map(move |x| pixel(u64::from(x / 4), x % 4, y)))
                .collect();
            for case in 0..4u32.pow(6) {
                let found: [Found; 6] =
                    std::array::from_fn(|tile| FOUND[(case >> (2 * tile)) as usize % 4]);
                let of = |kind: Found| (0..6).filter(move |&i| found[i as usize] == kind);
                // a slide of its own: nothing of the cases before is in the cache
                let id = SlideId(1 + case + window.h * 4096);
                let slide = Arc::new(SlideState {
                    limits: None,
                    desc: Arc::clone(&desc),
                    id,
                    blocking_io: true,
                    extra: std::sync::RwLock::default(),
                    ahead: Default::default(),
                });
                let claim = |index: u64| {
                    let key = ChunkKey {
                        slide: id,
                        image: 0,
                        level: 0,
                        kind: ChunkKind::Pixels { reduce: 0 },
                        index,
                    };
                    let Claimed::Mine(claim) = cache.claim(key) else {
                        panic!("tile {index} is claimed");
                    };
                    claim
                };
                for index in of(Found::Cached) {
                    claim(index).publish(Ok(tile(index))).unwrap();
                }
                let made: Vec<_> = of(Found::Made).map(|i| (i, claim(i))).collect();
                let given_up: Vec<_> = of(Found::GivenUp).map(claim).collect();
                dec.order.lock().unwrap().clear();
                dec.parts.lock().unwrap().clear();

                let job = ReadJob {
                    slide: &slide,
                    image: 0,
                    level: 0,
                    rect: window,
                    reduce: 0,
                    cache: true,
                };
                let budget = Budget {
                    work: u64::MAX,
                    held: u64::MAX,
                };
                let name = || format!("{mode:?} {window:?} {found:?}");
                let read = read::read_within(&core, job, PixelFormat::Rgb8, Mode::Lane, budget);
                let mut read = pin!(read);
                let mut got = read.as_mut().poll(&mut cx);
                let waits = !made.is_empty() || !given_up.is_empty();
                assert_eq!(got.is_pending(), waits, "{}", name());
                let free: Vec<u64> = of(Found::Free).collect();
                assert_eq!(*dec.order.lock().unwrap(), free, "{}", name());
                for (index, claim) in made {
                    claim.publish(Ok(tile(index))).unwrap();
                }
                drop(given_up);
                if waits {
                    got = read.as_mut().poll(&mut cx);
                }
                let Poll::Ready(Ok(Some(pixels))) = got else {
                    panic!("{}: {got:?}", name());
                };
                assert!(pixels == want, "{}", name());
                let mut order = dec.order.lock().unwrap().clone();
                order[free.len()..].sort_unstable();
                let decoded: Vec<u64> = free.into_iter().chain(of(Found::GivenUp)).collect();
                assert_eq!(order, decoded, "{}", name());
                let parts = match mode {
                    RegionDecode::Always if window.h < 4 => order.len(),
                    _ => 0,
                };
                assert_eq!(dec.parts.lock().unwrap().len(), parts, "{}", name());
            }
        }
        spawn.join();
    }
}

/// [`PartPattern`], whose decodes panic or fail now and then.
struct Faulty {
    pattern: Arc<PartPattern>,
    decodes: AtomicUsize,
}

impl Decoders for Faulty {
    fn probe(&self, codec: &Codec, parts: &[Bytes]) -> Result<FrameInfo> {
        self.pattern.probe(codec, parts)
    }

    fn decode(
        &self,
        codec: &Codec,
        parts: &[Bytes],
        req: &DecodeReq,
        cx: &DecodeCx<'_>,
    ) -> Result<Chunk> {
        let n = self.decodes.fetch_add(1, Ordering::SeqCst);
        if n.is_multiple_of(11) {
            panic!("a decode panicked");
        }
        if n.is_multiple_of(7) {
            return Err(crate::core::error::corrupt(
                crate::core::error::CorruptKind::Inconsistent,
                "a decode failed",
            ));
        }
        // whole chunks stay in flight for long enough that others wait for them
        if req.region.is_none() {
            thread::yield_now();
        }
        self.pattern.decode(codec, parts, req, cx)
    }

    fn can_reduce(&self, codec: &Codec, shift: u8) -> bool {
        self.pattern.can_reduce(codec, shift)
    }

    fn heavy_pixels(&self, codec: &Codec) -> u64 {
        self.pattern.heavy_pixels(codec)
    }

    fn name(&self, codec: &Codec) -> CodecName {
        self.pattern.name(codec)
    }

    fn decodes_regions(&self, codec: &Codec) -> bool {
        self.pattern.decodes_regions(codec)
    }
}

/// Stress: reads of parts beside reads of whole chunks, in every mode, while decodes panic or
/// fail, some reads may hold too little, and some are dropped after one poll. Every read ends, a
/// read that is served has the right pixels, and no claim stays open.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn reads_of_parts_and_of_whole_chunks_end() {
    const THREADS: u64 = 8;
    let slide = state(grid_slide(4, 1, 16).0);
    let dec = Arc::new(Faulty {
        pattern: PartPattern::new(),
        decodes: AtomicUsize::new(1),
    });
    let core = part_core(dec, CountSpawn::new(), RegionDecode::Always);
    let (tx, rx) = mpsc::channel();
    for t in 0..THREADS {
        let (core, slide, tx) = (core.clone(), Arc::clone(&slide), tx.clone());
        thread::spawn(move || {
            let mut rng = Rng::new(31 + t);
            for _ in 0..3000 {
                let rect = if rng.below(3) > 0 {
                    let w = 3 + u32::try_from(rng.below(20)).unwrap();
                    Rect::new(rng.range_i64(0, 40), rng.range_i64(0, 8), w, 5)
                } else {
                    Rect::new(0, 0, 64, 16)
                };
                let mode = [Mode::Caller, Mode::Pool, Mode::Here, Mode::Lane]
                    [usize::try_from(rng.below(4)).unwrap()];
                let dropped = mode != Mode::Caller && rng.below(4) == 0;
                let budget = Budget {
                    work: u64::MAX,
                    held: [u64::MAX, u64::MAX, 40, 600][usize::try_from(rng.below(4)).unwrap()],
                };
                let job = ReadJob {
                    slide: &slide,
                    image: 0,
                    level: 0,
                    rect,
                    reduce: 0,
                    cache: true,
                };
                let got = catch_unwind(AssertUnwindSafe(|| {
                    let mut got = pin!(read::read_within(
                        &core,
                        job,
                        PixelFormat::Rgb8,
                        mode,
                        budget
                    ));
                    if dropped {
                        let _ = got.as_mut().poll(&mut Context::from_waker(Waker::noop()));
                        return None;
                    }
                    block_on(got).ok().flatten()
                }));
                if let Ok(Some(buf)) = got {
                    for (i, px) in buf.as_chunks::<3>().0.iter().enumerate() {
                        let i = u32::try_from(i).unwrap();
                        let x = u32::try_from(rect.x).unwrap() + i % rect.w;
                        let y = u32::try_from(rect.y).unwrap() + i / rect.w;
                        assert_eq!(
                            *px,
                            pixel(u64::from(x / 16), x % 16, y),
                            "{rect:?} {mode:?}"
                        );
                    }
                }
                if rng.below(3) == 0 {
                    core.cache(CacheClass::Chunks).clear();
                }
            }
            tx.send(()).ok();
        });
    }
    drop(tx);
    for _ in 0..THREADS {
        rx.recv_timeout(Duration::from_secs(120))
            .expect("a read never ended, or gave another pixel");
    }
    let end = Instant::now() + Duration::from_secs(20);
    while core.cache(CacheClass::Chunks).claimed() > 0 {
        assert!(Instant::now() < end, "a claim stayed open");
        thread::sleep(Duration::from_millis(1));
    }
}

/// A file counting the bytes it is asked for, none at hand.
struct Asked {
    bytes: Bytes,
    asked: AtomicUsize,
}

impl Blob for Asked {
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
        let out = ranges
            .iter()
            .map(|r| {
                let r = r.start as usize..r.end as usize;
                self.asked.fetch_add(r.len(), Ordering::SeqCst);
                self.bytes.slice(r)
            })
            .collect();
        Box::pin(std::future::ready(Ok(out)))
    }
}

/// A slide of `locs`, tiles of `tile` pixels in rows of `cols`, over a file of `bytes`.
fn over_file(cols: u32, tile: u32, locs: Vec<Range<u64>>, bytes: Bytes) -> (SlideDesc, Arc<Asked>) {
    let (mut desc, _) = grid_slide(cols, locs.len() as u32 / cols, tile);
    let Layout::Grid { grid, .. } = &desc.images[0].levels[0].layout else {
        panic!("a grid");
    };
    let grid = *grid;
    desc.images[0].levels[0].layout = Layout::Grid {
        grid,
        index: Arc::new(Fixed {
            locs: locs
                .into_iter()
                .map(|r| {
                    Some(Loc {
                        blob: BlobId(0),
                        ranges: smallvec![r],
                        codec: 0,
                        size: Size { w: tile, h: tile },
                    })
                })
                .collect(),
        }),
    };
    let file = Arc::new(Asked {
        bytes,
        asked: AtomicUsize::new(0),
    });
    desc.blobs = vec![file.clone()];
    (desc, file)
}

/// 4,096 tiles naming one range of 32 MiB ask for it once; as many ranges of it, each a byte
/// further, are refused before anything is asked. A source that copies would hold 128 GiB.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn tiles_of_one_range_ask_for_it_once() {
    const LEN: u64 = 32 << 20;
    let spawn = CountSpawn::new();
    let bytes = Bytes::from(vec![0u8; LEN as usize]);
    let read_all = |locs: Vec<Range<u64>>| {
        let (desc, file) = over_file(64, 8, locs, bytes.clone());
        let dec = Arc::new(Pattern {
            calls: AtomicUsize::new(0),
        });
        let core = core_of(dec as Arc<dyn Decoders>, Arc::clone(&spawn));
        let slide = state(desc);
        let job = ReadJob {
            slide: &slide,
            image: 0,
            level: 0,
            rect: Rect::new(0, 0, 512, 512),
            reduce: 0,
            cache: true,
        };
        let mut window = Window::new(PixelFormat::Rgb8, 512, 512);
        let got = block_on(read(&core, job, &mut window, Mode::Caller));
        (got.map(|()| window.buf), file.asked.load(Ordering::SeqCst))
    };
    let (got, asked) = read_all(vec![0..LEN; 4096]);
    assert_eq!(asked as u64, LEN);
    let got = got.unwrap();
    assert_eq!(got[..3], pixel(0, 0, 0));
    assert_eq!(got[(511 * 512 + 511) * 3..], pixel(4095, 7, 7));
    let (got, asked) = read_all((0..4096).map(|i| i..LEN - 4096 + i).collect());
    let e = got.unwrap_err();
    assert!(e.to_string().contains("in ranges that overlap"), "{e}");
    assert_eq!(asked, 0);
    spawn.join();
}

/// Chunks of 12 MB of which two name one range: each gets its own bytes, whatever their order in
/// the file.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn shared_ranges_reach_each_of_their_chunks() {
    const TILE: u64 = 2048 * 2048 * 3;
    let bytes = [vec![10u8; TILE as usize], vec![20u8; TILE as usize]].concat();
    let locs = vec![TILE..2 * TILE, 0..TILE, TILE..2 * TILE];
    let (desc, file) = over_file(3, 2048, locs, bytes.into());
    let spawn = CountSpawn::new();
    let core = core_of(Arc::new(crate::codecs::CodecSet::new()), Arc::clone(&spawn));
    let slide = state(desc);
    let job = ReadJob {
        slide: &slide,
        image: 0,
        level: 0,
        rect: Rect::new(0, 0, 6144, 1),
        reduce: 0,
        cache: true,
    };
    let mut window = Window::new(PixelFormat::Rgb8, 6144, 1);
    block_on(read(&core, job, &mut window, Mode::Caller)).unwrap();
    let want = [[20u8; 6144], [10; 6144], [20; 6144]].concat();
    assert!(window.buf == want, "another chunk's bytes");
    assert_eq!(file.asked.load(Ordering::SeqCst) as u64, 2 * TILE);
    spawn.join();
}

/// An associated image reads each of its chunks: 4,096 of them naming one MiB, 4 GiB in all, are
/// past `image_bytes`, and nothing is asked.
#[test]
fn an_associated_image_of_one_range_is_bounded() {
    let (desc, file) = over_file(64, 8, vec![0..1 << 20; 4096], vec![0u8; 1 << 20].into());
    let dec = Arc::new(Pattern {
        calls: AtomicUsize::new(0),
    });
    let spawn = CountSpawn::new();
    let core = core_of(dec as Arc<dyn Decoders>, Arc::clone(&spawn));
    let slide = state(desc);
    let src = &slide.desc.images[0].levels[0];
    let Err(e) = block_on(whole(&core, &slide, src, Mode::Caller)) else {
        panic!("read 4 GiB");
    };
    assert!(
        matches!(
            e,
            Error::LimitExceeded {
                limit: crate::core::error::Limit::ImageBytes,
                value: 4_294_967_296,
                ..
            }
        ),
        "{e}"
    );
    assert_eq!(file.asked.load(Ordering::SeqCst), 0);
    spawn.join();
}
