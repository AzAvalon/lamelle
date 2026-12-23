//! An associated image: every chunk of a level, read and not cached.

use std::sync::Arc;

use super::{
    extra::SlideState,
    meter::{self, Budget, Meter, ReadKind},
    need::satisfy,
    pool::DecodeJob,
    read::limits,
    sched::Mode,
};
use crate::core::{
    buf::PoolBuf,
    chunk::Chunk,
    cursor::saturating_usize,
    error::{ChunkAt, CorruptKind, InvalidRequest, Limit, Result, corrupt, exceeded},
    geom::{Extent, Size},
    io::{Access, read_many},
    owner::Core,
    pixel::{PixelFormat, SampleLayout},
    plan::{self, PlanError, Tables},
    source::{DecodeReq, Layout, LevelSource, Loc},
};

/// Pixels an associated image may hold, whatever `Limits::image_bytes` allows (2^28).
pub(super) const MAX_WHOLE_PIXELS: u64 = 1 << 28;

/// Every chunk of `src`, read and not cached: an associated image. Its size is checked first,
/// its tables are fetched as a read fetches them, each location is checked as a read checks
/// it, and in `Pool` mode each decode is a pool job. One chunk the size of the image is
/// returned as decoded; otherwise the chunks (strips, tiles) are painted into one RGB image,
/// clipped to it, white where the file holds no chunk, each as it is decoded: the image and
/// one chunk are held at a time.
///
/// # Errors
///
/// `src` is not a grid of stored chunks, the image is past `Limits::image_bytes` (or 2^28
/// pixels), or a chunk cannot be read or decoded.
pub async fn whole(
    core: &Core,
    slide: &Arc<SlideState>,
    src: &LevelSource,
    mode: Mode,
) -> Result<Chunk> {
    let Layout::Grid { grid, index } = &src.layout else {
        return Err(InvalidRequest::Settings(
            "an associated image is a grid of stored chunks".into(),
        )
        .into());
    };
    // listed 0 by 0 in chunks of 0 by 0: sized by its one chunk, whose location (found from
    // its header) has the size (a MIRAX image), or an image the open found damaged,
    // whose index fails
    let sized_by_chunk = src.extent == Extent { w: 0, h: 0 } && grid.tile == Size { w: 0, h: 0 };
    let n = if sized_by_chunk {
        1
    } else {
        grid.chunks()
            .ok_or_else(|| corrupt(CorruptKind::OutOfRange, "an associated image of no chunks"))?
    };
    limits(core, slide).within(Limit::PlannedTiles, n)?;
    // sizes from the file: their product must not wrap under the limits, whatever the chunks
    let checked = |w: u64, h: u64| -> Result<u64> {
        let pixels = w
            .checked_mul(h)
            .filter(|&p| p <= MAX_WHOLE_PIXELS)
            .ok_or_else(|| corrupt(CorruptKind::Other, format!("associated image of {w}x{h}")))?;
        let bytes = pixels.saturating_mul(3);
        limits(core, slide).within(Limit::ImageBytes, bytes)?;
        Ok(bytes)
    };
    let mut wh = (src.extent.w, src.extent.h);
    let mut bytes = if sized_by_chunk {
        0
    } else {
        checked(wh.0, wh.1)?
    };
    let tables = Tables::new(
        &slide.desc.blobs,
        core.meta(),
        slide.id,
        limits(core, slide),
    );
    let wanted: Vec<u64> = (0..n).collect();
    let mut out = Vec::with_capacity(wanted.len());
    {
        let _claims = tables.need_loop();
        loop {
            out.clear();
            match index.locate_many(&wanted, &tables, &mut out) {
                Ok(()) => break,
                Err(PlanError::Fail(e)) => return Err(e),
                Err(PlanError::Need(need)) => satisfy(&slide.desc.blobs, &tables, need).await?,
                Err(PlanError::Wait(w)) => tables.wait(w).await?,
            }
        }
    }
    // the chunks are read one after the other: a grid of chunks naming one range reads it again
    // for each
    let stored = out
        .iter()
        .flatten()
        .flat_map(|loc| &loc.ranges)
        .fold(0u64, |sum, r| {
            sum.saturating_add(r.end.saturating_sub(r.start))
        });
    limits(core, slide).within(Limit::ImageBytes, stored)?;
    let decoded = out.iter().flatten().fold(0u64, |sum, loc| {
        // a codec that is not on the level is refused with its chunk
        let frame = src
            .codecs
            .get(usize::from(loc.codec))
            .map_or(0, |c| meter::frame_most(c, loc.size, limits(core, slide)));
        sum.saturating_add(frame)
    });
    if sized_by_chunk {
        let [Some(loc)] = out.as_slice() else {
            return Err(corrupt(
                CorruptKind::Inconsistent,
                "an associated image sized by its chunk located no chunk",
            ));
        };
        wh = (u64::from(loc.size.w), u64::from(loc.size.h));
        bytes = checked(wh.0, wh.1)?;
    }
    let (w, h) = wh;
    // the image is as large as a read's window, and its file says how many pixels it holds
    let image = Size {
        w: u32::try_from(w).unwrap_or(u32::MAX),
        h: u32::try_from(h).unwrap_or(u32::MAX),
    };
    Meter::new(Budget::of(ReadKind::Whole, limits(core, slide), image, 0)).work(decoded)?;
    // one chunk the size of the image (an iSyntax label, a TIFF image in one strip): as decoded;
    // one chunk of another size is painted as several are
    let mut first = None;
    if let [Some(loc)] = out.as_slice() {
        let loc = loc.clone();
        let c = whole_chunk(core, slide, src, loc, 0, mode).await?;
        if c.size()
            .is_some_and(|s| u64::from(s.w) == w && u64::from(s.h) == h)
        {
            return Ok(c);
        }
        first = Some(c);
    }
    let (wu, hu) = (
        u32::try_from(w).map_err(|_| exceeded(Limit::ImageBytes, bytes, bytes))?,
        u32::try_from(h).map_err(|_| exceeded(Limit::ImageBytes, bytes, bytes))?,
    );
    // within `image_bytes` (above): the image, then each chunk painted as it is decoded and
    // dropped: one chunk held at a time, whatever the grid
    let mut data = vec![255u8; saturating_usize(bytes)];
    let stride = saturating_usize(w).saturating_mul(3);
    let cols = grid.cols().max(1);
    for (i, loc) in (0u64..).zip(out) {
        let chunk = match (first.take(), loc) {
            (Some(c), _) => c,
            (None, Some(loc)) => whole_chunk(core, slide, src, loc, i, mode).await?,
            (None, None) => continue,
        };
        let (size, px) = match &chunk {
            Chunk::U8 {
                size,
                layout: SampleLayout::RGB8,
                data,
            } => (size, data),
            // the file holds no pixels there: white, as for a chunk it does not list
            Chunk::Absent => continue,
            // samples the image cannot hold
            _ => {
                return Err(InvalidRequest::Format {
                    format: PixelFormat::Rgb8,
                }
                .into());
            }
        };
        // the chunk's place, clipped to the image
        let x0 = (i % cols).saturating_mul(u64::from(grid.tile.w));
        let y0 = (i / cols).saturating_mul(u64::from(grid.tile.h));
        if x0 >= w || y0 >= h {
            continue;
        }
        let cw = saturating_usize(u64::from(size.w).min(w - x0));
        let ch = saturating_usize(u64::from(size.h).min(h - y0));
        let src_stride = saturating_usize(u64::from(size.w)).saturating_mul(3);
        for row in 0..ch {
            let from = row.saturating_mul(src_stride);
            let to = (saturating_usize(y0) + row)
                .saturating_mul(stride)
                .saturating_add(saturating_usize(x0).saturating_mul(3));
            if let (Some(s), Some(d)) = (px.get(from..from + cw * 3), data.get_mut(to..to + cw * 3))
            {
                d.copy_from_slice(s);
            }
        }
    }
    Ok(Chunk::U8 {
        size: Size { w: wu, h: hu },
        layout: SampleLayout::RGB8,
        data: PoolBuf::detached(data),
    })
}

