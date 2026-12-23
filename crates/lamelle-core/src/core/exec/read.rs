//! One read: plan, claim, produce, paint.
//!
//! Caller mode produces on this thread. Pool mode detaches a producer that owns the claims, and
//! this future only receives each band, paints it and drops it. A nested read stays on that
//! producer: detaching it again would wait for a claim this read still holds.

use std::{
    panic::AssertUnwindSafe,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use futures_util::FutureExt;

use super::{
    band::{advise_rest, split_bands},
    canvas::{OutLayout, Sink},
    chan::{Chan, CloseOnDrop, StopOnDrop},
    extra::{SlideState, extra_depth},
    level::{LevelView, cell_rect, level_src, open_level, stored_grid},
    meter::{Budget, Meter, ReadKind},
    paint::{Got, Out, Target, background_pixel, bytes_of, chunk_from_buf, format_of},
    produce::{cached_key, produce, synth_of},
    sched::{Mode, Sched},
};
use crate::core::{
    chunk::{Chunk, ChunkKey, ChunkKind},
    cursor::{saturating_usize, wide},
    error::{CorruptKind, Error, InvalidRequest, Limit, Result, corrupt, exceeded, panicked},
    geom::{Grid, Point, Rect},
    io::Access,
    limits::Limits,
    owner::Core,
    pixel::{Color, PixelFormat, SampleLayout, SampleType},
    plan::{self, Plan, StepKind, Tables},
    source::{CacheClass, Layout, Missing},
};

/// The limits of `slide`'s reads: its own when its open tightened them, else the core's.
#[inline]
pub(super) fn limits<'a>(core: &'a Core, slide: &'a SlideState) -> &'a Limits {
    slide.limits.as_deref().unwrap_or_else(|| core.limits())
}

/// One window to read.
pub struct ReadJob<'a> {
    pub slide: &'a Arc<SlideState>,
    pub image: u16,
    /// Below the description's levels: one of those. Above: an [`ExtraLevel`](super::ExtraLevel).
    pub level: u16,
    pub rect: Rect,
    pub reduce: u8,
    /// False for an associated image: the chunks are produced and not cached.
    pub cache: bool,
}

/// How deep a read is nested in another, how deep it may go, and what it may cost.
#[derive(Clone, Debug)]
pub(super) struct Depth {
    pub(super) at: u32,
    pub(super) max: u64,
    /// The pixels decoded and held, counted over all the bands of a read, all the reads nested
    /// in it and the producer it may detach.
    pub(super) meter: Arc<Meter>,
}

impl Depth {
    /// A read of a stored level: its bound is the slide's `derive_depth`.
    pub(super) fn stored(core: &Core, job: &ReadJob<'_>) -> Depth {
        Depth {
            at: 0,
            max: limits(core, job.slide).derive_depth,
            meter: Meter::new(budget(core, job)),
        }
    }

    /// A read a caller asks for. Under the default `derive_depth`, a read of an extra level
    /// may nest as deep as its level says ([`ExtraLevel::depth`]) when that is more, never past
    /// the ceiling; a `derive_depth` the caller set, lower or higher, is the bound.
    pub(super) fn top(core: &Core, job: &ReadJob<'_>) -> Depth {
        let mut d = Depth::stored(core, job);
        let extra = extra_depth(job.slide, job.image, job.level);
        if d.max == Limits::DEFAULT.derive_depth
            && let Some(extra) = extra
        {
            d.max = d
                .max
                .max(u64::from(extra))
                .min(Limits::CEILING.derive_depth);
        }
        d
    }

    pub(super) fn deeper(self) -> Depth {
        Depth {
            at: self.at.saturating_add(1),
            ..self
        }
    }

    pub(super) fn check(&self) -> Result<()> {
        if u64::from(self.at) > self.max {
            return Err(exceeded(Limit::DeriveDepth, u64::from(self.at), self.max));
        }
        Ok(())
    }
}

