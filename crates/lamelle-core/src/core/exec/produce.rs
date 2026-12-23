//! The life of a read's chunks: claimed, located, fetched, decoded or composed, published.

use std::{
    future::poll_fn,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
};

use bytes::Bytes;

use super::{
    chan::{Chan, CloseOnDrop, StopOnDrop},
    fetch::fetch,
    level::{LevelView, cell_rect, codec_of, full_cell, level_codec, level_src, open_level},
    meter::{self, Hold, Meter},
    need::satisfy,
    paint::Got,
    part::{PartBoxes, part_boxes, part_worth},
    pool::{ActiveRead, DecodeJob},
    read::{Depth, ReadJob, boxed_buf, count_step_hits, launch, limits},
    sched::{Mode, run_many, wait_waiter},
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
    geom::{Grid, Point, Rect},
    io::Access,
    owner::Core,
    plan::{self, Plan, PlanError, Resolved, StepKind, Tables},
    source::{CacheClass, DecodeReq, DerivedKey, Input, Layout, Loc, Missing, Synthesize},
    tuning::RegionDecode,
};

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
pub(super) async fn produce(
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
pub(super) fn holds_claims(items: &[Item]) -> bool {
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

/// Ends the claim of the derived piece `item` with `err`, the error its inputs or its plan
/// failed with, and gives the error back for the read. A refusal of this read's `meter` says
/// nothing of the piece: its claim is abandoned, and its waiters claim it again, each under a
/// meter of its own.
pub(super) fn fail_piece(meter: &Meter, item: &mut Item, err: Error) -> Error {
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
pub(super) async fn produce_in(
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

pub(super) fn adopt(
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

pub(super) fn claim_stored(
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

/// Step `step`'s chunk `index`, which the cache did not hold ([`cache_hit`]), of which the read
/// paints `part` ([`part_boxes`]): the first time a read needs it under [`RegionDecode::Large`]
/// or every time under [`RegionDecode::Always`], only the part is decoded, without a claim: it
/// is not cached, and a read waiting for the whole chunk does not wait for it. Otherwise, or
/// when another read is decoding the whole chunk now (the read waits for it), the whole chunk is
/// claimed, as [`claim_stored`] claims it.
#[allow(clippy::too_many_arguments)]
pub(super) fn claim_part(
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

pub(super) fn claim_derived(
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

pub(super) fn cached_key(
    job: &ReadJob<'_>,
    synth: &dyn Synthesize,
    piece: Rect,
) -> Option<ChunkKey> {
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

pub(super) fn synth_of(job: &ReadJob<'_>, _plan: &Plan, _step: u32) -> Result<Arc<dyn Synthesize>> {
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

pub(super) async fn expand(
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

pub(super) fn claim_input(core: &Core, job: &ReadJob<'_>, input: Input) -> Inp {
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

pub(super) async fn locate(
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

pub(super) fn apply_resolved(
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

#[allow(clippy::too_many_arguments)]
pub(super) async fn decode(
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

pub(super) fn kind_reduce(kind: ChunkKind) -> u8 {
    match kind {
        ChunkKind::Pixels { reduce } => reduce,
        _ => 0,
    }
}

pub(super) fn stored_job(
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

pub(super) async fn fill_reads(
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

pub(super) async fn compose(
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
pub(super) async fn compose_some(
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

pub(super) fn apply_input_outcome(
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
pub(super) fn reclaim_input(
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
