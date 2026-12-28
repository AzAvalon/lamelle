//! Which chunks a window of a level is made of, and where each paints. It does no I/O.

use crate::core::{
    chunk::{ChunkKey, ChunkKind, SlideId, pack_region},
    cursor::{saturating_usize, wide},
    error::{InvalidRequest, Limit, Result, exceeded},
    geom::{Extent, Grid, Point, Rect, Size},
    limits::Limits,
    source::{ChunkIndex, DerivedKey, ImageDesc, Layout, LevelSource, SlideDesc, Synthesize},
};
use std::collections::{BTreeMap, HashMap};

/// A copy of part of a decoded chunk into the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Paint {
    /// The step whose chunk is painted: an index in the plan's steps.
    pub step: u32,
    /// Where the pixels go, in the pixels of the level. Never empty.
    pub dst: Rect,
    /// The chunk pixel painted at the top-left corner of `dst`.
    pub src: Point,
}

/// Which chunks a rectangle touches, and where they paint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub steps: Vec<Step>,
    /// In paint order: later is on top.
    pub paints: Vec<Paint>,
    /// True when two paints overlap, so their order has to be respected.
    pub ordered: bool,
}

/// One chunk or piece the read produces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    pub key: ChunkKey,
    pub what: StepKind,
}

/// A stored chunk of the level, or a piece of its synthesizer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepKind {
    /// A chunk of the level's index.
    Stored { chunk: u64 },
    /// A piece of the level's [`Synthesize`].
    Derived { piece: Rect },
}

/// Which chunks `rect` touches and where they paint.
///
/// No table and no I/O: a blob is never asked. `rect` is in the pixels of the level divided by
/// 2^`reduce`. Fails with [`InvalidRequest`] when `reduce` is not one this level can decode.
///
/// # Errors
///
/// `image` or `level` is not on the slide, the level cannot be reduced by `reduce`, or the
/// rectangle touches more chunks than [`Limits::planned_tiles`].
pub fn plan(
    slide: &SlideDesc,
    id: SlideId,
    image: u16,
    level: u16,
    rect: Rect,
    reduce: u8,
    dec: &dyn crate::core::source::Decoders,
    limits: &Limits,
) -> Result<Plan> {
    let (_, src) = image_level(slide, image, level)?;
    if reduce > 0 && !can_reduce(slide, image, level, reduce, dec) {
        return Err(InvalidRequest::Reduce { shift: reduce }.into());
    }
    match &src.layout {
        Layout::Grid { grid, index } => {
            let grid = if reduce == 0 {
                *grid
            } else {
                reduced_grid(*grid, reduce).ok_or(InvalidRequest::Reduce { shift: reduce })?
            };
            index.check_read(&grid, rect)?;
            plan_grid(id, image, level, rect, reduce, &grid, limits)
        }
        Layout::Placed {
            items,
            spatial,
            index,
        } => {
            if reduce == 0 {
                plan_placed(id, image, level, rect, reduce, items, spatial, limits)
            } else {
                plan_placed_reduced(
                    id,
                    image,
                    level,
                    rect,
                    reduce,
                    items,
                    spatial,
                    index.as_ref(),
                    limits,
                )
            }
        }
        Layout::Derived(synth) => plan_derived(id, image, level, rect, synth.as_ref(), limits),
    }
}

/// Whether the index of a level takes a read of `rect`, in its pixels, as [`plan`] asks it: for
/// a caller that reads a window in several plans.
///
/// # Errors
///
/// `image` or `level` is not on the slide, or the index refuses the read.
#[cfg(feature = "deepzoom")]
pub fn check_read(slide: &SlideDesc, image: u16, level: u16, rect: Rect) -> Result<()> {
    match &image_level(slide, image, level)?.1.layout {
        Layout::Grid { grid, index } => index.check_read(grid, rect),
        Layout::Placed { .. } | Layout::Derived(_) => Ok(()),
    }
}