/// What a read of `job` may cost, by the kind of its level.
fn budget(core: &Core, job: &ReadJob<'_>) -> Budget {
    let kind = match level_src(job, job.level) {
        None => ReadKind::Composed,
        Some(src) => match (&src.layout, &src.missing) {
            (Layout::Derived(_), _) | (_, Missing::Derive(_)) => ReadKind::Rebuild,
            _ => ReadKind::Plain,
        },
    };
    Budget::of(kind, limits(core, job.slide), job.rect.size(), job.reduce)
}

/// Reads `job` into `sink`.
///
/// # Errors
///
/// The request does not fit the slide, a limit is passed, or a chunk fails.
pub async fn read(core: &Core, job: ReadJob<'_>, sink: &mut dyn Sink, mode: Mode) -> Result<()> {
    let depth = Depth::top(core, &job);
    read_depth(
        core,
        &job,
        Out::Sink(sink),
        mode,
        depth,
        &AtomicBool::new(false),
    )
    .await
    .map(|_| ())
}

/// [`read`] into a buffer of its own, appended in row order a band at a time: each byte is
/// written once, the paint on top or the background, and nothing is filled first (the
/// owned output path).
///
/// # Errors
///
/// As [`read`].
pub async fn read_owned(
    core: &Core,
    job: ReadJob<'_>,
    format: PixelFormat,
    mode: Mode,
) -> Result<Vec<u8>> {
    read_owned_until(core, job, format, mode, &AtomicBool::new(false)).await
}

/// [`read_owned`] that a [`Mode::Lane`] task stops once `cancel` is set (its caller dropped
/// the read): it keeps producing the chunks other reads wait on, as a dropped `Pool` read's
/// producer does, drops the others, and returns [`Error::Cancelled`].
///
/// # Errors
///
/// As [`read`], and [`Error::Cancelled`] once `cancel` is set.
pub async fn read_owned_until(
    core: &Core,
    job: ReadJob<'_>,
    format: PixelFormat,
    mode: Mode,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    // refused before any work; `read_depth` checks it again before it allocates. The limit comes
    // first: a window too large for a 32-bit address space is a wrong request, not a bad file
    limits(core, job.slide).within(Limit::ReadBytes, bytes_of(job.rect.size(), format))?;
    let depth = Depth::top(core, &job);
    read_depth(core, &job, Out::Owned(format), mode, depth, cancel)
        .await?
        .ok_or_else(|| {
            corrupt(
                CorruptKind::Inconsistent,
                "an owned read returned no pixels",
            )
        })
}

/// One native grid chunk.
///
/// # Errors
///
/// The level is not a grid, `index` is outside it, or the chunk fails.
pub async fn chunk(
    core: &Core,
    slide: &Arc<SlideState>,
    image: u16,
    level: u16,
    index: u64,
    mode: Mode,
) -> Result<Arc<Chunk>> {
    chunk_until(
        core,
        slide,
        image,
        level,
        index,
        mode,
        &AtomicBool::new(false),
    )
    .await
}

