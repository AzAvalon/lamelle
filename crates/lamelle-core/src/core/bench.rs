//! Setups the external benches cannot build.
//!
//! [`Blob`](crate::core::io::Blob) is crate-private, and a slide owns blobs, so `plan` and a
//! warm read are prepared here. The benches call one function per iteration.

use std::{collections::BTreeMap, sync::Arc, thread};

use bytes::Bytes;
use smallvec::smallvec;

use super::{
    error::{CodecName, CorruptKind, Result, corrupt},
    exec::{Mode, ReadJob, Sink, SlideState, read},
    geom::{Extent, Grid, Point, Rect, Size},
    io::{Access, Blob, BoxFut},
    limits::Limits,
    owner::{Core, CoreParts},
    pixel::{PixelFormat, SampleLayout},
    plan::{PlanError, Tables},
    source::{
        BlobId, ChunkIndex, Codec, Container, DecodeCx, DecodeReq, Decoders, FrameInfo, ImageDesc,
        Layout, LevelSource, Loc, Metadata, Missing, Plane, RawLayout, SlideDesc, SlideIdentity,
    },
    task::{Spawn, block_on},
    tuning::Tuning,
};

/// One `plan` of a square grid of `tiles` by `tiles` chunks.
pub struct GridPlan {
    slide: SlideDesc,
    tiles: u32,
}

impl GridPlan {
    /// A grid of `tiles` by `tiles` chunks of 16 px. `tiles` of 1, 4 and 16 are 1, 16 and 256 chunks.
    #[must_use]
    pub fn new(tiles: u32) -> GridPlan {
        let tile = 16u32;
        let extent = Extent {
            w: u64::from(tiles) * u64::from(tile),
            h: u64::from(tiles) * u64::from(tile),
        };
        GridPlan {
            slide: slide(
                extent,
                tile,
                Layout::Grid {
                    grid: Grid {
                        extent,
                        tile: Size { w: tile, h: tile },
                        origin: Point::default(),
                        clipped_edge: true,
                    },
                    index: Arc::new(Nowhere),
                },
            ),
            tiles,
        }
    }

    /// Plans the whole grid. The length is the chunk count, so the plan cannot be removed.
    #[must_use]
    pub fn once(&self) -> usize {
        let side = self.tiles * 16;
        plan_len(&self.slide, Rect::new(0, 0, side, side))
    }
}

/// One `plan` over 10,000 placed items.
pub struct PlacedPlan {
    slide: SlideDesc,
}

impl PlacedPlan {
    /// 100 by 100 items of 8 px, in paint order.
    #[must_use]
    pub fn new() -> PlacedPlan {
        let n = 100u32;
        let tile = 8u32;
        let count = usize::try_from(n).unwrap_or(0);
        let mut items = Vec::with_capacity(count * count);
        for y in 0..n {
            for x in 0..n {
                items.push(super::source::Placed {
                    dst: Rect::new(i64::from(x * tile), i64::from(y * tile), tile, tile),
                    src: Point::default(),
                    chunk: u64::from(y * n + x),
                });
            }
        }
        let items: Arc<[super::source::Placed]> = Arc::from(items);
        let extent = Extent {
            w: u64::from(n * tile),
            h: u64::from(n * tile),
        };
        PlacedPlan {
            slide: slide(
                extent,
                tile,
                Layout::Placed {
                    spatial: super::source::SpatialIndex::new(Arc::clone(&items)),
                    items,
                    index: Arc::new(Nowhere),
                },
            ),
        }
    }

    /// Plans every item. The length is the item count.
    #[must_use]
    pub fn once(&self) -> usize {
        plan_len(&self.slide, Rect::new(0, 0, 800, 800))
    }
}

impl Default for PlacedPlan {
    fn default() -> PlacedPlan {
        PlacedPlan::new()
    }
}

/// A 512 px read whose one chunk is already cached.
pub struct WarmRead {
    core: Core,
    slide: Arc<SlideState>,
}

impl Default for WarmRead {
    fn default() -> WarmRead {
        WarmRead::new()
    }
}

impl WarmRead {
    /// Decodes the tile once, so later reads hit the cache.
    ///
    /// # Panics
    ///
    /// The warmup read failed. That is a bug in this setup, not a slide.
    #[must_use]
    pub fn new() -> WarmRead {
        let tile = 512u32;
        let extent = Extent {
            w: u64::from(tile),
            h: u64::from(tile),
        };
        let desc = slide(
            extent,
            tile,
            Layout::Grid {
                grid: Grid {
                    extent,
                    tile: Size { w: tile, h: tile },
                    origin: Point::default(),
                    clipped_edge: true,
                },
                index: Arc::new(OneTile),
            },
        );
        let desc = SlideDesc {
            blobs: vec![Arc::new(WarmBlob)],
            ..desc
        };
        let core = Core::new(CoreParts {
            limits: Limits::default(),
            chunk_cache: 32 << 20,
            metadata_cache: 1 << 20,
            derived_cache: 1 << 20,
            threads: 1,
            decoders: Arc::new(Fill),
            spawner: Arc::new(Detach),
            tuning: Tuning::default(),
        })
        .expect("the warmup engine starts");
        let slide = Arc::new(SlideState {
            limits: None,
            desc: Arc::new(desc),
            id: super::chunk::SlideId(1),
            blocking_io: true,
            extra: std::sync::RwLock::default(),
            ahead: Default::default(),
        });
        let pixels = usize::try_from(tile).unwrap_or(0);
        let mut dst = vec![0u8; pixels * pixels * 3];
        read_into(&core, &slide, &mut dst);
        WarmRead { core, slide }
    }