/// True when every stored chunk of the level decodes at 1/2^`shift` and the grid divides evenly.
/// `shift` 0 is the level itself.
#[must_use]
pub fn can_reduce(
    slide: &SlideDesc,
    image: u16,
    level: u16,
    shift: u8,
    dec: &dyn crate::core::source::Decoders,
) -> bool {
    if shift == 0 {
        return true;
    }
    let Ok((_, src)) = image_level(slide, image, level) else {
        return false;
    };
    let placed = match &src.layout {
        Layout::Grid { grid, .. } => reduced_grid(*grid, shift).is_some(),
        // a placed level reduces when its index places its items at that scale
        // (`ChunkIndex::reduced_item`; Leica's reduced plans). The hook answers
        // for the whole level, so its first item stands for all; `plan` still refuses a read
        // touching an item it does not place
        Layout::Placed { items, index, .. } => items
            .first()
            .is_none_or(|item| index.reduced_item(item, shift).is_some()),
        Layout::Derived(_) => false,
    };
    if !placed || src.codecs.is_empty() {
        return false;
    }
    src.codecs.iter().all(|codec| dec.can_reduce(codec, shift))
}

pub(super) fn image_level(
    slide: &SlideDesc,
    image: u16,
    level: u16,
) -> Result<(&ImageDesc, &LevelSource)> {
    let image_i = usize::from(image);
    let Some(img) = slide.images.get(image_i) else {
        return Err(InvalidRequest::Image {
            image: image_i,
            images: slide.images.len(),
        }
        .into());
    };
    let level_i = usize::from(level);
    let Some(src) = img.levels.get(level_i) else {
        return Err(InvalidRequest::Level {
            level: level_i,
            levels: img.levels.len(),
        }
        .into());
    };
    Ok((img, src))
}

/// The grid at 1/2^`shift`, with today's rounding: the level size rounds up, the tile divides
/// exactly. `None` when `shift` is not 1, 2 or 3, or the tile does not divide evenly.
pub(crate) fn reduced_grid(grid: Grid, shift: u8) -> Option<Grid> {
    if !(1..=3).contains(&shift) {
        return None;
    }
    let d = 1u32 << shift;
    if grid.tile.w == 0
        || grid.tile.h == 0
        || !grid.tile.w.is_multiple_of(d)
        || !grid.tile.h.is_multiple_of(d)
    {
        return None;
    }
    Some(Grid {
        extent: Extent {
            w: grid.extent.w.div_ceil(u64::from(d)),
            h: grid.extent.h.div_ceil(u64::from(d)),
        },
        tile: Size {
            w: grid.tile.w / d,
            h: grid.tile.h / d,
        },
        origin: Point {
            x: grid.origin.x.div_euclid(i64::from(d)),
            y: grid.origin.y.div_euclid(i64::from(d)),
        },
        clipped_edge: grid.clipped_edge,
    })
}

fn plan_grid(
    id: SlideId,
    image: u16,
    level: u16,
    rect: Rect,
    reduce: u8,
    grid: &Grid,
    limits: &Limits,
) -> Result<Plan> {
    let n = grid.count(rect);
    limits.within(Limit::PlannedTiles, n)?;
    let mut steps = Vec::with_capacity(saturating_usize(n));
    let mut paints = Vec::with_capacity(saturating_usize(n));
    for (index, paint) in grid.cover(rect) {
        let step = u32::try_from(steps.len()).unwrap_or(u32::MAX);
        steps.push(Step {
            key: chunk_key(id, image, level, ChunkKind::Pixels { reduce }, index),
            what: StepKind::Stored { chunk: index },
        });
        paints.push(Paint { step, ..paint });
    }
    Ok(Plan {
        steps,
        paints,
        ordered: false,
    })
}

/// Index entries a read of a placed level may look at, per tile it may plan
/// ([`Limits::planned_tiles`]), and [`LOOKED_LEAST`] at least: 4 M at the default, 32 MB of indices
/// held at most. A window meets an item once in each bucket of the item it covers: a read planning
/// few tiles may meet many more entries (6 a hit for a small window of the local CZIs, 30 for a
/// whole level), so a lowered `planned_tiles` lowers the cap only down to the floor. The local
/// slides of every placed format meet 65,355 entries at most, reading a whole level (bif0 level 0);
/// a window of 1,024 pixels 6,139 (a BIF level holding every level-0 tile in one bucket). Past the
/// cap the read fails with `LimitExceeded` on `planned_tiles`, its value the entries met and its
/// maximum the cap, in entries (a small read beside 2.9 M items piled in one bucket looked at all
/// of them, 13.8 ms; under `planned_tiles` 4 the cap refused small reads that fit).
const LOOKED_PER_TILE: u64 = 4;