/// [`chunk`] that a [`Mode::Lane`] task stops once `cancel` is set, as [`read_owned_until`].
///
/// # Errors
///
/// As [`chunk`], and [`Error::Cancelled`] once `cancel` is set.
pub async fn chunk_until(
    core: &Core,
    slide: &Arc<SlideState>,
    image: u16,
    level: u16,
    index: u64,
    mode: Mode,
    cancel: &AtomicBool,
) -> Result<Arc<Chunk>> {
    let (layout, _, view) = open_level(slide, image, level)?;
    let LevelView::Stored(src) = view else {
        return Err(corrupt(
            CorruptKind::Inconsistent,
            "an extra level has no stored chunk",
        ));
    };
    let Layout::Grid { grid, .. } = &src.layout else {
        return Err(InvalidRequest::Settings("the level is not a grid".into()).into());
    };
    let Some(rect) = cell_rect(grid, index) else {
        return Err(corrupt(
            CorruptKind::OutOfRange,
            format!("chunk {index} is outside the grid"),
        ));
    };
    let _ = layout;
    let job = ReadJob {
        slide,
        image,
        level,
        rect,
        reduce: 0,
        cache: true,
    };
    let key = ChunkKey {
        slide: slide.id,
        image,
        level,
        kind: ChunkKind::Pixels { reduce: 0 },
        index,
    };
    // One step and no paint: the chunk itself is the result, whether or not the cache keeps it.
    let planned = Plan {
        steps: vec![plan::Step {
            key,
            what: StepKind::Stored { chunk: index },
        }],
        paints: Vec::new(),
        ordered: false,
    };
    let bands = vec![vec![0u32]];
    let grid = Some(*grid);
    // a cached chunk is returned at once: no producer in `Pool` mode (invariant I9)
    if let Some(c) = core.cache(CacheClass::Chunks).get(&key) {
        core.cache(CacheClass::Chunks).count_hits(1);
        return Ok(c);
    }
    let mut got = if mode == Mode::Pool {
        let cancel = Arc::new(AtomicBool::new(false));
        let bands_out: Chan<Result<Got>> = Chan::new();
        let acks: Chan<()> = Chan::new();
        launch(
            core,
            &job,
            &planned,
            &bands,
            src.access,
            grid,
            Depth::stored(core, &job),
            &cancel,
            &bands_out,
            &acks,
        );
        let _stop = StopOnDrop(Arc::clone(&cancel));
        let _acks_closed = CloseOnDrop(acks);
        bands_out.recv().await.ok_or(Error::Cancelled)??
    } else {
        let active = core.pool().begin_read();
        let sched = Sched {
            core,
            mode,
            active: Some(&active),
        };
        let tables = Tables::new(
            &slide.desc.blobs,
            core.meta(),
            slide.id,
            limits(core, slide),
        );
        produce(
            core,
            &job,
            sched,
            &planned,
            &bands[0],
            src.access,
            grid,
            Depth::stored(core, &job),
            &tables,
            cancel,
        )
        .await?
    };
    if cancel.load(Ordering::Acquire) {
        return Err(Error::Cancelled);
    }
    got.remove(0).ok_or_else(|| {
        corrupt(
            CorruptKind::Inconsistent,
            "the chunk was produced and not returned",
        )
    })
}

/// [`read_owned`] of a stored or derived level at the cost of `budget`.
#[cfg(test)]
pub(super) async fn read_within(
    core: &Core,
    job: ReadJob<'_>,
    format: PixelFormat,
    mode: Mode,
    budget: Budget,
) -> Result<Option<Vec<u8>>> {
    let depth = Depth {
        meter: Meter::new(budget),
        ..Depth::top(core, &job)
    };
    let cancel = AtomicBool::new(false);
    read_depth(core, &job, Out::Owned(format), mode, depth, &cancel).await
}

async fn read_depth(
    core: &Core,
    job: &ReadJob<'_>,
    sink: Out<'_>,
    mode: Mode,
    depth: Depth,
    cancel: &AtomicBool,
) -> Result<Option<Vec<u8>>> {
    let out = match &sink {
        Out::Sink(s) => s.layout(),
        Out::Owned(format) => OutLayout {
            format: *format,
            size: job.rect.size(),
            stride: 0,
        },
    };
    let Prepared {
        view,
        planned,
        bands,
        bg,
    } = prepare(core, job, &out, &depth)?;
    if bands.len() > 1 {
        advise_rest(core, job, &view, &planned, &bands);
    }
    let access = match &view {
        LevelView::Stored(src) => src.access,
        LevelView::Extra { .. } => Access::Tiles,
    };
    let grid = stored_grid(&view, job.reduce);
    let origin = Point {
        x: job.rect.x,
        y: job.rect.y,
    };
    if mode == Mode::Pool && depth.at == 0 {
        pool_drive(
            core, job, sink, &planned, &bands, &bg, origin, access, grid, depth,
        )
        .await
    } else {
        drive(
            core, job, sink, mode, &planned, &bands, &bg, origin, access, grid, depth, cancel,
        )
        .await
    }
}