    /// Reads the cached tile into `dst` and returns its first byte.
    ///
    /// # Panics
    ///
    /// `dst` is not 512 by 512 of RGB8, or the read failed.
    pub fn read(&self, dst: &mut [u8]) -> u8 {
        read_into(&self.core, &self.slide, dst);
        dst[0]
    }
}

fn plan_len(slide: &SlideDesc, rect: Rect) -> usize {
    super::plan::plan(
        slide,
        super::chunk::SlideId(1),
        0,
        0,
        rect,
        0,
        &Silent,
        &Limits::default(),
    )
    .expect("the bench slide plans")
    .steps
    .len()
}

fn read_into(core: &Core, slide: &Arc<SlideState>, dst: &mut [u8]) {
    let mut sink = Pix { data: dst };
    block_on(read(
        core,
        ReadJob {
            slide,
            image: 0,
            level: 0,
            rect: Rect::new(0, 0, 512, 512),
            reduce: 0,
            cache: true,
        },
        &mut sink,
        Mode::Caller,
    ))
    .expect("the bench read succeeds");
}

fn slide(extent: Extent, tile: u32, layout: Layout) -> SlideDesc {
    SlideDesc {
        identity: SlideIdentity {
            driver: "test",
            location: "bench".into(),
            versions: vec![None],
            limits: None,
        },
        meta: Metadata {
            container: Container::Tiff,
            vendor: None,
            flavor: "bench",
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
                extent,
                downsample: 1.0,
                tile_hint: Size { w: tile, h: tile },
                layout,
                codecs: smallvec![Codec::Raw(RawLayout::Bgr { wide: false })],
                missing: Missing::Background,
                access: Access::Tiles,
                regions: None,
            }],
        }],
        associated: Vec::new(),
        icc: None,
        blobs: Vec::new(),
        profile: super::io::ProfileId(0),
    }
}

struct Nowhere;

impl ChunkIndex for Nowhere {
    fn locate_many(
        &self,
        chunks: &[u64],
        _: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        out.extend(chunks.iter().map(|_| None));
        Ok(())
    }
}

struct OneTile;

impl ChunkIndex for OneTile {
    fn locate_many(
        &self,
        chunks: &[u64],
        _: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        for &index in chunks {
            out.push(Some(Loc {
                blob: BlobId(0),
                ranges: smallvec![0..1],
                codec: 0,
                size: Size { w: 512, h: 512 },
            }));
            let _ = index;
        }
        Ok(())
    }
}

struct WarmBlob;

impl Blob for WarmBlob {
    fn len(&self) -> u64 {
        1
    }
    fn version(&self) -> Option<super::io::Version> {
        None
    }
    fn try_get(&self, range: std::ops::Range<u64>) -> Option<Bytes> {
        (range == (0..1)).then(|| Bytes::from_static(&[1]))
    }
    fn get<'a>(
        &'a self,
        ranges: &'a [std::ops::Range<u64>],
        _: Access,
    ) -> BoxFut<'a, Result<Vec<Bytes>>> {
        let out: Result<Vec<_>> = ranges
            .iter()
            .map(|range| {
                self.try_get(range.clone())
                    .ok_or_else(|| corrupt(CorruptKind::OutOfRange, "range"))
            })
            .collect();
        Box::pin(std::future::ready(out))
    }
}

struct Silent;

impl Decoders for Silent {
    fn probe(&self, _: &Codec, _: &[Bytes]) -> Result<FrameInfo> {
        Err(corrupt(CorruptKind::Other, "a plan asked a decoder"))
    }
    fn decode(
        &self,
        _: &Codec,
        _: &[Bytes],
        _: &DecodeReq,
        _: &DecodeCx<'_>,
    ) -> Result<super::chunk::Chunk> {
        Err(corrupt(CorruptKind::Other, "a plan asked a decoder"))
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

struct Fill;

impl Decoders for Fill {
    fn probe(&self, _: &Codec, _: &[Bytes]) -> Result<FrameInfo> {
        Err(corrupt(CorruptKind::Other, "probe"))
    }
    fn decode(
        &self,
        _: &Codec,
        _: &[Bytes],
        req: &DecodeReq,
        cx: &DecodeCx<'_>,
    ) -> Result<super::chunk::Chunk> {
        let n = usize::try_from(u64::from(req.expect.w) * u64::from(req.expect.h) * 3).unwrap_or(0);
        Ok(super::chunk::Chunk::U8 {
            size: req.expect,
            layout: SampleLayout::RGB8,
            data: cx.bufs.pixels_from(&vec![1u8; n]),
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

struct Detach;

impl Spawn for Detach {
    fn spawn(&self, fut: BoxFut<'static, ()>) {
        thread::spawn(move || block_on(fut));
    }
    fn spawn_blocking(&self, fut: BoxFut<'static, ()>) {
        self.spawn(fut);
    }
}

struct Pix<'a> {
    data: &'a mut [u8],
}

impl Sink for Pix<'_> {
    fn layout(&self) -> super::exec::OutLayout {
        super::exec::OutLayout {
            format: PixelFormat::Rgb8,
            size: Size { w: 512, h: 512 },
            stride: 512 * 3,
        }
    }
    fn rows(&mut self, y: u32, n: u32) -> &mut [u8] {
        let start = usize::try_from(y).unwrap_or(0) * 512 * 3;
        let len = usize::try_from(n).unwrap_or(0) * 512 * 3;
        &mut self.data[start..start + len]
    }
}
