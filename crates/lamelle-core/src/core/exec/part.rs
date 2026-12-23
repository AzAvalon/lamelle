//! Which chunks a read decodes in part: only the rectangle it paints.

use std::collections::HashMap;

use super::{
    level::{cell_rect, level_src},
    read::{Planned, ReadJob},
};
use crate::core::{
    cursor::saturating_usize,
    geom::{Grid, Rect, Size},
    owner::Core,
    plan::StepKind,
    source::{Layout, RegionWorth},
    tuning::RegionDecode,
};

#[cfg(test)]
thread_local! {
    /// The calls of [`part_boxes`] on this thread.
    static PART_BOX_RUNS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The calls of [`part_boxes`] on this thread: a read in [`Mode::Caller`](super::Mode::Caller)
/// works them out on it.
#[cfg(test)]
pub(super) fn part_box_runs() -> u64 {
    PART_BOX_RUNS.get()
}

/// The steps of a read whose chunk it may decode in part: by step, the box of the step's
/// paints in its chunk's pixels at the read's resolution.
pub(super) struct PartBoxes(pub(super) Vec<Option<Rect>>);

impl PartBoxes {
    pub(super) fn get(&self, step: u32) -> Option<Rect> {
        *self.0.get(saturating_usize(u64::from(step)))?
    }
}

/// What a part decode of a chunk of the read's level is worth ([`RegionWorth`]), when the level
/// can take parts at all: region decode on, a codec of the level that decodes regions, a grid
/// or a placed level read at full resolution, and under [`RegionDecode::Large`] chunks at least
/// as large as the worth asks. Otherwise `None`: every chunk is decoded whole. A few lookups.
pub(super) fn part_worth(
    core: &Core,
    job: &ReadJob<'_>,
    grid: Option<Grid>,
) -> Option<RegionWorth> {
    let mode = core.tuning().region_decode;
    if mode == RegionDecode::Off {
        return None;
    }
    let src = level_src(job, job.level)?;
    // a chunk of a codec that decodes no region is decoded whole when its location names it
    // (`decode`)
    let worth = src
        .codecs
        .iter()
        .filter(|codec| core.decoders().decodes_regions(codec))
        .map(|codec| core.decoders().region_worth(codec))
        .min_by_key(|w| w.min_pixels)?;
    let largest = match &src.layout {
        Layout::Grid { .. } => grid?.tile,
        Layout::Placed { .. } if job.reduce == 0 => src.tile_hint,
        _ => return None,
    };
    // a level whose chunks are all smaller than a large one (JPEG 2000 slides' tiles): no step
    // looked at
    if mode == RegionDecode::Large && largest.pixels() < worth.min_pixels {
        return None;
    }
    Some(worth)
}

/// The stored steps of `steps` whose chunk the read decodes in part ([`RegionDecode`]), on a
/// level that can take parts ([`part_worth`], which gives `worth`): a chunk of which the read
/// paints a part, under [`RegionDecode::Large`] at most `1 / worth.share` of a chunk of at
/// least `worth.min_pixels`. A chunk's size is its grid cell, or on a placed level the part of
/// it its items show (at full resolution only). A chunk with a paint from before its corner is
/// decoded whole.
pub(super) fn part_boxes(
    core: &Core,
    job: &ReadJob<'_>,
    planned: &Planned,
    steps: &[u32],
    worth: RegionWorth,
) -> PartBoxes {
    #[cfg(test)]
    PART_BOX_RUNS.set(PART_BOX_RUNS.get() + 1);
    let none = PartBoxes(Vec::new());
    let (planned, grid) = (&planned.plan, planned.grid);
    let mode = core.tuning().region_decode;
    if mode == RegionDecode::Off || planned.paints.is_empty() {
        return none;
    }
    let Some(src) = level_src(job, job.level) else {
        return none;
    };
    // the size of each chunk the read paints from a placed level, as its items show it
    let shown: Option<HashMap<u64, Size>> = match &src.layout {
        Layout::Grid { .. } if grid.is_some() => None,
        Layout::Placed { items, spatial, .. } if job.reduce == 0 => {
            let Ok(hits) = spatial.query(job.rect, u64::MAX) else {
                return none;
            };
            let mut shown: HashMap<u64, Size> = HashMap::new();
            for item in hits.filter_map(|i| items.get(i)) {
                let (Ok(x), Ok(y)) = (u32::try_from(item.src.x), u32::try_from(item.src.y)) else {
                    continue;
                };
                let size = shown.entry(item.chunk).or_default();
                size.w = size.w.max(x.saturating_add(item.dst.w));
                size.h = size.h.max(y.saturating_add(item.dst.h));
            }
            Some(shown)
        }
        _ => return none,
    };
    // the box of the chunk pixels each step's paints put in the window: left, top, right,
    // bottom (a placed item's paint is its whole place, which the window cuts)
    let mut boxes: Vec<Option<[i64; 4]>> = vec![None; planned.steps.len()];
    // steps with a paint from before the chunk's corner (a placed item's negative source): the
    // whole decode paints nothing of it (`clip_to_chunk`), a part would paint chunk pixels, so
    // the chunk is decoded whole
    let mut negative = vec![false; planned.steps.len()];
    for p in &planned.paints {
        let i = saturating_usize(u64::from(p.step));
        if p.src.x < 0 || p.src.y < 0 {
            if let Some(w) = negative.get_mut(i) {
                *w = true;
            }
            continue;
        }
        let Some(b) = boxes.get_mut(i) else {
            continue;
        };
        let Some(seen) = p.dst.intersect(&job.rect) else {
            continue;
        };
        let (x, y) = (
            p.src.x.saturating_add(seen.x.saturating_sub(p.dst.x)),
            p.src.y.saturating_add(seen.y.saturating_sub(p.dst.y)),
        );
        let (r, d) = (
            x.saturating_add(i64::from(seen.w)),
            y.saturating_add(i64::from(seen.h)),
        );
        *b = Some(match *b {
            None => [x, y, r, d],
            Some([x0, y0, x1, y1]) => [x0.min(x), y0.min(y), x1.max(r), y1.max(d)],
        });
    }
    let mut out = vec![None; planned.steps.len()];
    let mut any = false;
    for &step in steps {
        let i = saturating_usize(u64::from(step));
        let (Some(s), Some(Some([x0, y0, x1, y1])), Some(false)) =
            (planned.steps.get(i), boxes.get(i), negative.get(i).copied())
        else {
            continue;
        };
        let StepKind::Stored { chunk } = s.what else {
            continue;
        };
        let size = match (&shown, grid) {
            (Some(shown), _) => shown.get(&chunk).copied(),
            (None, Some(g)) => cell_rect(&g, chunk).map(|c| c.size()),
            (None, None) => None,
        };
        let (Some(size), Ok(w), Ok(h)) = (size, u32::try_from(x1 - x0), u32::try_from(y1 - y0))
        else {
            continue;
        };
        let part = Rect::new(*x0, *y0, w, h);
        let whole = Rect::new(0, 0, size.w, size.h);
        // a box past the chunk, or holding all of it, is decoded whole
        if *x0 < 0 || *y0 < 0 || part.size().pixels() == 0 || part == whole {
            continue;
        }
        let decoded = match mode {
            RegionDecode::Off => false,
            RegionDecode::Large => {
                size.pixels() >= worth.min_pixels
                    && part.size().pixels().saturating_mul(worth.share) <= size.pixels()
            }
            RegionDecode::Always => part.size().pixels() < size.pixels(),
        };
        if decoded {
            out[i] = Some(part);
            any = true;
        }
    }
    if !any {
        return none;
    }
    PartBoxes(out)
}
