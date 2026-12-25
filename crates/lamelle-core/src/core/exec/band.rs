//! The bands of a large read: which of its steps are made, painted and dropped together.

use std::{
    collections::{BTreeMap, HashMap},
    ops::Range,
};

use super::{
    level::{LevelView, stored_grid},
    read::{Planned, ReadJob, limits},
};
use crate::core::{
    cursor::{saturating_usize, wide},
    io::MaybeSend,
    owner::Core,
    pixel::SampleLayout,
    plan::{Plan, StepKind, Tables},
    source::{CacheClass, ChunkIndex, Layout, LevelSource},
};

pub(super) fn split_bands(
    view: &LevelView<'_>,
    plan: &Plan,
    reduce: u8,
    budget: u64,
    layout: SampleLayout,
) -> Vec<Vec<u32>> {
    let all = vec![
        (0..plan.steps.len())
            .filter_map(|i| u32::try_from(i).ok())
            .collect(),
    ];
    if plan.ordered || plan.steps.is_empty() {
        return all;
    }
    let Some(grid) = stored_grid(view, reduce) else {
        return all;
    };
    let cols = grid.cols().max(1);
    let bpp = wide(layout.bytes_per_pixel());
    // a read whose chunks fit one band is that band, without sorting its rows
    let total = plan.steps.iter().fold(0u64, |sum, step| match step.what {
        StepKind::Stored { chunk } => sum.saturating_add(
            grid.stored_size(chunk)
                .map_or(0, |s| s.pixels().saturating_mul(bpp)),
        ),
        StepKind::Derived { .. } => sum,
    });
    if total <= budget {
        return all;
    }
    // Keyed by the chunk row: a read far down a grid whose size comes from the file allocates
    // per row it touches, not per row above it.
    let mut by_row: BTreeMap<u64, (Vec<u32>, u64)> = BTreeMap::new();
    for (i, step) in plan.steps.iter().enumerate() {
        let Ok(step_i) = u32::try_from(i) else {
            return all;
        };
        let StepKind::Stored { chunk } = step.what else {
            return all;
        };
        let bytes = grid
            .stored_size(chunk)
            .map(|s| s.pixels().saturating_mul(bpp))
            .unwrap_or(0);
        let (steps, total) = by_row.entry(chunk / cols).or_default();
        steps.push(step_i);
        *total = total.saturating_add(bytes);
    }
    let rows: Vec<Vec<u32>> = by_row.values().map(|(steps, _)| steps.clone()).collect();
    let per = by_row.values().map(|(_, b)| *b).max().unwrap_or(0);
    super::band_rows(wide(rows.len()), per, budget)
        .into_iter()
        .map(|span| {
            let mut steps = Vec::new();
            for row in span {
                if let Some(of) = rows.get(saturating_usize(row)) {
                    steps.extend_from_slice(of);
                }
            }
            steps
        })
        .filter(|s| !s.is_empty())
        .collect()
}

