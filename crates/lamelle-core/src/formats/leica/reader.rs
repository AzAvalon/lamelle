//! The Leica SCN levels: each level places the tiles of its areas (the main images' directories)
//! where the areas sit, in collection order; nothing is painted between them.

use std::sync::Arc;

use smallvec::SmallVec;

use crate::{
    core::{
        error::{CorruptKind, corrupt},
        geom::{Point, Rect, Region, Size},
        plan::{Need, PlanError, Tables},
        source::{ChunkIndex, Loc, Placed},
    },
    formats::tiff::TiffImage,
};

/// A main image's directory within a level, `x`/`y` its top-left in level pixels.
pub(super) struct Area {
    pub(super) image: TiffImage,
    pub(super) x: i64,
    pub(super) y: i64,
}

impl Area {
    /// The area on its level.
    pub(super) fn region(&self) -> Region {
        Region {
            x: self.x,
            y: self.y,
            width: self.image.width,
            height: self.image.height,
        }
    }
}

/// Bits of a chunk number below the area number: the tile's index in its area's grid. An area
/// of 2^32 tiles or more is refused at open.
pub(super) const TILE_BITS: u32 = 32;

/// The chunk of tile `tile` of area `area`.
fn chunk(area: u16, tile: u64) -> u64 {
    u64::from(area) << TILE_BITS | tile
}

/// The items of a level: every tile of each area where the area places it, cut at the area's
/// edges, areas in collection order (a later area paints over an earlier one), each area's
/// tiles row by row. Areas are fewer than 2^16, tiles of one fewer than 2^32 (see [`TILE_BITS`]).
pub(super) fn items(areas: &[Area]) -> Vec<Placed> {
    let mut out = Vec::new();
    for (n, a) in areas.iter().enumerate() {
        // fewer than 2^16 areas (checked at open)
        let n = u16::try_from(n).unwrap_or(u16::MAX);
        let g = a.image.grid();
        let (tw, th) = (u64::from(g.tile.w), u64::from(g.tile.h));
        for row in 0..g.rows() {
            for col in 0..g.cols() {
                // inside the image: the start below its side (2^31), the rest of it a u32
                let (x0, y0) = (col.saturating_mul(tw), row.saturating_mul(th));
                let w = u32::try_from(tw.min(a.image.width.saturating_sub(x0))).unwrap_or(0);
                let h = u32::try_from(th.min(a.image.height.saturating_sub(y0))).unwrap_or(0);
                let (Ok(x0), Ok(y0)) = (i64::try_from(x0), i64::try_from(y0)) else {
                    continue;
                };
                if w == 0 || h == 0 {
                    continue;
                }
                out.push(Placed {
                    // the area's far corner fits an `i64` (checked at open)
                    dst: Rect::new(a.x.saturating_add(x0), a.y.saturating_add(y0), w, h),
                    src: Point::default(),
                    chunk: chunk(n, row.saturating_mul(g.cols()).saturating_add(col)),
                });
            }
        }
    }
    out
}

/// Where the tiles of a level's areas are: each area's own TIFF index, its codec the area's
/// number.
pub(super) struct AreaIndex {
    areas: Vec<Arc<dyn ChunkIndex>>,
    /// The shifts (1 to 3) every area's tiles divide by: a reduced read of a level is
    /// planned only when each area had a reduced grid.
    reducible: [bool; 4],
}

impl AreaIndex {
    /// `tiles`: each area's tile size.
    pub(super) fn new(areas: Vec<Arc<dyn ChunkIndex>>, tiles: &[Size]) -> AreaIndex {
        let mut reducible = [false; 4];
        for (shift, ok) in reducible.iter_mut().enumerate().skip(1) {
            let d = 1u32 << shift;
            *ok = !tiles.is_empty()
                && tiles
                    .iter()
                    .all(|t| t.w > 0 && t.h > 0 && t.w.is_multiple_of(d) && t.h.is_multiple_of(d));
        }
        AreaIndex { areas, reducible }
    }
}

impl ChunkIndex for AreaIndex {
    /// The reduced plans: each area at its origin rounded to the nearest reduced pixel, its
    /// tiles at their offsets divided (whole, the tile dividing by the scale), a tile cut at the
    /// area's edge rounded up. An item's place is its area's origin plus a multiple of the
    /// tile, so rounding the item's origin is rounding the area's.
    fn reduced_item(&self, item: &Placed, shift: u8) -> Option<Rect> {
        if !*self.reducible.get(usize::from(shift))? {
            return None;
        }
        let d = 1i64 << shift;
        let at = |v: i64| v.saturating_add(d / 2).div_euclid(d);
        let du = 1u32 << shift;
        Some(Rect::new(
            at(item.dst.x),
            at(item.dst.y),
            item.dst.w.div_ceil(du),
            item.dst.h.div_ceil(du),
        ))
    }

