//! The level a read is for: one the slide stores, or one added after its open.

use std::sync::Arc;

use super::{extra::SlideState, read::ReadJob};
use crate::core::{
    error::{InvalidRequest, Result},
    geom::{Grid, Rect},
    pixel::SampleLayout,
    plan::{self},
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

/// The stored level `level` of the job's image.
pub(super) fn level_src<'a>(job: &ReadJob<'a>, level: u16) -> Option<&'a LevelSource> {
    job.slide
        .desc
        .images
        .get(usize::from(job.image))?
        .levels
        .get(usize::from(level))
}

/// The cell of stored chunk `index` of the job's level at full resolution, whatever the read's
/// reduce: the rectangle a rebuild draws.
pub(super) fn full_cell(job: &ReadJob<'_>, index: u64) -> Option<Rect> {
    let Layout::Grid { grid, .. } = &level_src(job, job.level)?.layout else {
        return None;
    };
    cell_rect(grid, index)
}