/// The least cap on the index entries of a read, whatever `planned_tiles`: 2^20 entries, 8 MB.
const LOOKED_LEAST: u64 = 1 << 20;

/// The items of `spatial` meeting `rect`, within what a read may look at.
fn placed_hits(
    spatial: &crate::core::source::SpatialIndex,
    rect: Rect,
    limits: &Limits,
) -> Result<Vec<usize>> {
    let most = limits
        .planned_tiles
        .saturating_mul(LOOKED_PER_TILE)
        .max(LOOKED_LEAST);
    let hits = spatial
        .query(rect, most)
        .map_err(|met| exceeded(Limit::PlannedTiles, met, most))?;
    Ok(hits.collect())
}

fn plan_placed(
    id: SlideId,
    image: u16,
    level: u16,
    rect: Rect,
    reduce: u8,
    items: &[crate::core::source::Placed],
    spatial: &crate::core::source::SpatialIndex,
    limits: &Limits,
) -> Result<Plan> {
    let hits = placed_hits(spatial, rect, limits)?;
    limits.within(Limit::PlannedTiles, wide(hits.len()))?;
    let mut steps = Vec::new();
    let mut paints = Vec::with_capacity(hits.len());
    let mut step_of: HashMap<u64, u32> = HashMap::new();
    for i in hits {
        let Some(item) = items.get(i) else {
            continue;
        };
        // a read names a few chunks (MIRAX: ~5 for ~68 items): a look along them costs less
        // than hashing every item's chunk; the map takes over past `FEW_STEPS`
        let step = if steps.len() <= FEW_STEPS {
            step_among(&steps, item.chunk)
        } else {
            step_of.get(&item.chunk).copied()
        };
        let step = if let Some(step) = step {
            step
        } else {
            let step = u32::try_from(steps.len()).unwrap_or(u32::MAX);
            steps.push(Step {
                key: chunk_key(id, image, level, ChunkKind::Pixels { reduce }, item.chunk),
                what: StepKind::Stored { chunk: item.chunk },
            });
            if steps.len() == FEW_STEPS + 1 {
                // the map starts with every step so far
                for (j, s) in (0u32..).zip(&steps) {
                    if let StepKind::Stored { chunk } = s.what {
                        step_of.insert(chunk, j);
                    }
                }
            } else if steps.len() > FEW_STEPS {
                step_of.insert(item.chunk, step);
            }
            step
        };
        paints.push(Paint {
            step,
            dst: item.dst,
            src: item.src,
        });
    }
    let ordered = any_overlap(paints.iter().map(|p| p.dst));
    Ok(Plan {
        steps,
        paints,
        ordered,
    })
}

/// Steps [`plan_placed`] looks along before it hashes.
const FEW_STEPS: usize = 16;

/// The index of the step of stored chunk `chunk`, looked for along `steps`.
fn step_among(steps: &[Step], chunk: u64) -> Option<u32> {
    let i = steps
        .iter()
        .position(|s| matches!(s.what, StepKind::Stored { chunk: c } if c == chunk))?;
    u32::try_from(i).ok()
}

