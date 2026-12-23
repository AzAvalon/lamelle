//! An associated image: every chunk of a level, read and not cached.

use std::sync::{Arc, atomic::AtomicBool};

use super::{
    canvas::{Canvas, OutLayout, Sink},
    extra::SlideState,
    level::cell_rect,
    meter::{Budget, Meter, ReadKind, frame_most},
    need::ask,
    paint::blit,
    produce::{Read, Work},
    read::{Depth, ReadJob, limits},
    sched::{Mode, Sched},
    unit::{At, Flight, Make, Step, Stored},
};
use crate::core::{
    buf::PoolBuf,
    chunk::Chunk,
    cursor::saturating_usize,
    error::{CorruptKind, InvalidRequest, Limit, Result, corrupt, exceeded},
    geom::{Extent, Point, Rect, Size},
    owner::Core,
    pixel::{PixelFormat, SampleLayout},
    plan::{self, Resolved, Tables},
    source::{Layout, LevelSource},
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
    let Layout::Grid { grid, .. } = &src.layout else {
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
    if !sized_by_chunk {
        checked(wh.0, wh.1)?;
    }
    let job = ReadJob {
        slide,
        image: 0,
        level: 0,
        rect: Rect::default(),
        reduce: 0,
        cache: false,
    };
    let active = core.pool().begin_read();
    let sched = Sched {
        core,
        mode,
        active: Some(&active),
    };
    let never = AtomicBool::new(false);
    let depth = Depth::stored(core, slide);
    let tables = Tables::new(
        &slide.desc.blobs,
        core.meta(),
        slide.id,
        limits(core, slide),
    );
    let wanted: Vec<u64> = (0..n).collect();
    let found = ask(&slide.desc.blobs, &tables, |t| {
        plan::locate(src, &wanted, t)
    })
    .await?;
    // a grid of chunks naming one range reads it again for each
    let (mut stored, mut decoded) = (0u64, 0u64);
    for loc in found.iter().flatten() {
        // a codec that is not on the level is refused with its chunk
        let frame = src
            .codecs
            .get(usize::from(loc.codec))
            .map_or(0, |codec| frame_most(codec, loc.size, limits(core, slide)));
        decoded = decoded.saturating_add(frame);
        for r in &loc.ranges {
            stored = stored.saturating_add(r.end.saturating_sub(r.start));
        }
    }
    limits(core, slide).within(Limit::ImageBytes, stored)?;
    if sized_by_chunk {
        let size = found.iter().flatten().map(|loc| loc.size).next();
        let size = size.ok_or_else(|| {
            corrupt(
                CorruptKind::Inconsistent,
                "an associated image sized by its chunk located no chunk",
            )
        })?;
        wh = (u64::from(size.w), u64::from(size.h));
    }
    let bytes = checked(wh.0, wh.1)?;
    // the image is as large as a read's window, and its file says how many pixels it holds
    let window = Size {
        w: u32::try_from(wh.0).unwrap_or(u32::MAX),
        h: u32::try_from(wh.1).unwrap_or(u32::MAX),
    };
    let budget = Budget::of(ReadKind::Whole, limits(core, slide), window, 0);
    // refused at once, not after some of its chunks are decoded
    Meter::new(budget).work(decoded)?;
    let read = Read::new(
        core,
        job,
        Some(src),
        sched,
        Meter::new(budget),
        depth,
        &never,
    );
    let side = |n: u64| u32::try_from(n).map_err(|_| exceeded(Limit::ImageBytes, bytes, bytes));
    let size = Size {
        w: side(wh.0)?,
        h: side(wh.1)?,
    };
    let single = found.len() == 1;
    let mut image: Option<White> = None;
    for (index, one) in (0u64..).zip(found) {
        let Resolved::Stored { loc, heavy } = read.checked(one)? else {
            continue;
        };
        // one chunk at a time, painted and dropped before the next is read
        let mut work = Work::default();
        work.steps.push(Step {
            step: 0,
            make: Make::Stored(Stored {
                flight: Flight::alone(None),
                level: 0,
                index,
                reduce: 0,
                part: None,
                at: At::Located { loc, heavy },
            }),
            awaited: None,
        });
        read.run(&mut work).await?;
        let Some(chunk) = work.out.remove(0) else {
            continue;
        };
        // one chunk the size of the image (an iSyntax label, a TIFF image in one strip): as
        // decoded
        if single && chunk.size() == Some(size) {
            return Arc::try_unwrap(chunk)
                .map_err(|_| corrupt(CorruptKind::Inconsistent, "a chunk of one read is shared"));
        }
        // samples the image cannot hold
        if chunk.layout().is_some_and(|l| l != SampleLayout::RGB8) {
            return Err(InvalidRequest::Format {
                format: PixelFormat::Rgb8,
            }
            .into());
        }
        let cell = cell_rect(grid, index).unwrap_or_default();
        let paint = plan::Paint {
            step: 0,
            dst: Rect {
                w: chunk.size().map_or(0, |s| s.w),
                h: chunk.size().map_or(0, |s| s.h),
                ..cell
            },
            src: Point::default(),
        };
        let image = image.get_or_insert_with(|| White::new(size, bytes));
        blit(
            &mut Canvas::on_sink(Point::default(), image, false),
            &paint,
            &chunk,
        )?;
    }
    let image = image.unwrap_or_else(|| White::new(size, bytes));
    Ok(Chunk::U8 {
        size,
        layout: SampleLayout::RGB8,
        data: PoolBuf::detached(image.pixels),
    })
}

/// An RGB image, white where nothing is painted.
struct White {
    layout: OutLayout,
    pixels: Vec<u8>,
}

impl White {
    /// `bytes`: those of `size`, within `Limits::image_bytes`.
    fn new(size: Size, bytes: u64) -> White {
        let stride = saturating_usize(u64::from(size.w)).saturating_mul(3);
        White {
            layout: OutLayout::new(PixelFormat::Rgb8, size.w, size.h, stride),
            pixels: vec![255; saturating_usize(bytes)],
        }
    }
}

impl Sink for White {
    fn layout(&self) -> OutLayout {
        self.layout
    }

    fn rows(&mut self, y: u32, n: u32) -> &mut [u8] {
        let row = |y: u32| saturating_usize(u64::from(y)).saturating_mul(self.layout.stride);
        let (from, len) = (row(y), row(n));
        self.pixels
            .get_mut(from..from.saturating_add(len))
            .unwrap_or_default()
    }

    fn background(&self) -> bool {
        true
    }
}
