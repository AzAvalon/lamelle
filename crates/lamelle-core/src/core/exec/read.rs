//! One read: plan, claim, produce, paint.
//!
//! Caller mode produces on this thread. Pool mode detaches a producer that owns the claims, and
//! this future only receives each band, paints it and drops it. A nested read stays on that
//! producer: detaching it again would wait for a claim this read still holds.

use std::{
    ops::Range,
    panic::AssertUnwindSafe,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use futures_util::FutureExt;

use super::{
    band::{fetch_rest, split_bands},
    canvas::{Append, Sink},
    chan::{Chan, CloseOnDrop, StopOnDrop},
    extra::{SlideState, extra_depth},
    level::{LevelView, cell_rect, level_src, open_level, stored_grid},
    meter::{Budget, Meter, ReadKind},
    paint::{Got, Out, Target, background_pixel, bytes_of},
    prepare::follow,
    produce::{Read, derived_key},
    sched::{Mode, Sched},
};
use crate::core::{
    ahead::depth::Found,
    chunk::{Chunk, ChunkKey, ChunkKind},
    cursor::saturating_usize,
    error::{CorruptKind, Error, InvalidRequest, Limit, Result, corrupt, exceeded, panicked},
    geom::{Grid, Point, Rect},
    limits::Limits,
    owner::Core,
    pixel::PixelFormat,
    plan::{self, Plan, StepKind},
    source::{CacheClass, Layout, LevelSource, Missing, Synthesize},
};

/// The limits of `slide`'s reads: its own when its open tightened them, else the core's.
#[inline]
pub(super) fn limits<'a>(core: &'a Core, slide: &'a SlideState) -> &'a Limits {
    slide.limits.as_deref().unwrap_or_else(|| core.limits())
}

/// One window to read.
#[derive(Clone, Copy)]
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

/// How deep a read is nested in another, and how deep it may go.
#[derive(Clone, Copy, Debug)]
pub(super) struct Depth {
    pub(super) at: u32,
    max: u64,
}

impl Depth {
    /// A read of a stored level of `slide`: its bound is the slide's `derive_depth`.
    pub(super) fn stored(core: &Core, slide: &SlideState) -> Depth {
        Depth {
            at: 0,
            max: limits(core, slide).derive_depth,
        }
    }

    /// A read a caller asks for. Under the default `derive_depth`, a read of an extra level
    /// may nest as deep as its level says ([`ExtraLevel::depth`](super::ExtraLevel::depth)) when that is more, never past
    /// the ceiling; a `derive_depth` the caller set, lower or higher, is the bound.
    pub(super) fn top(core: &Core, job: &ReadJob<'_>) -> Depth {
        let mut d = Depth::stored(core, job.slide);
        if d.max == Limits::DEFAULT.derive_depth
            && let Some(extra) = extra_depth(job.slide, job.image, job.level)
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

    pub(super) fn check(self) -> Result<()> {
        if u64::from(self.at) > self.max {
            return Err(exceeded(Limit::DeriveDepth, u64::from(self.at), self.max));
        }
        Ok(())
    }
}

/// Reads `job` into `sink`.
///
/// # Errors
///
/// The request does not fit the slide, a limit is passed, or a chunk fails.
pub async fn read(core: &Core, job: ReadJob<'_>, sink: &mut dyn Sink, mode: Mode) -> Result<()> {
    let out = sink.layout();
    let asked = (job.rect.w, job.rect.h);
    if (out.size.w, out.size.h) != asked {
        // the level is looked at first: a wrong level is the error of a read of a wrong level
        open_level(job.slide, job.image, job.level)?;
        return Err(InvalidRequest::BufferShape {
            expected: asked,
            actual: (out.size.w, out.size.h),
        }
        .into());
    }
    let never = AtomicBool::new(false);
    read_into(core, job, Out::Sink(sink), out.format, mode, &never)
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
    // refused before any work. The limit comes first: a window too large for a 32-bit address
    // space is a wrong request, not a bad file
    limits(core, job.slide).within(Limit::ReadBytes, bytes_of(job.rect.size(), format))?;
    read_into(core, job, Out::Owned(format), format, mode, cancel)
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
    let (_, _, view) = open_level(slide, image, level)?;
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
    // a cached chunk is returned at once: no producer in `Pool` mode (invariant I9)
    if let Some(c) = core.cache(CacheClass::Chunks).get(&key) {
        core.cache(CacheClass::Chunks).count_hits(1);
        return Ok(c);
    }
    // One step and no paint: the chunk itself is the result, whether or not the cache keeps it.
    let planned = Arc::new(Planned {
        plan: Plan {
            steps: vec![plan::Step {
                key,
                what: StepKind::Stored { chunk: index },
            }],
            paints: Vec::new(),
            ordered: false,
        },
        bands: vec![vec![0]],
        background: Vec::new(),
        grid: Some(*grid),
        synth: None,
    });
    let depth = Depth::stored(core, slide);
    let meter = Meter::new(budget(core, &job, Some(src)));
    let mut got = if mode == Mode::Pool {
        launch(core, &job, &planned, 0..1, &meter, depth)
            .next()
            .await?
    } else {
        let active = core.pool().begin_read();
        let _reading = slide.ahead.begin_read();
        let sched = Sched {
            core,
            mode,
            active: Some(&active),
        };
        Read::new(core, job, Some(src), sched, meter, depth, cancel)
            .make(&planned, 0)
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

/// What a read of `job` may cost, by the kind of its level.
pub(super) fn budget(core: &Core, job: &ReadJob<'_>, src: Option<&LevelSource>) -> Budget {
    let kind = match src {
        None => ReadKind::Composed,
        Some(src) => match (&src.layout, &src.missing) {
            (Layout::Derived(_), _) | (_, Missing::Derive(_)) => ReadKind::Rebuild,
            _ => ReadKind::Plain,
        },
    };
    Budget::of(kind, limits(core, job.slide), job.rect.size(), job.reduce)
}

/// What a read knows before it claims anything. The read and the producer it detaches share it.
pub(super) struct Planned {
    pub(super) plan: Plan,
    /// The steps made, painted and dropped together, by index in the plan.
    pub(super) bands: Vec<Vec<u32>>,
    /// One pixel of the background, in the format of the window.
    pub(super) background: Vec<u8>,
    /// The level's grid at the read's resolution.
    pub(super) grid: Option<Grid>,
    /// Composes the level's pieces; `None` for a level of stored chunks.
    synth: Option<Arc<dyn Synthesize>>,
}

impl Planned {
    pub(super) fn synth(&self) -> Result<&Arc<dyn Synthesize>> {
        self.synth.as_ref().ok_or_else(|| {
            corrupt(
                CorruptKind::Inconsistent,
                "a stored step was planned as derived",
            )
        })
    }

    /// An empty window for the pixels of `job`, of its own.
    pub(super) fn window(&self, job: &ReadJob<'_>, format: PixelFormat) -> Result<Append> {
        Append::new(corner(job), format, job.rect.size())
    }

    /// Adds the hits of `steps` to their caches' counts: one add per cache.
    pub(super) fn count_hits(&self, core: &Core, steps: impl Iterator<Item = u32>) {
        let (mut stored, mut derived) = (0u64, 0u64);
        for step in steps {
            match self
                .plan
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
            && let Some(synth) = &self.synth
        {
            core.cache(synth.cache()).count_hits(derived);
        }
    }

    /// Every step's chunk from the cache, or `None` at the first one it does not hold.
    fn all_cached(&self, core: &Core, job: &ReadJob<'_>) -> Option<Got> {
        if !job.cache {
            return None;
        }
        let mut out = Got::with_steps(self.plan.steps.len());
        for (i, step) in (0u32..).zip(&self.plan.steps) {
            let (class, key) = match step.what {
                StepKind::Stored { .. } => (CacheClass::Chunks, step.key),
                StepKind::Derived { piece } => {
                    let synth = self.synth.as_ref()?;
                    (synth.cache(), derived_key(job, synth.as_ref(), piece)?)
                }
            };
            out.insert(i, core.cache(class).get(&key)?);
        }
        Some(out)
    }
}

fn corner(job: &ReadJob<'_>) -> Point {
    Point {
        x: job.rect.x,
        y: job.rect.y,
    }
}

/// The checks and the plan of a read into a window of `format`: no table, no I/O, no claim.
pub(super) fn prepare(
    core: &Core,
    job: &ReadJob<'_>,
    format: PixelFormat,
    depth: Depth,
) -> Result<Planned> {
    depth.check()?;
    let limits = limits(core, job.slide);
    let (samples, background, view) = open_level(job.slide, job.image, job.level)?;
    if !format.paints_from(samples) {
        return Err(InvalidRequest::Format { format }.into());
    }
    limits.within(Limit::ReadBytes, bytes_of(job.rect.size(), format))?;
    let (plan, synth) = match &view {
        LevelView::Stored(src) => (
            plan::plan(
                &job.slide.desc,
                job.slide.id,
                job.image,
                job.level,
                job.rect,
                job.reduce,
                core.decoders(),
                limits,
            )?,
            match &src.layout {
                Layout::Derived(synth) => Some(Arc::clone(synth)),
                Layout::Grid { .. } | Layout::Placed { .. } => None,
            },
        ),
        LevelView::Extra { synth } => {
            if job.reduce > 0 {
                return Err(InvalidRequest::Reduce { shift: job.reduce }.into());
            }
            (
                plan::plan_derived(
                    job.slide.id,
                    job.image,
                    job.level,
                    job.rect,
                    synth.as_ref(),
                    limits,
                )?,
                Some(Arc::clone(synth)),
            )
        }
    };
    Ok(Planned {
        bands: split_bands(&view, &plan, job.reduce, core.tuning().band_bytes, samples),
        plan,
        background: background_pixel(format, background),
        grid: stored_grid(&view, job.reduce),
        synth,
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
    let planned = prepare(core, &job, format, Depth::top(core, &job))?;
    let mut target = Target::new(Out::Owned(format), corner(&job), job.rect.size())?;
    if planned.plan.steps.is_empty() {
        // nothing stored under the window: its background
        return target.finish(&planned.background);
    }
    if planned.bands.len() > 1 {
        return Ok(None);
    }
    let Some(chunks) = planned.all_cached(core, &job) else {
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
    planned.count_hits(core, chunks.steps());
    follow(core, &job, Found::Ready);
    target.band(&planned.plan, &chunks, &planned.background)?;
    target.finish(&planned.background)
}

/// Plans `job`, makes its bands one after the other, and paints each into `out`.
async fn read_into(
    core: &Core,
    job: ReadJob<'_>,
    out: Out<'_>,
    format: PixelFormat,
    mode: Mode,
    cancel: &AtomicBool,
) -> Result<Option<Vec<u8>>> {
    let meter = Meter::new(budget(core, &job, level_src(&job, job.level)));
    read_with(core, job, out, format, mode, cancel, meter).await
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
    let meter = Meter::new(budget);
    let cancel = AtomicBool::new(false);
    read_with(core, job, Out::Owned(format), format, mode, &cancel, meter).await
}

/// [`read_into`], at the cost of `meter`.
async fn read_with(
    core: &Core,
    job: ReadJob<'_>,
    out: Out<'_>,
    format: PixelFormat,
    mode: Mode,
    cancel: &AtomicBool,
    meter: Arc<Meter>,
) -> Result<Option<Vec<u8>>> {
    let depth = Depth::top(core, &job);
    let planned = Arc::new(prepare(core, &job, format, depth)?);
    let bg = planned.background.as_slice();
    let mut target = Target::new(out, corner(&job), job.rect.size())?;
    if planned.plan.steps.is_empty() {
        return target.finish(bg);
    }
    let src = level_src(&job, job.level);
    // ends with this read
    let _rest = src
        .filter(|_| planned.bands.len() > 1)
        .map(|src| fetch_rest(core, &job, src, &planned));
    if mode == Mode::Pool {
        // A read whose every chunk is cached has nothing to produce: no producer is started
        // (invariant I9, both modes).
        if let Some(chunks) = planned.all_cached(core, &job) {
            let _painting = core.pool().begin_paint();
            planned.count_hits(core, chunks.steps());
            follow(core, &job, Found::Ready);
            target.band(&planned.plan, &chunks, bg)?;
            return target.finish(bg);
        }
        let bands = 0..planned.bands.len();
        let producer = launch(core, &job, &planned, bands.clone(), &meter, depth);
        for band in bands {
            if band > 0 {
                producer.more();
            }
            let chunks = producer.next().await?;
            target.band(&planned.plan, &chunks, bg)?;
        }
        return target.finish(bg);
    }
    let active = core.pool().begin_read();
    let _reading = job.slide.ahead.begin_read();
    let sched = Sched {
        core,
        mode,
        active: Some(&active),
    };
    let read = Read::new(core, job, src, sched, meter, depth, cancel);
    for band in 0..planned.bands.len() {
        let chunks = read.make(&planned, band).await?;
        // a cancelled read stops between bands, as a dropped `Pool` read's producer does
        if cancel.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        target.band(&planned.plan, &chunks, bg)?;
    }
    target.finish(bg)
}

/// A producer making bands on the spawner's lane, as the read sees it. Dropped, it stops the
/// producer: the producer sees the flag, and an ack it waits for never comes. The flag first: the
/// producer looks at it once the acks are closed.
pub(super) struct Producer {
    bands: Chan<Result<Got>>,
    _stop: StopOnDrop,
    acks: CloseOnDrop<()>,
}

impl Producer {
    /// The next band.
    pub(super) async fn next(&self) -> Result<Got> {
        self.bands.recv().await.ok_or(Error::Cancelled)?
    }

    /// The last band is painted and dropped: the producer may make another.
    fn more(&self) {
        self.acks.0.push(());
    }
}

/// Starts a producer of `bands` on the spawner's lane. A plain function, so the future it builds
/// cannot capture the caller's sink: a sink is not [`Send`].
///
/// The producer closes its bands however it ends, including when the spawner drops it unpolled,
/// so the read never waits for a band that will not come.
///
/// The producer keeps the group of an extra level: it may outlive the read, and the caller's
/// handle with it, and the level's number would then go to another group's level.
pub(super) fn launch(
    core: &Core,
    job: &ReadJob<'_>,
    planned: &Arc<Planned>,
    bands: Range<usize>,
    meter: &Arc<Meter>,
    depth: Depth,
) -> Producer {
    let cancel = Arc::new(AtomicBool::new(false));
    let producer = Producer {
        bands: Chan::new(),
        _stop: StopOnDrop(Arc::clone(&cancel)),
        acks: CloseOnDrop(Chan::new()),
    };
    let send = CloseOnDrop(producer.bands.clone());
    let acks = producer.acks.0.clone();
    let slide = Arc::clone(job.slide);
    let group = slide.group_of(job.image, job.level);
    let (image, level, rect, reduce, cache) =
        (job.image, job.level, job.rect, job.reduce, job.cache);
    let (core_b, planned, meter) = (core.clone(), Arc::clone(planned), Arc::clone(meter));
    core.spawn_on(
        slide.blocking_io,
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
            let src = level_src(&job, level);
            for band in bands.clone() {
                // the caller may take its time: meanwhile this is no read in progress
                if band > bands.start && acks.recv().await.is_none() {
                    break;
                }
                if cancel.load(Ordering::Acquire) {
                    break;
                }
                let active = core_b.pool().begin_read();
                let _reading = slide.ahead.begin_read();
                let sched = Sched {
                    core: &core_b,
                    mode: Mode::Pool,
                    active: Some(&active),
                };
                let meter = Arc::clone(&meter);
                let mut read = Read::new(&core_b, job, src, sched, meter, depth, &cancel);
                read.gone = Some(&acks);
                // a panic dropped the claims it unwound through; the read gets it as an error
                let got = AssertUnwindSafe(read.make(&planned, band))
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|payload| Err(panicked(payload)));
                let failed = got.is_err();
                send.0.push(got);
                if failed {
                    break;
                }
            }
        }),
    );
    producer
}
