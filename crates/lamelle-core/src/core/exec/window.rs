//! Makes the chunks of a window before its reads: their bytes first, then their pixels, one at a
//! time on idle cores. A chunk is claimed only when a core is free for it, so a read that comes
//! first makes it itself.

use std::{
    collections::BTreeSet,
    future::{Future, poll_fn},
    ops::Range,
    pin::pin,
    sync::{Arc, atomic::Ordering},
    task::Poll,
};

use futures_util::future::{Either, select};

use super::{
    level::{level_src, open_level},
    meter::Meter,
    paint::format_of,
    prepare::{Asked, Going},
    produce::{Read, Work, derived_key},
    read::{Depth, ReadJob, budget, prepare},
    sched::{Mode, Sched},
    unit::{At, Flight, Make, Piece, PieceInput, Place, Step, Stored, stored_at, stored_mut},
};
use crate::core::{
    chunk::Chunk,
    cursor::saturating_usize,
    error::{Error, InvalidRequest, Result},
    io::ToFetch,
    owner::Core,
    plan::StepKind,
    source::CacheClass,
    telemetry::Stamp,
};

/// Makes the chunks of `job` that the cache does not hold and leaves them there, for the reads that
/// come next: nothing is painted, and the decodes wait behind those of every read. Whether nothing
/// else was making some of them.
///
/// # Errors
///
/// As a read of `job`, and [`Error::Cancelled`] once `run` is stopped.
pub(super) async fn prepare_window(core: &Core, job: &ReadJob<'_>, run: &Going) -> Result<bool> {
    let depth = Depth::top(core, job);
    let (samples, ..) = open_level(job.slide, job.image, job.level)?;
    let mut planned = prepare(core, job, format_of(samples)?, depth)?;
    // a piece is composed alone: its claim waits for a core
    planned.bands = (0u32..)
        .zip(&planned.plan.steps)
        .map(|(step, _)| vec![step])
        .collect();
    let planned = Arc::new(planned);
    let src = level_src(job, job.level);
    let active = core.pool().begin_ahead();
    let sched = Sched {
        core,
        // the bytes of a file on this machine are at hand: its chunks are decoded where they are
        // read. Those of a store come to a thread that serves its replies
        mode: if job.slide.blocking_io {
            Mode::Lane
        } else {
            Mode::Pool
        },
        active: Some(&active),
    };
    let meter = || Meter::new(budget(core, job, src));
    let read = Read::new(core, *job, src, sched, meter(), depth, &run.stop);
    let window = Read {
        claims_late: true,
        ..Read::new(core, *job, src, sched, meter(), depth, &run.stop)
    };
    let cache = core.cache(CacheClass::Chunks);
    let mut coming = job.slide.ahead.coming();
    let mut whole = true;
    let mut work = Work::default();
    // the pieces that the cache keeps. The others are cut at their read's origin: only that read
    // can use them, and their inputs alone are made here
    let mut composed: BTreeSet<u32> = BTreeSet::new();
    for (step, planned_step) in (0u32..).zip(&planned.plan.steps) {
        let make = match planned_step.what {
            StepKind::Stored { chunk } => {
                let key = planned_step.key;
                if cache.get(&key).is_some() {
                    continue;
                }
                if cache.in_flight(&key) || !coming.takes(key) {
                    whole = false;
                    continue;
                }
                Make::Stored(Stored {
                    flight: Flight::alone(Some((CacheClass::Chunks, key))),
                    level: job.level,
                    index: chunk,
                    reduce: job.reduce,
                    part: None,
                    at: At::Unknown,
                })
            }
            StepKind::Derived { piece } => {
                let synth = planned.synth()?;
                if let Some(key) = derived_key(job, synth.as_ref(), piece) {
                    if core.cache(synth.cache()).get(&key).is_some() {
                        continue;
                    }
                    composed.insert(step);
                }
                Make::Piece(Piece::new(Flight::alone(None), piece, Arc::clone(synth), 0))
            }
        };
        work.steps.push(Step {
            step,
            make,
            awaited: None,
        });
    }
    let of_chunks: Vec<u32> = work
        .steps
        .iter()
        .filter(|step| step.is_stored())
        .map(|step| step.step)
        .collect();
    window.locate(&mut work).await?;
    if work.refused {
        return Err(InvalidRequest::Reduce { shift: job.reduce }.into());
    }
    for step in &work.steps {
        if step.flight().done().is_some() {
            // nothing is stored there
            let planned_step = planned
                .plan
                .steps
                .get(saturating_usize(u64::from(step.step)));
            if let Some(key) = planned_step.map(|s| s.key) {
                let mut flight = Flight::claim(core, CacheClass::Chunks, key);
                if flight.claimed() {
                    flight.publish(Ok(Chunk::Absent))?;
                }
            }
        } else if !step.is_stored() && of_chunks.binary_search(&step.step).is_ok() {
            // it is rebuilt from others
            composed.insert(step.step);
        }
    }
    work.steps.retain(|step| step.flight().done().is_none());
    window.expand(&mut work).await?;
    for step in &mut work.steps {
        let mut elsewhere = false;
        let Make::Piece(piece) = &mut step.make else {
            continue;
        };
        for stored in piece.stored_inputs_mut() {
            let Some(key) = stored.flight.key() else {
                continue;
            };
            let here = cache.get(&key).is_some();
            let takes = !here && !cache.in_flight(&key) && coming.takes(key);
            if !takes {
                stored.at = At::Decoded;
                elsewhere |= !here && !coming.has(&key);
            }
        }
        // its read composes it, once another run has made the rest
        whole &= !elsewhere;
        // composed here only of tiles that are at hand: its claim waits for no bytes
        let nested = |input: &PieceInput| matches!(input, PieceInput::Nested(_));
        if elsewhere || piece.inputs().iter().any(nested) {
            composed.remove(&step.step);
        }
    }
    bring(&window, run, &mut work).await?;
    let fetched: Vec<(Place, At)> = stored_mut(&mut work.steps)
        .filter(|(_, stored)| matches!(stored.at, At::Fetched { .. }))
        .map(|(place, stored)| (place, std::mem::replace(&mut stored.at, At::Decoded)))
        .collect();
    let mut idle = None;
    for (place, at) in fetched {
        idle = Some(core.pool().keep_core(idle, run.id).await);
        if run.stop.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        let Some(stored) = stored_at(&mut work.steps, place) else {
            continue;
        };
        stored.flight.claim_late(core);
        if !stored.flight.claimed() {
            whole &= place.input.is_some() || stored.flight.done().is_some();
            continue;
        }
        stored.at = at;
        window
            .decode(&mut work.steps[place.step..=place.step])
            .await?;
        // one stored and not there is rebuilt by its read, which must not wait for this run
        work.steps[place.step].flight_mut().unclaim();
        whole &= place.input.is_some() || work.steps[place.step].is_stored();
        if job.slide.blocking_io {
            give_way().await;
        }
    }
    for step in composed {
        idle = Some(core.pool().keep_core(idle, run.id).await);
        if run.stop.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        read.make(&planned, saturating_usize(u64::from(step)))
            .await?;
        if job.slide.blocking_io {
            give_way().await;
        }
    }
    Ok(whole)
}