/// Chunk `index` of an associated image at `loc`: checked, fetched and decoded.
pub(super) async fn whole_chunk(
    core: &Core,
    slide: &Arc<SlideState>,
    src: &LevelSource,
    loc: Loc,
    index: u64,
    mode: Mode,
) -> Result<Chunk> {
    // ranges inside the blob, `tile_bytes`, the codec index: before any fetch
    plan::check_loc(&slide.desc, src, &loc, limits(core, slide)).map_err(|e| match e {
        PlanError::Fail(e) => e,
        PlanError::Need(_) | PlanError::Wait(_) => {
            corrupt(CorruptKind::Inconsistent, "a check asked for tables")
        }
    })?;
    let blob = slide
        .desc
        .blobs
        .get(saturating_usize(u64::from(loc.blob.0)))
        .ok_or_else(|| {
            corrupt(
                CorruptKind::OutOfRange,
                format!("blob {} is not one of this slide's blobs", loc.blob.0),
            )
        })?;
    let codec = src.codecs.get(usize::from(loc.codec)).ok_or_else(|| {
        corrupt(
            CorruptKind::OutOfRange,
            format!("codec {} of a level of {}", loc.codec, src.codecs.len()),
        )
    })?;
    let parts = read_many(blob.as_ref(), &loc.ranges, Access::Tiles).await?;
    let req = DecodeReq {
        region: None,
        reduce: 0,
        expect: loc.size,
        at: ChunkAt {
            image: 0,
            level: 0,
            index,
        },
    };
    let job = DecodeJob::Stored {
        codec: codec.clone(),
        parts,
        req,
        limits: slide.limits.clone(),
    };
    match mode {
        Mode::Caller | Mode::Lane => core.pool().run_inline(job),
        Mode::Here => core.pool().run_now(job),
        Mode::Pool => core.pool().submit(job).await,
    }
}
