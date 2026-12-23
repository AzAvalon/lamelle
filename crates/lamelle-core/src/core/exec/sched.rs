//! Where a read's decodes run, and how it waits for another read.

use super::pool::{ActiveRead, DecodeJob, decode_on_pool, fan_out};
#[allow(
    unused_imports,
    reason = "native or browser exports wait_caller; the other file is empty on this target"
)]
use super::{browser::*, native::*};
use crate::core::{
    cache::{Outcome, Waiter},
    chunk::Chunk,
    error::{CorruptKind, Error, corrupt},
    owner::Core,
};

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

/// Where one read's decodes run and how it waits. A read gives it jobs and claims' waiters, and
/// knows nothing of threads.
#[derive(Clone, Copy)]
pub(super) struct Sched<'a> {
    pub(super) core: &'a Core,
    pub(super) mode: Mode,
    /// The read in progress these decodes belong to. A nested read shares its outer read's.
    pub(super) active: Option<&'a ActiveRead>,
}

impl Sched<'_> {
    /// Runs `jobs`, and gives their results in the same order. `heavy`: by job, worth a pool
    /// thread of its own.
    pub(super) async fn run(
        &self,
        jobs: Vec<DecodeJob>,
        heavy: &[bool],
    ) -> Vec<Result<Chunk, Error>> {
        let Sched { core, mode, active } = *self;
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
        let mut placed: Vec<Option<Result<Chunk, Error>>> = (0..n).map(|_| None).collect();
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

    /// Waits for a chunk another read is producing, with this read parked (not counted by the
    /// decode rule) for the wait. A `Caller` read blocks its own thread; a `Pool` producer awaits,
    /// so it never blocks a thread of the spawner. There is no deadline: every claim resolves,
    /// so the wait ends when the claim does.
    pub(super) async fn wait(&self, waiter: Waiter) -> Outcome {
        let _parked = self.active.map(ActiveRead::parked);
        let waiter = if self.mode == Mode::Caller {
            match wait_caller(waiter) {
                Ok(outcome) => return outcome,
                Err(waiter) => waiter,
            }
        } else {
            waiter
        };
        waiter.await
    }
}

#[cfg(test)]
mod tests {
    /// Oldest read first, on the fan-out path of a `Caller` read: it queues all but
    /// one of its heavy decodes with its read number, so they run before the jobs of a read
    /// that began after it, even when that read queued its jobs first. Two of the pool's three
    /// threads are held, so the third runs the queue one job at a time, in the queue's order.
    #[test]
    fn a_fanned_out_read_queues_its_jobs_with_its_number() {
        use std::{collections::BTreeSet, thread};

        use super::{
            super::{
                checks::CountSpawn,
                claims::{Dec, core, decode_job, until},
            },
            Mode, Sched,
        };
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
            let sched = Sched {
                core: &core_a,
                mode: Mode::Lane,
                active: Some(&a),
            };
            let got = block_on(sched.run(jobs, &[true; 3]));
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

        use super::{
            super::{
                checks::CountSpawn,
                claims::{Dec, core, decode_job, until},
            },
            Mode, Sched,
        };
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
        let sched = |mode| Sched {
            core: &core,
            mode,
            active: None,
        };
        let here = sched(Mode::Here);
        let mut here = pin!(here.run(jobs(), &[false; 3]));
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
        let want = block_on(sched(Mode::Caller).run(jobs(), &[false; 3]));
        assert_eq!(got.len(), 3);
        for (g, w) in got.iter().zip(&want) {
            assert_eq!(bytes(g.as_ref().unwrap()), bytes(w.as_ref().unwrap()));
        }
    }
}
