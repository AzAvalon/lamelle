//! The life of a read's chunks: claimed, located, fetched, decoded or composed, published.
//!
//! [`Read::run`] is the only place where a chunk moves from one state to the next. It goes over
//! the chunks the read makes, moves each as far as it can go, and waits for another read only
//! when nothing it holds can move.

use std::{
    collections::VecDeque,
    future::poll_fn,
    ops::Range,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
};

use futures_util::future::{Either, select};

use super::{
    chan::Chan,
    level::{LevelView, cell_rect, level_src, open_level},
    meter::{Hold, Meter, charge_piece, held},
    need::bring,
    paint::{Got, band_paints, chunk_from_buf, format_of},
    part::{PartBoxes, part_boxes, part_worth},
    pool::{ActiveRead, DecodeJob},
    prepare::{Losses, STORE_NS, follow},
    read::{Depth, Planned, ReadJob, launch, limits, prepare},
    sched::{HEAVY_WORK, Mode, Sched},
    shrink::compose_job,
    unit::{
        At, Flight, Make, Nested, NestedGot, Piece, PieceInput, Place, Step, Stored, shared,
        stored_at, stored_mut, unshared,
    },
};
use crate::core::{
    ahead::depth::Found,
    chunk::{Chunk, ChunkKey, ChunkKind, pack_region},
    cursor::{saturating_usize, wide},
    error::{ChunkAt, CorruptKind, Error, InvalidRequest, Result, corrupt, refuses_reduce},
    geom::{Point, Rect, Size},
    io::{Access, Blob, BoxFut},
    limits::Limits,
    owner::Core,
    pixel::{Color, PixelFormat, SampleLayout, SampleType},
    plan::{self, PlanError, Resolved, StepKind, Tables},
    source::{
        CacheClass, Codec, DecodeReq, DerivedKey, Input, Layout, LevelSource, Loc, Missing,
        Synthesize,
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
    /// Closed when the caller is gone: a producer that waits for a store then stops waiting, unless
    /// others wait for its chunks.
    pub(super) gone: Option<&'a Chan<()>>,
    /// Nothing is claimed before it is decoded ([`Flight::claim_late`]).
    pub(super) claims_late: bool,
}

/// The chunks of one band, by how far they are.
#[derive(Default)]
pub(super) struct Work {
    /// Those this read makes.
    pub(super) steps: Vec<Step>,
    /// Those other reads make.
    pub(super) waiting: VecDeque<Step>,
    /// Every step of `waiting` is located and counted ([`Read::hold_awaited`]).
    counted: bool,
    /// Those done.
    pub(super) out: Got,
    /// The level refuses this reduced read for a chunk of the window.
    pub(super) refused: bool,
    lost: Losses,
}

impl Work {
    fn add(&mut self, mut step: Step) {
        if let Some(chunk) = step.flight_mut().take_done() {
            self.out.insert(step.step, chunk);
        } else if step.flight().waiting() {
            self.counted &= step.awaited.is_some();
            self.waiting.push_back(step);
        } else {
            // a part is decoded without a claim, as if no read had been decoding the whole chunk
            if let Make::Stored(stored) = &mut step.make
                && stored.part.is_some()
            {
                stored.flight.unclaim();
            }
            // counted as any chunk this read makes, when its bytes are fetched
            step.awaited = None;
            self.steps.push(step);
        }
    }

    /// Moves the chunks made to the band's.
    fn harvest(&mut self) {
        let out = &mut self.out;
        self.steps.retain_mut(|step| {
            let Some(chunk) = step.flight_mut().take_done() else {
                return true;
            };
            match &step.make {
                Make::Stored(Stored {
                    part: Some(part), ..
                }) => out.insert_part(
                    step.step,
                    chunk,
                    Point {
                        x: part.x,
                        y: part.y,
                    },
                ),
                _ => out.insert(step.step, chunk),
            }
            false
        });
    }

    /// Ends every claim still held with `err`, a failure of the storage: each waiter would
    /// otherwise ask the failing storage in its turn, with all its retries. The claims of any
    /// other error are dropped: those chunks are not damaged, and their waiters claim them again.
    fn fail_held(&mut self, err: Error) -> Error {
        let holds = |step: &Step| {
            step.flight().claimed()
                || step
                    .inputs()
                    .iter()
                    .any(|input| matches!(input, PieceInput::Stored(s) if s.flight.claimed()))
        };
        if !self.steps.iter().any(holds) {
            return err;
        }
        let err = Arc::new(err);
        for (_, input) in stored_mut(&mut self.steps) {
            input.flight.fail_with(&err);
        }
        for step in &mut self.steps {
            step.flight_mut().fail_with(&err);
        }
        self.steps.clear();
        unshared(err)
    }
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
            gone: None,
            claims_late: false,
        }
    }

    /// It prepares a window nobody has asked for yet.
    pub(super) fn is_ahead(&self) -> bool {
        self.sched.active.is_some_and(ActiveRead::is_ahead)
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

    /// Makes band `band` of `planned`.
    ///
    /// A [`Mode::Here`] read is polled once here. When that does not end it, its claims are
    /// given up at once and a producer on a lane makes the band: the read then waits for the
    /// producer, holding no claim.
    pub(super) async fn make(&self, planned: &Arc<Planned>, band: usize) -> Result<Got> {
        self.tables.begin_band();
        let mut work = self.claim(planned, planned.bands.get(band).map_or(&[], Vec::as_slice))?;
        // every step a hit: nothing to make, nothing to wait for
        let ready = work.steps.is_empty() && work.waiting.is_empty();
        if self.depth.at == 0 && !self.is_ahead() {
            let shared = |step: &Step| step.is_stored() || step.flight().claimed();
            let found = if ready {
                Found::Ready
            } else if !work.waiting.is_empty() || work.steps.iter().any(shared) {
                Found::Waited
            } else {
                Found::Own
            };
            if follow(self.core, &self.job, found) && !ready {
                work.lost = Losses::begin(self.core, &self.job.slide.ahead);
            }
        }
        if ready {
            return Ok(work.out);
        }
        let counted = self.meter.counted();
        let ended = {
            let mut run = pin!(self.run(&mut work));
            if self.sched.mode == Mode::Here && self.depth.at == 0 {
                poll_fn(|cx| Poll::Ready(run.as_mut().poll(cx))).await
            } else {
                Poll::Ready(run.await)
            }
        };
        match ended {
            Poll::Ready(Ok(())) => {
                work.lost.end(&self.job.slide.ahead);
                Ok(work.out)
            }
            Poll::Ready(Err(err)) if err.storage_failed() => Err(work.fail_held(err)),
            Poll::Ready(Err(err)) => Err(err),
            Poll::Pending => {
                drop(work);
                // the producer counts the chunks given up here
                self.meter.back_to(counted);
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
        // work ahead of the reads makes whole chunks, and says nothing of where the reads are
        let worth = part_worth(core, job, planned.grid).filter(|_| !self.is_ahead());
        // a read near the last ones is a viewer or a scan: it reads the chunks around it next,
        // so it decodes them whole, to be cached (`Always` takes every read through the parts).
        // Every read of a level that can take parts is remembered, those the cache serves too: a
        // scan entering the next chunk is near the reads the cache served before it.
        let near = worth.is_some_and(|worth| {
            core.tuning().region_decode == RegionDecode::Large
                && core.near_recent(
                    (job.slide.id, job.image, job.level, job.reduce),
                    job.rect,
                    worth.after,
                )
        });
        let worth = worth.filter(|_| !near);
        let mut parts: Option<PartBoxes> = None;
        // A chunk that another read is making: that read claims in the same order, so this one goes
        // on from the other end of the band. Two reads of one window started together then make
        // half of it each, instead of one that makes it all while the other waits.
        let mut rest = band;
        let mut from_end = false;
        // the steps claimed from the end, last one first
        let mut tail = Vec::new();
        while let Some((&step, others)) = match from_end {
            true => rest.split_last(),
            false => rest.split_first(),
        } {
            rest = others;
            let in_tail = from_end;
            let Some(planned_step) = planned.plan.steps.get(saturating_usize(u64::from(step)))
            else {
                continue;
            };
            let key = planned_step.key;
            let claimed = match planned_step.what {
                StepKind::Stored { chunk } => {
                    // a read that may decode parts looks in the cache first, a step the cache
                    // holds needing no box; any other claims its steps at once, the claim looking
                    // in the cache itself
                    let part = match worth {
                        None => None,
                        Some(_) if job.cache && cache_hit(core, key, step, &mut work.out) => {
                            continue;
                        }
                        Some(worth) => parts
                            .get_or_insert_with(|| part_boxes(core, job, planned, band, worth))
                            .get(step)
                            .filter(|_| self.takes_part(key)),
                    };
                    let class_key = (CacheClass::Chunks, key);
                    // a part is read from the whole chunk when another read is making that now
                    let mut flight = match part {
                        None if job.cache => Flight::claim(core, class_key.0, key),
                        Some(_) if job.cache && core.cache(CacheClass::Chunks).in_flight(&key) => {
                            Flight::claim(core, class_key.0, key)
                        }
                        _ => Flight::alone(job.cache.then_some(class_key)),
                    };
                    // most steps of a read are here in the cache: no step is built for them
                    if let Some(chunk) = flight.take_done() {
                        work.out.insert(step, chunk);
                        continue;
                    }
                    Step {
                        step,
                        make: Make::Stored(Stored {
                            flight,
                            level: job.level,
                            index: chunk,
                            reduce: job.reduce,
                            part,
                            at: At::Unknown,
                        }),
                        awaited: None,
                    }
                }
                StepKind::Derived { piece } => {
                    let synth = planned.synth()?;
                    let class = synth.cache();
                    let key = derived_key(job, synth.as_ref(), piece);
                    if key.is_none() && matches!(synth.key(piece), DerivedKey::Region) {
                        core.cache(class).count_uncached_region();
                    }
                    let flight = match key.filter(|_| job.cache) {
                        Some(key) => Flight::claim(core, class, key),
                        None => Flight::alone(None),
                    };
                    Step {
                        step,
                        make: Make::Piece(Piece::new(flight, piece, Arc::clone(synth), 0)),
                        awaited: None,
                    }
                }
            };
            from_end ^= claimed.flight().waiting();
            let made = work.steps.len();
            work.add(claimed);
            if in_tail {
                tail.extend(work.steps.drain(made..));
            }
        }
        // fetched and decoded in the order of the band: read backwards, a mapped file gets no
        // read-ahead
        work.steps.extend(tail.into_iter().rev());
        // the steps found cached, counted once for the read
        planned.count_hits(core, work.out.steps());
        Ok(work)
    }

    /// The read decodes its part of the chunk `key`, not all of it: the first time a read needs
    /// the chunk under [`RegionDecode::Large`], every time under [`RegionDecode::Always`]. A part
    /// takes no claim and is not cached, so a read waiting for the whole chunk does not wait for
    /// it, and may decode the chunk whole alongside.
    fn takes_part(&self, key: ChunkKey) -> bool {
        self.core.tuning().region_decode != RegionDecode::Large || self.core.first_part(key)
    }

    /// Makes the chunks of `work`. Every chunk made is published before an error is returned.
    /// The chunk or piece that failed was told the error where it failed; what becomes of the
    /// other claims is [`Work::fail_held`]'s.
    ///
    /// # Errors
    ///
    /// The first chunk that cannot be made, or the read is past its [`Meter`].
    pub(super) async fn run(&self, work: &mut Work) -> Result<()> {
        loop {
            if self.cancel.load(Ordering::Acquire) {
                // nothing is waited for any more: two reads given up could wait for each other
                work.waiting.clear();
                work.steps.retain(|step| step.flight().listeners() > 0);
                if work.steps.is_empty() {
                    break;
                }
            }
            let slide = self.job.slide;
            let from = work.lost.begins(slide);
            let mut progress = self.expand(work).await?;
            progress |= self.locate(work).await?;
            // tables that came from a store are waited for like tiles; the rest is work
            work.lost.waited(slide, from, STORE_NS);
            self.hold_awaited(work)?;
            let from = work.lost.begins(slide);
            let fetched = {
                // a read that waits for a store leaves its core to the windows prepared ahead
                let leaves = !slide.blocking_io && slide.ahead.prepares();
                let _parked = self.sched.active.filter(|_| leaves).map(ActiveRead::parked);
                self.fetch(&mut work.steps, &mut work.waiting, &mut work.out.hold)
                    .await?
            };
            if fetched {
                let least = if slide.blocking_io { 0 } else { STORE_NS };
                work.lost.waited(slide, from, least);
            }
            // nothing is decoded for a caller that left meanwhile
            if fetched && self.cancel.load(Ordering::Acquire) {
                continue;
            }
            progress |= fetched;
            progress |= self.decode(&mut work.steps).await?;
            progress |= self.compose(&mut work.steps, 0..usize::MAX).await?;
            // Nested reads last: one may wait for another read, and every piece whose inputs are
            // complete is published by then (invariant I3).
            progress |= self.fill(work).await?;
            work.harvest();
            if progress {
                continue;
            }
            // Nothing this read makes can move. The inputs of its own pieces first: others may
            // wait for those pieces.
            if let Some(place) = waiting_input(&mut work.steps) {
                let waiter = stored_at(&mut work.steps, place)
                    .and_then(|stored| stored.flight.take_waiter());
                if let Some(waiter) = waiter {
                    let wait = self.sched.wait(waiter);
                    let outcome = self
                        .unless_gone(&mut work.steps, &mut work.waiting, wait)
                        .await;
                    let outcome = outcome.ok_or(Error::Cancelled)?;
                    let Some(stored) = stored_at(&mut work.steps, place) else {
                        continue;
                    };
                    if let Err(e) = stored.flight.settle(self.core, outcome) {
                        return Err(self.fail(&mut work.steps[place.step], e));
                    }
                    // one that this read makes now is counted when its bytes are fetched
                    let pixels = match stored.flight.done() {
                        Some(_) => self.awaited_pixels(stored)?,
                        None => 0,
                    };
                    // the pieces before this one are composed and hold nothing more, so an input
                    // that several pieces share is counted once at a time
                    if let Make::Piece(piece) = &mut work.steps[place.step].make {
                        piece.inputs_mut().1.add(&self.meter, pixels)?;
                    }
                }
                continue;
            }
            let Some(mut step) = work.waiting.pop_front() else {
                break;
            };
            if let Some(waiter) = step.flight_mut().take_waiter() {
                let from = work.lost.begins_for_tile(self.core, slide);
                let wait = self.sched.wait(waiter);
                let outcome = self
                    .unless_gone(&mut work.steps, &mut work.waiting, wait)
                    .await;
                let outcome = outcome.ok_or(Error::Cancelled)?;
                work.lost.waited_for_tile(from);
                step.flight_mut().settle(self.core, outcome)?;
                if step.flight().done().is_some() {
                    work.out.hold.join(step.awaited.take().unwrap_or_default());
                }
            }
            work.add(step);
        }
        if work.refused {
            return Err(InvalidRequest::Reduce {
                shift: self.job.reduce,
            }
            .into());
        }
        Ok(())
    }

    /// Waits for `wait`; `None` once the caller is gone and no other read waits for a chunk this one
    /// makes. Its own waits for chunks of others end first, but for those of a piece another read
    /// waits for: two reads given up could else keep each other going.
    pub(super) async fn unless_gone<F: Future>(
        &self,
        steps: &mut [Step],
        waiting: &mut VecDeque<Step>,
        wait: F,
    ) -> Option<F::Output> {
        let Some(gone) = self.gone else {
            return Some(wait.await);
        };
        let mut wait = pin!(wait);
        // the caller first, here and below: a slot that another dropped read gave back would else
        // send a request for nobody
        if let Either::Right((got, _)) = select(pin!(gone.closed()), wait.as_mut()).await {
            return Some(got);
        }
        waiting.clear();
        for step in &mut *steps {
            if step.flight().listeners() == 0 {
                for input in step.inputs_mut() {
                    if let PieceInput::Stored(stored) = input {
                        stored.flight.take_waiter();
                    }
                }
            }
        }
        poll_fn(|cx| {
            let awaited = |input: &PieceInput| {
                matches!(input, PieceInput::Stored(s) if s.flight.awaited(cx.waker()))
            };
            let on = |step: &Step| {
                step.flight().awaited(cx.waker()) || step.inputs().iter().any(awaited)
            };
            if steps.iter().any(on) {
                wait.as_mut().poll(cx).map(Some)
            } else {
                Poll::Ready(None)
            }
        })
        .await
    }

    /// Counts the chunks other reads make as held, before this read decodes its own: past its
    /// limit, it is refused at once.
    fn hold_awaited(&self, work: &mut Work) -> Result<()> {
        // looked at again after each wait, the list would cost the square of its length
        if work.counted {
            return Ok(());
        }
        for step in &mut work.waiting {
            #[cfg(test)]
            AWAITED_VISITS.set(AWAITED_VISITS.get() + 1);
            if step.awaited.is_some() {
                continue;
            }
            let pixels = match &step.make {
                Make::Stored(stored) => self.awaited_pixels(stored)?,
                Make::Piece(piece) => piece.rect.size().pixels(),
            };
            step.awaited = Some(Hold::of(&self.meter, pixels)?);
        }
        work.counted = true;
        Ok(())
    }

    /// The pixels the read counts as held for a chunk another read makes. One that is composed
    /// counts without its inputs, which the other read holds. Any other counts as one that this
    /// read decodes: a read that needs a part of a chunk and waits for the whole of it counts the
    /// part only, and may then hold more than it counts.
    fn awaited_pixels(&self, stored: &Stored) -> Result<u64> {
        match &stored.at {
            At::Located { loc, .. } => {
                let codec = self.codec(stored.level, loc.codec)?;
                Ok(held(
                    self.limits(),
                    codec,
                    (loc.size, stored.part, stored.reduce),
                ))
            }
            At::Unknown => {
                let Some((codec, size)) = self.sized(stored) else {
                    return Ok(0);
                };
                let codec = self.codec(stored.level, codec)?;
                // a chunk of a codec that decodes no region is decoded whole
                let part = stored
                    .part
                    .filter(|_| self.core.decoders().decodes_regions(codec));
                Ok(held(self.limits(), codec, (size, part, stored.reduce)))
            }
            // rebuilt as a piece of the size of its cell, unless the read is refused for it
            At::Missing if !self.refuses_missing() && self.rebuilds().is_some() => {
                Ok(self.cell(stored.index).size().pixels())
            }
            _ => Ok(0),
        }
    }

    /// Ends the claim of the piece `step` with `err`, and gives the error back for the read. An
    /// error of this read's meter says nothing of the piece: its waiters claim it again, each
    /// under its own meter.
    fn fail(&self, step: &mut Step, err: Error) -> Error {
        if self.meter.refused() {
            return err;
        }
        step.flight_mut().fail(err)
    }

    /// The answer of `question`, as [`need::ask`](super::need::ask) gives it, but the tables are read
    /// only while somebody waits for `work`.
    async fn ask<T>(
        &self,
        work: &mut Work,
        mut question: impl FnMut(&mut Work, &Tables<'_>) -> std::result::Result<T, PlanError>,
    ) -> Result<T> {
        let _claims = self.tables.need_loop();
        loop {
            match question(work, &self.tables) {
                Ok(answer) => return Ok(answer),
                Err(missing) => {
                    let brought = bring(self.blobs(), &self.tables, missing);
                    self.unless_gone(&mut work.steps, &mut work.waiting, brought)
                        .await
                        .ok_or(Error::Cancelled)??;
                }
            }
        }
    }

    /// Lists the inputs of the pieces, and claims those stored.
    pub(super) async fn expand(&self, work: &mut Work) -> Result<bool> {
        let listed = |step: &Step| match &step.make {
            Make::Piece(piece) => piece.listed(),
            Make::Stored(_) => true,
        };
        if work.steps.iter().all(listed) {
            return Ok(false);
        }
        self.ask(work, |work, tables| {
            let (steps, hold) = (&mut work.steps, &mut work.out.hold);
            // Every piece is asked before anything is fetched: the table bytes all of them miss
            // are one round, not one round per piece.
            let mut need: Option<plan::Need> = None;
            let mut wait: Option<plan::TableWait> = None;
            for step in steps.iter_mut() {
                let Make::Piece(piece) = &mut step.make else {
                    continue;
                };
                if piece.listed() {
                    continue;
                }
                let listed = piece.synth.inputs(piece.rect, tables).and_then(|inputs| {
                    self.check_inputs(&inputs)?;
                    let paid = charge_piece(&self.meter, hold, piece.rect.size())
                        .map_err(PlanError::Fail)?;
                    Ok((inputs, paid))
                });
                match listed {
                    Ok((inputs, paid)) => {
                        let inputs: Vec<PieceInput> = inputs
                            .into_iter()
                            .map(|input| self.claim_input(input))
                            .collect();
                        let hits = inputs.iter().filter(|input| input.done().is_some());
                        self.core
                            .cache(CacheClass::Chunks)
                            .count_hits(wide(hits.count()));
                        piece.list(inputs, paid);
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
                    Err(PlanError::Fail(e)) => return Err(PlanError::Fail(self.fail(step, e))),
                }
            }
            match (wait, need) {
                (Some(wait), _) => Err(PlanError::Wait(wait)),
                (None, Some(need)) => Err(PlanError::Need(need)),
                (None, None) => Ok(()),
            }
        })
        .await?;
        Ok(true)
    }

    /// A stored input's location is checked as [`plan::resolved`] checks a step's.
    fn check_inputs(&self, inputs: &[Input]) -> std::result::Result<(), PlanError> {
        for input in inputs {
            if let Input::Stored { level, loc, .. } = input {
                plan::check_input_loc(
                    &self.job.slide.desc,
                    self.job.image,
                    *level,
                    loc,
                    self.limits(),
                )
                .map_err(PlanError::Fail)?;
            }
        }
        Ok(())
    }

    fn claim_input(&self, input: Input) -> PieceInput {
        match input {
            Input::Stored {
                level,
                kind,
                index,
                loc,
            } => {
                let key = ChunkKey {
                    slide: self.job.slide.id,
                    image: self.job.image,
                    level,
                    kind,
                    index,
                };
                let heavy = self.codec(level, loc.codec).is_ok_and(|codec| {
                    loc.size.pixels() >= self.core.decoders().heavy_pixels(codec)
                });
                PieceInput::Stored(Stored {
                    flight: match self.job.cache {
                        true if self.claims_late => Flight::alone(Some((CacheClass::Chunks, key))),
                        true => Flight::claim(self.core, CacheClass::Chunks, key),
                        false => Flight::alone(None),
                    },
                    level,
                    index,
                    reduce: match kind {
                        ChunkKind::Pixels { reduce } => reduce,
                        _ => 0,
                    },
                    part: None,
                    at: At::Located { loc, heavy },
                })
            }
            Input::Read {
                level,
                rect,
                alpha,
                reduce,
                fallback,
            } => PieceInput::Nested(Nested {
                level,
                rect,
                alpha,
                reduce,
                fallback,
                got: NestedGot::Todo,
            }),
        }
    }

    /// Finds the stored chunks not found yet, all in one call: those the read makes, and those it
    /// waits for, whose size it counts and which it may have to make in the end. A chunk whose
    /// size is known without that ([`plan::sized`]) is found only when another read gave one up:
    /// all those still waited for then, not one call for each.
    pub(super) async fn locate(&self, work: &mut Work) -> Result<bool> {
        let mut chunks = Vec::new();
        let mut unknown = Vec::new();
        for (i, step) in work.steps.iter_mut().enumerate() {
            if let Some(stored) = not_found(step) {
                chunks.push(stored.index);
                unknown.push(i);
            }
        }
        let own = unknown.len();
        let given_up = work.counted && own > 0;
        if given_up || !work.counted {
            for (i, step) in work.waiting.iter_mut().enumerate() {
                #[cfg(test)]
                AWAITED_VISITS.set(AWAITED_VISITS.get() + 1);
                if let Some(stored) = not_found(step)
                    && (given_up || self.sized(stored).is_none())
                {
                    chunks.push(stored.index);
                    unknown.push(i);
                }
            }
        }
        let mut progress = !chunks.is_empty();
        if progress {
            let Some(src) = self.src else {
                return Err(corrupt(
                    CorruptKind::Inconsistent,
                    "an extra level has no stored chunk",
                ));
            };
            let found = self
                .ask(work, |_, tables| plan::locate(src, &chunks, tables))
                .await?;
            for (k, (i, loc)) in unknown.into_iter().zip(found).enumerate() {
                let step = if k < own {
                    work.steps.get_mut(i)
                } else {
                    // none is waited for any more once the caller is gone
                    work.waiting.get_mut(i)
                };
                if let Some(stored) = step.and_then(not_found) {
                    self.place(stored, loc)?;
                }
            }
        }
        for step in &mut work.steps {
            let Make::Stored(stored) = &mut step.make else {
                continue;
            };
            if !matches!(stored.at, At::Missing) {
                continue;
            }
            progress = true;
            if self.refuses_missing() {
                // A reduced read of a window holding a chunk the level rebuilds is refused: the
                // caller reads the window whole instead. The chunk's claim gets the refusal; the
                // read's other chunks are made and published as usual (a read of a window
                // without it takes them), then the read fails with the refusal.
                let refusal = InvalidRequest::Reduce {
                    shift: self.job.reduce,
                };
                stored.flight.fail(refusal.into());
                stored.flight.publish(Ok(Chunk::Absent))?;
                work.refused = true;
            } else if !self.rebuild(step) {
                step.flight_mut().publish(Ok(Chunk::Absent))?;
            }
        }
        Ok(progress)
    }

    /// The codec and the size of a chunk of the read's level, when they are known without its
    /// location.
    fn sized(&self, stored: &Stored) -> Option<(u16, Size)> {
        plan::sized(self.src?, stored.index)
    }

    /// Gives `stored` its location, or says that the level does not store it.
    fn place(&self, stored: &mut Stored, loc: Option<Loc>) -> Result<()> {
        let Resolved::Stored { loc, heavy } = self.checked(loc)? else {
            // rebuilt or left to the background, whole
            stored.part = None;
            stored.at = At::Missing;
            return Ok(());
        };
        let codec = self.codec(stored.level, loc.codec)?;
        let decoders = self.core.decoders();
        // a chunk of a codec that decodes no region (a level of several codecs) is decoded whole,
        // and claimed, so the next read paints it from the cache
        if stored.part.is_some() && !decoders.decodes_regions(codec) {
            stored.part = None;
            stored.flight.claim_late(self.core);
            if stored.flight.done().is_some() {
                self.core.cache(CacheClass::Chunks).count_hits(1);
                stored.at = At::Decoded;
                return Ok(());
            }
        }
        // a part is worth a hand-off as a chunk of its size is
        let heavy = match stored.part {
            Some(part) => part.size().pixels() >= decoders.heavy_pixels(codec),
            None => heavy,
        };
        stored.at = At::Located { loc, heavy };
        Ok(())
    }

    /// A location of a chunk of the read's level, checked before anything is read there.
    pub(super) fn checked(&self, loc: Option<Loc>) -> Result<Resolved> {
        let Some(src) = self.src else {
            return Ok(Resolved::Missing);
        };
        plan::resolved(
            &self.job.slide.desc,
            src,
            loc,
            self.core.decoders(),
            self.limits(),
        )
    }

    /// Turns a stored chunk that is not there into the piece that rebuilds it, under the same
    /// claim. False when the level rebuilds nothing.
    fn rebuild(&self, step: &mut Step) -> bool {
        let (Make::Stored(stored), Some(synth)) = (&mut step.make, self.rebuilds()) else {
            return false;
        };
        // the whole cell at full size, shrunk afterwards when the read is reduced
        let cell = self.cell(stored.index);
        let flight = stored.flight.take();
        step.make = Make::Piece(Piece::new(flight, cell, Arc::clone(synth), self.job.reduce));
        true
    }

    /// The cell of chunk `index` of the level, empty when the level is not a grid.
    fn cell(&self, index: u64) -> Rect {
        match self.src.map(|src| &src.layout) {
            Some(Layout::Grid { grid, .. }) => cell_rect(grid, index).unwrap_or_default(),
            _ => Rect::default(),
        }
    }

    /// What rebuilds the chunks the level does not store.
    pub(super) fn rebuilds(&self) -> Option<&'a Arc<dyn Synthesize>> {
        match &self.src?.missing {
            Missing::Derive(synth) => Some(synth),
            Missing::Background | Missing::BackgroundNoReduce => None,
        }
    }

    /// The read is reduced, and the level refuses that for a chunk it does not store.
    fn refuses_missing(&self) -> bool {
        self.job.reduce > 0
            && self.src.is_some_and(|src| {
                matches!(
                    src.missing,
                    Missing::Derive(_) | Missing::BackgroundNoReduce
                )
            })
    }

    /// Decodes every chunk fetched.
    pub(super) async fn decode(&self, steps: &mut [Step]) -> Result<bool> {
        let mut places = Vec::new();
        let mut jobs = Vec::new();
        let mut heavies = Vec::new();
        let mut work = 0u64;
        for (place, stored) in stored_mut(steps) {
            if !matches!(stored.at, At::Fetched { .. }) {
                continue;
            }
            let At::Fetched {
                codec,
                size,
                heavy,
                parts,
                paid: _,
            } = std::mem::replace(&mut stored.at, At::Decoded)
            else {
                continue;
            };
            let codec = self.codec(stored.level, codec)?;
            let pixels = stored.part.map_or(size, |part| part.size()).pixels();
            let heavy_pixels = self.core.decoders().heavy_pixels(codec).max(1);
            work = work.saturating_add(pixels.saturating_mul(HEAVY_WORK) / heavy_pixels);
            jobs.push(DecodeJob::Stored {
                codec: codec.clone(),
                parts,
                req: DecodeReq {
                    region: stored.part,
                    reduce: stored.reduce,
                    expect: size,
                    at: ChunkAt {
                        image: self.job.image,
                        level: stored.level,
                        index: stored.index,
                    },
                },
                limits: self.job.slide.limits.clone(),
            });
            places.push(place);
            heavies.push(heavy);
        }
        if jobs.is_empty() {
            return Ok(false);
        }
        let decoded = self.sched.run(jobs, &heavies, work).await;
        // Every result is published before an error is returned: a chunk that decoded is not
        // left to abandon, and every claim's waiters learn their outcome now.
        let mut first_err = None;
        for (place, chunk) in places.into_iter().zip(decoded) {
            // a chunk stored but not there (a JPEG tile whose marker an Aperio scanner overwrote)
            // is rebuilt as a missing one is
            if place.input.is_none()
                && matches!(chunk, Ok(Chunk::Absent))
                && self.rebuild(&mut steps[place.step])
            {
                continue;
            }
            let Some(stored) = stored_at(steps, place) else {
                continue;
            };
            let waited = stored.flight.waited();
            if let Err(err) = stored.flight.publish(chunk) {
                let err = match place.input {
                    Some(_) => self.fail(&mut steps[place.step], err),
                    None if waited => shared(err),
                    None => err,
                };
                first_err.get_or_insert(err);
            }
        }
        first_err.map_or(Ok(true), Err)
    }

    /// Composes the pieces of `steps[among]` whose inputs are all there.
    async fn compose(&self, steps: &mut [Step], among: Range<usize>) -> Result<bool> {
        let mut at = Vec::new();
        let mut jobs = Vec::new();
        for (i, step) in steps.iter().enumerate().take(among.end).skip(among.start) {
            let Make::Piece(piece) = &step.make else {
                continue;
            };
            if !piece.flight.ours() {
                continue;
            }
            // most pieces miss an input at first: looked at before anything is allocated
            if !piece.listed() || piece.inputs().iter().any(|input| input.done().is_none()) {
                continue;
            }
            let inputs: Option<Vec<Arc<Chunk>>> = piece
                .inputs()
                .iter()
                .map(|input| input.done().cloned())
                .collect();
            if let Some(inputs) = inputs {
                at.push(i);
                jobs.push(compose_job(piece, inputs, self.job.slide.limits.clone()));
            }
        }
        if jobs.is_empty() {
            return Ok(false);
        }
        let heavy = vec![true; jobs.len()];
        let composed = self.sched.run(jobs, &heavy, 0).await;
        // as in `decode`: every piece is published, then the first error returned
        let mut first_err = None;
        for (i, chunk) in at.into_iter().zip(composed) {
            if let Make::Piece(piece) = &mut steps[i].make {
                piece.composed();
            }
            if let Err(err) = steps[i].flight_mut().publish(chunk) {
                first_err.get_or_insert(err);
            }
        }
        first_err.map_or(Ok(true), Err)
    }

    /// Runs the nested reads, all in one pass (one pass per nested read made a derived level
    /// quadratic in its pieces). The piece a nested read completes is composed and published
    /// before the next one starts, as that one may wait for another read (invariant I3). The
    /// inputs of a piece are read in order, so a fallback sees the input before it done.
    async fn fill(&self, work: &mut Work) -> Result<bool> {
        let Work { steps, waiting, .. } = work;
        let mut todo: Vec<Place> = Vec::new();
        for (step, one) in steps.iter().enumerate() {
            for (i, input) in one.inputs().iter().enumerate() {
                if matches!(
                    input,
                    PieceInput::Nested(Nested {
                        got: NestedGot::Todo,
                        ..
                    })
                ) {
                    let input = Some(i);
                    todo.push(Place { step, input });
                }
            }
        }
        let mut ran = false;
        for Place { step, input } in todo {
            // a dropped `Pool` read stops between nested reads, not after all of them
            if self.cancel.load(Ordering::Acquire) && steps[step].flight().listeners() == 0 {
                continue;
            }
            ran = true;
            let i = input.unwrap_or(0);
            let got = match window_of(steps[step].inputs(), i) {
                Some(window) => {
                    let read = self.nested(window);
                    let read = self.unless_gone(steps, waiting, read).await;
                    // given up, not failed: a read that came for the piece just now makes it
                    read.ok_or(Error::Cancelled)?
                }
                None => Ok(NestedGot::Skipped(Arc::new(Chunk::Absent))),
            };
            let got = match got {
                Ok(got) => got,
                Err(e) => return Err(self.fail(&mut steps[step], e)),
            };
            if let Some(PieceInput::Nested(nested)) = steps[step].inputs_mut().get_mut(i) {
                nested.got = got;
            }
            self.compose(steps, step..step.saturating_add(1)).await?;
        }
        Ok(ran)
    }

    /// `window`, a read of another level into a window of its own. With `alpha`, an RGB8 level is
    /// read as RGBA: alpha 0 (and colour 0) where the level has no data, 255 elsewhere.
    async fn nested(&self, nested: NestedWindow) -> Result<NestedGot> {
        self.meter.work(nested.rect.size().pixels())?;
        let job = ReadJob {
            level: nested.level,
            rect: nested.rect,
            reduce: nested.reduce,
            ..self.job
        };
        match self.boxed_window(job, nested.alpha).await {
            Ok(chunk) => {
                let hold = Hold::of(&self.meter, chunk.size().map_or(0, |size| size.pixels()))?;
                Ok(NestedGot::Done(Arc::new(chunk), hold))
            }
            Err(e) if nested.reduce > 0 && refuses_reduce(&e) => {
                Ok(NestedGot::Refused(Arc::new(Chunk::Absent)))
            }
            Err(e) => Err(e),
        }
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

/// What a nested input reads.
struct NestedWindow {
    level: u16,
    rect: Rect,
    alpha: bool,
    reduce: u8,
}

/// The window that input `i` of a piece reads; `None` for a fallback nothing asks for.
fn window_of(inputs: &[PieceInput], i: usize) -> Option<NestedWindow> {
    let PieceInput::Nested(nested) = inputs.get(i)? else {
        return None;
    };
    // a fallback is read only after a refused reduced read; else it stands for nothing
    let refused = |input: &PieceInput| {
        matches!(
            input,
            PieceInput::Nested(Nested {
                got: NestedGot::Refused(_),
                ..
            })
        )
    };
    if nested.fallback && !i.checked_sub(1).is_some_and(|b| refused(&inputs[b])) {
        return None;
    }
    Some(NestedWindow {
        level: nested.level,
        rect: nested.rect,
        alpha: nested.alpha,
        reduce: nested.reduce,
    })
}

/// The stored chunk of `step`, when its place in the file is not known.
fn not_found(step: &mut Step) -> Option<&mut Stored> {
    match &mut step.make {
        Make::Stored(stored) if matches!(stored.at, At::Unknown) => Some(stored),
        _ => None,
    }
}

/// The first input another read makes.
fn waiting_input(steps: &mut [Step]) -> Option<Place> {
    stored_mut(steps)
        .find(|(place, stored)| place.input.is_some() && stored.flight.waiting())
        .map(|(place, _)| place)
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
    /// The steps other reads make that the reads of this thread looked at, to locate or count them.
    static AWAITED_VISITS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The steps other reads make that the reads of this thread looked at, to locate or count them.
#[cfg(test)]
pub(super) fn awaited_visits() -> u64 {
    AWAITED_VISITS.get()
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
        Some(chunk) => {
            out.insert(step, chunk);
            true
        }
        None => false,
    }
}