/// What a read knows before it claims anything: its level, plan, bands and background.
struct Prepared<'a> {
    view: LevelView<'a>,
    planned: Plan,
    bands: Vec<Vec<u32>>,
    bg: Vec<u8>,
}

/// The checks and the plan of a read into `out`: no table, no I/O, no claim.
fn prepare<'a>(
    core: &Core,
    job: &ReadJob<'a>,
    out: &OutLayout,
    depth: &Depth,
) -> Result<Prepared<'a>> {
    depth.check()?;
    let (samples, background, view) = open_level(job.slide, job.image, job.level)?;
    if out.size.w != job.rect.w || out.size.h != job.rect.h {
        return Err(InvalidRequest::BufferShape {
            expected: (job.rect.w, job.rect.h),
            actual: (out.size.w, out.size.h),
        }
        .into());
    }
    if !out.format.paints_from(samples) {
        return Err(InvalidRequest::Format { format: out.format }.into());
    }
    limits(core, job.slide).within(
        Limit::ReadBytes,
        u64::from(out.size.w)
            .saturating_mul(u64::from(out.size.h))
            .saturating_mul(wide(out.format.bytes_per_pixel())),
    )?;
    let planned = match &view {
        LevelView::Stored(_) => plan::plan(
            &job.slide.desc,
            job.slide.id,
            job.image,
            job.level,
            job.rect,
            job.reduce,
            core.decoders(),
            limits(core, job.slide),
        )?,
        LevelView::Extra { synth } => {
            if job.reduce > 0 {
                return Err(InvalidRequest::Reduce { shift: job.reduce }.into());
            }
            plan::plan_derived(
                job.slide.id,
                job.image,
                job.level,
                job.rect,
                synth.as_ref(),
                limits(core, job.slide),
            )?
        }
    };
    let bands = split_bands(
        &view,
        &planned,
        job.reduce,
        core.tuning().band_bytes,
        samples,
    );
    let bg = background_pixel(out.format, background);
    Ok(Prepared {
        view,
        planned,
        bands,
        bg,
    })
}

/// The largest window, in bytes, that [`read_owned_cached`] paints: a scan's or a viewer's
/// tile (512 x 512 RGBA). A larger window may take milliseconds to paint, which a caller's
/// executor must not run.
const CACHED_PAINT_BYTES: u64 = 1 << 20;

/// [`read_owned`] of a window of at most [`CACHED_PAINT_BYTES`] whose every chunk is cached
/// (or that has none), painted here; `None`, with nothing done, when one is not, when one has
/// 16-bit samples, or when the window is larger. It reads
/// nothing, claims nothing and starts nothing (invariant I9): an async read of a local slide
/// tries it on the caller's executor before it hands the read to a lane.
///
/// # Errors
///
/// As [`read_owned`], for the checks made before any chunk is looked up.
pub(crate) fn read_owned_cached(
    core: &Core,
    job: ReadJob<'_>,
    format: PixelFormat,
) -> Result<Option<Vec<u8>>> {
    if bytes_of(job.rect.size(), format) > CACHED_PAINT_BYTES || !job.cache {
        return Ok(None);
    }
    let out = OutLayout {
        format,
        size: job.rect.size(),
        stride: 0,
    };
    let depth = Depth::top(core, &job);
    let Prepared {
        planned, bands, bg, ..
    } = prepare(core, &job, &out, &depth)?;
    let origin = Point {
        x: job.rect.x,
        y: job.rect.y,
    };
    if planned.steps.is_empty() {
        // nothing stored under the window: its background
        return Target::new(Out::Owned(format), origin, job.rect.size())?.finish(&bg);
    }
    if bands.len() > 1 {
        return Ok(None);
    }
    let Some(chunks) = all_cached(core, &job, &planned) else {
        return Ok(None);
    };
    // the cap bounds the output, not the work: a 16-bit chunk is converted whole before it
    // paints (`band_paints`), however little of it the window covers
    if chunks
        .chunks
        .iter()
        .flatten()
        .any(|c| matches!(**c, Chunk::U16 { .. }))
    {
        return Ok(None);
    }
    count_step_hits(core, &job, &planned, chunks.steps());
    let mut target = Target::new(Out::Owned(format), origin, job.rect.size())?;
    target.band(&planned, &chunks, &bg)?;
    target.finish(&bg)
}

