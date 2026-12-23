//! The life of a read's chunks: claimed, located, fetched, decoded or composed, published.

use std::{
    future::poll_fn,
    ops::Range,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
};

use bytes::Bytes;

use super::{
    fetch::fetch,
    level::{LevelView, cell_rect, full_cell, level_src, open_level},
    meter::{self, Hold, Meter},
    need::ask,
    paint::{Got, band_paints, chunk_from_buf, format_of},
    part::{PartBoxes, part_boxes, part_worth},
    pool::{ActiveRead, DecodeJob},
    read::{Depth, Planned, ReadJob, launch, limits, prepare},
    sched::{Mode, Sched},
    shrink::compose_job,
    unit::{
        Dv, Inp, InpSpec, Item, Pending, arc_err, fresh_derived, fresh_stored, listeners,
        publish_absent, publish_held,
    },
};
use crate::core::{
    cache::{Claim, Claimed, Outcome},
    chunk::{Chunk, ChunkKey, ChunkKind, pack_region},
    cursor::{saturating_usize, wide},
    error::{ChunkAt, CorruptKind, Error, InvalidRequest, Result, corrupt, refuses_reduce},
    geom::{Point, Rect},
    io::{Access, Blob, BoxFut},
    limits::Limits,
    owner::Core,
    pixel::{Color, PixelFormat, SampleLayout, SampleType},
    plan::{self, PlanError, Resolved, StepKind, Tables},
    source::{
        CacheClass, Codec, DecodeReq, DerivedKey, Input, LevelSource, Loc, Missing, Synthesize,
    },
    tuning::RegionDecode,
};

/// One read as it runs: what is asked, and what it runs with. A nested read has its own.
pub(super) struct Read<'a> {
    pub(super) core: &'a Core,
    pub(super) job: ReadJob<'a>,
    /// The level read; `None` for one added after the open, which stores nothing.
    pub(super) src: Option<&'a LevelSource>,
    pub(super) access: Access,
    pub(super) tables: Tables<'a>,
    pub(super) sched: Sched<'a>,
    pub(super) meter: Arc<Meter>,
    pub(super) depth: Depth,
    /// Set when the caller is gone: the read then makes only the chunks others wait for.
    pub(super) cancel: &'a AtomicBool,
}

/// The chunks of one band, by how far they are.
#[derive(Default)]
struct Work {
    /// Those this read makes.
    items: Vec<Item>,
    /// Those other reads make.
    waiting: Vec<Pending>,
    /// Those done.
    out: Got,
    /// The level refuses this reduced read for a chunk of the window.
    refused: bool,
}

