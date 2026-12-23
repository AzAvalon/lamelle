//! One read: plan, claim, produce, paint.
//!
//! Caller mode produces on this thread. Pool mode detaches a producer that owns the claims, and
//! this future only receives each band, paints it and drops it. A nested read stays on that
//! producer: detaching it again would wait for a claim this read still holds.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    future::poll_fn,
    ops::Range,
    panic::AssertUnwindSafe,
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    task::{Poll, Waker},
};

use bytes::Bytes;
use futures_util::{FutureExt, future::join_all};

#[allow(
    unused_imports,
    reason = "native or browser exports wait_caller; the other file is empty on this target"
)]
use super::{browser::*, native::*};
use super::{
    canvas::{Append, Canvas, OutLayout, SampleView, Sink},
    meter::{self, Budget, Hold, Meter, ReadKind},
    pool::{ActiveRead, DecodeJob, decode_on_pool, fan_out},
};
use crate::core::{
    buf::PoolBuf,
    cache::{Claim, Claimed, Outcome, Waiter},
    chunk::{Chunk, ChunkKey, ChunkKind, pack_region},
    cursor::{saturating_usize, wide},
    error::{
        ChunkAt, CorruptKind, Error, InvalidRequest, Limit, Result, corrupt, exceeded, panicked,
        refuses_reduce,
    },
    geom::{Extent, Grid, Point, Rect, Region, Size},
    io::{Access, Advice, Blob, METADATA_BLOCK_BYTES, local_file, read_many},
    limits::Limits,
    owner::Core,
    pixel::{Color, PixelFormat, SampleLayout, SampleType, box_downscale_rgb8},
    plan::{self, Plan, PlanError, Resolved, StepKind, Tables},
    source::{
        BlobId, CacheClass, ChunkIndex, DecodeCx, DecodeReq, DerivedKey, Input, Layout,
        LevelSource, Loc, Missing, RegionWorth, Synthesize,
    },
    sync::lock,
    tuning::RegionDecode,
};

/// The limits of `slide`'s reads: its own when its open tightened them, else the core's.
#[inline]
fn limits<'a>(core: &'a Core, slide: &'a SlideState) -> &'a Limits {
    slide.limits.as_deref().unwrap_or_else(|| core.limits())
}

/// What the engine keeps for one open slide.
pub struct SlideState {
    pub desc: Arc<crate::core::source::SlideDesc>,
    /// The limits of the slide's reads when its open options tightened the engine's; `None`:
    /// the engine's.
    pub limits: Option<Arc<Limits>>,
    pub id: crate::core::chunk::SlideId,
    /// Opened from a local path: producers may block their thread.
    pub blocking_io: bool,
    /// Levels added after open, and the groups that added them. Locked only when a job names
    /// an extra level, or a group is registered or released.
    pub extra: std::sync::RwLock<ExtraLevels>,
}

/// A level added after open.
pub struct ExtraLevel {
    pub image: u16,
    pub extent: Extent,
    pub synth: Arc<dyn Synthesize>,
    /// The nesting a read of this level may take when the slide keeps the default
    /// `Limits::derive_depth` and this is more (a Deep Zoom pyramid's level count): a composed
    /// chain is as deep as its pyramid, at most the ceiling. A `derive_depth` the caller set is
    /// the bound instead.
    pub depth: u32,
}

/// The extra levels of a slide: a slot per level, `None` once its group is released, and the
/// groups alive, by variant.
#[derive(Default)]
pub struct ExtraLevels {
    levels: Vec<Option<ExtraLevel>>,
    groups: Vec<GroupEntry>,
}

/// A group alive, as the slide finds it: by its options or by one of its levels. What it is
/// looked up by is here, so a lookup takes a handle of the group it returns only: another
/// handle, dropped as the last one while the levels are locked, would lock them again.
struct GroupEntry {
    variant: u32,
    image: u16,
    levels: Vec<u16>,
    group: std::sync::Weak<ExtraGroup>,
}

/// Extra levels registered together under one variant (one set of Deep Zoom options). Their
/// slots are released when the last handle of the group drops, and taken again by later groups.
pub struct ExtraGroup {
    slide: std::sync::Weak<SlideState>,
    /// Slots in [`ExtraLevels`], in the order the group gave its levels.
    slots: Vec<usize>,
    /// The level number of each slot, as a job names it.
    levels: Vec<u16>,
}

impl ExtraGroup {
    /// The level number of each level of the group, in the order `make` returned them.
    #[must_use]
    pub fn levels(&self) -> &[u16] {
        &self.levels
    }
}

impl Drop for ExtraGroup {
    fn drop(&mut self) {
        let Some(slide) = self.slide.upgrade() else {
            return;
        };
        let mut extra = slide
            .extra
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for &slot in &self.slots {
            if let Some(level) = extra.levels.get_mut(slot) {
                *level = None;
            }
        }
        while extra.levels.last().is_some_and(Option::is_none) {
            extra.levels.pop();
        }
        // this group's entry, and any other whose last handle is gone
        extra.groups.retain(|g| g.group.strong_count() > 0);
    }
}

impl SlideState {
    /// The extra levels of image `image` registered under `variant`: the group alive if there
    /// is one, else `count` levels made by `make`, which gets their level numbers first (a level
    /// may name another of its group in an `Input::Read`) and returns the levels in that order.
    ///
    /// Slots of released groups are taken first, so a slide holds no more extra levels than
    /// the groups alive need.
    ///
    /// # Errors
    ///
    /// `image` is not on the slide, the level numbers pass `u16`, or `make` fails.
    #[allow(
        clippy::arc_with_non_send_sync,
        reason = "in a browser nothing is `Send`; slides are shared as `Arc` on every target"
    )]
    pub fn extra_group(
        self: &Arc<Self>,
        image: u16,
        variant: u32,
        count: usize,
        make: impl FnOnce(&[u16]) -> Result<Vec<ExtraLevel>>,
    ) -> Result<Arc<ExtraGroup>> {
        let stored = self
            .desc
            .images
            .get(usize::from(image))
            .map(|i| i.levels.len())
            .ok_or(InvalidRequest::Image {
                image: usize::from(image),
                images: self.desc.images.len(),
            })?;
        let mut extra = self
            .extra
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(group) = extra
            .groups
            .iter()
            .filter(|g| g.variant == variant && g.image == image && g.levels.len() == count)
            .find_map(|g| g.group.upgrade())
        {
            return Ok(group);
        }
        // free slots first, then new ones past the end
        let mut slots = Vec::with_capacity(count);
        slots.extend(
            extra
                .levels
                .iter()
                .enumerate()
                .filter(|(_, l)| l.is_none())
                .map(|(i, _)| i)
                .take(count),
        );
        let mut next = extra.levels.len();
        while slots.len() < count {
            slots.push(next);
            next = next.saturating_add(1);
        }
        let too_many = || {
            Error::from(InvalidRequest::Settings(
                "too many extra levels on one slide".into(),
            ))
        };
        let levels = slots
            .iter()
            .map(|&slot| {
                stored
                    .checked_add(slot)
                    .and_then(|l| u16::try_from(l).ok())
                    .ok_or_else(too_many)
            })
            .collect::<Result<Vec<u16>>>()?;
        let made = make(&levels)?;
        if made.len() != count || made.iter().any(|l| l.image != image) {
            return Err(corrupt(
                CorruptKind::Inconsistent,
                "a group of extra levels made another number of levels than it asked for",
            ));
        }
        if next > extra.levels.len() {
            extra.levels.resize_with(next, || None);
        }
        for (&slot, level) in slots.iter().zip(made) {
            extra.levels[slot] = Some(level);
        }
        let group = Arc::new(ExtraGroup {
            slide: Arc::downgrade(self),
            slots,
            levels: levels.clone(),
        });
        extra.groups.retain(|g| g.group.strong_count() > 0);
        extra.groups.push(GroupEntry {
            variant,
            image,
            levels,
            group: Arc::downgrade(&group),
        });
        Ok(group)
    }

    /// The group alive that level `level` of `image` belongs to; `None` for a stored level (no
    /// lock taken).
    fn group_of(&self, image: u16, level: u16) -> Option<Arc<ExtraGroup>> {
        let stored = self.desc.images.get(usize::from(image))?.levels.len();
        if usize::from(level) < stored {
            return None;
        }
        self.extra
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .groups
            .iter()
            .filter(|g| g.image == image && g.levels.contains(&level))
            .find_map(|g| g.group.upgrade())
    }

    /// Extra levels held now: those of the groups alive.
    #[must_use]
    pub fn extra_count(&self) -> usize {
        self.extra
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .levels
            .iter()
            .filter(|l| l.is_some())
            .count()
    }
}

/// One window to read.
pub struct ReadJob<'a> {
    pub slide: &'a Arc<SlideState>,
    pub image: u16,
    /// Below the description's levels: one of those. Above: an [`ExtraLevel`].
    pub level: u16,
    pub rect: Rect,
    pub reduce: u8,
    /// False for an associated image: the chunks are produced and not cached.
    pub cache: bool,
}

/// Who runs the production.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// This thread may decode and may drive fetches.
    Caller,
    /// Every decode is a pool job. Production is detached from this future.
    Pool,
    /// The whole read runs on an engine lane, off the caller's executor (`Slide::read_async`
    /// of a local slide): it decodes as `Caller` does, and waits for other reads' claims as
    /// `Pool` does, by awaiting, so it never parks the lane's thread on a claim.
    Lane,
    /// A `Lane` read run on the caller's executor (a small window of small uncompressed chunks
    /// of a mapped local file): as `Lane`, but every decode runs at once on this thread, with a
    /// slot when one is free and without one otherwise. Only its caller's polls drive it, so it
    /// never waits while it holds claims: a caller that stops polling it would block every other
    /// read of those chunks. When its first poll cannot end it (another read is building a table
    /// it needs, or decoding one of its chunks), it gives its claims up and a producer on a lane
    /// makes its chunks, as for a `Pool` read.
    Here,
}

/// How deep a read is nested in another, how deep it may go, and what it may cost.
#[derive(Clone, Debug)]
struct Depth {
    at: u32,
    max: u64,
    /// The pixels decoded and held, counted over all the bands of a read, all the reads nested
    /// in it and the producer it may detach.
    meter: Arc<Meter>,
}

impl Depth {
    /// A read of a stored level: its bound is the slide's `derive_depth`.
    fn stored(core: &Core, job: &ReadJob<'_>) -> Depth {
        Depth {
            at: 0,
            max: limits(core, job.slide).derive_depth,
            meter: Meter::new(budget(core, job)),
        }
    }