/// A nested read into an owned buffer. Production finishes before the buffer is borrowed, so
/// this future stays [`Send`] and a detached producer can run it. `sched` is the outer read's:
/// a nested read is part of it, and parks it when it waits.
/// A nested read of `job` into a window of its own. With `alpha`, an RGB8 level is read as RGBA:
/// alpha 0 (and colour 0) where the level has no data, 255 elsewhere.
pub(super) async fn read_buf(
    core: &Core,
    job: &ReadJob<'_>,
    sched: Sched<'_>,
    depth: Depth,
    alpha: bool,
) -> Result<Arc<Chunk>> {
    depth.check()?;
    let (samples, background, view) = open_level(job.slide, job.image, job.level)?;
    let (format, out_layout) = match format_of(samples)? {
        PixelFormat::Rgb8 if alpha => (
            PixelFormat::Rgba8,
            SampleLayout {
                channels: 4,
                sample: SampleType::U8,
                color: Color::Rgba,
            },
        ),
        f => (f, samples),
    };
    // a nested read allocates its window too: the same limit as a caller's read
    limits(core, job.slide).within(
        Limit::ReadBytes,
        job.rect
            .size()
            .pixels()
            .saturating_mul(wide(format.bytes_per_pixel())),
    )?;
    let planned = match &view {
        LevelView::Stored(_) => plan::plan(
            &job.slide.desc,
            job.slide.id,
            job.image,
            job.level,
            job.rect,
            job.reduce,
            core.decoders(),
            limits(core, job.slide),
        )?,
        LevelView::Extra { synth } => {
            if job.reduce > 0 {
                return Err(InvalidRequest::Reduce { shift: job.reduce }.into());
            }
            plan::plan_derived(
                job.slide.id,
                job.image,
                job.level,
                job.rect,
                synth.as_ref(),
                limits(core, job.slide),
            )?
        }
    };
    let bands = split_bands(
        &view,
        &planned,
        job.reduce,
        core.tuning().band_bytes,
        samples,
    );
    let access = match &view {
        LevelView::Stored(src) => src.access,
        LevelView::Extra { .. } => Access::Tiles,
    };
    let grid = stored_grid(&view, job.reduce);
    // A nested read has its own tables, so its own `plan_rounds`: whether it should count against
    // the outer read's instead is an open question. Shared, nine nested
    // reads of one round each fail a legitimate read at the default of 8.
    let tables = Tables::new(
        &job.slide.desc.blobs,
        core.meta(),
        job.slide.id,
        limits(core, job.slide),
    );
    // Every band is produced before the buffer is borrowed: a canvas over a sink is not `Send`,
    // and this future runs on a detached producer.
    let mut got = Vec::with_capacity(bands.len());
    for band in &bands {
        got.push(
            produce(
                core,
                job,
                sched,
                &planned,
                band,
                access,
                grid,
                depth.clone(),
                &tables,
                &AtomicBool::new(false),
            )
            .await?,
        );
    }
    let bg = background_pixel(format, background);
    let origin = Point {
        x: job.rect.x,
        y: job.rect.y,
    };
    let mut target = Target::new(Out::Owned(format), origin, job.rect.size())?;
    for chunks in &got {
        target.band(&planned, chunks, &bg)?;
    }
    let buf = target.finish(&bg)?.unwrap_or_default();
    Ok(Arc::new(chunk_from_buf(job.rect.size(), buf, out_layout)?))
}

