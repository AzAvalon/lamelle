//! Where a read's decodes run, and how it waits for another read.

use super::pool::{ActiveRead, DecodeJob, Share, decode_on_pool, fan_out};
#[allow(
    unused_imports,
    reason = "native or browser exports wait_caller; the other file is empty on this target"
)]
use super::{browser::*, native::*};
use crate::core::{
    cache::{Outcome, Waiter},
    chunk::Chunk,
    cursor::saturating_usize,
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

/// The work of a chunk just heavy enough for a pool thread of its own
/// ([`Decoders::heavy_pixels`](crate::core::source::Decoders::heavy_pixels)). Lighter chunks are
/// counted in parts of it.
pub(super) const HEAVY_WORK: u64 = 64;
/// The least work light chunks are shared from when most threads are idle: a quarter of a heavy
/// chunk, 64 Ki pixels of JPEG, about 0.2 ms. Twice that when half of the threads or more are
/// busy: a pool thread then often shares its core with one of them.
const SHARED_WORK: u64 = HEAVY_WORK / 4;
/// The work each pool thread asked to help is there for.
const HELPER_WORK: u64 = HEAVY_WORK / 8;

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
    /// thread of its own. `work`: what all of them cost, in parts of [`HEAVY_WORK`]; not looked at
    /// when one of them is heavy.
    pub(super) async fn run(
        &self,
        jobs: Vec<DecodeJob>,
        heavy: &[bool],
        work: u64,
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
        let any_heavy = heavy.iter().any(|h| *h);
        let helpers = if any_heavy {
            0
        } else {
            self.helpers(jobs.len(), work)
        };
        if helpers > 0 {
            let mut placed: Vec<Option<Result<Chunk, Error>>> =
                (0..jobs.len()).map(|_| None).collect();
            let share = Share::new(jobs);
            let asked = pool.help(&share, helpers, active);
            while let Some((i, job)) = share.take() {
                placed[i] = Some(pool.run_inline(job));
            }
            for helper in asked {
                for (i, chunk) in helper.finish().await {
                    placed[i] = Some(chunk);
                }
            }
            return in_order(placed);
        }
        // Heavy chunks fan out while a pool thread is idle (the decodes running now and this one
        // leave a slot) or helps another read, which it leaves once they wait for a slot. They
        // always do from a lane: its thread runs other reads' futures too (cache hits, reads
        // waiting on this one's chunks), which wait behind every decode it runs inline but not
        // behind a queued one; its decodes still take the pool's slots.
        let busy = pool.busy().saturating_sub(pool.helping());
        let fan = (mode == Mode::Lane || fan_out(busy + 1, pool.threads(), tuning))
            && tuning.fan_out
            && jobs.len() > 1
            && any_heavy;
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
        in_order(placed)
    }

    /// The pool threads to share `jobs` light jobs with, which cost `work` together: none when they
    /// are not worth waking one, never more than the cores that have nothing to do.
    fn helpers(&self, jobs: usize, work: u64) -> usize {
        if jobs < 2 || work < SHARED_WORK || !self.core.tuning().fan_out {
            return 0;
        }
        let pool = self.core.pool();
        let idle = pool.idle();
        if idle <= pool.threads() / 2 && work < 2 * SHARED_WORK {
            return 0;
        }
        idle.min(jobs - 1).min(saturating_usize(work / HELPER_WORK))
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

/// The results of a read's jobs, each at its job's place.
fn in_order(placed: Vec<Option<Result<Chunk, Error>>>) -> Vec<Result<Chunk, Error>> {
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

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, ops::Range, thread};

    use super::{
        super::{
            checks::CountSpawn,
            claims::{Dec, core, decode_job, until},
        },
        HEAVY_WORK, Mode, SHARED_WORK, Sched,
    };
    use crate::core::{chunk::Chunk, task::block_on};

    fn bytes(c: &Chunk) -> Vec<u8> {
        match c {
            Chunk::U8 { data, .. } => data.to_vec(),
            _ => panic!("not 8-bit samples"),
        }
    }

    /// Oldest read first, on the fan-out path of a `Caller` read: it queues all but
    /// one of its heavy decodes with its read number, so they run before the jobs of a read
    /// that began after it, even when that read queued its jobs first. Two of the pool's three
    /// threads are held, so the third runs the queue one job at a time, in the queue's order.
    #[test]
    fn a_fanned_out_read_queues_its_jobs_with_its_number() {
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
            let got = block_on(sched.run(jobs, &[true; 3], 0));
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

    /// Light chunks are shared when they are enough work together, with the cores that have nothing
    /// to do: they have to be twice as much once half of the threads are busy.
    #[rstest::rstest]
    #[case::alone(1, 4, SHARED_WORK, 2)]
    #[case::a_thread_for_each_part_of_the_work(1, 9, HEAVY_WORK, 7)]
    #[case::a_job_stays_with_the_read(1, 3, HEAVY_WORK, 2)]
    #[case::one_job(1, 1, HEAVY_WORK, 0)]
    #[case::too_little_work(1, 4, SHARED_WORK - 1, 0)]
    #[case::half_of_the_threads_busy(4, 4, SHARED_WORK, 0)]
    #[case::half_of_them_and_more_work(4, 9, 2 * SHARED_WORK, 4)]
    #[case::a_thread_left(7, 9, HEAVY_WORK, 1)]
    #[case::every_thread_busy(8, 9, HEAVY_WORK, 0)]
    fn light_chunks_are_shared_with_idle_cores(
        #[case] reads: usize,
        #[case] jobs: usize,
        #[case] work: u64,
        #[case] want: usize,
    ) {
        let core = core(Dec::new(), CountSpawn::new(), 8);
        let reads: Vec<_> = (0..reads).map(|_| core.pool().begin_read()).collect();
        let sched = Sched {
            core: &core,
            mode: Mode::Caller,
            active: reads.first(),
        };
        assert_eq!(sched.helpers(jobs, work), want);
    }

    /// A read alone decodes several of its light chunks at once, and gets them in order.
    #[test]
    fn a_read_alone_decodes_light_chunks_side_by_side() {
        let dec = Dec::with(BTreeSet::from([0, 1, 2]), u64::MAX);
        let core = core(dec.clone(), CountSpawn::new(), 4);
        let of_reader = core.clone();
        let reader = thread::spawn(move || {
            let active = of_reader.pool().begin_read();
            let sched = Sched {
                core: &of_reader,
                mode: Mode::Caller,
                active: Some(&active),
            };
            let jobs = (0..6).map(decode_job).collect();
            block_on(sched.run(jobs, &[false; 6], HEAVY_WORK))
        });
        // none of the three ends before all of them have begun
        until(
            || [0, 1, 2].iter().all(|i| dec.decoded().contains(i)),
            "three decodes at once",
        );
        for i in [2, 1, 0] {
            dec.release(i);
        }
        let got = reader.join().unwrap();
        let alone = Sched {
            core: &core,
            mode: Mode::Here,
            active: None,
        };
        let want = block_on(alone.run((0..6).map(decode_job).collect(), &[false; 6], 0));
        assert_eq!(got.len(), 6);
        for (g, w) in got.iter().zip(&want) {
            assert_eq!(bytes(g.as_ref().unwrap()), bytes(w.as_ref().unwrap()));
        }
    }

    /// A read of heavy chunks that begins while every thread decodes the light ones of another gets
    /// the threads that helped it, before that one ends.
    #[test]
    fn heavy_chunks_get_the_threads_that_help_a_read() {
        const LIGHT_JOBS: u64 = 1000;
        let heavy = LIGHT_JOBS..LIGHT_JOBS + 4;
        let dec = Dec::with((0..heavy.end).collect(), u64::MAX);
        let core = core(dec.clone(), CountSpawn::new(), 4);
        let read = |jobs: Range<u64>, heavy: bool| {
            let core = core.clone();
            thread::spawn(move || {
                let active = core.pool().begin_read();
                let sched = Sched {
                    core: &core,
                    mode: Mode::Caller,
                    active: Some(&active),
                };
                let jobs: Vec<_> = jobs.map(decode_job).collect();
                let heavy = vec![heavy; jobs.len()];
                block_on(sched.run(jobs, &heavy, 4 * HEAVY_WORK)).len()
            })
        };
        let light = read(0..LIGHT_JOBS, false);
        until(|| dec.decoded().len() == 4, "a decode on each thread");
        let other = read(heavy.clone(), true);
        until(
            || core.pool().waiting() >= 2,
            "the other read and a pool thread wait",
        );
        // the light chunks go on until the last helper has left
        until(
            || {
                for i in dec.decoded() {
                    if !heavy.contains(&i) && core.pool().helping() > 0 {
                        dec.release(i);
                    }
                }
                core.pool().helping() == 0
            },
            "the helpers leave",
        );
        until(
            || dec.decoded().iter().filter(|i| heavy.contains(i)).count() >= 3,
            "three heavy decodes at once",
        );
        let light_begun = dec.decoded().iter().filter(|i| !heavy.contains(i)).count();
        assert!(
            light_begun < LIGHT_JOBS as usize,
            "the helpers stayed until the end"
        );
        for i in 0..heavy.end {
            dec.release(i);
        }
        assert_eq!(other.join().unwrap(), 4);
        assert_eq!(light.join().unwrap() as u64, LIGHT_JOBS);
    }

    /// A `Here` read (on the caller's executor) decodes at its first poll, whatever the pool
    /// does: with every slot held by other decodes, and with more reads in progress than
    /// threads. It holds claims meanwhile, so waiting would let a caller that stops polling it
    /// block the other reads of its chunks. The chunks are the same as a `Caller` read's.
    #[test]
    fn a_here_read_never_waits() {
        use std::{
            future::Future,
            pin::pin,
            task::{Context, Poll, Waker},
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
        let mut here = pin!(here.run(jobs(), &[false; 3], 0));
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
        let want = block_on(sched(Mode::Caller).run(jobs(), &[false; 3], 0));
        assert_eq!(got.len(), 3);
        for (g, w) in got.iter().zip(&want) {
            assert_eq!(bytes(g.as_ref().unwrap()), bytes(w.as_ref().unwrap()));
        }
    }
}