/// [`plan_placed`] for a read at 1/2^`reduce`: each item where its index places it at that
/// scale ([`ChunkIndex::reduced_item`]), its source offset divided as its pixels are. Items are
/// found around the window at full resolution, with a margin of one reduced pixel for the
/// index's rounding, and kept when their reduced place meets the window, in paint order.
#[allow(clippy::too_many_arguments)]
fn plan_placed_reduced(
    id: SlideId,
    image: u16,
    level: u16,
    rect: Rect,
    reduce: u8,
    items: &[crate::core::source::Placed],
    spatial: &crate::core::source::SpatialIndex,
    index: &dyn ChunkIndex,
    limits: &Limits,
) -> Result<Plan> {
    // `can_reduce` keeps shifts within 3; past it nothing decodes, so nothing is planned
    if reduce > 3 {
        return Err(InvalidRequest::Reduce { shift: reduce }.into());
    }
    let d = 1i64 << reduce;
    let du = 1u32 << reduce;
    let full = Rect {
        x: rect.x.saturating_mul(d).saturating_sub(d),
        y: rect.y.saturating_mul(d).saturating_sub(d),
        w: rect.w.saturating_add(2).saturating_mul(du),
        h: rect.h.saturating_add(2).saturating_mul(du),
    };
    let hits = placed_hits(spatial, full, limits)?;
    limits.within(Limit::PlannedTiles, wide(hits.len()))?;
    let mut steps = Vec::new();
    let mut paints = Vec::with_capacity(hits.len());
    let mut step_of: HashMap<u64, u32> = HashMap::new();
    for i in hits {
        let Some(item) = items.get(i) else {
            continue;
        };
        let Some(dst) = index.reduced_item(item, reduce) else {
            return Err(InvalidRequest::Reduce { shift: reduce }.into());
        };
        if dst.intersect(&rect).is_none() {
            continue;
        }
        let step = if let Some(step) = step_of.get(&item.chunk).copied() {
            step
        } else {
            let step = u32::try_from(steps.len()).unwrap_or(u32::MAX);
            steps.push(Step {
                key: chunk_key(id, image, level, ChunkKind::Pixels { reduce }, item.chunk),
                what: StepKind::Stored { chunk: item.chunk },
            });
            step_of.insert(item.chunk, step);
            step
        };
        paints.push(Paint {
            step,
            dst,
            src: Point {
                x: item.src.x.div_euclid(d),
                y: item.src.y.div_euclid(d),
            },
        });
    }
    let ordered = any_overlap(paints.iter().map(|p| p.dst));
    Ok(Plan {
        steps,
        paints,
        ordered,
    })
}

/// True when two of `rects` intersect. A sweep along x: each rectangle is compared with those
/// still open at its left edge, not with every earlier one, so 10,000 tiles side by side cost
/// about a column each instead of all pairs.
fn any_overlap(rects: impl Iterator<Item = Rect>) -> bool {
    let mut by_x: Vec<Rect> = rects.filter(|r| !r.is_empty()).collect();
    // Neighbours in the given order usually are neighbours on the level (MIRAX camera images in
    // a row overlap): checked first, most overlapping reads stop here without the sort.
    if by_x.windows(2).any(|p| p[0].intersect(&p[1]).is_some()) {
        return true;
    }
    by_x.sort_unstable_by_key(|r| r.x);
    // The rectangles still open at the left edge of the next one all cover that column. Two of
    // them whose rows met would overlap, and the sweep would have stopped: so their row ranges
    // are disjoint, and the open set is a map from first row to (row end, column end). The
    // next rectangle meets one of them exactly when the open range starting last before its
    // row end reaches into its rows. O(n log n) whatever the layout (a column, full rows).
    let mut open: BTreeMap<i64, (i64, i64)> = BTreeMap::new();
    let mut closing: std::collections::BinaryHeap<std::cmp::Reverse<(i64, i64)>> =
        std::collections::BinaryHeap::new();
    for r in by_x {
        while let Some(&std::cmp::Reverse((x_end, y))) = closing.peek() {
            if x_end > r.x {
                break;
            }
            closing.pop();
            if open.get(&y).is_some_and(|&(_, e)| e == x_end) {
                open.remove(&y);
            }
        }
        if let Some((_, &(y_end, _))) = open.range(..r.y_end()).next_back()
            && y_end > r.y
        {
            return true;
        }
        open.insert(r.y, (r.y_end(), r.x_end()));
        closing.push(std::cmp::Reverse((r.x_end(), r.y)));
    }
    false
}