    /// A read a caller asks for. Under the default `derive_depth`, a read of an extra level
    /// may nest as deep as its level says ([`ExtraLevel::depth`]) when that is more, never past
    /// the ceiling; a `derive_depth` the caller set, lower or higher, is the bound.
    fn top(core: &Core, job: &ReadJob<'_>) -> Depth {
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

    fn deeper(self) -> Depth {
        Depth {
            at: self.at.saturating_add(1),
            ..self
        }
    }

    fn check(&self) -> Result<()> {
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

/// The nesting extra level `level` of `image` adds; `None` for a stored level (no lock taken).
fn extra_depth(slide: &SlideState, image: u16, level: u16) -> Option<u32> {
    let stored = slide.desc.images.get(usize::from(image))?.levels.len();
    let slot = usize::from(level).checked_sub(stored)?;
    let extra = slide
        .extra
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    extra.levels.get(slot)?.as_ref().map(|l| l.depth)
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

/// Where a read's pixels go.
enum Out<'s> {
    /// A caller's sink, painted in place.
    Sink(&'s mut dyn Sink),
    /// A window of the read's own, appended.
    Owned(PixelFormat),
}

/// The window a read paints, one band at a time.
enum Target<'s> {
    Sink(Canvas<'s>),
    Owned(Append),
}

impl<'s> Target<'s> {
    fn new(out: Out<'s>, origin: Point, size: Size) -> Result<Target<'s>> {
        Ok(match out {
            Out::Sink(sink) => {
                let track = !sink.background();
                Target::Sink(Canvas::on_sink(origin, sink, track))
            }
            Out::Owned(format) => Target::Owned(Append::new(origin, format, size)?),
        })
    }

    fn band(&mut self, planned: &Plan, chunks: &Got, bg: &[u8]) -> Result<()> {
        match self {
            Target::Sink(canvas) => paint_band(canvas, planned, chunks),
            Target::Owned(append) => {
                let mut wide = Vec::new();
                append.band(&band_paints(planned, chunks, &mut wide)?, bg)
            }
        }
    }

    /// The background where nothing was painted; the pixels of an owned window.
    fn finish(self, bg: &[u8]) -> Result<Option<Vec<u8>>> {
        match self {
            Target::Sink(mut canvas) => canvas.fill_background(bg).map(|()| None),
            Target::Owned(append) => append.finish(bg).map(Some),
        }
    }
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
        let tables = Tables::new(
            &slide.desc.blobs,
            core.meta(),
            slide.id,
            limits(core, slide),
        );
        produce(
            core,
            &job,
            mode,
            &planned,
            &bands[0],
            src.access,
            grid,
            Depth::stored(core, &job),
            Some(&active),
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
fn window_steps(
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
async fn ranges_of_chunks(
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

/// Pixels an associated image may hold, whatever `Limits::image_bytes` allows (2^28).
const MAX_WHOLE_PIXELS: u64 = 1 << 28;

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
async fn whole_chunk(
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
/// this future stays [`Send`] and a detached producer can run it. `active` is the outer read's:
/// a nested read is part of it, and parks it when it waits.
/// A nested read of `job` into a window of its own. With `alpha`, an RGB8 level is read as RGBA:
/// alpha 0 (and colour 0) where the level has no data, 255 elsewhere.
async fn read_buf(
    core: &Core,
    job: &ReadJob<'_>,
    mode: Mode,
    depth: Depth,
    active: Option<&ActiveRead>,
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
                mode,
                &planned,
                band,
                access,
                grid,
                depth.clone(),
                active,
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

fn boxed_buf<'a>(
    core: &'a Core,
    job: &'a ReadJob<'a>,
    mode: Mode,
    depth: Depth,
    active: Option<&'a ActiveRead>,
    alpha: bool,
) -> crate::core::io::BoxFut<'a, Result<Arc<Chunk>>> {
    Box::pin(read_buf(core, job, mode, depth, active, alpha))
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
            mode,
            planned,
            band,
            access,
            grid,
            depth.clone(),
            Some(&active),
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
fn launch(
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
                    Mode::Pool,
                    &planned_task,
                    band,
                    access,
                    grid,
                    depth.clone(),
                    Some(&active),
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

/// Runs the read's state machine over `steps`. Every claim the read holds is resolved before it
/// returns an error. The chunk or piece that failed was told the error where it failed
/// ([`fail_piece`]). The others are not damaged: their claims are abandoned, and their waiters
/// claim them again. A failure of the storage is published on all of them instead: each waiter
/// would otherwise ask the failing storage in its turn, with all its retries.
///
/// A [`Mode::Here`] read is polled once here. When that does not end it, its claims are abandoned
/// at once and a producer on a lane runs `steps` instead: the read then waits for the producer,
/// holding no claim.
#[allow(clippy::too_many_arguments)]
async fn produce(
    core: &Core,
    job: &ReadJob<'_>,
    mode: Mode,
    planned: &Plan,
    steps: &[u32],
    access: Access,
    grid: Option<Grid>,
    depth: Depth,
    active: Option<&ActiveRead>,
    tables: &Tables<'_>,
    cancel: &AtomicBool,
) -> Result<Got> {
    let mut items: Vec<Item> = Vec::new();
    let got = {
        let mut run = pin!(produce_in(
            core,
            job,
            mode,
            planned,
            steps,
            access,
            grid,
            depth.clone(),
            active,
            tables,
            cancel,
            &mut items,
        ));
        if mode == Mode::Here && depth.at == 0 {
            poll_fn(|cx| Poll::Ready(run.as_mut().poll(cx))).await
        } else {
            Poll::Ready(run.await)
        }
    };
    let Poll::Ready(got) = got else {
        drop(items);
        let stop = Arc::new(AtomicBool::new(false));
        let bands_out: Chan<Result<Got>> = Chan::new();
        let acks: Chan<()> = Chan::new();
        launch(
            core,
            job,
            planned,
            &[steps.to_vec()],
            access,
            grid,
            depth,
            &stop,
            &bands_out,
            &acks,
        );
        let _stop = StopOnDrop(stop);
        let _acks_closed = CloseOnDrop(acks);
        // the producer counts as the read in progress meanwhile
        let _parked = active.map(ActiveRead::parked);
        return bands_out.recv().await.ok_or(Error::Cancelled)?;
    };
    match got {
        Err(err) if err.storage_failed() && holds_claims(&items) => {
            let err = Arc::new(err);
            fail_held(&mut items, &err);
            drop(items);
            Err(arc_err(err))
        }
        got => got,
    }
}

/// True when an item or one of its inputs still holds a claim.
fn holds_claims(items: &[Item]) -> bool {
    items.iter().any(|item| {
        item.hold.is_some()
            || item
                .derived
                .as_ref()
                .and_then(|d| d.inputs.as_ref())
                .is_some_and(|inputs| inputs.iter().any(|inp| inp.hold.is_some()))
    })
}

/// Ends every claim still held with `err`: the inputs first, then the pieces.
fn fail_held(items: &mut [Item], err: &Arc<Error>) {
    for item in items {
        if let Some(inputs) = item.derived.as_mut().and_then(|d| d.inputs.as_mut()) {
            for inp in inputs {
                if let Some(claim) = inp.hold.take() {
                    let _ = claim.publish(Err(Error::Shared(Arc::clone(err))));
                }
            }
        }
        if let Some(claim) = item.hold.take() {
            let _ = claim.publish(Err(Error::Shared(Arc::clone(err))));
        }
    }
}

/// Ends the claim of the derived piece `item` with `err`, the error its inputs or its plan
/// failed with, and gives the error back for the read. A refusal of this read's `meter` says
/// nothing of the piece: its claim is abandoned, and its waiters claim it again, each under a
/// meter of its own.
fn fail_piece(meter: &Meter, item: &mut Item, err: Error) -> Error {
    if meter.refused() {
        return err;
    }
    let Some(claim) = item.hold.take() else {
        return err;
    };
    let err = Arc::new(err);
    let _ = claim.publish(Err(Error::Shared(Arc::clone(&err))));
    arc_err(err)
}

#[allow(clippy::too_many_arguments)]
async fn produce_in(
    core: &Core,
    job: &ReadJob<'_>,
    mode: Mode,
    planned: &Plan,
    steps: &[u32],
    access: Access,
    grid: Option<Grid>,
    depth: Depth,
    active: Option<&ActiveRead>,
    tables: &Tables<'_>,
    cancel: &AtomicBool,
    items: &mut Vec<Item>,
) -> Result<Got> {
    let mut waiting: Vec<Pending> = Vec::new();
    let last = steps
        .iter()
        .max()
        .map_or(0, |&m| saturating_usize(u64::from(m)) + 1);
    let mut out = Got::with_steps(last);
    // a reduced read the level refuses for a chunk of the window (`apply_resolved`)
    let mut refused = false;
    // the boxes of the parts the read may decode ([`part_boxes`]), worked out at the first
    // stored step the cache does not hold: a read the cache serves pays nothing for them
    let worth = part_worth(core, job, grid);
    // a read near the last ones is a viewer or a scan: it reads the chunks around it next, so
    // it decodes them whole, to be cached (`Always` takes every read through the parts). Every
    // read of a level that can take parts is remembered, those the cache serves too: a scan
    // entering the next chunk is near the reads the cache served before it.
    let near = worth.is_some()
        && core.tuning().region_decode == RegionDecode::Large
        && core.near_recent((job.slide.id, job.image, job.level, job.reduce), job.rect);
    // a read that may decode parts looks in the cache first, a step the cache holds needing no
    // box; any other read claims its steps at once, the claim looking in the cache itself
    let may_part = worth.is_some() && !near;
    let mut parts: Option<PartBoxes> = (!may_part).then(|| PartBoxes(Vec::new()));
    for &step_i in steps {
        let Some(step) = planned.steps.get(saturating_usize(u64::from(step_i))) else {
            continue;
        };
        match step.what {
            StepKind::Stored { .. }
                if may_part && job.cache && cache_hit(core, step.key, step_i, &mut out) => {}
            StepKind::Stored { chunk } => match parts
                .get_or_insert_with(|| match worth {
                    Some(worth) => part_boxes(core, job, planned, steps, grid, worth),
                    None => PartBoxes(Vec::new()),
                })
                .get(step_i)
            {
                Some(part) => claim_part(
                    core,
                    job,
                    step.key,
                    step_i,
                    chunk,
                    part,
                    items,
                    &mut waiting,
                    &mut out,
                ),
                None => claim_stored(
                    core,
                    job,
                    step.key,
                    step_i,
                    chunk,
                    items,
                    &mut waiting,
                    &mut out,
                ),
            },
            StepKind::Derived { piece } => {
                let synth = synth_of(job, planned, step_i)?;
                claim_derived(
                    core,
                    job,
                    synth,
                    step_i,
                    piece,
                    items,
                    &mut waiting,
                    &mut out,
                );
            }
        }
    }
    // the steps the claims above found cached, counted once for the read
    count_step_hits(core, job, planned, out.steps());
    // every step a hit: nothing to produce, nothing to wait for
    if items.is_empty() && waiting.is_empty() {
        return Ok(out);
    }
    loop {
        if cancel.load(Ordering::Acquire) {
            abandon(items);
            if items.is_empty() {
                break;
            }
        }
        let mut progress = false;
        progress |= expand(items, tables, core, job, &depth, &mut out.hold).await?;
        progress |= locate(
            core,
            job,
            planned,
            tables,
            items,
            &mut waiting,
            grid,
            &mut refused,
        )
        .await?;
        hold_waited(core, job, planned, grid, &depth.meter, &mut waiting)?;
        if fetch(job, access, items).await? {
            progress = true;
        }
        if decode(
            core,
            job,
            mode,
            &depth,
            planned,
            items,
            &mut out.hold,
            active,
        )
        .await?
        {
            progress = true;
        }
        if compose(core, job, mode, items, active).await? {
            progress = true;
        }
        // Nested reads last: one may wait for another read, and every piece whose inputs are
        // complete is published by then (invariant I3).
        if fill_reads(core, job, mode, depth.clone(), active, cancel, items).await? {
            progress = true;
        }
        harvest(items, &mut out);
        if progress {
            continue;
        }
        if let Some((item_i, input_i)) = next_input_waiter(items) {
            let waiter = items[item_i]
                .derived
                .as_mut()
                .unwrap()
                .inputs
                .as_mut()
                .unwrap()[input_i]
                .waiter
                .take()
                .unwrap();
            let outcome = wait_waiter(mode, active, waiter).await;
            if let Err(e) = apply_input_outcome(&mut items[item_i], input_i, outcome, core, job) {
                return Err(fail_piece(&depth.meter, &mut items[item_i], e));
            }
            // the pieces before this one are composed and hold nothing more, so an input that
            // several pieces share is counted once at a time
            if let Some(dv) = items[item_i].derived.as_mut()
                && let Some(inp) = dv.inputs.as_ref().and_then(|list| list.get(input_i))
            {
                let pixels = waited_input_pixels(core, job, inp)?;
                dv.hold.add(&depth.meter, pixels)?;
            }
            continue;
        }
        if let Some(pos) = waiting.iter().position(|p| p.waiter.is_some()) {
            let mut pending = waiting.remove(pos);
            let waiter = pending.waiter.take().unwrap();
            // An abandoned claim is an owner dropped or panicking, not a chunk that failed: it
            // is claimed again and not counted (I5: a waiter needs no fallback). Each claim
            // again is `Mine` at worst, which this read then produces.
            match wait_waiter(mode, active, waiter).await {
                Outcome::Ready(c) => {
                    out.hold.join(pending.hold.take().unwrap_or_default());
                    out.insert(pending.step, c);
                    continue;
                }
                Outcome::Failed(err) => {
                    if pending.retries >= 2 {
                        return Err(Error::Shared(err));
                    }
                    pending.retries += 1;
                }
                Outcome::Abandoned => {}
            }
            match core.cache(pending.class).claim(pending.key) {
                Claimed::Hit(c) => {
                    out.hold.join(pending.hold.take().unwrap_or_default());
                    out.insert(pending.step, c);
                }
                Claimed::Theirs(waiter) => {
                    pending.waiter = Some(waiter);
                    waiting.push(pending);
                }
                Claimed::Mine(claim) => {
                    // counted as any chunk this read makes, when it is decoded
                    pending.hold = None;
                    let (at, step, found) = (items.len(), pending.step, pending.found.take());
                    adopt(items, planned, job, pending, claim)?;
                    let found = found.into_iter().collect();
                    refused |=
                        apply_resolved(core, job, planned, items, &[(at, step)], found, grid)?;
                }
            }
            continue;
        }
        break;
    }
    harvest(items, &mut out);
    if refused {
        return Err(InvalidRequest::Reduce { shift: job.reduce }.into());
    }
    Ok(out)
}

/// Adds the hits of `steps` (indices in `planned`) to their caches' counts: one add per cache.
fn count_step_hits(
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
fn all_cached(core: &Core, job: &ReadJob<'_>, planned: &Plan) -> Option<Got> {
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

fn adopt(
    items: &mut Vec<Item>,
    planned: &Plan,
    job: &ReadJob<'_>,
    pending: Pending,
    claim: Claim,
) -> Result<()> {
    let Some(step) = planned.steps.get(saturating_usize(u64::from(pending.step))) else {
        drop(claim);
        return Err(Error::Shared(Arc::new(Error::Cancelled)));
    };
    let mut item = match step.what {
        // a part is decoded without a claim, as if no read had been decoding the whole chunk
        StepKind::Stored { chunk } => {
            let mut item =
                fresh_stored(pending.step, chunk, pending.part.is_none().then_some(claim));
            item.part = pending.part;
            item
        }
        StepKind::Derived { piece } => fresh_derived(
            pending.step,
            piece,
            synth_of(job, planned, pending.step)?,
            Some(claim),
        ),
    };
    item.from_waiter = true;
    item.retries = pending.retries;
    items.push(item);
    Ok(())
}

struct Item {
    step: u32,
    from_waiter: bool,
    retries: u8,
    decode_started: bool,
    hold: Option<Claim>,
    ready: Option<Arc<Chunk>>,
    stored: Option<St>,
    derived: Option<Dv>,
    /// Only this part of the stored chunk is decoded, in its pixels at the read's resolution
    /// ([`part_boxes`]): no claim, nothing cached.
    part: Option<Rect>,
}

struct St {
    index: u64,
    loc: Option<Loc>,
    heavy: bool,
    parts: Option<Vec<Bytes>>,
}

struct Dv {
    piece: Rect,
    synth: Arc<dyn Synthesize>,
    inputs: Option<Vec<Inp>>,
    /// The piece stands for a stored chunk of a read at 1/2^`shrink` (a rebuilt tile): it is
    /// derived at full size and shrunk by the box mean before it is published under the stored
    /// chunk's key. 0: published as composed.
    shrink: u8,
    /// Its inputs, given back once it is composed.
    hold: Hold,
}

struct Inp {
    spec: InpSpec,
    /// A reduced nested read the level refused: `ready` is absent, and a fallback input after
    /// it is read.
    refused: bool,
    hold: Option<Claim>,
    waiter: Option<Waiter>,
    loc: Option<Loc>,
    heavy: bool,
    parts: Option<Vec<Bytes>>,
    ready: Option<Arc<Chunk>>,
    decode_started: bool,
    key: ChunkKey,
    retries: u8,
}

enum InpSpec {
    Stored {
        index: u64,
    },
    Read {
        level: u16,
        rect: Rect,
        alpha: bool,
        reduce: u8,
        fallback: bool,
    },
}

struct Pending {
    step: u32,
    key: ChunkKey,
    class: CacheClass,
    waiter: Option<Waiter>,
    from_waiter: bool,
    retries: u8,
    /// The part of the chunk the read decodes when no other read is decoding the whole of it.
    part: Option<Rect>,
    /// Where a stored chunk is, located with those the read decodes ([`locate`]).
    found: Option<Resolved>,
    /// What counts the chunk's pixels, from before this read decodes any ([`hold_waited`]).
    hold: Option<Hold>,
}

fn claim_stored(
    core: &Core,
    job: &ReadJob<'_>,
    key: ChunkKey,
    step: u32,
    index: u64,
    items: &mut Vec<Item>,
    waiting: &mut Vec<Pending>,
    out: &mut Got,
) {
    if !job.cache {
        items.push(fresh_stored(step, index, None));
        return;
    }
    match core.cache(CacheClass::Chunks).claim(key) {
        Claimed::Hit(c) => {
            out.insert(step, c);
        }
        Claimed::Mine(claim) => items.push(fresh_stored(step, index, Some(claim))),
        Claimed::Theirs(waiter) => waiting.push(Pending {
            step,
            key,
            class: CacheClass::Chunks,
            waiter: Some(waiter),
            from_waiter: true,
            retries: 0,
            part: None,
            found: None,
            hold: None,
        }),
    }
}

#[cfg(test)]
thread_local! {
    /// The calls of [`cache_hit`] on this thread.
    static CACHE_HIT_RUNS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The calls of [`cache_hit`] on this thread: a read in [`Mode::Caller`] makes them on it.
#[cfg(test)]
pub(super) fn cache_hit_runs() -> u64 {
    CACHE_HIT_RUNS.get()
}

/// Step `step`'s chunk from the cache into `out`: false when the cache does not hold it.
fn cache_hit(core: &Core, key: ChunkKey, step: u32, out: &mut Got) -> bool {
    #[cfg(test)]
    CACHE_HIT_RUNS.set(CACHE_HIT_RUNS.get() + 1);
    match core.cache(CacheClass::Chunks).get(&key) {
        Some(c) => {
            out.insert(step, c);
            true
        }
        None => false,
    }
}

/// Step `step`'s chunk `index`, which the cache did not hold ([`cache_hit`]), of which the read
/// paints `part` ([`part_boxes`]): the first time a read needs it under [`RegionDecode::Large`]
/// or every time under [`RegionDecode::Always`], only the part is decoded, without a claim: it
/// is not cached, and a read waiting for the whole chunk does not wait for it. Otherwise, or
/// when another read is decoding the whole chunk now (the read waits for it), the whole chunk is
/// claimed, as [`claim_stored`] claims it.
#[allow(clippy::too_many_arguments)]
fn claim_part(
    core: &Core,
    job: &ReadJob<'_>,
    key: ChunkKey,
    step: u32,
    index: u64,
    part: Rect,
    items: &mut Vec<Item>,
    waiting: &mut Vec<Pending>,
    out: &mut Got,
) {
    // a part takes no claim: a concurrent read near it may decode the chunk whole alongside
    if core.tuning().region_decode == RegionDecode::Large && !core.first_part(key) {
        claim_stored(core, job, key, step, index, items, waiting, out);
        return;
    }
    if job.cache && core.cache(CacheClass::Chunks).in_flight(&key) {
        claim_stored(core, job, key, step, index, items, waiting, out);
        if let Some(pending) = waiting.last_mut().filter(|p| p.step == step) {
            pending.part = Some(part);
        }
        return;
    }
    let mut item = fresh_stored(step, index, None);
    item.part = Some(part);
    items.push(item);
}

#[cfg(test)]
thread_local! {
    /// The calls of [`part_boxes`] on this thread.
    static PART_BOX_RUNS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The calls of [`part_boxes`] on this thread: a read in [`Mode::Caller`] works them out on it.
#[cfg(test)]
pub(super) fn part_box_runs() -> u64 {
    PART_BOX_RUNS.get()
}

/// The steps of a read whose chunk it may decode in part: by step, the box of the step's
/// paints in its chunk's pixels at the read's resolution.
struct PartBoxes(Vec<Option<Rect>>);

impl PartBoxes {
    fn get(&self, step: u32) -> Option<Rect> {
        *self.0.get(saturating_usize(u64::from(step)))?
    }
}

/// What a part decode of a chunk of the read's level is worth ([`RegionWorth`]), when the level
/// can take parts at all: region decode on, a codec of the level that decodes regions, a grid
/// or a placed level read at full resolution, and under [`RegionDecode::Large`] chunks at least
/// as large as the worth asks. Otherwise `None`: every chunk is decoded whole. A few lookups.
fn part_worth(core: &Core, job: &ReadJob<'_>, grid: Option<Grid>) -> Option<RegionWorth> {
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
fn part_boxes(
    core: &Core,
    job: &ReadJob<'_>,
    planned: &Plan,
    steps: &[u32],
    grid: Option<Grid>,
    worth: RegionWorth,
) -> PartBoxes {
    #[cfg(test)]
    PART_BOX_RUNS.set(PART_BOX_RUNS.get() + 1);
    let none = PartBoxes(Vec::new());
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

fn fresh_stored(step: u32, index: u64, hold: Option<Claim>) -> Item {
    Item {
        step,
        from_waiter: false,
        retries: 0,
        decode_started: false,
        hold,
        ready: None,
        stored: Some(St {
            index,
            loc: None,
            heavy: false,
            parts: None,
        }),
        derived: None,
        part: None,
    }
}

fn claim_derived(
    core: &Core,
    job: &ReadJob<'_>,
    synth: Arc<dyn Synthesize>,
    step: u32,
    piece: Rect,
    items: &mut Vec<Item>,
    waiting: &mut Vec<Pending>,
    out: &mut Got,
) {
    let class = synth.cache();
    let key = cached_key(job, synth.as_ref(), piece);
    if key.is_none() {
        if matches!(synth.key(piece), DerivedKey::Region) {
            core.cache(class).count_uncached_region();
        }
        items.push(fresh_derived(step, piece, synth, None));
        return;
    }
    let key = key.unwrap();
    if !job.cache {
        items.push(fresh_derived(step, piece, synth, None));
        return;
    }
    match core.cache(class).claim(key) {
        Claimed::Hit(c) => {
            out.insert(step, c);
        }
        Claimed::Mine(claim) => items.push(fresh_derived(step, piece, synth, Some(claim))),
        Claimed::Theirs(waiter) => waiting.push(Pending {
            step,
            key,
            class,
            waiter: Some(waiter),
            from_waiter: true,
            retries: 0,
            part: None,
            found: None,
            hold: None,
        }),
    }
}

fn fresh_derived(step: u32, piece: Rect, synth: Arc<dyn Synthesize>, hold: Option<Claim>) -> Item {
    Item {
        step,
        from_waiter: false,
        retries: 0,
        decode_started: false,
        hold,
        ready: None,
        stored: None,
        derived: Some(Dv {
            piece,
            synth,
            inputs: None,
            shrink: 0,
            hold: Hold::default(),
        }),
        part: None,
    }
}

fn cached_key(job: &ReadJob<'_>, synth: &dyn Synthesize, piece: Rect) -> Option<ChunkKey> {
    let variant = synth.variant();
    let (kind, index) = match synth.key(piece) {
        DerivedKey::Uncached => return None,
        DerivedKey::Chunk(index) => (ChunkKind::Derived { variant }, index),
        DerivedKey::Region => {
            let index = pack_region(piece)?;
            (ChunkKind::Region { variant }, index)
        }
    };
    Some(ChunkKey {
        slide: job.slide.id,
        image: job.image,
        level: job.level,
        kind,
        index,
    })
}

fn synth_of(job: &ReadJob<'_>, _plan: &Plan, _step: u32) -> Result<Arc<dyn Synthesize>> {
    let (_, _, view) = open_level(job.slide, job.image, job.level)?;
    match view {
        LevelView::Extra { synth } => Ok(synth),
        LevelView::Stored(src) => match &src.layout {
            Layout::Derived(synth) => Ok(Arc::clone(synth)),
            _ => Err(corrupt(
                CorruptKind::Inconsistent,
                "a stored step was planned as derived",
            )),
        },
    }
}

async fn expand(
    items: &mut [Item],
    tables: &Tables<'_>,
    core: &Core,
    job: &ReadJob<'_>,
    depth: &Depth,
    hold: &mut Hold,
) -> Result<bool> {
    let mut progress = false;
    let _claims = tables.need_loop();
    loop {
        // Every piece is asked before anything is fetched: the table bytes all of them miss
        // are one round, not one round per piece.
        let mut need: Option<plan::Need> = None;
        let mut wait: Option<plan::TableWait> = None;
        for item in items.iter_mut() {
            let Some(dv) = item.derived.as_mut() else {
                continue;
            };
            if item.ready.is_some() || dv.inputs.is_some() {
                continue;
            }
            match dv.synth.inputs(dv.piece, tables) {
                Ok(list) => {
                    // A stored input's location is checked as `resolve` checks a step's.
                    for input in &list {
                        if let Input::Stored { level, loc, .. } = input
                            && let Err(e) = plan::check_input_loc(
                                &job.slide.desc,
                                job.image,
                                *level,
                                loc,
                                limits(core, job.slide),
                            )
                        {
                            return Err(fail_piece(&depth.meter, item, e));
                        }
                    }
                    let pixels = dv.piece.size().pixels();
                    depth.meter.work(pixels)?;
                    hold.add(&depth.meter, pixels)?;
                    let inputs: Vec<Inp> = list
                        .into_iter()
                        .map(|input| claim_input(core, job, input))
                        .collect();
                    core.cache(CacheClass::Chunks)
                        .count_hits(wide(inputs.iter().filter(|i| i.ready.is_some()).count()));
                    dv.inputs = Some(inputs);
                    progress = true;
                }
                // duplicates are left to `satisfy`, which drops them in linear time
                Err(PlanError::Need(n)) => match &mut need {
                    None => need = Some(n),
                    Some(all) => all.wants.extend(n.wants),
                },
                // another read builds a table: waited for once every piece was asked
                Err(PlanError::Wait(w)) => {
                    wait.get_or_insert(w);
                }
                Err(PlanError::Fail(e)) => return Err(fail_piece(&depth.meter, item, e)),
            }
        }
        if let Some(w) = wait {
            tables.wait(w).await?;
            progress = true;
            continue;
        }
        if let Some(n) = need {
            satisfy(&job.slide.desc.blobs, tables, n).await?;
            progress = true;
            continue;
        }
        return Ok(progress);
    }
}

fn claim_input(core: &Core, job: &ReadJob<'_>, input: Input) -> Inp {
    match input {
        Input::Stored {
            level,
            kind,
            index,
            loc,
        } => {
            let key = ChunkKey {
                slide: job.slide.id,
                image: job.image,
                level,
                kind,
                index,
            };
            let pixels = u64::from(loc.size.w).saturating_mul(u64::from(loc.size.h));
            let heavy = level_codec(job, level, loc.codec)
                .is_some_and(|codec| pixels >= core.decoders().heavy_pixels(codec));
            let mut inp = Inp {
                spec: InpSpec::Stored { index },
                refused: false,
                hold: None,
                waiter: None,
                loc: Some(loc),
                heavy,
                parts: None,
                ready: None,
                decode_started: false,
                key,
                retries: 0,
            };
            if job.cache {
                match core.cache(CacheClass::Chunks).claim(key) {
                    Claimed::Hit(c) => inp.ready = Some(c),
                    Claimed::Mine(claim) => inp.hold = Some(claim),
                    Claimed::Theirs(waiter) => inp.waiter = Some(waiter),
                }
            }
            inp
        }
        Input::Read {
            level,
            rect,
            alpha,
            reduce,
            fallback,
        } => Inp {
            spec: InpSpec::Read {
                level,
                rect,
                alpha,
                reduce,
                fallback,
            },
            refused: false,
            hold: None,
            waiter: None,
            loc: None,
            heavy: false,
            parts: None,
            ready: None,
            decode_started: false,
            retries: 0,
            key: ChunkKey {
                slide: job.slide.id,
                image: job.image,
                level,
                kind: ChunkKind::Pixels { reduce: 0 },
                index: 0,
            },
        },
    }
}

/// `r` cut into consecutive ranges of `n` bytes at most (one empty range for an empty `r`).
fn windows(r: &Range<u64>, n: u64) -> impl Iterator<Item = Range<u64>> + '_ {
    let n = n.max(1);
    let count = (r.end - r.start).div_ceil(n).max(1);
    (0..count).map(move |k| {
        let a = r.start.saturating_add(k * n).min(r.end);
        a..a.saturating_add(n).min(r.end)
    })
}

/// The bytes of `range` when `blob` holds them all at hand, of exactly its length.
fn held(blob: &dyn Blob, range: &Range<u64>) -> Option<Bytes> {
    blob.try_get(range.clone())
        .filter(|b| b.len() as u64 == range.end - range.start)
}

/// `pieces` merged where they overlap or touch, by start.
fn stretches<'a>(pieces: impl Iterator<Item = &'a Range<u64>>) -> Vec<Range<u64>> {
    let mut v: Vec<Range<u64>> = pieces.cloned().collect();
    v.sort_unstable_by_key(|r| r.start);
    let mut out: Vec<Range<u64>> = Vec::with_capacity(v.len());
    for r in v {
        match out.last_mut() {
            Some(m) if r.start <= m.end => m.end = m.end.max(r.end),
            _ => out.push(r),
        }
    }
    out
}

/// The bytes of `range`, a scan piece, from the stretch (`stretches`, by start, with their
/// bytes `whole`) holding it: a slice, no copy.
fn piece_of(
    stretches: &[Range<u64>],
    whole: &[Option<Bytes>],
    range: &Range<u64>,
) -> Result<Bytes> {
    let k = stretches.partition_point(|s| s.start <= range.start);
    let found = k.checked_sub(1).and_then(|k| {
        let (s, b) = (stretches.get(k)?, whole.get(k)?.as_ref()?);
        let (a, z) = (
            range.start.checked_sub(s.start)?,
            range.end.checked_sub(s.start)?,
        );
        (range.end <= s.end && z <= wide(b.len()))
            .then(|| b.slice(saturating_usize(a)..saturating_usize(z)))
    });
    found.ok_or_else(|| {
        corrupt(
            CorruptKind::Inconsistent,
            "a scan piece outside the stretches read",
        )
    })
}

/// A scan piece from the `parts` its windows were read as. Their blocks are cached now: the
/// piece is a slice of one of them, or put together by the store when it spans several; the
/// windows are put together only when the store let them go meanwhile (a copy of
/// every piece cost a DICOM walk 4 % of its tiles/s and 150 MiB of peak memory).
fn of_windows(blob: &dyn Blob, range: &Range<u64>, parts: &[Bytes]) -> Bytes {
    held(blob, range).unwrap_or_else(|| {
        let mut b = Vec::with_capacity(saturating_usize(range.end - range.start));
        for p in parts {
            b.extend_from_slice(p);
        }
        Bytes::from(b)
    })
}

async fn satisfy(blobs: &[Arc<dyn Blob>], tables: &Tables<'_>, need: plan::Need) -> Result<()> {
    let mut seen: std::collections::HashSet<(u32, u64, u64)> =
        std::collections::HashSet::with_capacity(need.wants.len());
    let mut unique = Vec::with_capacity(need.wants.len());
    for (blob, range) in need.wants {
        // a range named twice (by two pieces, or twice by one) is fetched, pinned and counted
        // once
        if seen.insert((blob.0, range.start, range.end)) {
            unique.push((blob, range));
        }
    }
    // the scan pieces of the last round are dropped, those of this one fitted to the room
    // left; the round is charged unless the pieces as fetched only move scans forward
    let scans = tables
        .begin_round(&mut unique, |wants, scans, room| {
            fit_scans(wants, scans, room);
        })
        .map_err(|err| match err {
            PlanError::Fail(e) => e,
            PlanError::Need(_) | PlanError::Wait(_) => {
                corrupt(CorruptKind::PlanLoop, "a need round returned another need")
            }
        })?;
    // The bytes are counted against `tile_table_bytes` before they are fetched, not after.
    let asked = unique.iter().fold(0u64, |n, (_, r)| {
        n.saturating_add(r.end.saturating_sub(r.start))
    });
    tables.within(asked).map_err(|err| match err {
        PlanError::Fail(e) => e,
        PlanError::Need(_) | PlanError::Wait(_) => {
            corrupt(CorruptKind::PlanLoop, "a limit check asked for tables")
        }
    })?;
    // a scan piece walks bytes the tiles read next (DICOM fragments, restart segments): on a
    // store it is asked for in ranges the store reads through its blocks and keeps
    // whole; any other range, and any range of a local file
    // (nothing keeps its blocks), as it is
    let mut grouped: HashMap<u32, Vec<(Range<u64>, bool)>> = HashMap::new();
    for ((blob, range), scan) in unique.iter().zip(&scans) {
        grouped
            .entry(blob.0)
            .or_default()
            .push((range.clone(), scan.is_some()));
    }
    let mut fetched: HashMap<(u32, u64, u64), Bytes> = HashMap::new();
    for (blob_id, wanted) in grouped {
        let Some(blob) = blobs.get(saturating_usize(u64::from(blob_id))) else {
            return Err(corrupt(
                CorruptKind::OutOfRange,
                format!("blob {blob_id} is not one of this slide's blobs"),
            ));
        };
        let windowed = wanted.iter().any(|(_, scan)| *scan) && !local_file(blob.as_ref());
        // the scan pieces of a store, as stretches of the pieces that overlap or touch (a scan
        // resumes from the last row it kept): each stretch read once, in windows, put together
        // once, and every piece a slice of it, as the store's blocks served such a round
        let stretches = if windowed {
            stretches(wanted.iter().filter(|(_, scan)| *scan).map(|(r, _)| r))
        } else {
            Vec::new()
        };
        let mut ranges = Vec::with_capacity(wanted.len());
        let mut spans = Vec::with_capacity(wanted.len());
        let mut whole: Vec<Option<Bytes>> = Vec::with_capacity(stretches.len());
        let mut cut = Vec::with_capacity(stretches.len());
        for s in &stretches {
            let first = ranges.len();
            // a stretch whose blocks are all cached: a slice of its block when it lies in one
            let at_hand = held(blob.as_ref(), s);
            if at_hand.is_none() {
                ranges.extend(windows(s, METADATA_BLOCK_BYTES));
            }
            whole.push(at_hand);
            cut.push(first..ranges.len());
        }
        for (range, scan) in &wanted {
            let first = ranges.len();
            if !(*scan && windowed) {
                ranges.push(range.clone());
            }
            spans.push(first..ranges.len());
        }
        let got = match read_many(blob.as_ref(), &ranges, Access::Metadata).await {
            Ok(got) => got,
            Err(e) => return Err(tables.fail_claims(e)),
        };
        for ((s, w), c) in stretches.iter().zip(&mut whole).zip(cut) {
            if w.is_none() {
                *w = Some(match &got[c] {
                    [one] => one.clone(),
                    parts => of_windows(blob.as_ref(), s, parts),
                });
            }
        }
        for ((range, scan), span) in wanted.into_iter().zip(spans) {
            let bytes = if scan && windowed {
                piece_of(&stretches, &whole, &range)?
            } else {
                match &got[span] {
                    [one] => one.clone(),
                    _ => {
                        return Err(corrupt(
                            CorruptKind::Inconsistent,
                            "a table range was read as another count of ranges",
                        ));
                    }
                }
            };
            fetched.insert((blob_id, range.start, range.end), bytes);
        }
    }
    for ((blob, range), scan) in unique.into_iter().zip(scans) {
        let Some(bytes) = fetched.get(&(blob.0, range.start, range.end)).cloned() else {
            return Err(corrupt(
                CorruptKind::Inconsistent,
                "a table range was fetched and then missing",
            ));
        };
        let kept = if scan.is_some() {
            // held for the next call only, never remembered: the scan keeps what it finds
            tables.hold(blob, range, bytes)
        } else {
            tables.pin(blob, range.clone(), bytes.clone()).map(|()| {
                tables.remember(blob, range, bytes);
            })
        };
        kept.map_err(|err| match err {
            PlanError::Fail(e) => e,
            PlanError::Need(_) | PlanError::Wait(_) => {
                corrupt(CorruptKind::PlanLoop, "pinning a table asked for another")
            }
        })?;
    }
    Ok(())
}

/// Shortens the scan pieces of a round (`scans`: the range missed in each, `None` for the other
/// wants) so that the round fits `room` bytes of tables: the room left after the other wants is
/// shared among the pieces in proportion to what each asked past its least, the end of the
/// range it missed. A piece keeps its start and is cut to whole lengths of its missed range from
/// there (the scan reads that much at a time), never to end before the missed range does. When
/// the leasts do not fit together, the round serves the pieces whose least fits seven eighths
/// of the room, in order (the rest is left for the tables the served scans build from their
/// pieces while those are held), and leaves the others out: their scans ask again in a later
/// round, from where they were. When not one fits, they are asked as their least and the limit
/// check fails.
fn fit_scans(
    wants: &mut Vec<(BlobId, Range<u64>)>,
    scans: &mut Vec<Option<Range<u64>>>,
    room: u64,
) {
    let len = |r: &Range<u64>| r.end.saturating_sub(r.start);
    // where each scan piece may end at the earliest: past its missed range, and not empty
    let least = |r: &Range<u64>, m: &Range<u64>| m.end.max(r.start.saturating_add(1)).min(r.end);
    let (mut other, mut floor) = (0u64, 0u64);
    for ((_, r), scan) in wants.iter().zip(scans.iter()) {
        match scan {
            Some(m) => floor = floor.saturating_add(least(r, m) - r.start),
            None => other = other.saturating_add(len(r)),
        }
    }
    let room = room.saturating_sub(other);
    // when the leasts do not fit together, an eighth of the room is left for the tables the
    // served scans build from their pieces while those are held
    let room = if floor > room { room - room / 8 } else { room };
    // the pieces whose least fits what the ones before them left
    let mut left = room;
    let keep: Vec<bool> = wants
        .iter()
        .zip(scans.iter())
        .map(|((_, r), scan)| match scan {
            Some(m) => {
                let least = least(r, m) - r.start;
                let fits = least <= left;
                if fits {
                    left -= least;
                }
                fits
            }
            None => true,
        })
        .collect();
    let served = keep
        .iter()
        .zip(scans.iter())
        .any(|(&k, s)| k && s.is_some());
    if served && keep.contains(&false) {
        let mut k = keep.iter();
        wants.retain(|_| k.next() == Some(&true));
        let mut k = keep.iter();
        scans.retain(|_| k.next() == Some(&true));
    }
    let (mut asked, mut floor) = (0u64, 0u64);
    for ((_, r), scan) in wants.iter().zip(scans.iter()) {
        if let Some(m) = scan {
            asked = asked.saturating_add(len(r));
            floor = floor.saturating_add(least(r, m) - r.start);
        }
    }
    let slack = asked - floor;
    if asked <= room || slack == 0 {
        return;
    }
    let spare = room.saturating_sub(floor);
    for ((_, r), scan) in wants.iter_mut().zip(scans.iter()) {
        let Some(m) = scan else { continue };
        let min_end = least(r, m);
        // spare <= slack: the share is at most what the piece asked past its least
        let share = u128::from(r.end - min_end) * u128::from(spare) / u128::from(slack);
        let n = (min_end - r.start).saturating_add(u64::try_from(share).unwrap_or(u64::MAX));
        let unit = len(m).max(1);
        r.end = r.start + (n / unit * unit).max(min_end - r.start);
    }
}

async fn locate(
    core: &Core,
    job: &ReadJob<'_>,
    planned: &Plan,
    tables: &Tables<'_>,
    items: &mut [Item],
    waiting: &mut [Pending],
    grid: Option<Grid>,
    refused: &mut bool,
) -> Result<bool> {
    let mut progress = false;
    let _claims = tables.need_loop();
    loop {
        let mine: Vec<(usize, u32)> = items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                let stored = item.stored.as_ref()?;
                (item.ready.is_none() && stored.loc.is_none()).then_some((i, item.step))
            })
            .collect();
        let theirs = |pending: &&mut Pending| {
            let step = planned.steps.get(saturating_usize(u64::from(pending.step)));
            let what = step.map(|step| &step.what);
            pending.found.is_none() && matches!(what, Some(StepKind::Stored { .. }))
        };
        let mut indices: Vec<u32> = mine.iter().map(|(_, step)| *step).collect();
        indices.extend(
            waiting
                .iter_mut()
                .filter(theirs)
                .map(|pending| pending.step),
        );
        if indices.is_empty() {
            return Ok(progress);
        }
        match plan::resolve(
            &job.slide.desc,
            job.image,
            job.level,
            planned,
            &indices,
            tables,
            core.decoders(),
            limits(core, job.slide),
        ) {
            Ok(mut resolved) => {
                let others = resolved.split_off(mine.len().min(resolved.len()));
                for (pending, found) in waiting.iter_mut().filter(theirs).zip(others) {
                    pending.found = Some(found);
                }
                *refused |= apply_resolved(core, job, planned, items, &mine, resolved, grid)?;
                return Ok(true);
            }
            Err(PlanError::Need(n)) => {
                satisfy(&job.slide.desc.blobs, tables, n).await?;
                progress = true;
            }
            Err(PlanError::Wait(w)) => {
                tables.wait(w).await?;
                progress = true;
            }
            Err(PlanError::Fail(e)) => return Err(e),
        }
    }
}

fn apply_resolved(
    core: &Core,
    job: &ReadJob<'_>,
    planned: &Plan,
    items: &mut [Item],
    mine: &[(usize, u32)],
    resolved: Vec<Resolved>,
    grid: Option<Grid>,
) -> Result<bool> {
    let mut refused = false;
    for ((i, _), one) in mine.iter().zip(resolved) {
        match one {
            Resolved::Stored { loc, heavy } => {
                let item = &mut items[*i];
                // a chunk of a codec that decodes no region (a level of several codecs) is
                // decoded whole, and claimed as `claim_stored` claims it, so the next read
                // paints it from the cache
                if item.part.is_some()
                    && !level_codec(job, job.level, loc.codec)
                        .is_some_and(|codec| core.decoders().decodes_regions(codec))
                {
                    item.part = None;
                    let key = planned
                        .steps
                        .get(saturating_usize(u64::from(item.step)))
                        .map(|s| s.key);
                    if let Some(key) = key.filter(|_| job.cache && item.hold.is_none()) {
                        match core.cache(CacheClass::Chunks).claim(key) {
                            Claimed::Hit(c) => {
                                core.cache(CacheClass::Chunks).count_hits(1);
                                item.stored = None;
                                item.ready = Some(c);
                                continue;
                            }
                            Claimed::Mine(claim) => item.hold = Some(claim),
                            // another read is decoding it: this one decodes it too, uncached
                            Claimed::Theirs(_) => {}
                        }
                    }
                }
                // a part is worth a hand-off as a chunk of its size is
                let heavy = match item.part {
                    Some(part) => level_codec(job, job.level, loc.codec).is_some_and(|codec| {
                        part.size().pixels() >= core.decoders().heavy_pixels(codec)
                    }),
                    None => heavy,
                };
                let stored = item.stored.as_mut().ok_or_else(|| {
                    corrupt(CorruptKind::Inconsistent, "a stored step lost its state")
                })?;
                stored.loc = Some(loc);
                stored.heavy = heavy;
            }
            // A reduced read of a window holding a chunk the level rebuilds is refused, as the
            // old reduced plans refused it: the caller reads the window whole instead. The
            // chunk's claim gets the refusal; the read's other chunks are produced and
            // published as usual (a read of a window without it takes them), then the read
            // fails with the refusal.
            Resolved::Missing if job.reduce > 0 && missing_refuses_reduce(job) => {
                let item = &mut items[*i];
                item.part = None;
                let refusal = InvalidRequest::Reduce { shift: job.reduce }.into();
                let _ = publish_held(&mut item.hold, Err(refusal));
                item.stored = None;
                item.ready = Some(Arc::new(Chunk::Absent));
                refused = true;
            }
            Resolved::Missing => {
                // nothing stored: the cell is rebuilt or left to the background, whole
                items[*i].part = None;
                if let Some(synth) = derive_missing(job) {
                    let index = items[*i].stored.as_ref().map(|s| s.index).unwrap_or(0);
                    let piece = grid.and_then(|g| cell_rect(&g, index)).unwrap_or_default();
                    items[*i].stored = None;
                    items[*i].derived = Some(Dv {
                        piece,
                        synth,
                        inputs: None,
                        shrink: 0,
                        hold: Hold::default(),
                    });
                } else {
                    publish_absent(&mut items[*i])?;
                }
            }
        }
    }
    Ok(refused)
}

fn derive_missing(job: &ReadJob<'_>) -> Option<Arc<dyn Synthesize>> {
    let src = level_src(job, job.level)?;
    match &src.missing {
        Missing::Derive(synth) => Some(Arc::clone(synth)),
        Missing::Background | Missing::BackgroundNoReduce => None,
    }
}

/// The job's level refuses a reduced read of a window holding a chunk it does not store.
fn missing_refuses_reduce(job: &ReadJob<'_>) -> bool {
    level_src(job, job.level).is_some_and(|src| {
        matches!(
            src.missing,
            Missing::Derive(_) | Missing::BackgroundNoReduce
        )
    })
}

fn publish_absent(item: &mut Item) -> Result<()> {
    if let Some(claim) = item.hold.take() {
        match claim.publish(Ok(Chunk::Absent)) {
            Ok(c) => item.ready = Some(c),
            Err(e) => return Err(arc_err(e)),
        }
    } else {
        item.ready = Some(Arc::new(Chunk::Absent));
    }
    Ok(())
}

fn arc_err(arc: Arc<Error>) -> Error {
    match Arc::try_unwrap(arc) {
        Ok(err) => err,
        Err(err) => Error::Shared(err),
    }
}

/// Fetches every located chunk not fetched yet, the read's items and their stored inputs. Each
/// gets its parts, one per range of its location: a location of no ranges (an iSyntax tile
/// without codeblocks) gets none and is decoded as it is. Left unfetched, its claim would never
/// be published, and a piece of the same read waiting on that chunk would wait forever
/// (invariant I5).
/// A chunk's parts as they are fetched: a slot per range.
type Parts = Vec<Option<Bytes>>;

/// The bytes one blob is asked for in one batch from which its ranges are looked over for those
/// it would give several times: a read of a few chunks asks for less and pays nothing.
const SHARED_FROM: u64 = 16 << 20;

/// How many times over the ranges of such a batch may cover the bytes they name, identical ranges
/// counted once. The chunks of a file do not overlap, or by the few bytes a writer rounds up; a
/// source that copies (a store, a file not mapped) allocates each range it is asked for.
const OVERLAP: u64 = 4;

async fn fetch(job: &ReadJob<'_>, access: Access, items: &mut [Item]) -> Result<bool> {
    enum At {
        Item(usize, usize),
        Input(usize, usize),
    }
    // what each range fetched is for: a chunk's slot (an index in `item_parts` or
    // `input_parts`) and its range there, and where it is in its blob's request (`asks`)
    let mut wants: Vec<(At, usize, usize)> = Vec::new();
    // the parts of each chunk fetched, a slot per range: by item, and by (item, input)
    let mut item_parts: Vec<(usize, Parts)> = Vec::new();
    let mut input_parts: Vec<((usize, usize), Parts)> = Vec::new();
    // one request per blob: its ranges in the order wanted (a read names one blob or a few)
    let mut asks: Vec<(u32, Vec<Range<u64>>)> = Vec::new();
    let mut ask = |blob: u32, range: Range<u64>| -> (usize, usize) {
        let a = match asks.iter().position(|(b, _)| *b == blob) {
            Some(a) => a,
            None => {
                asks.push((blob, Vec::new()));
                asks.len() - 1
            }
        };
        asks[a].1.push(range);
        (a, asks[a].1.len() - 1)
    };
    for (i, item) in items.iter().enumerate() {
        if item.ready.is_some() {
            continue;
        }
        if let Some(stored) = &item.stored
            && stored.parts.is_none()
            && let Some(loc) = &stored.loc
        {
            let k = item_parts.len();
            item_parts.push((i, vec![None; loc.ranges.len()]));
            for (r, range) in loc.ranges.iter().cloned().enumerate() {
                let (a, n) = ask(loc.blob.0, range);
                wants.push((At::Item(k, r), a, n));
            }
        }
        if let Some(dv) = &item.derived
            && let Some(inputs) = &dv.inputs
        {
            for (j, inp) in inputs.iter().enumerate() {
                // A waiter does not fetch the chunk another read owns. Fetching it
                // would decode it too, so a shared input would be produced twice.
                if inp.ready.is_some() || inp.parts.is_some() || inp.waiter.is_some() {
                    continue;
                }
                if let Some(loc) = &inp.loc {
                    let k = input_parts.len();
                    input_parts.push(((i, j), vec![None; loc.ranges.len()]));
                    for (r, range) in loc.ranges.iter().cloned().enumerate() {
                        let (a, n) = ask(loc.blob.0, range);
                        wants.push((At::Input(k, r), a, n));
                    }
                }
            }
        }
    }
    if item_parts.is_empty() && input_parts.is_empty() {
        return Ok(false);
    }
    // chunks may name the same bytes (one blank tile stored once): past `SHARED_FROM` each range
    // is asked for once, and `places` holds, by blob, where each one wanted is in the request
    let mut places: Vec<Vec<usize>> = Vec::new();
    for (blob_id, ranges) in &mut asks {
        let mut place = Vec::new();
        let bytes = |ranges: &[Range<u64>]| {
            ranges
                .iter()
                .fold(0u64, |sum, r| sum.saturating_add(r.end - r.start))
        };
        if ranges.len() > 1 && bytes(ranges) > SHARED_FROM {
            let mut order: Vec<usize> = (0..ranges.len()).collect();
            order.sort_unstable_by_key(|&i| (ranges[i].start, ranges[i].end));
            let mut once: Vec<Range<u64>> = Vec::new();
            place.resize(ranges.len(), 0);
            // the bytes named, each counted once, and the end of those counted
            let (mut named, mut upto) = (0u64, 0u64);
            for i in order {
                let r = &ranges[i];
                if once.last() != Some(r) {
                    named += r.end.saturating_sub(upto.max(r.start));
                    upto = upto.max(r.end);
                    once.push(r.clone());
                }
                place[i] = once.len() - 1;
            }
            let asked = bytes(&once);
            if asked > named.saturating_mul(OVERLAP) {
                return Err(corrupt(
                    CorruptKind::Inconsistent,
                    format!(
                        "chunks of a read ask blob {blob_id} for {asked} bytes in ranges that \
                         overlap, of {named} bytes"
                    ),
                ));
            }
            // nothing named twice: asked for in the order wanted
            if once.len() < ranges.len() {
                *ranges = once;
            } else {
                place.clear();
            }
        }
        places.push(place);
    }
    let mut blobs = Vec::with_capacity(asks.len());
    for (blob_id, _) in &asks {
        let Some(blob) = job
            .slide
            .desc
            .blobs
            .get(saturating_usize(u64::from(*blob_id)))
        else {
            return Err(corrupt(
                CorruptKind::OutOfRange,
                format!("blob {blob_id} is not one of this slide's blobs"),
            ));
        };
        blobs.push(blob.as_ref());
    }
    // One request batch per blob, all in the air together: a read over several data files
    // (MIRAX) waits for the slowest, not for their sum.
    let replies = join_all(
        asks.iter()
            .zip(&blobs)
            .map(|((_, ranges), blob)| read_many(*blob, ranges, access)),
    )
    .await;
    let mut got = Vec::with_capacity(replies.len());
    for bytes in replies {
        got.push(bytes?);
    }
    for (at, a, n) in wants {
        let n = places.get(a).and_then(|p| p.get(n)).copied().unwrap_or(n);
        let bytes = got.get(a).and_then(|b| b.get(n)).cloned().ok_or_else(|| {
            corrupt(
                CorruptKind::Inconsistent,
                "a chunk range was fetched and then missing",
            )
        })?;
        let slot = match at {
            At::Item(k, r) => item_parts.get_mut(k).and_then(|(_, p)| p.get_mut(r)),
            At::Input(k, r) => input_parts.get_mut(k).and_then(|(_, p)| p.get_mut(r)),
        };
        if let Some(slot) = slot {
            *slot = Some(bytes);
        }
    }
    for (i, parts) in item_parts {
        if let Some(stored) = items[i].stored.as_mut() {
            stored.parts = Some(parts.into_iter().flatten().collect());
        }
    }
    for ((i, j), parts) in input_parts {
        if let Some(inp) = items[i]
            .derived
            .as_mut()
            .and_then(|d| d.inputs.as_mut())
            .and_then(|inps| inps.get_mut(j))
        {
            inp.parts = Some(parts.into_iter().flatten().collect());
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn decode(
    core: &Core,
    job: &ReadJob<'_>,
    mode: Mode,
    depth: &Depth,
    planned: &Plan,
    items: &mut [Item],
    hold: &mut Hold,
    active: Option<&ActiveRead>,
) -> Result<bool> {
    struct Work {
        item: usize,
        input: Option<usize>,
        heavy: bool,
    }
    let mut work = Vec::new();
    let mut jobs = Vec::new();
    for (i, item) in items.iter_mut().enumerate() {
        if item.ready.is_some() || item.decode_started {
            continue;
        }
        let ready = {
            let Some(stored) = item.stored.as_mut() else {
                continue;
            };
            let Some(parts) = stored.parts.take() else {
                continue;
            };
            let loc = stored.loc.clone().ok_or_else(|| {
                corrupt(CorruptKind::Inconsistent, "a fetched chunk has no location")
            })?;
            Some((stored.index, stored.heavy, loc, parts))
        };
        let Some((index, heavy, loc, parts)) = ready else {
            continue;
        };
        let reduce = planned
            .steps
            .get(saturating_usize(u64::from(item.step)))
            .map(|s| kind_reduce(s.key.kind))
            .unwrap_or(job.reduce);
        item.decode_started = true;
        meter::charge(
            &depth.meter,
            hold,
            limits(core, job.slide),
            codec_of(job, job.level, loc.codec)?,
            (loc.size, item.part, reduce),
        )?;
        jobs.push(stored_job(
            job, job.level, index, &loc, parts, reduce, item.part,
        )?);
        work.push(Work {
            item: i,
            input: None,
            heavy,
        });
    }
    for (i, item) in items.iter_mut().enumerate() {
        let Some(dv) = item.derived.as_mut() else {
            continue;
        };
        let Some(inputs) = dv.inputs.as_mut() else {
            continue;
        };
        for (j, inp) in inputs.iter_mut().enumerate() {
            if inp.ready.is_some() || inp.decode_started || inp.waiter.is_some() {
                continue;
            }
            let InpSpec::Stored { index } = inp.spec else {
                continue;
            };
            let Some(parts) = inp.parts.take() else {
                continue;
            };
            let loc = inp.loc.clone().ok_or_else(|| {
                corrupt(CorruptKind::Inconsistent, "a fetched input has no location")
            })?;
            let heavy = inp.heavy;
            let level = inp.key.level;
            let reduce = kind_reduce(inp.key.kind);
            inp.decode_started = true;
            meter::charge(
                &depth.meter,
                &mut dv.hold,
                limits(core, job.slide),
                codec_of(job, level, loc.codec)?,
                (loc.size, None, reduce),
            )?;
            jobs.push(stored_job(job, level, index, &loc, parts, reduce, None)?);
            work.push(Work {
                item: i,
                input: Some(j),
                heavy,
            });
        }
    }
    if jobs.is_empty() {
        return Ok(false);
    }
    let heavy: Vec<bool> = work.iter().map(|w| w.heavy).collect();
    let decoded = run_many(core, mode, jobs, &heavy, active).await;
    // Every result is published before an error is returned: a chunk that decoded is not
    // left to abandon, and every claim's waiters learn their outcome now.
    let mut first_err = None;
    for (w, chunk) in work.into_iter().zip(decoded) {
        if let Some(j) = w.input {
            let inp = &mut items[w.item]
                .derived
                .as_mut()
                .unwrap()
                .inputs
                .as_mut()
                .unwrap()[j];
            match publish_held(&mut inp.hold, chunk) {
                Ok(arc) => inp.ready = Some(arc),
                Err(err) => {
                    let err = fail_piece(&depth.meter, &mut items[w.item], err);
                    first_err.get_or_insert(err);
                }
            }
            continue;
        }
        // a chunk stored but not there (a JPEG tile whose marker an Aperio scanner overwrote):
        // derived as a missing chunk is, under its claim, when the level derives them
        if let Ok(Chunk::Absent) = chunk
            && let Some(synth) = derive_missing(job)
        {
            let item = &mut items[w.item];
            let index = item.stored.as_ref().map(|s| s.index).unwrap_or(0);
            item.stored = None;
            item.decode_started = false;
            // the whole cell is rebuilt
            item.part = None;
            // the whole cell at full size, shrunk afterwards when the read is reduced (the
            // tile rendered, then its box mean taken)
            item.derived = Some(Dv {
                piece: full_cell(job, index).unwrap_or_default(),
                synth,
                inputs: None,
                shrink: job.reduce,
                hold: Hold::default(),
            });
            continue;
        }
        match publish_held(&mut items[w.item].hold, chunk) {
            Ok(arc) => items[w.item].ready = Some(arc),
            Err(err) if items[w.item].from_waiter => {
                first_err.get_or_insert(Error::Shared(Arc::new(err)));
            }
            Err(err) => {
                first_err.get_or_insert(err);
            }
        }
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(true),
    }
}

fn kind_reduce(kind: ChunkKind) -> u8 {
    match kind {
        ChunkKind::Pixels { reduce } => reduce,
        _ => 0,
    }
}

fn stored_job(
    job: &ReadJob<'_>,
    level: u16,
    index: u64,
    loc: &Loc,
    parts: Vec<Bytes>,
    reduce: u8,
    region: Option<Rect>,
) -> Result<DecodeJob> {
    let codec = codec_of(job, level, loc.codec)?.clone();
    Ok(DecodeJob::Stored {
        codec,
        parts,
        req: DecodeReq {
            region,
            reduce,
            expect: loc.size,
            at: ChunkAt {
                image: job.image,
                level,
                index,
            },
        },
        limits: job.slide.limits.clone(),
    })
}

fn level_src<'a>(job: &'a ReadJob<'_>, level: u16) -> Option<&'a LevelSource> {
    job.slide
        .desc
        .images
        .get(usize::from(job.image))?
        .levels
        .get(usize::from(level))
}

fn level_codec<'a>(
    job: &'a ReadJob<'_>,
    level: u16,
    codec: u16,
) -> Option<&'a crate::core::source::Codec> {
    level_src(job, level)?.codecs.get(usize::from(codec))
}

/// [`level_codec`], of a chunk that was located: its codec is on the level.
fn codec_of<'a>(
    job: &'a ReadJob<'_>,
    level: u16,
    codec: u16,
) -> Result<&'a crate::core::source::Codec> {
    level_codec(job, level, codec).ok_or_else(|| {
        corrupt(
            CorruptKind::Inconsistent,
            format!("codec {codec} is not on level {level}"),
        )
    })
}

fn publish_held(
    hold: &mut Option<Claim>,
    result: std::result::Result<Chunk, Error>,
) -> Result<Arc<Chunk>> {
    if let Some(claim) = hold.take() {
        claim.publish(result).map_err(arc_err)
    } else {
        result.and_then(Chunk::checked).map(Arc::new)
    }
}

async fn fill_reads(
    core: &Core,
    job: &ReadJob<'_>,
    mode: Mode,
    depth: Depth,
    active: Option<&ActiveRead>,
    cancel: &AtomicBool,
    items: &mut [Item],
) -> Result<bool> {
    let pending: Vec<(usize, usize)> = items
        .iter()
        .enumerate()
        .filter_map(|(i, item)| {
            let dv = item.derived.as_ref()?;
            let inputs = dv.inputs.as_ref()?;
            Some(
                inputs
                    .iter()
                    .enumerate()
                    .filter(|(_, inp)| {
                        matches!(inp.spec, InpSpec::Read { .. }) && inp.ready.is_none()
                    })
                    .map(|(j, _)| (i, j))
                    .collect::<Vec<_>>(),
            )
        })
        .flatten()
        .collect();
    if pending.is_empty() {
        return Ok(false);
    }
    // Every nested read in one pass (one pass per nested read made a derived level quadratic in
    // its pieces), and the piece a nested read completes is composed and published before the
    // next one starts, as that one may wait for another read (invariant I3). The inputs of a
    // piece are read in order, so a fallback sees the input before it done.
    let mut ran = false;
    let depth = depth.deeper();
    for (i, j) in pending {
        // a dropped Pool read stops between nested reads, not after all of them
        if cancel.load(Ordering::Acquire) && listeners(&items[i]) == 0 {
            continue;
        }
        let inputs = items[i].derived.as_ref().and_then(|d| d.inputs.as_ref());
        let Some(InpSpec::Read {
            level,
            rect,
            alpha,
            reduce,
            fallback,
        }) = inputs.and_then(|l| l.get(j)).map(|inp| &inp.spec)
        else {
            continue;
        };
        let (level, rect, alpha, reduce, fallback) = (*level, *rect, *alpha, *reduce, *fallback);
        ran = true;
        // a fallback is read only after a refused reduced read; else it stands for nothing
        let read_it = !fallback
            || j.checked_sub(1)
                .and_then(|before| inputs.and_then(|l| l.get(before)))
                .is_some_and(|inp| inp.refused);
        if read_it {
            depth.meter.work(rect.size().pixels())?;
        }
        let (chunk, refused) = if read_it {
            let nested = ReadJob {
                slide: job.slide,
                image: job.image,
                level,
                rect,
                reduce,
                cache: job.cache,
            };
            // The nested read keeps this read's mode: in `Pool` mode its decodes are jobs too.
            match boxed_buf(core, &nested, mode, depth.clone(), active, alpha).await {
                Ok(chunk) => (chunk, false),
                Err(e) if reduce > 0 && refuses_reduce(&e) => (Arc::new(Chunk::Absent), true),
                Err(e) => return Err(fail_piece(&depth.meter, &mut items[i], e)),
            }
        } else {
            (Arc::new(Chunk::Absent), false)
        };
        let dv = items[i].derived.as_mut().unwrap();
        if let Some(size) = chunk.size() {
            dv.hold.add(&depth.meter, size.pixels())?;
        }
        let inp = &mut dv.inputs.as_mut().unwrap()[j];
        inp.ready = Some(chunk);
        inp.refused = refused;
        compose_some(core, job, mode, items, Some(i), active).await?;
    }
    Ok(ran)
}

/// The window a nested read painted, as a chunk of the level's samples: 16-bit windows hold
/// native-endian samples (`band_paints`).
fn chunk_from_buf(size: Size, buf: Vec<u8>, layout: SampleLayout) -> Result<Chunk> {
    match layout.sample {
        SampleType::U8 => Chunk::U8 {
            size,
            layout,
            data: PoolBuf::detached(buf),
        },
        SampleType::U16 => Chunk::U16 {
            size,
            layout,
            data: PoolBuf::detached(
                buf.as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&b| u16::from_ne_bytes(b))
                    .collect(),
            ),
        },
    }
    .checked()
}

async fn compose(
    core: &Core,
    job: &ReadJob<'_>,
    mode: Mode,
    items: &mut [Item],
    active: Option<&ActiveRead>,
) -> Result<bool> {
    compose_some(core, job, mode, items, None, active).await
}

/// Composes every piece whose inputs are all present, or only item `only`: a nested read
/// composes the one piece it completed without a scan of every item.
async fn compose_some(
    core: &Core,
    job: &ReadJob<'_>,
    mode: Mode,
    items: &mut [Item],
    only: Option<usize>,
    active: Option<&ActiveRead>,
) -> Result<bool> {
    let mut work: Vec<(usize, DecodeJob)> = Vec::new();
    // `only` is looked at directly: a scan of every item per nested read was quadratic again
    let (from, to) = match only {
        Some(i) => (i, i.saturating_add(1).min(items.len())),
        None => (0, items.len()),
    };
    for (i, item) in items.iter().enumerate().take(to).skip(from) {
        if item.ready.is_some() {
            continue;
        }
        let Some(dv) = &item.derived else {
            continue;
        };
        let Some(inputs) = &dv.inputs else {
            continue;
        };
        if inputs.iter().any(|inp| inp.ready.is_none()) {
            continue;
        }
        let got = inputs
            .iter()
            .map(|inp| Arc::clone(inp.ready.as_ref().unwrap()))
            .collect();
        work.push((i, compose_job(dv, got, job.slide.limits.clone())));
    }
    if work.is_empty() {
        return Ok(false);
    }
    let heavy = vec![true; work.len()];
    let (at, jobs): (Vec<usize>, Vec<DecodeJob>) = work.into_iter().unzip();
    let decoded = run_many(core, mode, jobs, &heavy, active).await;
    // As in `decode`: publish every piece, then return the first error.
    let mut first_err = None;
    for (i, chunk) in at.into_iter().zip(decoded) {
        items[i].decode_started = true;
        if let Some(dv) = items[i].derived.as_mut() {
            // its inputs are held for it alone
            dv.inputs = Some(Vec::new());
            dv.hold = Hold::default();
        }
        match publish_held(&mut items[i].hold, chunk) {
            Ok(arc) => items[i].ready = Some(arc),
            Err(err) => {
                first_err.get_or_insert(err);
            }
        }
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(true),
    }
}

async fn run_many(
    core: &Core,
    mode: Mode,
    jobs: Vec<DecodeJob>,
    heavy: &[bool],
    active: Option<&ActiveRead>,
) -> Vec<std::result::Result<Chunk, Error>> {
    if jobs.is_empty() {
        return Vec::new();
    }
    let pool = core.pool();
    if mode == Mode::Here {
        return jobs.into_iter().map(|job| pool.run_now(job)).collect();
    }
    let tuning = core.tuning();
    let submit_all =
        mode == Mode::Pool || decode_on_pool(pool.active(), pool.threads(), tuning, false);
    // A `Caller` read queued on the pool (more reads than threads) hands its decodes over in one
    // batch, run in order on one pool thread. A job
    // per chunk cost a queued job, a wake and a wait each (MIRAX random warm, laptop: 0.89 of the
    // earlier speed with a job per chunk, 0.96 with a batch).
    if submit_all && mode == Mode::Caller && jobs.len() > 1 {
        let n = jobs.len();
        let mut out = pool.submit_batch_for(jobs, active).await;
        out.truncate(n);
        while out.len() < n {
            out.push(Err(corrupt(
                CorruptKind::Inconsistent,
                "a decode produced nothing",
            )));
        }
        return out;
    }
    if submit_all {
        let tickets: Vec<_> = jobs
            .into_iter()
            .map(|job| pool.submit_for(job, active))
            .collect();
        let mut out = Vec::with_capacity(tickets.len());
        for ticket in tickets {
            out.push(ticket.await);
        }
        return out;
    }
    // Heavy chunks fan out while a pool thread is idle (the decodes running now and this one
    // leave a slot), and always from a lane: its thread runs other reads' futures too (cache
    // hits, reads waiting on this one's chunks), which wait behind every decode it runs inline
    // but not behind a queued one; its decodes still take the pool's slots.
    let fan = (mode == Mode::Lane || fan_out(pool.busy() + 1, pool.threads(), tuning))
        && tuning.fan_out
        && jobs.len() > 1
        && heavy.iter().any(|h| *h);
    if !fan {
        return jobs.into_iter().map(|job| pool.run_inline(job)).collect();
    }
    // Queue all but one heavy job, decode that one here, then help with whatever no pool
    // thread has started. Helping first would take every job back from the pool
    // before its threads wake.
    let n = jobs.len();
    let mut first = None;
    let mut rest = Vec::new();
    for (i, job) in jobs.into_iter().enumerate() {
        if first.is_none() && heavy.get(i).copied().unwrap_or(false) {
            first = Some((i, job));
        } else {
            rest.push((i, pool.submit_for(job, active)));
        }
    }
    let mut placed: Vec<Option<std::result::Result<Chunk, Error>>> = (0..n).map(|_| None).collect();
    if let Some((i, job)) = first {
        placed[i] = Some(pool.run_inline(job));
    }
    for (_, ticket) in &rest {
        ticket.try_run_inline();
    }
    for (i, ticket) in rest {
        placed[i] = Some(ticket.await);
    }
    placed
        .into_iter()
        .map(|c| {
            c.unwrap_or_else(|| {
                Err(corrupt(
                    CorruptKind::Inconsistent,
                    "a decode produced nothing",
                ))
            })
        })
        .collect()
}

/// The chunks of a read's steps, by step. A step whose chunk is a part of its chunk (a region
/// decode, [`part_boxes`]) has the corner of that part in `parts`, by step: its paints are moved
/// by it.
#[derive(Default)]
struct Got {
    chunks: Vec<Option<Arc<Chunk>>>,
    parts: Vec<Option<Point>>,
    /// The chunks this read made, given back once they are painted.
    hold: Hold,
}

impl Got {
    fn with_steps(n: usize) -> Got {
        Got {
            chunks: Vec::with_capacity(n),
            parts: Vec::new(),
            hold: Hold::default(),
        }
    }

    fn insert(&mut self, step: u32, chunk: Arc<Chunk>) {
        let i = saturating_usize(u64::from(step));
        if i >= self.chunks.len() {
            self.chunks.resize(i.saturating_add(1), None);
        }
        self.chunks[i] = Some(chunk);
        // the whole chunk: its paints are not moved
        if let Some(corner) = self.parts.get_mut(i) {
            *corner = None;
        }
    }

    /// `chunk`, the part of step `step`'s chunk whose pixel (0, 0) is the chunk's `corner`.
    fn insert_part(&mut self, step: u32, chunk: Arc<Chunk>, corner: Point) {
        self.insert(step, chunk);
        let i = saturating_usize(u64::from(step));
        if i >= self.parts.len() {
            self.parts.resize(i.saturating_add(1), None);
        }
        self.parts[i] = Some(corner);
    }

    fn get(&self, step: u32) -> Option<&Arc<Chunk>> {
        self.chunks.get(saturating_usize(u64::from(step)))?.as_ref()
    }

    fn remove(&mut self, step: u32) -> Option<Arc<Chunk>> {
        self.chunks
            .get_mut(saturating_usize(u64::from(step)))?
            .take()
    }

    /// `paint` from its step's chunk as held. From a part: moved by the part's corner, and cut
    /// where it starts before the part (outside the window, which the part covers).
    fn placed(&self, paint: &plan::Paint) -> plan::Paint {
        let Some(Some(corner)) = self.parts.get(saturating_usize(u64::from(paint.step))) else {
            return *paint;
        };
        let cut = |src: i64, at: i64| u32::try_from(at.saturating_sub(src)).unwrap_or(0);
        let (dx, dy) = (cut(paint.src.x, corner.x), cut(paint.src.y, corner.y));
        plan::Paint {
            step: paint.step,
            dst: Rect {
                x: paint.dst.x.saturating_add(i64::from(dx)),
                y: paint.dst.y.saturating_add(i64::from(dy)),
                w: paint.dst.w.saturating_sub(dx),
                h: paint.dst.h.saturating_sub(dy),
            },
            src: Point {
                x: paint
                    .src
                    .x
                    .saturating_add(i64::from(dx))
                    .saturating_sub(corner.x),
                y: paint
                    .src
                    .y
                    .saturating_add(i64::from(dy))
                    .saturating_sub(corner.y),
            },
        }
    }

    /// The steps that have their chunk.
    fn steps(&self) -> impl Iterator<Item = u32> + '_ {
        (0u32..)
            .zip(&self.chunks)
            .filter_map(|(step, c)| c.as_ref().map(|_| step))
    }
}

fn harvest(items: &mut Vec<Item>, out: &mut Got) {
    items.retain_mut(|item| match item.ready.take() {
        Some(c) => {
            match item.part {
                Some(part) => out.insert_part(
                    item.step,
                    c,
                    Point {
                        x: part.x,
                        y: part.y,
                    },
                ),
                None => out.insert(item.step, c),
            }
            false
        }
        None => true,
    });
}

fn abandon(items: &mut Vec<Item>) {
    items.retain(|item| item.decode_started || listeners(item) > 0);
}

fn listeners(item: &Item) -> usize {
    item.hold.as_ref().map(Claim::listeners).unwrap_or(0)
}

fn next_input_waiter(items: &mut [Item]) -> Option<(usize, usize)> {
    for (i, item) in items.iter().enumerate() {
        let Some(dv) = &item.derived else {
            continue;
        };
        let Some(inputs) = &dv.inputs else {
            continue;
        };
        for (j, inp) in inputs.iter().enumerate() {
            if inp.waiter.is_some() {
                return Some((i, j));
            }
        }
    }
    None
}

/// Waits for a chunk another read is producing, with this read parked (not counted by the
/// decode rule) for the wait. A `Caller` read blocks its own thread; a `Pool` producer awaits,
/// so it never blocks a thread of the spawner. There is no deadline: every claim resolves,
/// so the wait ends when the claim does.
async fn wait_waiter(mode: Mode, active: Option<&ActiveRead>, waiter: Waiter) -> Outcome {
    let _parked = active.map(ActiveRead::parked);
    let waiter = if mode == Mode::Caller {
        match wait_caller(waiter) {
            Ok(outcome) => return outcome,
            Err(waiter) => waiter,
        }
    } else {
        waiter
    };
    waiter.await
}

fn apply_input_outcome(
    item: &mut Item,
    input_i: usize,
    outcome: Outcome,
    core: &Core,
    job: &ReadJob<'_>,
) -> Result<()> {
    let inp = &mut item.derived.as_mut().unwrap().inputs.as_mut().unwrap()[input_i];
    match outcome {
        Outcome::Ready(c) => {
            inp.waiter = None;
            inp.ready = Some(c);
            Ok(())
        }
        Outcome::Failed(err) => reclaim_input(inp, core, job, Some(err)),
        // a dropped or panicking owner: claimed again, not counted (as for a step)
        Outcome::Abandoned => reclaim_input(inp, core, job, None),
    }
}

/// The producer failed (`failed`: counted, a bounded number of times, then the error is
/// surfaced) or gave up (`None`: a dropped or panicking owner, not counted). Claim the input
/// again. Decoding it without a claim would race the next owner.
fn reclaim_input(
    inp: &mut Inp,
    core: &Core,
    job: &ReadJob<'_>,
    failed: Option<Arc<Error>>,
) -> Result<()> {
    if let Some(err) = failed {
        if inp.retries >= 2 {
            return Err(Error::Shared(err));
        }
        inp.retries += 1;
    }
    inp.waiter = None;
    inp.hold = None;
    inp.parts = None;
    inp.decode_started = false;
    inp.ready = None;
    if !job.cache {
        return Ok(());
    }
    match core.cache(CacheClass::Chunks).claim(inp.key) {
        Claimed::Hit(c) => inp.ready = Some(c),
        Claimed::Mine(claim) => inp.hold = Some(claim),
        Claimed::Theirs(waiter) => inp.waiter = Some(waiter),
    }
    Ok(())
}

/// The pixels the read counts as held for an input it waited for: those it counts for one it
/// makes. 0 when the wait gave no chunk: the read makes it, and counts it then.
fn waited_input_pixels(core: &Core, job: &ReadJob<'_>, inp: &Inp) -> Result<u64> {
    let (Some(_), Some(loc)) = (&inp.ready, &inp.loc) else {
        return Ok(0);
    };
    Ok(meter::held(
        limits(core, job.slide),
        codec_of(job, inp.key.level, loc.codec)?,
        (loc.size, None, kind_reduce(inp.key.kind)),
    ))
}

/// Counts the chunks other reads make as held, before this read decodes its own: past its limit,
/// it is refused at once. A chunk that is composed counts without its inputs, which the other
/// read holds. Any other counts as one that this read decodes.
///
/// # Errors
///
/// The read holds all it may, or a chunk names a codec the level does not have.
fn hold_waited(
    core: &Core,
    job: &ReadJob<'_>,
    planned: &Plan,
    grid: Option<Grid>,
    meter: &Arc<Meter>,
    waiting: &mut [Pending],
) -> Result<()> {
    for pending in waiting.iter_mut().filter(|pending| pending.hold.is_none()) {
        let step = planned.steps.get(saturating_usize(u64::from(pending.step)));
        let pixels = match (step.map(|step| &step.what), &pending.found) {
            (Some(StepKind::Derived { piece }), _) => piece.size().pixels(),
            (Some(StepKind::Stored { .. }), Some(Resolved::Stored { loc, .. })) => {
                let codec = codec_of(job, job.level, loc.codec)?;
                // a chunk of a codec that decodes no region is decoded whole
                let part = pending
                    .part
                    .filter(|_| core.decoders().decodes_regions(codec));
                meter::held(limits(core, job.slide), codec, (loc.size, part, job.reduce))
            }
            // the read is refused for this chunk, unless the other read makes it
            (Some(StepKind::Stored { .. }), Some(Resolved::Missing))
                if job.reduce > 0 && missing_refuses_reduce(job) =>
            {
                0
            }
            // rebuilt as a piece of the size of its cell
            (Some(StepKind::Stored { chunk }), Some(Resolved::Missing))
                if derive_missing(job).is_some() =>
            {
                grid.and_then(|g| cell_rect(&g, *chunk))
                    .map_or(0, |cell| cell.size().pixels())
            }
            _ => 0,
        };
        let mut hold = Hold::default();
        hold.add(meter, pixels)?;
        pending.hold = Some(hold);
    }
    Ok(())
}

fn paint_band(canvas: &mut Canvas<'_>, planned: &Plan, chunks: &Got) -> Result<()> {
    for paint in &planned.paints {
        let Some(chunk) = chunks.get(paint.step) else {
            continue;
        };
        blit(canvas, &chunks.placed(paint), chunk)?;
    }
    Ok(())
}

/// The paints of a band, in plan order, borrowing their chunks' samples (16-bit samples are
/// converted to bytes into `wide` first).
fn band_paints<'c>(
    planned: &Plan,
    chunks: &'c Got,
    wide: &'c mut Vec<Vec<u8>>,
) -> Result<Vec<super::canvas::Paint<'c>>> {
    for paint in &planned.paints {
        if let Some(Chunk::U16 { data, .. }) = chunks.get(paint.step).map(|c| &**c) {
            wide.push(u16_bytes(data));
        }
    }
    let mut converted = wide.iter();
    let mut out = Vec::with_capacity(planned.paints.len());
    for paint in &planned.paints {
        let Some(chunk) = chunks.get(paint.step) else {
            continue;
        };
        let bytes = match &**chunk {
            Chunk::U16 { .. } => converted.next().map(Vec::as_slice),
            _ => None,
        };
        if let Some(p) = chunk_paint(&chunks.placed(paint), chunk, bytes)? {
            out.push(p);
        }
    }
    Ok(out)
}

/// The part of `dst` that `chunk` has pixels for, from its pixel `src`. A decoded chunk may be
/// smaller than its cell (a short edge tile); the paint is clipped to it and leaves
/// the rest to the background. `None` when nothing is left.
fn clip_to_chunk(paint: &plan::Paint, size: Size) -> Option<Size> {
    let x = u32::try_from(paint.src.x).ok()?;
    let y = u32::try_from(paint.src.y).ok()?;
    let w = paint.dst.w.min(size.w.checked_sub(x)?);
    let h = paint.dst.h.min(size.h.checked_sub(y)?);
    (w > 0 && h > 0).then_some(Size { w, h })
}

fn blit(canvas: &mut Canvas<'_>, paint: &plan::Paint, chunk: &Chunk) -> Result<()> {
    let bytes = match chunk {
        Chunk::U16 { data, .. } => Some(u16_bytes(data)),
        _ => None,
    };
    match chunk_paint(paint, chunk, bytes.as_deref())? {
        Some(p) => canvas.paint(p),
        None => Ok(()),
    }
}

/// What `paint` paints from `chunk`: `None` when the chunk has nothing there. `bytes` are a
/// 16-bit chunk's samples as bytes.
fn chunk_paint<'c>(
    paint: &plan::Paint,
    chunk: &'c Chunk,
    bytes: Option<&'c [u8]>,
) -> Result<Option<super::canvas::Paint<'c>>> {
    let (size, layout, data): (Size, SampleLayout, &[u8]) = match chunk {
        Chunk::Absent => return Ok(None),
        Chunk::Coeffs(_) => {
            return Err(corrupt(
                CorruptKind::Inconsistent,
                "coefficients are not painted",
            ));
        }
        Chunk::U8 { size, layout, data } => (*size, *layout, data),
        Chunk::U16 { size, layout, .. } => {
            let Some(bytes) = bytes else {
                return Err(corrupt(
                    CorruptKind::Inconsistent,
                    "16-bit samples painted without their bytes",
                ));
            };
            (*size, *layout, bytes)
        }
    };
    let Some(painted) = clip_to_chunk(paint, size) else {
        return Ok(None);
    };
    let bpp = layout.bytes_per_pixel();
    let stride = usize::try_from(size.w).unwrap_or(0).saturating_mul(bpp);
    let offset = src_offset(paint.src, stride, bpp);
    Ok(Some(super::canvas::Paint {
        at: Point {
            x: paint.dst.x,
            y: paint.dst.y,
        },
        size: painted,
        view: SampleView {
            layout,
            stride,
            offset,
            data,
        },
    }))
}

fn src_offset(src: Point, stride: usize, bpp: usize) -> usize {
    let x = usize::try_from(src.x).unwrap_or(0);
    let y = usize::try_from(src.y).unwrap_or(0);
    y.saturating_mul(stride)
        .saturating_add(x.saturating_mul(bpp))
}

fn u16_bytes(data: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len().saturating_mul(2));
    for &s in data {
        out.extend_from_slice(&s.to_ne_bytes());
    }
    out
}

enum LevelView<'a> {
    Stored(&'a LevelSource),
    Extra { synth: Arc<dyn Synthesize> },
}

fn open_level(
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

fn stored_grid(view: &LevelView<'_>, reduce: u8) -> Option<Grid> {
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

fn cell_rect(grid: &Grid, index: u64) -> Option<Rect> {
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

/// The cell of stored chunk `index` of the job's level at full resolution, whatever the read's
/// reduce: the rectangle a rebuild draws.
fn full_cell(job: &ReadJob<'_>, index: u64) -> Option<Rect> {
    let Layout::Grid { grid, .. } = &level_src(job, job.level)?.layout else {
        return None;
    };
    cell_rect(grid, index)
}

/// A piece derived at full size for a read at 1/2^`shift`, shrunk by the box mean as a rebuilt
/// tile is shrunk. An absent piece (nothing rebuilt) stays absent.
fn shrink_derived(chunk: Chunk, shift: u8) -> Result<Chunk> {
    if shift == 0 {
        return Ok(chunk);
    }
    match chunk {
        Chunk::Absent => Ok(Chunk::Absent),
        Chunk::U8 { size, layout, data } if layout == SampleLayout::RGB8 => {
            let d = 1u32 << shift.min(3);
            let (w, h, px) = box_downscale_rgb8(size.w, size.h, &data, d).ok_or_else(|| {
                corrupt(
                    CorruptKind::Inconsistent,
                    "a rebuilt chunk does not hold its pixels",
                )
            })?;
            Chunk::U8 {
                size: Size { w, h },
                layout,
                data: PoolBuf::detached(px),
            }
            .checked()
        }
        _ => Err(InvalidRequest::Reduce { shift }.into()),
    }
}

/// The pool job composing piece `dv` from `inputs`. A piece standing for a reduced stored
/// chunk is shrunk in the same job, on the pool when the job is: an async caller never shrinks
/// on its own thread.
fn compose_job(dv: &Dv, inputs: Vec<Arc<Chunk>>, limits: Option<Arc<Limits>>) -> DecodeJob {
    let synth: Arc<dyn Synthesize> = if dv.shrink > 0 {
        Arc::new(Shrunk {
            inner: Arc::clone(&dv.synth),
            shift: dv.shrink,
        })
    } else {
        Arc::clone(&dv.synth)
    };
    DecodeJob::Compose {
        synth,
        piece: dv.piece,
        inputs,
        limits,
    }
}

/// A synthesizer whose pieces are shrunk by 2^`shift` after `inner` composes them: a rebuilt
/// chunk of a reduced read ([`shrink_derived`]), run as one compose job.
struct Shrunk {
    inner: Arc<dyn Synthesize>,
    shift: u8,
}

impl Synthesize for Shrunk {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        self.inner.pieces(rect, out);
    }

    fn key(&self, piece: Rect) -> DerivedKey {
        self.inner.key(piece)
    }

    fn variant(&self) -> u32 {
        self.inner.variant()
    }

    fn cache(&self) -> CacheClass {
        self.inner.cache()
    }

    fn inputs(&self, piece: Rect, t: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        self.inner.inputs(piece, t)
    }

    fn compose(&self, piece: Rect, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        shrink_derived(self.inner.compose(piece, got, cx)?, self.shift)
    }
}

fn split_bands(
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

fn advise_rest(
    core: &Core,
    job: &ReadJob<'_>,
    view: &LevelView<'_>,
    plan: &Plan,
    bands: &[Vec<u32>],
) {
    let LevelView::Stored(src) = view else {
        return;
    };
    let index: &dyn ChunkIndex = match &src.layout {
        Layout::Grid { index, .. } | Layout::Placed { index, .. } => index.as_ref(),
        Layout::Derived(_) => return,
    };
    // Only chunks the cache does not hold: a warm read locates nothing.
    let cache = core.cache(CacheClass::Chunks);
    let mut chunks = Vec::new();
    for band in bands.iter().skip(1) {
        for &step in band {
            if let Some(step) = plan.steps.get(saturating_usize(u64::from(step)))
                && let StepKind::Stored { chunk } = step.what
                && (!job.cache || cache.get(&step.key).is_none())
            {
                chunks.push(chunk);
            }
        }
    }
    if chunks.is_empty() {
        return;
    }
    let tables = Tables::new(
        &job.slide.desc.blobs,
        core.meta(),
        job.slide.id,
        limits(core, job.slide),
    );
    let mut located = Vec::new();
    if index.locate_many(&chunks, &tables, &mut located).is_err() {
        return;
    }
    let mut by_blob: HashMap<u32, Vec<Range<u64>>> = HashMap::new();
    for loc in located.into_iter().flatten() {
        by_blob
            .entry(loc.blob.0)
            .or_default()
            .extend(loc.ranges.iter().cloned());
    }
    for (id, ranges) in by_blob {
        if let Some(blob) = job.slide.desc.blobs.get(saturating_usize(u64::from(id))) {
            blob.advise(Advice::WillNeed(ranges));
        }
    }
}

fn format_of(layout: SampleLayout) -> Result<PixelFormat> {
    Ok(match (layout.color, layout.sample, layout.channels) {
        (Color::Rgb, SampleType::U8, 3) => PixelFormat::Rgb8,
        (Color::Gray, SampleType::U8, 1) => PixelFormat::Gray8,
        (Color::Gray, SampleType::U16, 1) => PixelFormat::Gray16,
        (Color::Rgb, SampleType::U16, 3) => PixelFormat::Rgb16,
        _ => {
            return Err(InvalidRequest::Format {
                format: PixelFormat::Rgb8,
            }
            .into());
        }
    })
}

/// The bytes of a `size` image: more than a 32-bit address space holds, for a large window.
fn bytes_of(size: Size, format: PixelFormat) -> u64 {
    size.pixels().saturating_mul(wide(format.bytes_per_pixel()))
}

fn background_pixel(format: PixelFormat, rgb: [u8; 3]) -> Vec<u8> {
    let [r, g, b] = rgb;
    match format {
        PixelFormat::Rgb8 => vec![r, g, b],
        // transparent black where the slide has no data
        PixelFormat::Rgba8 | PixelFormat::Bgra8 => vec![0; 4],
        PixelFormat::Gray8 => vec![r],
        PixelFormat::Gray16 => u16::from(r).to_ne_bytes().to_vec(),
        PixelFormat::Rgb16 => [r, g, b]
            .into_iter()
            .flat_map(|c| u16::from(c).to_ne_bytes())
            .collect(),
    }
}

/// Sets its flag when dropped: the work done for a read sees that the read is gone, and stops.
pub(crate) struct StopOnDrop(pub(crate) Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// A queue from the producer to the read, or back. Closing it ends `recv` with `None` once the
/// queue is empty.
struct Chan<T> {
    inner: Arc<Mutex<ChanInner<T>>>,
}

struct ChanInner<T> {
    q: VecDeque<T>,
    waker: Option<Waker>,
    closed: bool,
}

impl<T> Clone for Chan<T> {
    fn clone(&self) -> Chan<T> {
        Chan {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<T> Chan<T> {
    fn new() -> Chan<T> {
        Chan {
            inner: Arc::new(Mutex::new(ChanInner {
                q: VecDeque::new(),
                waker: None,
                closed: false,
            })),
        }
    }

    fn push(&self, value: T) {
        let waker = {
            let mut g = lock(&self.inner);
            g.q.push_back(value);
            g.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn close(&self) {
        let waker = {
            let mut g = lock(&self.inner);
            g.closed = true;
            g.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    async fn recv(&self) -> Option<T> {
        poll_fn(|cx| {
            let mut g = lock(&self.inner);
            if let Some(v) = g.q.pop_front() {
                return Poll::Ready(Some(v));
            }
            if g.closed {
                return Poll::Ready(None);
            }
            g.waker = Some(cx.waker().clone());
            Poll::Pending
        })
        .await
    }
}

/// Closes its channel when dropped: the other side then stops waiting.
struct CloseOnDrop<T>(Chan<T>);

impl<T> Drop for CloseOnDrop<T> {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use smallvec::SmallVec;

    use bytes::Bytes;

    use super::{LevelView, fit_scans, of_windows, piece_of, split_bands, stretches, windows};
    use crate::core::{
        chunk::{ChunkKey, ChunkKind, SlideId},
        geom::{Extent, Grid, Point, Size},
        io::{Access, Blob, METADATA_BLOCK_BYTES, MemBlob},
        pixel::SampleLayout,
        plan::{Plan, PlanError, Step, StepKind, Tables},
        source::{BlobId, ChunkIndex, Layout, LevelSource, Loc, Missing},
        tuning::Tuning,
    };

    /// A piece inside an earlier one does not shorten its stretch.
    #[test]
    #[allow(
        clippy::single_range_in_vec_init,
        reason = "the stretches of the pieces: one range"
    )]
    fn contained_piece_keeps_the_stretch() {
        let pieces = [0..100, 10..20, 30..40, 100..101];
        assert_eq!(stretches(pieces.iter()), [0..101]);
    }

    /// Objects in memory behind a store, each with its own entity tag.
    struct Objects(Vec<(&'static str, Bytes)>);

    impl Objects {
        fn find(&self, key: &str) -> crate::core::error::Result<&Bytes> {
            self.0
                .iter()
                .find(|(k, _)| key.ends_with(k))
                .map(|(_, b)| b)
                .ok_or_else(|| crate::core::error::Error::NotFound { path: key.into() })
        }

        fn meta(&self, key: &str) -> crate::core::error::Result<crate::store::ObjectMeta> {
            let b = self.find(key)?;
            Ok(crate::store::ObjectMeta {
                len: b.len() as u64,
                version: crate::store::object_version(Some(&format!("\"{key}\"")), b.len() as u64),
            })
        }
    }

    impl crate::store::Backend for Objects {
        fn head<'a>(
            &'a self,
            key: &'a str,
        ) -> crate::core::io::BoxFut<'a, crate::core::error::Result<crate::store::ObjectMeta>>
        {
            Box::pin(std::future::ready(self.meta(key)))
        }

        fn open<'a>(
            &'a self,
            key: &'a str,
            first: u64,
            _: Option<&'a crate::core::io::Version>,
        ) -> crate::core::io::BoxFut<'a, crate::core::error::Result<crate::store::Opened>> {
            let got = self.meta(key).and_then(|meta| {
                let b = self.find(key)?;
                let n = (first as usize).min(b.len());
                Ok(crate::store::Opened::Fresh {
                    meta,
                    first: b.slice(..n),
                })
            });
            Box::pin(std::future::ready(got))
        }

        fn get_ranges<'a>(
            &'a self,
            key: &'a str,
            _: Option<&'a crate::core::io::Version>,
            ranges: &'a [std::ops::Range<u64>],
        ) -> crate::core::io::BoxFut<'a, crate::core::error::Result<Vec<Bytes>>> {
            let got = self.find(key).map(|b| {
                ranges
                    .iter()
                    .map(|r| b.slice(r.start as usize..r.end as usize))
                    .collect()
            });
            Box::pin(std::future::ready(got))
        }

        fn list<'a>(
            &'a self,
            _: &'a str,
            _: usize,
        ) -> crate::core::io::BoxFut<'a, crate::core::error::Result<Vec<crate::core::io::Entry>>>
        {
            Box::pin(std::future::ready(Ok(Vec::new())))
        }
    }

    /// A scan stretch of blob 1 is read from blob 1, also when blob 0 of
    /// the same store holds other bytes at the same offsets in its cached blocks (the files of
    /// a DICOM series or a MIRAX slide): nothing of blob 1 is cached, so its windows are read
    /// and the stretch is put together from its own blocks.
    #[test]
    fn a_stretch_is_read_from_its_own_blob() {
        use crate::core::{io::read, plan::MetaCache, task::block_on};
        use crate::store::{Store, StoreOptions};

        const MIB: u64 = 1 << 20;
        let len = 3 * MIB;
        let zero: Bytes = (0..len).map(|i| (i % 7) as u8).collect::<Vec<u8>>().into();
        let one: Bytes = (0..len)
            .map(|i| (i % 251) as u8 ^ 0x5a)
            .collect::<Vec<u8>>()
            .into();
        let objects = Arc::new(Objects(vec![("zero", zero.clone()), ("one", one.clone())]));
        let store = Store::new(
            StoreOptions::default(),
            crate::core::limits::Limits::default(),
            super::super::checks::CountSpawn::new(),
        )
        .unwrap();
        let dir = store.dir(objects, "");
        let blobs: Vec<Arc<dyn Blob>> = vec![
            block_on(dir.open("zero")).unwrap(),
            block_on(dir.open("one")).unwrap(),
        ];
        // the block at 1 MiB of blob 0, cached by a short metadata read
        block_on(read(&*blobs[0], MIB + 10..MIB + 20, Access::Metadata)).unwrap();
        let piece = MIB + 100..MIB + (300 << 10) + 7;
        let meta = MetaCache::new(1 << 30);
        let limits = crate::core::limits::Limits::default();
        let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
        let b = BlobId(1);
        let Err(PlanError::Need(need)) = t.scan_bytes(b, piece.clone()) else {
            panic!("at hand before the round");
        };
        block_on(super::satisfy(&blobs, &t, need)).unwrap();
        let got = t.scan_bytes(b, piece.clone()).ok().unwrap();
        let want = one.slice(piece.start as usize..piece.end as usize);
        assert!(got == want, "not blob 1's bytes");
    }

    /// The scan pieces of a round that overlap or touch (a scan resuming from the
    /// last row it kept) are one stretch, read and put together once; each piece is a slice
    /// of it, not a copy of its own.
    #[test]
    fn overlapping_scan_pieces_are_slices_of_one_stretch() {
        let pieces = [30..40, 0..10, 5..20, 40..50, 60..61];
        assert_eq!(stretches(pieces.iter()), [0..20, 30..50, 60..61]);
        let s = stretches(pieces.iter());
        let whole: Vec<Option<Bytes>> = s
            .iter()
            .map(|r| {
                Some(Bytes::from(
                    (r.start..r.end).map(|i| i as u8).collect::<Vec<u8>>(),
                ))
            })
            .collect();
        for p in &pieces {
            let got = piece_of(&s, &whole, p).unwrap();
            assert_eq!(
                &got[..],
                &(p.start..p.end).map(|i| i as u8).collect::<Vec<u8>>()[..]
            );
            let k = s
                .iter()
                .position(|r| r.start <= p.start && p.end <= r.end)
                .unwrap();
            let base = whole[k].as_ref().unwrap().as_ptr() as usize;
            assert_eq!(
                got.as_ptr() as usize,
                base + (p.start - s[k].start) as usize,
                "a copy"
            );
        }
        assert!(
            piece_of(&s, &whole, &(15..35)).is_err(),
            "across two stretches"
        );
    }

    /// A scan piece read in windows is the blob's own bytes once the blob holds it
    /// at hand (a store's cached block), not a copy of its windows; put together from the
    /// windows only when the blob does not hold it.
    #[test]
    fn a_piece_read_in_windows_is_not_copied() {
        let at_hand = MemBlob::new((0..300u32 << 10).map(|i| i as u8).collect::<Vec<u8>>());
        let range = 1000..(200 << 10) + 7;
        let parts: Vec<Bytes> = windows(&range, METADATA_BLOCK_BYTES)
            .map(|w| at_hand.try_get(w).unwrap())
            .collect();
        assert_eq!(parts.len(), 4);
        let held = at_hand.try_get(range.clone()).unwrap();
        let got = of_windows(&at_hand, &range, &parts);
        assert_eq!(got, held);
        assert_eq!(got.as_ptr(), held.as_ptr(), "a copy");
        // a blob that holds nothing at hand: the windows put together
        struct Gone(MemBlob);
        impl Blob for Gone {
            fn len(&self) -> u64 {
                self.0.len()
            }
            fn version(&self) -> Option<crate::core::io::Version> {
                None
            }
            fn try_get(&self, _: std::ops::Range<u64>) -> Option<Bytes> {
                None
            }
            fn get<'a>(
                &'a self,
                ranges: &'a [std::ops::Range<u64>],
                why: Access,
            ) -> crate::core::io::BoxFut<'a, crate::core::error::Result<Vec<Bytes>>> {
                self.0.get(ranges, why)
            }
        }
        let gone = Gone(MemBlob::new(held.to_vec()));
        assert_eq!(of_windows(&gone, &range, &parts), held);
    }

    /// The scan pieces of a round share the room left by the other wants
    /// in proportion to what each asked past its missed range, cut to whole lengths of that
    /// range from their start, never short of it; a round that fits is left alone.
    #[test]
    fn scan_pieces_share_the_room_of_a_round() {
        let b = BlobId(0);
        let fit = |wants: &[(u64, u64)], scans: &[Option<(u64, u64)>], room: u64| {
            let mut w: Vec<_> = wants.iter().map(|&(s, e)| (b, s..e)).collect();
            let mut m: Vec<_> = scans.iter().map(|m| m.map(|(s, e)| s..e)).collect();
            fit_scans(&mut w, &mut m, room);
            w.into_iter()
                .map(|(_, r)| (r.start, r.end))
                .collect::<Vec<_>>()
        };
        let three = [(0, 600), (1000, 1600), (2000, 2600)];
        let missed = [Some((0, 100)), Some((1000, 1100)), Some((2000, 2100))];
        assert_eq!(fit(&three, &missed, 1800), three, "fits");
        // 700 spare over the misses, 233 each, cut to 100s
        assert_eq!(
            fit(&three, &missed, 1000),
            [(0, 300), (1000, 1300), (2000, 2300)]
        );
        assert_eq!(
            fit(&three, &missed, 10),
            [(0, 100), (1000, 1100), (2000, 2100)],
            "never short of the missed range"
        );
        // The misses do not fit together; the first two do and are served,
        // sharing what is left, the third waits for a later round
        assert_eq!(fit(&three, &missed, 250), [(0, 100), (1000, 1100)]);
        // a later piece whose miss fits is served after one that does not
        assert_eq!(
            fit(
                &[(0, 600), (1000, 1050)],
                &[Some((0, 300)), Some((1000, 1050))],
                100
            ),
            [(1000, 1050)]
        );
        // the other wants always stay: with no room for a piece, nothing is left out
        assert_eq!(
            fit(&[(0, 50), (100, 200)], &[None, Some((100, 200))], 120),
            [(0, 50), (100, 200)]
        );
        // a table range takes its room first; a piece that starts before its miss keeps
        // the bytes up to it
        assert_eq!(
            fit(
                &[(0, 50), (100, 1100), (5000, 6000)],
                &[None, Some((400, 500)), Some((5000, 5100))],
                1050
            ),
            [(0, 50), (100, 700), (5000, 5400)]
        );
    }

    /// A piece that starts before its miss, by a length that is not a
    /// whole number of misses, still ends past the miss; pieces that cannot shrink and do not
    /// fit are left as they are (the limit check fails), without a panic.
    #[test]
    fn a_scan_piece_ends_past_its_miss_and_unfit_pieces_stay() {
        let b = BlobId(0);
        let fit = |wants: &[(u64, u64)], scans: &[Option<(u64, u64)>], room: u64| {
            let mut w: Vec<_> = wants.iter().map(|&(s, e)| (b, s..e)).collect();
            let mut m: Vec<_> = scans.iter().map(|m| m.map(|(s, e)| s..e)).collect();
            fit_scans(&mut w, &mut m, room);
            w.into_iter()
                .map(|(_, r)| (r.start, r.end))
                .collect::<Vec<_>>()
        };
        let got = fit(
            &[(150, 1150), (5000, 6000)],
            &[Some((400, 500)), Some((5000, 5100))],
            500,
        );
        assert!(got[0].1 >= 500 && got[1].1 >= 5100, "{got:?}");
        assert!(got[0].1 - got[0].0 + got[1].1 - got[1].0 <= 500, "{got:?}");
        let tight = [(0, 100), (200, 300)];
        assert_eq!(fit(&tight, &[Some((0, 100)), Some((200, 300))], 50), tight);
    }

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

    /// Oldest read first, on the fan-out path of a `Caller` read: it queues all but
    /// one of its heavy decodes with its read number, so they run before the jobs of a read
    /// that began after it, even when that read queued its jobs first. Two of the pool's three
    /// threads are held, so the third runs the queue one job at a time, in the queue's order.
    #[test]
    fn a_fanned_out_read_queues_its_jobs_with_its_number() {
        use std::{collections::BTreeSet, thread};

        use super::super::{
            checks::CountSpawn,
            claims::{Dec, core, decode_job, until},
        };
        use super::{Mode, run_many};
        use crate::core::task::block_on;

        let dec = Dec::with(BTreeSet::from([97, 98, 99]), 1);
        let core = core(dec.clone(), CountSpawn::new(), 3);
        let pool = core.pool();
        let blockers: Vec<_> = [97, 98, 99].map(|i| pool.submit(decode_job(i))).into();
        until(
            || dec.decoded().len() == 3,
            "the pool threads took the blockers",
        );
        let a = pool.begin_read();
        let b = pool.begin_read();
        let b_jobs: Vec<_> = [10, 11, 12]
            .map(|i| pool.submit_for(decode_job(i), Some(&b)))
            .into();
        let core_a = core.clone();
        let reader = thread::spawn(move || {
            let jobs = vec![decode_job(0), decode_job(1), decode_job(2)];
            // every pool thread is busy: only a lane read fans out then
            let got = block_on(run_many(&core_a, Mode::Lane, jobs, &[true; 3], Some(&a)));
            got.into_iter().all(|r| r.is_ok())
        });
        until(
            || core.pool().queued() == 5,
            "A queued two of its three decodes",
        );
        dec.release(99);
        assert!(reader.join().unwrap(), "A's decodes");
        for t in b_jobs {
            block_on(t).unwrap();
        }
        dec.release(97);
        dec.release(98);
        for t in blockers {
            block_on(t).unwrap();
        }
        let queued: Vec<u64> = dec
            .decoded()
            .into_iter()
            .filter(|i| [1, 2, 10, 11, 12].contains(i))
            .collect();
        assert_eq!(
            queued,
            vec![1, 2, 10, 11, 12],
            "A began first: its jobs run first"
        );
    }

    /// A `Here` read (on the caller's executor) decodes at its first poll, whatever the pool
    /// does: with every slot held by other decodes, and with more reads in progress than
    /// threads. It holds claims meanwhile, so waiting would let a caller that stops polling it
    /// block the other reads of its chunks. The chunks are the same as a `Caller` read's.
    #[test]
    fn a_here_read_never_waits() {
        use std::{
            collections::BTreeSet,
            future::Future,
            pin::pin,
            task::{Context, Poll, Waker},
        };

        use super::super::{
            checks::CountSpawn,
            claims::{Dec, core, decode_job, until},
        };
        use super::{Mode, run_many};
        use crate::core::{chunk::Chunk, task::block_on};

        let bytes = |c: &Chunk| match c {
            Chunk::U8 { data, .. } => data.to_vec(),
            _ => panic!("not 8-bit samples"),
        };
        let dec = Dec::with(BTreeSet::from([97, 98, 99]), u64::MAX);
        let core = core(dec.clone(), CountSpawn::new(), 3);
        let pool = core.pool();
        let blockers: Vec<_> = [97, 98, 99].map(|i| pool.submit(decode_job(i))).into();
        until(
            || dec.decoded().len() == 3,
            "the pool threads took every slot",
        );
        let reads: Vec<_> = (0..4).map(|_| pool.begin_read()).collect();
        let jobs = || vec![decode_job(0), decode_job(1), decode_job(2)];
        let mut here = pin!(run_many(&core, Mode::Here, jobs(), &[false; 3], None));
        let mut cx = Context::from_waker(Waker::noop());
        let Poll::Ready(got) = here.as_mut().poll(&mut cx) else {
            panic!("the read waits");
        };
        assert_eq!(pool.queued(), 0);
        drop(reads);
        for i in [97, 98, 99] {
            dec.release(i);
        }
        for t in blockers {
            block_on(t).unwrap();
        }
        let want = block_on(run_many(&core, Mode::Caller, jobs(), &[false; 3], None));
        assert_eq!(got.len(), 3);
        for (g, w) in got.iter().zip(&want) {
            assert_eq!(bytes(g.as_ref().unwrap()), bytes(w.as_ref().unwrap()));
        }
    }
}

#[cfg(test)]
mod compose_job_tests {
    use super::{super::pool::DecodePool, *};
    use crate::core::{buf::BufPool, task::block_on};

    /// Paints a 16 x 16 ramp whatever it is asked.
    struct Ramp16;

    impl Synthesize for Ramp16 {
        fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
            out.push(rect);
        }
        fn key(&self, _: Rect) -> DerivedKey {
            DerivedKey::Uncached
        }
        fn inputs(&self, _: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
            Ok(Vec::new())
        }
        fn compose(&self, piece: Rect, _: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
            let data: Vec<u8> = (0..piece.w * piece.h * 3)
                .map(|v| u8::try_from(v % 251).unwrap_or(0))
                .collect();
            Ok(Chunk::U8 {
                size: piece.size(),
                layout: SampleLayout::RGB8,
                data: cx.bufs.pixels_from(&data),
            })
        }
    }

    /// The job of a piece standing for a reduced chunk shrinks it itself: run on a pool
    /// thread (or wherever the job runs), it returns the shrunk chunk, so nothing is left to do
    /// on the producer's thread.
    #[test]
    fn a_rebuilt_chunk_is_shrunk_inside_its_job() {
        let pool = DecodePool::new(
            1,
            Arc::new(super::super::checks::Pattern {
                calls: std::sync::atomic::AtomicUsize::new(0),
            }),
            BufPool::new(0),
            Limits::default(),
        )
        .unwrap();
        for (shrink, side) in [(0u8, 16u32), (1, 8), (3, 2)] {
            let dv = Dv {
                piece: Rect::new(16, 0, 16, 16),
                synth: Arc::new(Ramp16),
                inputs: None,
                shrink,
                hold: Hold::default(),
            };
            let got = block_on(pool.submit(compose_job(&dv, Vec::new(), None))).unwrap();
            assert_eq!(
                got.size(),
                Some(Size { w: side, h: side }),
                "shrink {shrink}"
            );
        }
    }
}
