//! Where chunks are, without reading them: locations, prefetches, data regions.

use std::{collections::HashMap, ops::Range, sync::Arc};

use super::{
    extra::SlideState,
    level::{LevelView, open_level},
    need::satisfy,
    read::limits,
};
use crate::core::{
    chunk::ChunkKey,
    cursor::{saturating_usize, wide},
    error::{CorruptKind, InvalidRequest, Limit, Result, corrupt},
    geom::{Rect, Region},
    io::Advice,
    owner::Core,
    plan::{self, PlanError, StepKind, Tables},
    source::{CacheClass, ChunkIndex, Layout, Loc},
};

/// Where the stored chunks `indices` of one level are. `None`: the chunk is not stored.
/// A derived level locates nothing.
///
/// # Errors
///
/// The image or level does not exist, or its tables fail.
pub async fn locate_indices(
    core: &Core,
    slide: &Arc<SlideState>,
    image: u16,
    level: u16,
    indices: &[u64],
) -> Result<Vec<Option<Loc>>> {
    if indices.is_empty() {
        return Ok(Vec::new());
    }
    let (_, _, view) = open_level(slide, image, level)?;
    let LevelView::Stored(src) = view else {
        return Ok(std::iter::repeat_with(|| None)
            .take(indices.len())
            .collect());
    };
    let index: &dyn ChunkIndex = match &src.layout {
        Layout::Grid { index, .. } | Layout::Placed { index, .. } => index.as_ref(),
        Layout::Derived(_) => {
            return Ok(std::iter::repeat_with(|| None)
                .take(indices.len())
                .collect());
        }
    };
    let tables = Tables::new(
        &slide.desc.blobs,
        core.meta(),
        slide.id,
        limits(core, slide),
    );
    let mut out = Vec::new();
    {
        let _claims = tables.need_loop();
        loop {
            out.clear();
            match index.locate_many(indices, &tables, &mut out) {
                Ok(()) => break,
                Err(PlanError::Fail(e)) => return Err(e),
                Err(PlanError::Need(need)) => satisfy(&slide.desc.blobs, &tables, need).await?,
                Err(PlanError::Wait(w)) => tables.wait(w).await?,
            }
        }
    }
    if out.len() != indices.len() {
        return Err(corrupt(
            CorruptKind::Inconsistent,
            format!(
                "locate_many returned {} locations for {} chunks",
                out.len(),
                indices.len()
            ),
        ));
    }
    Ok(out)
}

/// Plans every window, skips chunks the cache already holds, and announces the rest with
/// [`Advice::WillNeed`]. The bytes are not kept here: a blob that remembers them (a mapped
/// file, a block cache) serves the paint, and one that does not fetches them once, in the
/// paint, instead of once to throw away and once again.
///
/// # Errors
///
/// A window does not fit the slide, or the chunks or their bytes pass a limit.
pub async fn prefetch_reads(
    core: &Core,
    slide: &Arc<SlideState>,
    jobs: &[(u16, u16, Rect, u8)],
) -> Result<()> {
    let lim = limits(core, slide);
    let cache = core.cache(CacheClass::Chunks);
    let mut grouped: HashMap<(u16, u16), Vec<u64>> = HashMap::new();
    for &(image, level, rect, reduce) in jobs {
        if rect.w == 0 || rect.h == 0 {
            continue;
        }
        let planned = plan::plan(
            &slide.desc,
            slide.id,
            image,
            level,
            rect,
            reduce,
            core.decoders(),
            lim,
        )?;
        for step in &planned.steps {
            if let StepKind::Stored { chunk } = step.what {
                if cache.get(&step.key).is_some() {
                    continue;
                }
                grouped.entry((image, level)).or_default().push(chunk);
            }
        }
    }
    let mut nchunks = 0u64;
    for chunks in grouped.values() {
        nchunks = nchunks.saturating_add(wide(chunks.len()));
    }
    lim.within(Limit::PlannedTiles, nchunks)?;
    let mut by_blob: HashMap<u32, Vec<Range<u64>>> = HashMap::new();
    let mut bytes = 0u64;
    for ((image, level), mut chunks) in grouped {
        chunks.sort_unstable();
        chunks.dedup();
        let located = locate_indices(core, slide, image, level, &chunks).await?;
        for loc in located.into_iter().flatten() {
            for range in &loc.ranges {
                bytes = bytes.saturating_add(range.end.saturating_sub(range.start));
            }
            by_blob.entry(loc.blob.0).or_default().extend(loc.ranges);
        }
    }
    lim.within(Limit::ReadBytes, bytes)?;
    for (blob_id, mut ranges) in by_blob {
        let Some(blob) = slide.desc.blobs.get(saturating_usize(u64::from(blob_id))) else {
            return Err(corrupt(
                CorruptKind::OutOfRange,
                format!("blob {blob_id} is not one of this slide's blobs"),
            ));
        };
        ranges.sort_by(|a, b| a.start.cmp(&b.start).then(a.end.cmp(&b.end)));
        ranges.dedup();
        if !ranges.is_empty() {
            blob.advise(Advice::WillNeed(ranges));
        }
    }
    Ok(())
}