/// Plans a derived level, including one added after open.
pub fn plan_derived(
    id: SlideId,
    image: u16,
    level: u16,
    rect: Rect,
    synth: &dyn Synthesize,
    limits: &Limits,
) -> Result<Plan> {
    let mut pieces = Vec::new();
    synth.pieces(rect, &mut pieces);
    limits.within(Limit::PlannedTiles, wide(pieces.len()))?;
    let mut steps = Vec::with_capacity(pieces.len());
    let mut paints = Vec::with_capacity(pieces.len());
    let ordered = any_overlap(pieces.iter().copied());
    let variant = synth.variant();
    for piece in pieces {
        let key = match synth.key(piece) {
            DerivedKey::Chunk(index) => {
                chunk_key(id, image, level, ChunkKind::Derived { variant }, index)
            }
            DerivedKey::Region => chunk_key(
                id,
                image,
                level,
                ChunkKind::Region { variant },
                pack_region(piece).unwrap_or(u64::MAX),
            ),
            DerivedKey::Uncached => {
                chunk_key(id, image, level, ChunkKind::Region { variant }, u64::MAX)
            }
        };
        let step = u32::try_from(steps.len()).unwrap_or(u32::MAX);
        steps.push(Step {
            key,
            what: StepKind::Derived { piece },
        });
        paints.push(Paint {
            step,
            dst: piece,
            src: Point::default(),
        });
    }
    Ok(Plan {
        steps,
        paints,
        ordered,
    })
}