pub(super) fn boxed_buf<'a>(
    core: &'a Core,
    job: &'a ReadJob<'a>,
    sched: Sched<'a>,
    depth: Depth,
    alpha: bool,
) -> crate::core::io::BoxFut<'a, Result<Arc<Chunk>>> {
    Box::pin(read_buf(core, job, sched, depth, alpha))
}

#[allow(clippy::too_many_arguments)]
async fn drive(
    core: &Core,
    job: &ReadJob<'_>,
    sink: Out<'_>,
    mode: Mode,
    planned: &Plan,
    bands: &[Vec<u32>],
    bg: &[u8],
    origin: Point,
    access: Access,
    grid: Option<Grid>,
    depth: Depth,
    cancel: &AtomicBool,
) -> Result<Option<Vec<u8>>> {
    let mut target = Target::new(sink, origin, job.rect.size())?;
    if planned.steps.is_empty() {
        return target.finish(bg);
    }
    let active = core.pool().begin_read();
    let sched = Sched {
        core,
        mode,
        active: Some(&active),
    };
    let tables = Tables::new(
        &job.slide.desc.blobs,
        core.meta(),
        job.slide.id,
        limits(core, job.slide),
    );
    for band in bands {
        let chunks = produce(
            core,
            job,
            sched,
            planned,
            band,
            access,
            grid,
            depth.clone(),
            &tables,
            cancel,
        )
        .await?;
        // a cancelled read stops between bands, as a dropped `Pool` read's producer does
        if cancel.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        target.band(planned, &chunks, bg)?;
    }
    target.finish(bg)
}

/// Starts the producer on the spawner's lane. A plain function, so the future it builds cannot
/// capture the caller's sink: a sink is not [`Send`].
///
/// The producer closes `bands_out` however it ends, including when the spawner drops it
/// unpolled, so the read never waits for a band that will not come. It stops when `acks` is
/// closed: the read is gone.
///
/// The producer keeps the group of an extra level: it may outlive the read, and the caller's
/// handle with it, and the level's number would then go to another group's level.
#[allow(clippy::too_many_arguments)]
pub(super) fn launch(
    core: &Core,
    job: &ReadJob<'_>,
    planned: &Plan,
    bands: &[Vec<u32>],
    access: Access,
    grid: Option<Grid>,
    depth: Depth,
    cancel: &Arc<AtomicBool>,
    bands_out: &Chan<Result<Got>>,
    acks: &Chan<()>,
) {
    let core_b = core.clone();
    let slide = Arc::clone(job.slide);
    let group = slide.group_of(job.image, job.level);
    let image = job.image;
    let level = job.level;
    let rect = job.rect;
    let reduce = job.reduce;
    let cache = job.cache;
    let blocking = slide.blocking_io;
    let planned_task = planned.clone();
    let bands_task = bands.to_vec();
    let flag = Arc::clone(cancel);
    let send = CloseOnDrop(bands_out.clone());
    let acks_b = acks.clone();
    core.spawn_on(
        blocking,
        Box::pin(async move {
            let send = send;
            let _group = group;
            let job = ReadJob {
                slide: &slide,
                image,
                level,
                rect,
                reduce,
                cache,
            };
            let active = core_b.pool().begin_read();
            let sched = Sched {
                core: &core_b,
                mode: Mode::Pool,
                active: Some(&active),
            };
            let tables = Tables::new(
                &slide.desc.blobs,
                core_b.meta(),
                slide.id,
                limits(&core_b, &slide),
            );
            for (i, band) in bands_task.iter().enumerate() {
                if flag.load(Ordering::Acquire) {
                    break;
                }
                let made = AssertUnwindSafe(produce(
                    &core_b,
                    &job,
                    sched,
                    &planned_task,
                    band,
                    access,
                    grid,
                    depth.clone(),
                    &tables,
                    &flag,
                ))
                .catch_unwind()
                .await;
                // a panic dropped the claims it unwound through; the read gets it as an error
                let got = made.unwrap_or_else(|payload| Err(panicked(payload)));
                let failed = got.is_err();
                send.0.push(got);
                if failed || i + 1 == bands_task.len() {
                    break;
                }
                if acks_b.recv().await.is_none() {
                    break;
                }
            }
        }),
    );
}