impl<'a> Read<'a> {
    pub(super) fn new(
        core: &'a Core,
        job: ReadJob<'a>,
        src: Option<&'a LevelSource>,
        sched: Sched<'a>,
        meter: Arc<Meter>,
        depth: Depth,
        cancel: &'a AtomicBool,
    ) -> Read<'a> {
        Read {
            core,
            job,
            src,
            access: src.map_or(Access::Tiles, |src| src.access),
            tables: Tables::new(
                &job.slide.desc.blobs,
                core.meta(),
                job.slide.id,
                limits(core, job.slide),
            ),
            sched,
            meter,
            depth,
            cancel,
        }
    }

    pub(super) fn limits(&self) -> &'a Limits {
        limits(self.core, self.job.slide)
    }

    pub(super) fn blobs(&self) -> &'a [Arc<dyn Blob>] {
        &self.job.slide.desc.blobs
    }

    /// Codec `codec` of `level`, the read's own or one its pieces name.
    pub(super) fn codec(&self, level: u16, codec: u16) -> Result<&'a Codec> {
        let src = if level == self.job.level {
            self.src
        } else {
            level_src(&self.job, level)
        };
        src.and_then(|src| src.codecs.get(usize::from(codec)))
            .ok_or_else(|| {
                corrupt(
                    CorruptKind::Inconsistent,
                    format!("codec {codec} is not on level {level}"),
                )
            })
    }

    /// Makes band `band` of `planned`. Every claim the read holds is resolved before it returns an
    /// error. The chunk or piece that failed was told the error where it failed
    /// ([`Read::fail_piece`]). The others are not damaged: their claims are abandoned, and their
    /// waiters claim them again. A failure of the storage is published on all of them instead:
    /// each waiter would otherwise ask the failing storage in its turn, with all its retries.
    ///
    /// A [`Mode::Here`] read is polled once here. When that does not end it, its claims are
    /// abandoned at once and a producer on a lane makes the band instead: the read then waits for
    /// the producer, holding no claim.
    pub(super) async fn make(&self, planned: &Arc<Planned>, band: usize) -> Result<Got> {
        let mut work = self.claim(planned, planned.bands.get(band).map_or(&[], Vec::as_slice))?;
        // every step a hit: nothing to produce, nothing to wait for
        if work.items.is_empty() && work.waiting.is_empty() {
            return Ok(work.out);
        }
        let ended = {
            let mut run = pin!(self.run(planned, &mut work));
            if self.sched.mode == Mode::Here && self.depth.at == 0 {
                poll_fn(|cx| Poll::Ready(run.as_mut().poll(cx))).await
            } else {
                Poll::Ready(run.await)
            }
        };
        match ended {
            Poll::Ready(Ok(())) => Ok(work.out),
            Poll::Ready(Err(err)) if err.storage_failed() && holds_claims(&work.items) => {
                let err = Arc::new(err);
                fail_held(&mut work.items, &err);
                drop(work);
                Err(arc_err(err))
            }
            Poll::Ready(Err(err)) => Err(err),
            Poll::Pending => {
                drop(work);
                let bands: Range<usize> = band..band.saturating_add(1);
                let producer = launch(
                    self.core,
                    &self.job,
                    planned,
                    bands,
                    &self.meter,
                    self.depth,
                );
                // the producer counts as the read in progress meanwhile
                let _parked = self.sched.active.map(ActiveRead::parked);
                producer.next().await
            }
        }
    }

    /// Looks up or claims every step of a band.
    fn claim(&self, planned: &Planned, band: &[u32]) -> Result<Work> {
        let (core, job) = (self.core, &self.job);
        let last = band
            .iter()
            .max()
            .map_or(0, |&m| saturating_usize(u64::from(m)) + 1);
        let mut work = Work {
            out: Got::with_steps(last),
            ..Work::default()
        };
        // the boxes of the parts the read may decode ([`part_boxes`]), worked out at the first
        // stored step the cache does not hold: a read the cache serves pays nothing for them
        let worth = part_worth(core, job, planned.grid);
        // a read near the last ones is a viewer or a scan: it reads the chunks around it next,
        // so it decodes them whole, to be cached (`Always` takes every read through the parts).
        // Every read of a level that can take parts is remembered, those the cache serves too: a
        // scan entering the next chunk is near the reads the cache served before it.
        let near = worth.is_some()
            && core.tuning().region_decode == RegionDecode::Large
            && core.near_recent((job.slide.id, job.image, job.level, job.reduce), job.rect);
        let worth = worth.filter(|_| !near);
        let mut parts: Option<PartBoxes> = None;
        for &step_i in band {
            let Some(step) = planned.plan.steps.get(saturating_usize(u64::from(step_i))) else {
                continue;
            };
            match step.what {
                StepKind::Stored { chunk } => {
                    // a read that may decode parts looks in the cache first, a step the cache
                    // holds needing no box; any other claims its steps at once, the claim looking
                    // in the cache itself
                    let part = match worth {
                        None => None,
                        Some(_)
                            if job.cache && cache_hit(core, step.key, step_i, &mut work.out) =>
                        {
                            continue;
                        }
                        Some(worth) => parts
                            .get_or_insert_with(|| part_boxes(core, job, planned, band, worth))
                            .get(step_i),
                    };
                    match part {
                        Some(part) => self.claim_part(&mut work, step.key, step_i, chunk, part),
                        None => self.claim_stored(&mut work, step.key, step_i, chunk),
                    }
                }
                StepKind::Derived { piece } => {
                    self.claim_derived(&mut work, Arc::clone(planned.synth()?), step_i, piece);
                }
            }
        }
        // the steps the claims above found cached, counted once for the read
        planned.count_hits(core, work.out.steps());
        Ok(work)
    }

    /// Makes the chunks of `work`, and waits for those other reads make.
    async fn run(&self, planned: &Planned, work: &mut Work) -> Result<()> {
        loop {
            if self.cancel.load(Ordering::Acquire) {
                abandon(&mut work.items);
                if work.items.is_empty() {
                    break;
                }
            }
            let mut progress = self.expand(&mut work.items, &mut work.out.hold).await?;
            progress |= self.locate(work, planned).await?;
            self.hold_waited(&mut work.waiting, planned)?;
            progress |= fetch(&self.job, self.access, &mut work.items).await?;
            progress |= self
                .decode(&mut work.items, &mut work.out.hold, planned)
                .await?;
            progress |= self.compose(&mut work.items).await?;
            // Nested reads last: one may wait for another read, and every piece whose inputs are
            // complete is published by then (invariant I3).
            progress |= self.fill_reads(&mut work.items).await?;
            harvest(&mut work.items, &mut work.out);
            if progress {
                continue;
            }
            if let Some((item_i, input_i)) = next_input_waiter(&mut work.items) {
                let item = &mut work.items[item_i];
                let waiter = item.derived.as_mut().unwrap().inputs.as_mut().unwrap()[input_i]
                    .waiter
                    .take()
                    .unwrap();
                let outcome = self.sched.wait(waiter).await;
                if let Err(e) = self.apply_input_outcome(item, input_i, outcome) {
                    return Err(self.fail_piece(item, e));
                }
                // the pieces before this one are composed and hold nothing more, so an input that
                // several pieces share is counted once at a time
                if let Some(dv) = item.derived.as_mut()
                    && let Some(inp) = dv.inputs.as_ref().and_then(|list| list.get(input_i))
                {
                    let pixels = self.waited_input_pixels(inp)?;
                    dv.hold.add(&self.meter, pixels)?;
                }
                continue;
            }
            let Some(pos) = work.waiting.iter().position(|p| p.waiter.is_some()) else {
                break;
            };
            let mut pending = work.waiting.remove(pos);
            let waiter = pending.waiter.take().unwrap();
            // An abandoned claim is an owner dropped or panicking, not a chunk that failed: it
            // is claimed again and not counted (I5: a waiter needs no fallback). Each claim
            // again is `Mine` at worst, which this read then produces.
            match self.sched.wait(waiter).await {
                Outcome::Ready(c) => {
                    work.out.hold.join(pending.hold.take().unwrap_or_default());
                    work.out.insert(pending.step, c);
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
            match self.core.cache(pending.class).claim(pending.key) {
                Claimed::Hit(c) => {
                    work.out.hold.join(pending.hold.take().unwrap_or_default());
                    work.out.insert(pending.step, c);
                }
                Claimed::Theirs(waiter) => {
                    pending.waiter = Some(waiter);
                    work.waiting.push(pending);
                }
                Claimed::Mine(claim) => {
                    // counted as any chunk this read makes, when it is decoded
                    pending.hold = None;
                    let (at, found) = (work.items.len(), pending.found.take());
                    adopt(&mut work.items, planned, pending, claim)?;
                    self.apply_resolved(work, planned, &[at], found.into_iter().collect())?;
                }
            }
        }
        if work.refused {
            return Err(InvalidRequest::Reduce {
                shift: self.job.reduce,
            }
            .into());
        }
        Ok(())
    }

    /// Ends the claim of the derived piece `item` with `err`, the error its inputs or its plan
    /// failed with, and gives the error back for the read. A refusal of this read's meter says
    /// nothing of the piece: its claim is abandoned, and its waiters claim it again, each under a
    /// meter of its own.
    fn fail_piece(&self, item: &mut Item, err: Error) -> Error {
        if self.meter.refused() {
            return err;
        }
        let Some(claim) = item.hold.take() else {
            return err;
        };
        let err = Arc::new(err);
        let _ = claim.publish(Err(Error::Shared(Arc::clone(&err))));
        arc_err(err)
    }

    fn claim_stored(&self, work: &mut Work, key: ChunkKey, step: u32, index: u64) {
        let (core, job) = (self.core, &self.job);
        if !job.cache {
            work.items.push(fresh_stored(step, index, None));
            return;
        }
        match core.cache(CacheClass::Chunks).claim(key) {
            Claimed::Hit(c) => {
                work.out.insert(step, c);
            }
            Claimed::Mine(claim) => work.items.push(fresh_stored(step, index, Some(claim))),
            Claimed::Theirs(waiter) => work.waiting.push(Pending {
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

    /// Step `step`'s chunk `index`, which the cache did not hold ([`cache_hit`]), of which the read
    /// paints `part` ([`part_boxes`]): the first time a read needs it under [`RegionDecode::Large`]
    /// or every time under [`RegionDecode::Always`], only the part is decoded, without a claim: it
    /// is not cached, and a read waiting for the whole chunk does not wait for it. Otherwise, or
    /// when another read is decoding the whole chunk now (the read waits for it), the whole chunk is
    /// claimed, as [`claim_stored`] claims it.
    fn claim_part(&self, work: &mut Work, key: ChunkKey, step: u32, index: u64, part: Rect) {
        let (core, job) = (self.core, &self.job);
        // a part takes no claim: a concurrent read near it may decode the chunk whole alongside
        if core.tuning().region_decode == RegionDecode::Large && !core.first_part(key) {
            self.claim_stored(work, key, step, index);
            return;
        }
        if job.cache && core.cache(CacheClass::Chunks).in_flight(&key) {
            self.claim_stored(work, key, step, index);
            if let Some(pending) = work.waiting.last_mut().filter(|p| p.step == step) {
                pending.part = Some(part);
            }
            return;
        }
        let mut item = fresh_stored(step, index, None);
        item.part = Some(part);
        work.items.push(item);
    }

    fn claim_derived(&self, work: &mut Work, synth: Arc<dyn Synthesize>, step: u32, piece: Rect) {
        let (core, job) = (self.core, &self.job);
        let class = synth.cache();
        let key = derived_key(job, synth.as_ref(), piece);
        if key.is_none() {
            if matches!(synth.key(piece), DerivedKey::Region) {
                core.cache(class).count_uncached_region();
            }
            work.items.push(fresh_derived(step, piece, synth, None));
            return;
        }
        let key = key.unwrap();
        if !job.cache {
            work.items.push(fresh_derived(step, piece, synth, None));
            return;
        }
        match core.cache(class).claim(key) {
            Claimed::Hit(c) => {
                work.out.insert(step, c);
            }
            Claimed::Mine(claim) => work
                .items
                .push(fresh_derived(step, piece, synth, Some(claim))),
            Claimed::Theirs(waiter) => work.waiting.push(Pending {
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

    async fn expand(&self, items: &mut [Item], hold: &mut Hold) -> Result<bool> {
        let (core, job) = (self.core, &self.job);
        let mut progress = false;
        ask(self.blobs(), &self.tables, |tables| {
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
                                    self.limits(),
                                )
                            {
                                return Err(PlanError::Fail(self.fail_piece(item, e)));
                            }
                        }
                        let pixels = dv.piece.size().pixels();
                        self.meter
                            .work(pixels)
                            .and_then(|()| hold.add(&self.meter, pixels))
                            .map_err(PlanError::Fail)?;
                        let inputs: Vec<Inp> = list
                            .into_iter()
                            .map(|input| self.claim_input(input))
                            .collect();
                        core.cache(CacheClass::Chunks)
                            .count_hits(wide(inputs.iter().filter(|i| i.ready.is_some()).count()));
                        dv.inputs = Some(inputs);
                        progress = true;
                    }
                    // duplicates are left to the need round, which drops them in linear time
                    Err(PlanError::Need(n)) => match &mut need {
                        None => need = Some(n),
                        Some(all) => all.wants.extend(n.wants),
                    },
                    // another read builds a table: waited for once every piece was asked
                    Err(PlanError::Wait(w)) => {
                        wait.get_or_insert(w);
                    }
                    Err(PlanError::Fail(e)) => {
                        return Err(PlanError::Fail(self.fail_piece(item, e)));
                    }
                }
            }
            progress |= wait.is_some() || need.is_some();
            match (wait, need) {
                (Some(wait), _) => Err(PlanError::Wait(wait)),
                (None, Some(need)) => Err(PlanError::Need(need)),
                (None, None) => Ok(()),
            }
        })
        .await?;
        Ok(progress)
    }

    fn claim_input(&self, input: Input) -> Inp {
        let (core, job) = (self.core, &self.job);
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
                let heavy = self
                    .codec(level, loc.codec)
                    .is_ok_and(|codec| pixels >= core.decoders().heavy_pixels(codec));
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

    async fn locate(&self, work: &mut Work, planned: &Planned) -> Result<bool> {
        let (core, job) = (self.core, &self.job);
        let (mine, mut chunks): (Vec<usize>, Vec<u64>) = work
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                let stored = item.stored.as_ref()?;
                (item.ready.is_none() && stored.loc.is_none()).then_some((i, stored.index))
            })
            .unzip();
        let mut waited = Vec::new();
        for pending in work.waiting.iter_mut().filter(|one| one.found.is_none()) {
            let steps = &planned.plan.steps;
            let step = steps.get(saturating_usize(u64::from(pending.step)));
            if let Some(StepKind::Stored { chunk }) = step.map(|step| &step.what) {
                chunks.push(*chunk);
                waited.push(pending);
            }
        }
        if chunks.is_empty() {
            return Ok(false);
        }
        let src = self.src.ok_or_else(|| {
            corrupt(
                CorruptKind::Inconsistent,
                "a level of no stored chunks was asked to locate some",
            )
        })?;
        let located = ask(self.blobs(), &self.tables, |tables| {
            plan::locate(src, &chunks, tables)
        })
        .await?;
        // every location is checked before the first one is used
        let mut resolved = located
            .into_iter()
            .map(|loc| plan::resolved(&job.slide.desc, src, loc, core.decoders(), self.limits()))
            .collect::<Result<Vec<_>>>()?;
        let others = resolved.split_off(mine.len().min(resolved.len()));
        for (pending, found) in waited.into_iter().zip(others) {
            pending.found = Some(found);
        }
        self.apply_resolved(work, planned, &mine, resolved)?;
        Ok(true)
    }

    fn apply_resolved(
        &self,
        work: &mut Work,
        planned: &Planned,
        mine: &[usize],
        resolved: Vec<Resolved>,
    ) -> Result<()> {
        let (core, job) = (self.core, &self.job);
        let items = &mut work.items;
        for (i, one) in mine.iter().zip(resolved) {
            match one {
                Resolved::Stored { loc, heavy } => {
                    let item = &mut items[*i];
                    // a chunk of a codec that decodes no region (a level of several codecs) is
                    // decoded whole, and claimed as `claim_stored` claims it, so the next read
                    // paints it from the cache
                    if item.part.is_some()
                        && !self
                            .codec(job.level, loc.codec)
                            .is_ok_and(|codec| core.decoders().decodes_regions(codec))
                    {
                        item.part = None;
                        let key = planned
                            .plan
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
                        Some(part) => self.codec(job.level, loc.codec).is_ok_and(|codec| {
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
                    work.refused = true;
                }
                Resolved::Missing => {
                    // nothing stored: the cell is rebuilt or left to the background, whole
                    items[*i].part = None;
                    if let Some(synth) = derive_missing(job) {
                        let index = items[*i].stored.as_ref().map(|s| s.index).unwrap_or(0);
                        let piece = planned
                            .grid
                            .and_then(|g| cell_rect(&g, index))
                            .unwrap_or_default();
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
        Ok(())
    }

    async fn decode(&self, items: &mut [Item], hold: &mut Hold, planned: &Planned) -> Result<bool> {
        let job = &self.job;
        struct Decoded {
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
                .plan
                .steps
                .get(saturating_usize(u64::from(item.step)))
                .map(|s| kind_reduce(s.key.kind))
                .unwrap_or(job.reduce);
            item.decode_started = true;
            meter::charge(
                &self.meter,
                hold,
                self.limits(),
                self.codec(job.level, loc.codec)?,
                (loc.size, item.part, reduce),
            )?;
            jobs.push(self.stored_job(job.level, (index, &loc), parts, reduce, item.part)?);
            work.push(Decoded {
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
                    &self.meter,
                    &mut dv.hold,
                    self.limits(),
                    self.codec(level, loc.codec)?,
                    (loc.size, None, reduce),
                )?;
                jobs.push(self.stored_job(level, (index, &loc), parts, reduce, None)?);
                work.push(Decoded {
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
        let decoded = self.sched.run(jobs, &heavy).await;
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
                        let err = self.fail_piece(&mut items[w.item], err);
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

    fn stored_job(
        &self,
        level: u16,
        chunk: (u64, &Loc),
        parts: Vec<Bytes>,
        reduce: u8,
        region: Option<Rect>,
    ) -> Result<DecodeJob> {
        let job = &self.job;
        let (index, loc) = chunk;
        let codec = self.codec(level, loc.codec)?.clone();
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

    async fn fill_reads(&self, items: &mut [Item]) -> Result<bool> {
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
        for (i, j) in pending {
            // a dropped Pool read stops between nested reads, not after all of them
            if self.cancel.load(Ordering::Acquire) && listeners(&items[i]) == 0 {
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
            let (level, rect, alpha, reduce, fallback) =
                (*level, *rect, *alpha, *reduce, *fallback);
            ran = true;
            // a fallback is read only after a refused reduced read; else it stands for nothing
            let read_it = !fallback
                || j.checked_sub(1)
                    .and_then(|before| inputs.and_then(|l| l.get(before)))
                    .is_some_and(|inp| inp.refused);
            if read_it {
                self.meter.work(rect.size().pixels())?;
            }
            let (chunk, refused) = if read_it {
                let nested = ReadJob {
                    level,
                    rect,
                    reduce,
                    ..self.job
                };
                match self.boxed_window(nested, alpha).await {
                    Ok(chunk) => (Arc::new(chunk), false),
                    Err(e) if reduce > 0 && refuses_reduce(&e) => (Arc::new(Chunk::Absent), true),
                    Err(e) => return Err(self.fail_piece(&mut items[i], e)),
                }
            } else {
                (Arc::new(Chunk::Absent), false)
            };
            let dv = items[i].derived.as_mut().unwrap();
            if let Some(size) = chunk.size() {
                dv.hold.add(&self.meter, size.pixels())?;
            }
            let inp = &mut dv.inputs.as_mut().unwrap()[j];
            inp.ready = Some(chunk);
            inp.refused = refused;
            self.compose_some(items, Some(i)).await?;
        }
        Ok(ran)
    }

    async fn compose(&self, items: &mut [Item]) -> Result<bool> {
        self.compose_some(items, None).await
    }

    /// Composes every piece whose inputs are all present, or only item `only`: a nested read
    /// composes the one piece it completed without a scan of every item.
    async fn compose_some(&self, items: &mut [Item], only: Option<usize>) -> Result<bool> {
        let job = &self.job;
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
        let decoded = self.sched.run(jobs, &heavy).await;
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

    fn apply_input_outcome(&self, item: &mut Item, input_i: usize, outcome: Outcome) -> Result<()> {
        let inp = &mut item.derived.as_mut().unwrap().inputs.as_mut().unwrap()[input_i];
        match outcome {
            Outcome::Ready(c) => {
                inp.waiter = None;
                inp.ready = Some(c);
                Ok(())
            }
            Outcome::Failed(err) => self.reclaim_input(inp, Some(err)),
            // a dropped or panicking owner: claimed again, not counted (as for a step)
            Outcome::Abandoned => self.reclaim_input(inp, None),
        }
    }

    /// The producer failed (`failed`: counted, a bounded number of times, then the error is
    /// surfaced) or gave up (`None`: a dropped or panicking owner, not counted). Claim the input
    /// again. Decoding it without a claim would race the next owner.
    fn reclaim_input(&self, inp: &mut Inp, failed: Option<Arc<Error>>) -> Result<()> {
        let (core, job) = (self.core, &self.job);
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
    fn waited_input_pixels(&self, inp: &Inp) -> Result<u64> {
        let (Some(_), Some(loc)) = (&inp.ready, &inp.loc) else {
            return Ok(0);
        };
        Ok(meter::held(
            self.limits(),
            self.codec(inp.key.level, loc.codec)?,
            (loc.size, None, kind_reduce(inp.key.kind)),
        ))
    }

    /// Counts the chunks other reads make as held, before this read decodes its own: past its
    /// limit, it is refused at once. A chunk that is composed counts without its inputs, which
    /// the other read holds. Any other counts as one that this read decodes.
    fn hold_waited(&self, waiting: &mut [Pending], planned: &Planned) -> Result<()> {
        let job = &self.job;
        for pending in waiting.iter_mut().filter(|one| one.hold.is_none()) {
            let steps = &planned.plan.steps;
            let step = steps.get(saturating_usize(u64::from(pending.step)));
            let pixels = match (step.map(|step| &step.what), &pending.found) {
                (Some(StepKind::Derived { piece }), _) => piece.size().pixels(),
                (Some(StepKind::Stored { .. }), Some(Resolved::Stored { loc, .. })) => {
                    let codec = self.codec(job.level, loc.codec)?;
                    // a chunk of a codec that decodes no region is decoded whole
                    let decoders = self.core.decoders();
                    let part = pending.part.filter(|_| decoders.decodes_regions(codec));
                    meter::held(self.limits(), codec, (loc.size, part, job.reduce))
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
                    planned
                        .grid
                        .and_then(|g| cell_rect(&g, *chunk))
                        .map_or(0, |cell| cell.size().pixels())
                }
                _ => 0,
            };
            let mut hold = Hold::default();
            hold.add(&self.meter, pixels)?;
            pending.hold = Some(hold);
        }
        Ok(())
    }

    /// [`Read::window`] boxed: a read holds the reads nested in it.
    fn boxed_window<'f>(&'f self, job: ReadJob<'f>, alpha: bool) -> BoxFut<'f, Result<Chunk>> {
        Box::pin(self.window(job, alpha))
    }

    /// The nested read of `job`: it is part of this read, so it shares its scheduler and its
    /// meter, and stays on the same task (detached, it would wait for a claim this read holds).
    /// It has its own tables, so its own `plan_rounds`: shared, nine nested reads of one round
    /// each would fail a legitimate read at the default of 8.
    async fn window(&self, job: ReadJob<'_>, alpha: bool) -> Result<Chunk> {
        let depth = self.depth.deeper();
        depth.check()?;
        let (samples, _, view) = open_level(job.slide, job.image, job.level)?;
        let (format, layout) = match format_of(samples)? {
            PixelFormat::Rgb8 if alpha => (
                PixelFormat::Rgba8,
                SampleLayout {
                    channels: 4,
                    sample: SampleType::U8,
                    color: Color::Rgba,
                },
            ),
            format => (format, samples),
        };
        let src = match view {
            LevelView::Stored(src) => Some(src),
            LevelView::Extra { .. } => None,
        };
        let planned = Arc::new(prepare(self.core, &job, format, depth)?);
        // others may wait for the piece this read is for: it runs to its end
        let never = AtomicBool::new(false);
        let read = Read::new(
            self.core,
            job,
            src,
            self.sched,
            Arc::clone(&self.meter),
            depth,
            &never,
        );
        let mut window = planned.window(&job, format)?;
        for band in 0..planned.bands.len() {
            let got = read.make(&planned, band).await?;
            let mut wide = Vec::new();
            window.band(
                &band_paints(&planned.plan, &got, &mut wide)?,
                &planned.background,
            )?;
        }
        chunk_from_buf(job.rect.size(), window.finish(&planned.background)?, layout)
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
pub(super) fn fail_held(items: &mut [Item], err: &Arc<Error>) {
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

pub(super) fn adopt(
    items: &mut Vec<Item>,
    planned: &Planned,
    pending: Pending,
    claim: Claim,
) -> Result<()> {
    let Some(step) = planned
        .plan
        .steps
        .get(saturating_usize(u64::from(pending.step)))
    else {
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
            Arc::clone(planned.synth()?),
            Some(claim),
        ),
    };
    item.from_waiter = true;
    item.retries = pending.retries;
    items.push(item);
    Ok(())
}

/// Where `piece` of the job's level is cached; `None` when it is not.
pub(super) fn derived_key(
    job: &ReadJob<'_>,
    synth: &dyn Synthesize,
    piece: Rect,
) -> Option<ChunkKey> {
    let variant = synth.variant();
    let (kind, index) = match synth.key(piece) {
        DerivedKey::Uncached => return None,
        DerivedKey::Chunk(index) => (ChunkKind::Derived { variant }, index),
        DerivedKey::Region => (ChunkKind::Region { variant }, pack_region(piece)?),
    };
    Some(ChunkKey {
        slide: job.slide.id,
        image: job.image,
        level: job.level,
        kind,
        index,
    })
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
pub(super) fn cache_hit(core: &Core, key: ChunkKey, step: u32, out: &mut Got) -> bool {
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

pub(super) fn derive_missing(job: &ReadJob<'_>) -> Option<Arc<dyn Synthesize>> {
    let src = level_src(job, job.level)?;
    match &src.missing {
        Missing::Derive(synth) => Some(Arc::clone(synth)),
        Missing::Background | Missing::BackgroundNoReduce => None,
    }
}

/// The job's level refuses a reduced read of a window holding a chunk it does not store.
pub(super) fn missing_refuses_reduce(job: &ReadJob<'_>) -> bool {
    level_src(job, job.level).is_some_and(|src| {
        matches!(
            src.missing,
            Missing::Derive(_) | Missing::BackgroundNoReduce
        )
    })
}

pub(super) fn kind_reduce(kind: ChunkKind) -> u8 {
    match kind {
        ChunkKind::Pixels { reduce } => reduce,
        _ => 0,
    }
}

pub(super) fn harvest(items: &mut Vec<Item>, out: &mut Got) {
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

pub(super) fn abandon(items: &mut Vec<Item>) {
    items.retain(|item| item.decode_started || listeners(item) > 0);
}

pub(super) fn next_input_waiter(items: &mut [Item]) -> Option<(usize, usize)> {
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
