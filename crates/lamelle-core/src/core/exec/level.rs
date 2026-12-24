//! The level a read is for: one the slide stores, or one added after its open.

use std::sync::Arc;

use super::{extra::SlideState, read::ReadJob};
use crate::core::{
    error::{InvalidRequest, Result},
    geom::{Extent, Grid, Rect},
    pixel::SampleLayout,
    plan,
    source::{Layout, LevelSource, Synthesize},
};

pub(super) enum LevelView<'a> {
    Stored(&'a LevelSource),
    Extra { synth: Arc<dyn Synthesize> },
}

pub(super) fn open_level(
    slide: &SlideState,
    image: u16,
    level: u16,
) -> Result<(SampleLayout, [u8; 3], LevelView<'_>)> {
    let image_i = usize::from(image);
    let Some(img) = slide.desc.images.get(image_i) else {
        return Err(InvalidRequest::Image {
            image: image_i,
            images: slide.desc.images.len(),
        }
        .into());
    };
    let n = img.levels.len();
    let level_i = usize::from(level);
    if level_i < n {
        return Ok((
            img.layout,
            img.background,
            LevelView::Stored(&img.levels[level_i]),
        ));
    }
    let guard = slide
        .extra
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(extra) = guard.levels.get(level_i - n).and_then(Option::as_ref) else {
        return Err(InvalidRequest::Level {
            level: level_i,
            levels: n + guard.levels.len(),
        }
        .into());
    };
    if extra.image != image {
        return Err(InvalidRequest::Image {
            image: image_i,
            images: slide.desc.images.len(),
        }
        .into());
    }
    Ok((
        img.layout,
        img.background,
        LevelView::Extra {
            synth: Arc::clone(&extra.synth),
        },
    ))
}

pub(super) fn stored_grid(view: &LevelView<'_>, reduce: u8) -> Option<Grid> {
    let LevelView::Stored(src) = view else {
        return None;
    };
    let Layout::Grid { grid, .. } = &src.layout else {
        return None;
    };
    if reduce == 0 {
        Some(*grid)
    } else {
        plan::reduced_grid(*grid, reduce)
    }
}

pub(super) fn cell_rect(grid: &Grid, index: u64) -> Option<Rect> {
    let size = grid.stored_size(index)?;
    let cols = grid.cols();
    if cols == 0 {
        return None;
    }
    let (col, row) = (index % cols, index / cols);
    Some(Rect {
        x: grid
            .origin
            .x
            .saturating_add_unsigned(col.saturating_mul(u64::from(grid.tile.w))),
        y: grid
            .origin
            .y
            .saturating_add_unsigned(row.saturating_mul(u64::from(grid.tile.h))),
        w: size.w,
        h: size.h,
    })
}

/// The size of a level at 1/2^`reduce`; `None` when the slide has no such level.
pub(super) fn level_extent(
    slide: &SlideState,
    image: u16,
    level: u16,
    reduce: u8,
) -> Option<Extent> {
    let levels = &slide.desc.images.get(usize::from(image))?.levels;
    let whole = match usize::from(level).checked_sub(levels.len()) {
        None => levels.get(usize::from(level))?.extent,
        Some(slot) => {
            let extra = slide
                .extra
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            extra.levels.get(slot)?.as_ref()?.extent
        }
    };
    let part = 1u64.checked_shl(u32::from(reduce))?;
    Some(Extent {
        w: whole.w.div_ceil(part),
        h: whole.h.div_ceil(part),
    })
}

/// The stored level `level` of the job's image.
pub(super) fn level_src<'a>(job: &ReadJob<'a>, level: u16) -> Option<&'a LevelSource> {
    job.slide
        .desc
        .images
        .get(usize::from(job.image))?
        .levels
        .get(usize::from(level))
}