    fn locate_many(
        &self,
        chunks: &[u64],
        t: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> Result<(), PlanError> {
        let start = out.len();
        let mut wants = SmallVec::new();
        let mut run = Vec::new();
        let mut i = 0;
        // runs of chunks of one area, one call of that area's index each
        while let Some(&first) = chunks.get(i) {
            let area = first >> TILE_BITS;
            run.clear();
            while let Some(&c) = chunks.get(i).filter(|&&c| c >> TILE_BITS == area) {
                run.push(c & ((1 << TILE_BITS) - 1));
                i += 1;
            }
            let found = usize::try_from(area)
                .ok()
                .and_then(|a| self.areas.get(a))
                .zip(u16::try_from(area).ok());
            let Some((index, codec)) = found else {
                return Err(PlanError::Fail(corrupt(
                    CorruptKind::Inconsistent,
                    format!("SCN: a chunk of area {area} of {}", self.areas.len()),
                )));
            };
            let at = out.len();
            match index.locate_many(&run, t, out) {
                Ok(()) => {
                    for loc in out[at..].iter_mut().flatten() {
                        loc.codec = codec;
                    }
                }
                // every area's missing table bytes in one need
                Err(PlanError::Need(n)) => {
                    wants.extend(n.wants);
                    out.truncate(at);
                    out.resize_with(at + run.len(), || None);
                }
                Err(e) => return Err(e),
            }
        }
        if !wants.is_empty() {
            out.truncate(start);
            return Err(PlanError::Need(Need { wants }));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use lamelle_testkit::tiff::W;

    use super::*;
    use crate::{
        core::{geom::Size, io::MemBlob, source::BlobId, task::block_on},
        formats::tiff::{Tiff, testutil::two_tile_file},
    };

    /// A two-tile image (16 x 8, tiles of 8) placed twice.
    fn two_areas() -> Vec<Area> {
        let bytes = two_tile_file([5, 6, 7], vec![], vec![]);
        let blob = MemBlob::new(bytes);
        let limits = crate::core::limits::Limits::DEFAULT;
        let tiff = block_on(Tiff::open(&blob, &limits)).unwrap().unwrap();
        let image = block_on(TiffImage::new(&tiff, &blob, 0)).unwrap();
        vec![
            Area {
                image: image.clone(),
                x: 0,
                y: 0,
            },
            Area { image, x: 20, y: 4 },
        ]
    }

    /// Each area's tiles where the area sits, in collection order, each tile a chunk of its own.
    #[test]
    fn areas_are_placed_and_their_chunks_distinct() {
        let items = items(&two_areas());
        let got: Vec<(i64, i64, u32, u32, u64)> = items
            .iter()
            .map(|i| (i.dst.x, i.dst.y, i.dst.w, i.dst.h, i.chunk))
            .collect();
        assert_eq!(
            got,
            [
                (0, 0, 8, 8, 0),
                (8, 0, 8, 8, 1),
                (20, 4, 8, 8, 1 << 32),
                (28, 4, 8, 8, (1 << 32) + 1),
            ]
        );
        assert_eq!(chunk(u16::MAX, (1 << 32) - 1), (1 << 48) - 1);
    }

    /// Tiles cut at an area's edges: a 20 x 10 image of 8-pixel tiles.
    #[test]
    fn edge_tiles_are_cut_at_the_area() {
        let mut w = W::classic();
        let e = w.rgb_tiled(20, 10, 8, |x, y| [x as u8, y as u8, 0]);
        let d = w.ifd(&e);
        w.set_first(d);
        let blob = MemBlob::new(w.finish());
        let limits = crate::core::limits::Limits::DEFAULT;
        let tiff = block_on(Tiff::open(&blob, &limits)).unwrap().unwrap();
        let image = block_on(TiffImage::new(&tiff, &blob, 0)).unwrap();
        let items = items(&[Area { image, x: -3, y: 7 }]);
        let sizes: Vec<(i64, i64, u32, u32)> = items
            .iter()
            .map(|i| (i.dst.x, i.dst.y, i.dst.w, i.dst.h))
            .collect();
        assert_eq!(
            sizes,
            [
                (-3, 7, 8, 8),
                (5, 7, 8, 8),
                (13, 7, 4, 8),
                (-3, 15, 8, 2),
                (5, 15, 8, 2),
                (13, 15, 4, 2),
            ]
        );
    }

    /// An index answering from a list, or asking for bytes of its own, recording what it was
    /// asked.
    struct Fake {
        need: Option<std::ops::Range<u64>>,
        asked: Mutex<Vec<Vec<u64>>>,
    }

    impl ChunkIndex for Fake {
        fn locate_many(
            &self,
            chunks: &[u64],
            _: &Tables<'_>,
            out: &mut Vec<Option<Loc>>,
        ) -> Result<(), PlanError> {
            self.asked.lock().unwrap().push(chunks.to_vec());
            if let Some(r) = &self.need {
                // a partial answer, as an index may leave before it fails
                out.push(None);
                let mut wants = SmallVec::new();
                wants.push((BlobId(0), r.clone()));
                return Err(PlanError::Need(Need { wants }));
            }
            out.extend(chunks.iter().map(|&c| {
                (c % 2 == 0).then(|| {
                    let mut ranges = SmallVec::new();
                    ranges.push(c * 10..c * 10 + 5);
                    Loc {
                        blob: BlobId(0),
                        ranges,
                        codec: 0,
                        size: Size { w: 8, h: 8 },
                    }
                })
            }));
            Ok(())
        }
    }

    fn fake(need: Option<std::ops::Range<u64>>) -> Arc<Fake> {
        Arc::new(Fake {
            need,
            asked: Mutex::new(Vec::new()),
        })
    }

    fn locate(index: &AreaIndex, chunks: &[u64]) -> Result<Vec<Option<Loc>>, PlanError> {
        let cache = crate::core::plan::MetaCache::new(1 << 20);
        let limits = crate::core::limits::Limits::DEFAULT;
        let blobs: Vec<Arc<dyn crate::core::io::Blob>> = vec![Arc::new(MemBlob::new(vec![0; 64]))];
        let t = Tables::new(&blobs, &cache, crate::core::chunk::SlideId(1), &limits);
        let mut out = vec![None];
        index.locate_many(chunks, &t, &mut out).map(|()| out)
    }

    /// One call of an area's index per run of its chunks, the codec of each location the area's
    /// number; the needs of several areas in one.
    #[test]
    fn each_area_locates_its_runs() {
        let (a, b) = (fake(None), fake(None));
        let index = AreaIndex::new(vec![a.clone(), b.clone()], &[]);
        let out = locate(&index, &[2, 3, 1 << 32 | 4, 6]).unwrap();
        let got: Vec<Option<(u16, u64)>> = out
            .iter()
            .map(|l| l.as_ref().map(|l| (l.codec, l.ranges[0].start)))
            .collect();
        assert_eq!(
            got,
            [None, Some((0, 20)), None, Some((1, 40)), Some((0, 60))]
        );
        assert_eq!(*a.asked.lock().unwrap(), [vec![2, 3], vec![6]]);
        assert_eq!(*b.asked.lock().unwrap(), [vec![4]]);

        let (a, b) = (fake(Some(0..8)), fake(Some(16..24)));
        let index = AreaIndex::new(vec![a, b], &[]);
        match locate(&index, &[1, 1 << 32]) {
            Err(PlanError::Need(n)) => {
                assert_eq!(n.wants.to_vec(), [(BlobId(0), 0..8), (BlobId(0), 16..24)]);
            }
            _ => panic!("no need"),
        }
        // a chunk of no area
        let index = AreaIndex::new(vec![fake(None)], &[]);
        assert!(matches!(
            locate(&index, &[1 << 32]),
            Err(PlanError::Fail(_))
        ));
    }

    /// The reduced plans: an area at its origin rounded to the nearest reduced pixel, each
    /// tile at its offset divided, the tile cut at the edge rounded up; no reduced read when
    /// one area's tiles do not divide by the scale.
    #[test]
    fn items_reduce_with_the_reference_rounding() {
        let item = |x, y, w, h| Placed {
            dst: Rect::new(x, y, w, h),
            src: Point::default(),
            chunk: 0,
        };
        let sixty_four = Size { w: 64, h: 64 };
        let index = AreaIndex::new(vec![fake(None)], &[sixty_four]);
        // area at (21, 6): 21 / 4 = 5.25 rounds to 5, 6 / 4 = 1.5 rounds up to 2
        assert_eq!(
            index.reduced_item(&item(21, 6, 64, 64), 2),
            Some(Rect::new(5, 2, 16, 16))
        );
        // its second tile, 64 further: 16 further at 1/4; cut at 50 px: 13 at 1/4
        assert_eq!(
            index.reduced_item(&item(85, 6, 50, 64), 2),
            Some(Rect::new(21, 2, 13, 16))
        );
        // negative origins round toward the nearest too
        assert_eq!(
            index.reduced_item(&item(-3, -2, 8, 8), 1),
            Some(Rect::new(-1, -1, 4, 4))
        );
        assert_eq!(index.reduced_item(&item(0, 0, 8, 8), 0), None);
        assert_eq!(index.reduced_item(&item(0, 0, 8, 8), 4), None);
        // an area of 20 px tiles: 1/2 and 1/4 divide them, 1/8 does not, for every item
        let index = AreaIndex::new(
            vec![fake(None), fake(None)],
            &[sixty_four, Size { w: 20, h: 20 }],
        );
        assert!(index.reduced_item(&item(0, 0, 8, 8), 2).is_some());
        assert!(index.reduced_item(&item(0, 0, 8, 8), 3).is_none());
    }
}
