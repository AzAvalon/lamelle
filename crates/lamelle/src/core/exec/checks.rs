//! The executor tests that need no engine. Layouts are generated patterns: a pixel names the
//! chunk and the source position it came from.

use std::{
    collections::BTreeMap,
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use bytes::Bytes;
use smallvec::smallvec;

use super::read::Mode;
use super::{OutLayout, ReadJob, Sink, SlideState, chunk, read};
use crate::core::{
    chunk::{Chunk, SlideId},
    error::{CodecName, Result},
    geom::{Extent, Grid, Point, Rect, Size},
    io::{Access, Blob, BoxFut, Version},
    limits::Limits,
    owner::{Core, CoreParts},
    pixel::{PixelFormat, SampleLayout},
    source::{
        BlobId, ChunkIndex, Codec, Container, DecodeCx, DecodeReq, Decoders, FrameInfo, ImageDesc,
        Layout, LevelSource, Loc, Metadata, Missing, Plane, RawLayout, SlideDesc, SlideIdentity,
    },
    task::{Spawn, block_on},
    test_rng::Rng,
    tuning::Tuning,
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