#[allow(clippy::too_many_arguments)]
async fn pool_drive(
    core: &Core,
    job: &ReadJob<'_>,
    sink: Out<'_>,
    planned: &Plan,
    bands: &[Vec<u32>],
    bg: &[u8],
    origin: Point,
    access: Access,
    grid: Option<Grid>,
    depth: Depth,
) -> Result<Option<Vec<u8>>> {
    let mut target = Target::new(sink, origin, job.rect.size())?;
    if planned.steps.is_empty() {
        return target.finish(bg);
    }
    // A read whose every chunk is cached has nothing to produce: no producer is started
    // (invariant I9, both modes).
    if let Some(chunks) = all_cached(core, job, planned) {
        count_step_hits(core, job, planned, chunks.steps());
        target.band(planned, &chunks, bg)?;
        return target.finish(bg);
    }
    let cancel = Arc::new(AtomicBool::new(false));
    let bands_out: Chan<Result<Got>> = Chan::new();
    let acks: Chan<()> = Chan::new();
    launch(
        core, job, planned, bands, access, grid, depth, &cancel, &bands_out, &acks,
    );
    // Dropped with this future: the producer sees the flag, and an ack it waits for never comes.
    let _stop = StopOnDrop(Arc::clone(&cancel));
    let acks = CloseOnDrop(acks);
    for (i, _) in bands.iter().enumerate() {
        let Some(got) = bands_out.recv().await else {
            return Err(Error::Cancelled);
        };
        let chunks = got?;
        target.band(planned, &chunks, bg)?;
        drop(chunks);
        if i + 1 < bands.len() {
            acks.0.push(());
        }
    }
    target.finish(bg)
}

/// Adds the hits of `steps` (indices in `planned`) to their caches' counts: one add per cache.
pub(super) fn count_step_hits(
    core: &Core,
    job: &ReadJob<'_>,
    planned: &Plan,
    steps: impl Iterator<Item = u32>,
) {
    let (mut stored, mut derived) = (0u64, 0u64);
    for step in steps {
        match planned
            .steps
            .get(saturating_usize(u64::from(step)))
            .map(|s| s.what)
        {
            Some(StepKind::Stored { .. }) => stored += 1,
            Some(StepKind::Derived { .. }) => derived += 1,
            None => {}
        }
    }
    core.cache(CacheClass::Chunks).count_hits(stored);
    if derived > 0
        && let Ok(synth) = synth_of(job, planned, 0)
    {
        core.cache(synth.cache()).count_hits(derived);
    }
}

/// Every step's chunk from the cache, or `None` at the first one it does not hold.
pub(super) fn all_cached(core: &Core, job: &ReadJob<'_>, planned: &Plan) -> Option<Got> {
    if !job.cache {
        return None;
    }
    let mut out = Got::with_steps(planned.steps.len());
    for (i, step) in planned.steps.iter().enumerate() {
        let got = match step.what {
            StepKind::Stored { .. } => core.cache(CacheClass::Chunks).get(&step.key)?,
            StepKind::Derived { piece } => {
                let synth = synth_of(job, planned, 0).ok()?;
                let key = cached_key(job, synth.as_ref(), piece)?;
                core.cache(synth.cache()).get(&key)?
            }
        };
        out.insert(u32::try_from(i).ok()?, got);
    }
    Some(out)
}