/// Lets the other tasks of this thread go on, once: a read may have come to it, or have what it
/// waited for.
async fn give_way() {
    let mut gave = false;
    poll_fn(|cx| {
        if std::mem::replace(&mut gave, true) {
            // a thread that reads may wait for this core: it goes before the next claim, or the
            // reads of that chunk would wait for both
            std::thread::yield_now();
            return Poll::Ready(());
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
}

/// Fetches the bytes `work` needs for `run`, once it may, and waits until it may decode them.
async fn bring(window: &Read<'_>, run: &Going, work: &mut Work) -> Result<()> {
    let slide = window.job.slide;
    let (samples, ..) = open_level(slide, window.job.image, window.job.level)?;
    let pixel = u64::try_from(format_of(samples)?.bytes_per_pixel()).unwrap_or(u64::MAX);
    // the bytes it asks for, by blob, and the pixels stored in them
    let mut asks: Vec<(u32, Vec<Range<u64>>)> = Vec::new();
    let mut asked = Asked::default();
    for (_, stored) in stored_mut(&mut work.steps) {
        let At::Located { loc, .. } = &stored.at else {
            continue;
        };
        for r in &loc.ranges {
            asked.bytes = asked.bytes.saturating_add(r.end.saturating_sub(r.start));
        }
        asked.pixels = asked.pixels.saturating_add(loc.size.pixels());
        let decoded = loc.size.pixels() >> (2 * u32::from(stored.reduce.min(8)));
        asked.decoded = asked.decoded.saturating_add(decoded.saturating_mul(pixel));
        match asks.iter_mut().find(|(blob, _)| *blob == loc.blob.0) {
            Some((_, ranges)) => ranges.extend(loc.ranges.iter().cloned()),
            None => asks.push((loc.blob.0, loc.ranges.to_vec())),
        }
    }
    for step in &work.steps {
        if let Make::Piece(piece) = &step.make {
            let decoded = piece.rect.size().pixels();
            asked.decoded = asked.decoded.saturating_add(decoded.saturating_mul(pixel));
        }
    }
    let blob_of = |blob: u32| window.blobs().get(saturating_usize(u64::from(blob)));
    // a file is priced once it is open
    for (blob, _) in &asks {
        if let Some(blob) = blob_of(*blob) {
            blob.get(&[], window.access).await?;
        }
    }
    let ahead = &slide.ahead;
    if slide.blocking_io {
        let need = ToFetch {
            bytes: asked.bytes,
            on_disk: 0,
        };
        while !ahead.may_fetch(window.core, run.id, need, asked)? {
            run.admitted.opened().await;
            if run.stop.load(Ordering::Acquire) {
                return Err(Error::Cancelled);
            }
        }
        // a file that is not mapped blocks this thread: a read comes between two tiles
        for step in &mut work.steps {
            give_way().await;
            if run.stop.load(Ordering::Acquire) {
                return Err(Error::Cancelled);
            }
            window
                .fetch(
                    std::slice::from_mut(step),
                    &mut work.waiting,
                    &mut work.out.hold,
                )
                .await?;
        }
        run.near.opened().await;
        return Ok(());
    }
    let need = || {
        let mut need = ToFetch::default();
        for (blob, ranges) in &asks {
            if let Some(blob) = blob_of(*blob) {
                need = need.plus(blob.to_fetch(ranges));
            }
        }
        need
    };
    let from = {
        let mut fetch = pin!(window.fetch(&mut work.steps, &mut work.waiting, &mut work.out.hold));
        loop {
            if run.stop.load(Ordering::Acquire) {
                return Err(Error::Cancelled);
            }
            // its requests are recorded when it is first polled
            let polled = poll_fn(|cx| {
                let _asking = ahead.asking();
                let may = ahead.may_fetch(window.core, run.id, need(), asked);
                Poll::Ready(may.map(|may| may.then(|| (Stamp::now(), fetch.as_mut().poll(cx)))))
            })
            .await?;
            match polled {
                Some((from, Poll::Ready(got))) => {
                    got?;
                    break from;
                }
                Some((from, Poll::Pending)) => {
                    let closed = pin!(run.closed.opened());
                    match select(fetch.as_mut(), closed).await {
                        Either::Left((got, _)) => got.map(drop)?,
                        Either::Right(_) => return Err(Error::Cancelled),
                    }
                    break from;
                }
                None => run.admitted.opened().await,
            }
        }
    };
    if asked.bytes > 0 {
        ahead.arrived(from.elapsed_ns());
    }
    run.near.opened().await;
    Ok(())
}