/// Starts the fetch of the bytes the bands after the first will ask for. It ends when what is
/// returned is dropped.
pub(super) fn fetch_rest(
    core: &Core,
    job: &ReadJob<'_>,
    src: &LevelSource,
    planned: &Planned,
) -> Vec<Box<dyn MaybeSend>> {
    let index: &dyn ChunkIndex = match &src.layout {
        Layout::Grid { index, .. } | Layout::Placed { index, .. } => index.as_ref(),
        Layout::Derived(_) => return Vec::new(),
    };
    // Only chunks the cache does not hold: a warm read locates nothing.
    let cache = core.cache(CacheClass::Chunks);
    let mut chunks = Vec::new();
    for band in planned.bands.iter().skip(1) {
        for &step in band {
            if let Some(step) = planned.plan.steps.get(saturating_usize(u64::from(step)))
                && let StepKind::Stored { chunk } = step.what
                && (!job.cache || cache.get(&step.key).is_none())
            {
                chunks.push(chunk);
            }
        }
    }
    if chunks.is_empty() {
        return Vec::new();
    }
    let tables = Tables::new(
        &job.slide.desc.blobs,
        core.meta(),
        job.slide.id,
        limits(core, job.slide),
    );
    let mut located = Vec::new();
    if index.locate_many(&chunks, &tables, &mut located).is_err() {
        return Vec::new();
    }
    let mut by_blob: HashMap<u32, Vec<Range<u64>>> = HashMap::new();
    for loc in located.into_iter().flatten() {
        by_blob
            .entry(loc.blob.0)
            .or_default()
            .extend(loc.ranges.iter().cloned());
    }
    by_blob
        .into_iter()
        .filter_map(|(id, ranges)| {
            let blob = job.slide.desc.blobs.get(saturating_usize(u64::from(id)))?;
            blob.fetch_ahead(ranges)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use smallvec::SmallVec;

    use super::{LevelView, split_bands};
    use crate::core::{
        chunk::{ChunkKey, ChunkKind, SlideId},
        geom::{Extent, Grid, Point, Size},
        io::Access,
        pixel::SampleLayout,
        plan::{Plan, PlanError, Step, StepKind, Tables},
        source::{ChunkIndex, Layout, LevelSource, Loc, Missing},
        tuning::Tuning,
    };

    struct NoIndex;

    impl ChunkIndex for NoIndex {
        fn locate_many(
            &self,
            _: &[u64],
            _: &Tables<'_>,
            _: &mut Vec<Option<Loc>>,
        ) -> Result<(), PlanError> {
            Ok(())
        }
    }

    /// Bands of a read far down a grid whose size comes from the file allocate per row the read
    /// touches, not per row above it (the rows before were pushed one by one up to row 2^40).
    #[test]
    fn bands_of_a_read_far_down_a_huge_grid() {
        let grid = Grid {
            extent: Extent { w: 1, h: 1 << 50 },
            tile: Size { w: 1, h: 1 },
            origin: Point::default(),
            clipped_edge: true,
        };
        let src = LevelSource {
            extent: grid.extent,
            downsample: 1.0,
            tile_hint: grid.tile,
            layout: Layout::Grid {
                grid,
                index: Arc::new(NoIndex),
            },
            codecs: SmallVec::new(),
            missing: Missing::Background,
            access: Access::Tiles,
            regions: None,
        };
        let step = |chunk: u64| Step {
            key: ChunkKey {
                slide: SlideId(1),
                image: 0,
                level: 0,
                kind: ChunkKind::Pixels { reduce: 0 },
                index: chunk,
            },
            what: StepKind::Stored { chunk },
        };
        let row = 1u64 << 40;
        let plan = Plan {
            steps: vec![step(row), step(row + 1), step(row + 2)],
            paints: Vec::new(),
            ordered: false,
        };
        let bands = split_bands(&LevelView::Stored(&src), &plan, 0, 6, SampleLayout::RGB8);
        assert_eq!(bands, vec![vec![0, 1], vec![2]]);
    }

    /// A read over the two strips of a 6,000 x 4,000 RGB image stored in strips of 2,048
    /// rows (36.9 MB decoded each, the bench's tiff-strip-deflate) is one band at the default
    /// `band_bytes`, so its two strips can decode at once. At 64 MiB each strip was a band of
    /// its own and the read decoded them one after the other (0.56 of the
    /// tiles/s of a fan-out, 8 threads).
    #[test]
    fn two_wide_strips_are_one_band_at_the_default_budget() {
        let grid = Grid {
            extent: Extent { w: 6000, h: 4000 },
            tile: Size { w: 6000, h: 2048 },
            origin: Point::default(),
            clipped_edge: true,
        };
        let src = LevelSource {
            extent: grid.extent,
            downsample: 1.0,
            tile_hint: grid.tile,
            layout: Layout::Grid {
                grid,
                index: Arc::new(NoIndex),
            },
            codecs: SmallVec::new(),
            missing: Missing::Background,
            access: Access::Tiles,
            regions: None,
        };
        let step = |chunk: u64| Step {
            key: ChunkKey {
                slide: SlideId(1),
                image: 0,
                level: 0,
                kind: ChunkKind::Pixels { reduce: 0 },
                index: chunk,
            },
            what: StepKind::Stored { chunk },
        };
        let plan = Plan {
            steps: vec![step(0), step(1)],
            paints: Vec::new(),
            ordered: false,
        };
        let band = Tuning::default().band_bytes;
        let bands = split_bands(&LevelView::Stored(&src), &plan, 0, band, SampleLayout::RGB8);
        assert_eq!(bands, vec![vec![0, 1]]);
        // at 64 MiB the same read was two bands
        let narrow = split_bands(
            &LevelView::Stored(&src),
            &plan,
            0,
            64 << 20,
            SampleLayout::RGB8,
        );
        assert_eq!(narrow, vec![vec![0], vec![1]]);
    }
}