/// The byte ranges of every stored chunk of `rect`, cached or not: a scan's file-order key,
/// which must not depend on what the cache holds. Empty when the window is derived.
///
/// # Errors
///
/// The window does not fit the level, or its chunks pass a limit or cannot be located.
pub async fn window_ranges(
    core: &Core,
    slide: &Arc<SlideState>,
    image: u16,
    level: u16,
    rect: Rect,
) -> Result<Vec<(u32, Range<u64>)>> {
    let steps = window_steps(core, slide, image, level, rect)?;
    let chunks = steps.into_iter().map(|(_, chunk)| chunk).collect();
    ranges_of_chunks(core, slide, image, level, chunks).await
}

/// The byte ranges of the stored chunks of `rect` that the cache does not hold, for a scan's
/// look-ahead. Empty when the window is derived or already cached.
///
/// # Errors
///
/// The window does not fit the level, or its chunks pass a limit or cannot be located.
pub async fn uncached_window_ranges(
    core: &Core,
    slide: &Arc<SlideState>,
    image: u16,
    level: u16,
    rect: Rect,
) -> Result<Vec<(u32, Range<u64>)>> {
    let cache = core.cache(CacheClass::Chunks);
    let steps = window_steps(core, slide, image, level, rect)?;
    let chunks = steps
        .into_iter()
        .filter(|(key, _)| cache.get(key).is_none())
        .map(|(_, chunk)| chunk)
        .collect();
    ranges_of_chunks(core, slide, image, level, chunks).await
}

/// The stored chunks a read of `rect` paints, with their cache keys.
pub(super) fn window_steps(
    core: &Core,
    slide: &Arc<SlideState>,
    image: u16,
    level: u16,
    rect: Rect,
) -> Result<Vec<(ChunkKey, u64)>> {
    if rect.w == 0 || rect.h == 0 {
        return Ok(Vec::new());
    }
    let planned = plan::plan(
        &slide.desc,
        slide.id,
        image,
        level,
        rect,
        0,
        core.decoders(),
        limits(core, slide),
    )?;
    let mut out = Vec::new();
    for step in &planned.steps {
        if let StepKind::Stored { chunk } = step.what {
            out.push((step.key, chunk));
        }
    }
    Ok(out)
}

/// The byte ranges of `chunks` of one level, as `(blob, range)`.
pub(super) async fn ranges_of_chunks(
    core: &Core,
    slide: &Arc<SlideState>,
    image: u16,
    level: u16,
    mut chunks: Vec<u64>,
) -> Result<Vec<(u32, Range<u64>)>> {
    chunks.sort_unstable();
    chunks.dedup();
    let located = locate_indices(core, slide, image, level, &chunks).await?;
    let mut out = Vec::new();
    for loc in located.into_iter().flatten() {
        for range in loc.ranges {
            out.push((loc.blob.0, range));
        }
    }
    Ok(out)
}

/// The rectangles of a stored level that hold data, in its pixels, unclipped: what the
/// level's `DataRegions` says, its tables fetched as a read fetches them (the same need loop,
/// the same `plan_rounds` budget); the whole level when the driver says nothing.
///
/// # Errors
///
/// The image or level does not exist, is an extra level, or its tables fail.
pub async fn data_regions(
    core: &Core,
    slide: &Arc<SlideState>,
    image: u16,
    level: u16,
) -> Result<Vec<Region>> {
    let (_, _, view) = open_level(slide, image, level)?;
    let LevelView::Stored(src) = view else {
        return Err(InvalidRequest::Level {
            level: usize::from(level),
            levels: slide
                .desc
                .images
                .get(usize::from(image))
                .map_or(0, |i| i.levels.len()),
        }
        .into());
    };
    let Some(regions) = &src.regions else {
        return Ok(vec![Region {
            x: 0,
            y: 0,
            width: src.extent.w,
            height: src.extent.h,
        }]);
    };
    let tables = Tables::new(
        &slide.desc.blobs,
        core.meta(),
        slide.id,
        limits(core, slide),
    );
    let _claims = tables.need_loop();
    loop {
        match regions.regions(&tables) {
            Ok(r) => return Ok(r),
            Err(PlanError::Fail(e)) => return Err(e),
            Err(PlanError::Need(n)) => satisfy(&slide.desc.blobs, &tables, n).await?,
            Err(PlanError::Wait(w)) => tables.wait(w).await?,
        }
    }
}