fn chunk_key(slide: SlideId, image: u16, level: u16, kind: ChunkKind, index: u64) -> ChunkKey {
    ChunkKey {
        slide,
        image,
        level,
        kind,
        index,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            fixtures::{FixedIndex, NoReduce, limit_of, slide},
            tables::{PlanError, Tables},
        },
        *,
    };
    use crate::core::{error::Error, source::Loc, test_rng::Rng};
    use std::sync::Arc;

    /// `plan` never fetches: the blob panics if it is asked (invariant I2).
    #[test]
    fn plan_does_no_io() {
        let slide = slide();
        let dec = NoReduce;
        let mut rng = Rng::new(3);
        for _ in 0..30 {
            let rect = Rect {
                x: rng.range_i64(-20, 200),
                y: rng.range_i64(-20, 200),
                w: rng.below(80) as u32,
                h: rng.below(80) as u32,
            };
            let plan = plan(&slide, SlideId(1), 0, 0, rect, 0, &dec, &Limits::default()).unwrap();
            assert_eq!(plan.steps.len(), plan.paints.len());
            assert!(!plan.ordered);
        }
    }

    /// A level that does not divide by the shift is refused before any chunk is named.
    #[test]
    fn a_level_that_does_not_divide_is_not_reduced() {
        let mut slide = slide();
        let Layout::Grid { grid, .. } = &mut slide.images[0].levels[0].layout else {
            panic!("grid");
        };
        grid.tile = Size { w: 31, h: 64 };
        let dec = NoReduce;
        assert!(!can_reduce(&slide, 0, 0, 1, &dec));
        let err = plan(
            &slide,
            SlideId(1),
            0,
            0,
            Rect::new(0, 0, 10, 10),
            1,
            &dec,
            &Limits::default(),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            Error::InvalidRequest(InvalidRequest::Reduce { shift: 1 })
        ));
    }

    /// Reduced geometry uses the reference rounding: level size rounds up, the tile divides.
    #[test]
    fn reduced_grid_matches_the_reference_rounding() {
        let grid = Grid {
            extent: Extent { w: 100, h: 80 },
            tile: Size { w: 64, h: 64 },
            origin: Point::default(),
            clipped_edge: true,
        };
        let reduced = reduced_grid(grid, 1).unwrap();
        assert_eq!(reduced.extent, Extent { w: 50, h: 40 });
        assert_eq!(reduced.tile, Size { w: 32, h: 32 });
        assert_eq!((reduced.cols(), reduced.rows()), (2, 2));
        let paints: Vec<_> = reduced.cover(Rect::new(30, 0, 10, 10)).collect();
        assert_eq!(paints.len(), 2);
        assert_eq!(paints[0].0, 0);
        assert_eq!(
            paints[0].1.dst,
            Rect {
                x: 30,
                y: 0,
                w: 2,
                h: 10
            }
        );
        assert_eq!(paints[0].1.src, Point { x: 30, y: 0 });
        assert_eq!(paints[1].0, 1);
        assert_eq!(
            paints[1].1.dst,
            Rect {
                x: 32,
                y: 0,
                w: 8,
                h: 10
            }
        );
        assert_eq!(paints[1].1.src, Point { x: 0, y: 0 });
    }

    /// The sweep finds an overlap exactly when some pair of rectangles meets.
    #[test]
    fn overlap_sweep_matches_every_pair() {
        let mut rng = Rng::new(5);
        for _ in 0..300 {
            let n = rng.below(12) as usize;
            let rects: Vec<Rect> = (0..n)
                .map(|_| Rect {
                    x: rng.range_i64(-40, 40),
                    y: rng.range_i64(-40, 40),
                    w: rng.below(20) as u32,
                    h: rng.below(20) as u32,
                })
                .collect();
            let pairs = rects.iter().enumerate().any(|(i, a)| {
                rects[i + 1..]
                    .iter()
                    .any(|b| a.intersect(b).is_some() && !a.is_empty() && !b.is_empty())
            });
            assert_eq!(any_overlap(rects.iter().copied()), pairs, "{rects:?}");
        }
    }

    /// A plan names at most `planned_tiles` chunks: one more is refused before a step is made.
    #[test]
    fn plan_checks_planned_tiles() {
        let slide = slide();
        let limits = Limits {
            planned_tiles: 4,
            ..Limits::default()
        };
        let at = |rect| plan(&slide, SlideId(1), 0, 0, rect, 0, &NoReduce, &limits);
        assert_eq!(at(Rect::new(0, 0, 128, 128)).unwrap().steps.len(), 4);
        // 3 x 2 chunks
        let err = at(Rect::new(0, 0, 129, 128)).unwrap_err();
        assert_eq!(limit_of(&err), Some(Limit::PlannedTiles), "{err}");
    }

    /// A placed plan is `ordered` exactly when two of the paints it selected overlap; items
    /// that overlap outside the window do not count.
    #[test]
    fn placed_plans_are_ordered_when_paints_overlap() {
        let items: Arc<[crate::core::source::Placed]> = Arc::from(
            [
                (Rect::new(0, 0, 8, 8), 0),
                (Rect::new(8, 0, 8, 8), 1),
                (Rect::new(4, 4, 8, 8), 2),
                (Rect::new(40, 0, 8, 8), 3),
                (Rect::new(44, 0, 8, 8), 4),
            ]
            .map(|(dst, chunk)| crate::core::source::Placed {
                dst,
                src: Point::default(),
                chunk,
            }),
        );
        let mut slide = slide();
        slide.images[0].levels[0].layout = Layout::Placed {
            spatial: crate::core::source::SpatialIndex::new(Arc::clone(&items)),
            items,
            index: Arc::new(FixedIndex),
        };
        let ordered = |rect| {
            let p = plan(
                &slide,
                SlideId(1),
                0,
                0,
                rect,
                0,
                &NoReduce,
                &Limits::default(),
            )
            .unwrap();
            (p.paints.len(), p.ordered)
        };
        assert_eq!(ordered(Rect::new(0, 0, 16, 4)), (2, false), "side by side");
        assert_eq!(
            ordered(Rect::new(0, 0, 16, 16)),
            (3, true),
            "item 2 over 0 and 1"
        );
        assert_eq!(ordered(Rect::new(40, 0, 4, 8)), (1, false), "one item");
        assert_eq!(ordered(Rect::new(40, 0, 16, 8)), (2, true), "items 3 and 4");
    }

    /// Every chunk is one step, however its items interleave with other chunks', below and past
    /// the steps looked up along the list (`FEW_STEPS`) before the map takes over.
    #[rstest::rstest]
    #[case::few(FEW_STEPS - 1)]
    #[case::at_the_switch(FEW_STEPS + 1)]
    #[case::many(5 * FEW_STEPS)]
    fn placed_items_of_one_chunk_share_its_step(#[case] chunks: usize) {
        // three items a chunk, in rounds: chunk 0, 1, ..., n-1, then 0, 1, ... again
        let n = u64::try_from(chunks).unwrap();
        let items: Arc<[crate::core::source::Placed]> = (0..3 * n)
            .map(|i| crate::core::source::Placed {
                dst: Rect::new(i64::try_from(i).unwrap() * 4, 0, 4, 4),
                src: Point::default(),
                chunk: (i % n) * 7 + 3,
            })
            .collect();
        let mut slide = slide();
        slide.images[0].levels[0].layout = Layout::Placed {
            spatial: crate::core::source::SpatialIndex::new(Arc::clone(&items)),
            items: Arc::clone(&items),
            index: Arc::new(FixedIndex),
        };
        let w = u32::try_from(12 * n).unwrap();
        let p = plan(
            &slide,
            SlideId(1),
            0,
            0,
            Rect::new(0, 0, w, 4),
            0,
            &NoReduce,
            &Limits::default(),
        )
        .unwrap();
        assert_eq!(p.steps.len(), chunks);
        assert_eq!(p.paints.len(), 3 * chunks);
        for paint in &p.paints {
            let step = &p.steps[usize::try_from(paint.step).unwrap()];
            let want = items
                .iter()
                .find(|it| it.dst == paint.dst)
                .map(|it| it.chunk)
                .unwrap();
            assert!(
                matches!(step.what, StepKind::Stored { chunk } if chunk == want),
                "paint at {:?} has step {:?}, chunk {want}",
                paint.dst,
                step.what
            );
        }
        let mut seen: Vec<u64> = p
            .steps
            .iter()
            .filter_map(|s| match s.what {
                StepKind::Stored { chunk } => Some(chunk),
                StepKind::Derived { .. } => None,
            })
            .collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), chunks, "no chunk has two steps");
    }

    /// An index placing items at a reduced scale as Leica does: each item's
    /// origin rounded to the nearest reduced pixel, its size rounded up.
    struct Rounding;

    impl ChunkIndex for Rounding {
        fn locate_many(
            &self,
            chunks: &[u64],
            t: &Tables<'_>,
            out: &mut Vec<Option<Loc>>,
        ) -> std::result::Result<(), PlanError> {
            FixedIndex.locate_many(chunks, t, out)
        }

        fn reduced_item(&self, item: &crate::core::source::Placed, shift: u8) -> Option<Rect> {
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
    }

    /// A placed level takes a reduced read only when its index places items at that scale
    /// (`ChunkIndex::reduced_item`, Leica's reduced plans); the plan then paints each
    /// item where the index says, keys its chunks reduced, and leaves out the items the window
    /// misses at that scale. An index without the hook refuses: placed
    /// levels take no reduced read.
    #[test]
    fn placed_levels_reduce_through_their_index() {
        let items: Arc<[crate::core::source::Placed]> = Arc::from(
            [
                (Rect::new(0, 0, 64, 64), 0),
                (Rect::new(67, 3, 64, 50), 1),
                (Rect::new(200, 200, 30, 30), 2),
            ]
            .map(|(dst, chunk)| crate::core::source::Placed {
                dst,
                src: Point::default(),
                chunk,
            }),
        );
        let mut slide = slide();
        let placed = |index: Arc<dyn ChunkIndex>| Layout::Placed {
            spatial: crate::core::source::SpatialIndex::new(Arc::clone(&items)),
            items: Arc::clone(&items),
            index,
        };
        slide.images[0].levels[0].layout = placed(Arc::new(FixedIndex));
        assert!(!can_reduce(&slide, 0, 0, 1, &NoReduce));
        let refused = plan(
            &slide,
            SlideId(1),
            0,
            0,
            Rect::new(0, 0, 8, 8),
            1,
            &NoReduce,
            &Limits::default(),
        );
        assert!(matches!(
            refused,
            Err(Error::InvalidRequest(InvalidRequest::Reduce { shift: 1 }))
        ));
        slide.images[0].levels[0].layout = placed(Arc::new(Rounding));
        assert!(can_reduce(&slide, 0, 0, 2, &NoReduce));
        let p = plan(
            &slide,
            SlideId(1),
            0,
            0,
            Rect::new(0, 0, 40, 40),
            2,
            &NoReduce,
            &Limits::default(),
        )
        .unwrap();
        let paints: Vec<(i64, i64, u32, u32, u64)> = p
            .paints
            .iter()
            .map(|q| {
                let chunk = match p.steps[q.step as usize].what {
                    StepKind::Stored { chunk } => chunk,
                    StepKind::Derived { .. } => u64::MAX,
                };
                (q.dst.x, q.dst.y, q.dst.w, q.dst.h, chunk)
            })
            .collect();
        // 67 / 4 = 16.75 rounds to 17, 3 / 4 to 1; item 2 at 50 is outside the window
        assert_eq!(paints, [(0, 0, 16, 16, 0), (17, 1, 16, 13, 1)]);
        assert!(
            p.steps
                .iter()
                .all(|s| s.key.kind == ChunkKind::Pixels { reduce: 2 })
        );
    }

    /// Reduced placed plans divide an item's source offset by the scale, find an item whose
    /// rounded place reaches into the window though its full-resolution place does not, refuse
    /// a read touching an item the index does not place, and refuse a shift past 3.
    #[test]
    fn placed_reduced_plans_keep_sources_and_margins() {
        let placed =
            |dst: Rect, src: Point, chunk: u64| crate::core::source::Placed { dst, src, chunk };
        let items: Arc<[crate::core::source::Placed]> = Arc::from([
            // source offset 8, 4: 2, 1 at 1/4
            placed(Rect::new(40, 40, 16, 16), Point { x: 8, y: 4 }, 0),
            // 38..39 at full resolution, before the window's 40; (38 + 2) / 4 = 10 at 1/4
            placed(Rect::new(38, 44, 1, 4), Point::default(), 1),
            // far away: no reduced place
            placed(Rect::new(200, 200, 8, 8), Point::default(), 2),
        ]);
        struct Partial;
        impl ChunkIndex for Partial {
            fn locate_many(
                &self,
                chunks: &[u64],
                t: &Tables<'_>,
                out: &mut Vec<Option<Loc>>,
            ) -> std::result::Result<(), PlanError> {
                FixedIndex.locate_many(chunks, t, out)
            }
            fn reduced_item(&self, item: &crate::core::source::Placed, shift: u8) -> Option<Rect> {
                (item.chunk != 2).then(|| Rounding.reduced_item(item, shift))?
            }
        }
        let mut slide = slide();
        slide.images[0].levels[0].layout = Layout::Placed {
            spatial: crate::core::source::SpatialIndex::new(Arc::clone(&items)),
            items: Arc::clone(&items),
            index: Arc::new(Partial),
        };
        let at = |rect: Rect, shift: u8| {
            plan(
                &slide,
                SlideId(1),
                0,
                0,
                rect,
                shift,
                &NoReduce,
                &Limits::default(),
            )
        };
        let p = at(Rect::new(10, 10, 8, 8), 2).unwrap();
        let paints: Vec<(i64, i64, u32, u32, i64, i64)> = p
            .paints
            .iter()
            .map(|q| (q.dst.x, q.dst.y, q.dst.w, q.dst.h, q.src.x, q.src.y))
            .collect();
        assert_eq!(
            paints,
            [(10, 10, 4, 4, 2, 1), (10, 11, 1, 1, 0, 0)],
            "the source divided, the item past the edge found"
        );
        // a read touching the item the index does not place is refused
        assert!(matches!(
            at(Rect::new(48, 48, 8, 8), 2),
            Err(Error::InvalidRequest(InvalidRequest::Reduce { shift: 2 }))
        ));
        // nothing decodes past 1/8: `plan` refuses through `can_reduce`, and the placed plan
        // refuses on its own when asked directly
        assert!(matches!(
            at(Rect::new(0, 0, 4, 4), 4),
            Err(Error::InvalidRequest(InvalidRequest::Reduce { shift: 4 }))
        ));
        let spatial = crate::core::source::SpatialIndex::new(Arc::clone(&items));
        assert!(matches!(
            plan_placed_reduced(
                SlideId(1),
                0,
                0,
                Rect::new(0, 0, 4, 4),
                4,
                &items,
                &spatial,
                &Partial,
                &Limits::default(),
            ),
            Err(Error::InvalidRequest(InvalidRequest::Reduce { shift: 4 }))
        ));
    }
}
