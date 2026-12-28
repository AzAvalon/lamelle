//! The decode pool. A job is a stored decode or a compose: pure CPU, with no fetch and no look
//! at a cache. The pool has no `install` and no `scope`, and it never runs a whole read.
//!
//! A `Caller` read asks [`fan_out`] and [`decode_on_pool`], then:
//! - queues its jobs as one batch when [`decode_on_pool`] is true: one pool thread runs them in
//!   order, one hand-off a read, not one a chunk;
//! - otherwise, when [`fan_out`] is true (a pool thread is idle), queues all but one heavy job, runs one with
//!   [`DecodePool::run_inline`], and [`Ticket::try_run_inline`] on the rest before it awaits;
//! - otherwise, when its light jobs are enough work together and cores have nothing to do
//!   ([`DecodePool::idle`]), shares them ([`Share`]) with as many pool threads, which leave when
//!   other reads need the cores;
//! - otherwise runs each job with [`DecodePool::run_inline`].
//!
//! `Pool` mode queues every job. Pool threads and a caller that runs a job share one set of
//! slots, so together they never exceed [`DecodePool::threads`]. Queued jobs run the oldest
//! read's first, so a read's later stages do not queue behind reads that started after it. A
//! job does not call back into the pool: it would wait for a slot this run already holds.

use std::{
    cmp::{Ordering as CmpOrdering, Reverse},
    collections::BinaryHeap,
    fmt,
    future::poll_fn,
    iter::Enumerate,
    mem,
    panic::{self, AssertUnwindSafe},
    pin::Pin,
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
    vec::IntoIter,
};

use bytes::Bytes;

use crate::core::{
    buf::BufPool,
    chunk::Chunk,
    error::{CorruptKind, Result, corrupt, panicked},
    geom::Rect,
    limits::Limits,
    source::{Codec, DecodeCx, DecodeReq, Decoders, Synthesize},
    sync::lock,
    telemetry::{Count, Histogram, LiveHistogram, Sharded, Stamp, merged, total},
    tuning::{DecodeOn, Tuning},
};

use super::runner::Runner;

#[allow(
    unused_imports,
    reason = "native or browser exports runner; the other file is empty on this target"
)]
use super::{browser::*, native::*};

/// Fan heavy chunks out: fan-out is on, and fewer decodes would run than the pool has
/// threads. `busy`: the decodes running now (`DecodePool::busy`) and the one the caller is
/// about to run. Reads in progress are not the measure: a read parked on another's chunk, or
/// waiting for its bytes, holds no core, and a read whose chunks others wait for spreads them
/// while threads are idle.
#[must_use]
#[inline]
pub fn fan_out(busy: usize, threads: usize, tuning: &Tuning) -> bool {
    tuning.fan_out && busy < threads
}

/// Queue decodes on the pool instead of running them on the caller.
///
/// `on_pool_thread` is true when the caller is already running a job of this pool. A job must
/// not wait on another job queued behind it. The caller says so: the pool has no thread-local
/// and does not ask whether the thread belongs to some other pool.
///
/// [`DecodeOn::Auto`] queues only when more reads are in progress than the pool has threads.
/// That many reads, each decoding on its own thread, would run more decodes than there are
/// threads.
#[must_use]
#[inline]
pub fn decode_on_pool(
    active: usize,
    threads: usize,
    tuning: &Tuning,
    on_pool_thread: bool,
) -> bool {
    if on_pool_thread {
        return false;
    }
    match tuning.decode_on {
        DecodeOn::Pool => true,
        DecodeOn::Caller => false,
        DecodeOn::Auto => active > threads,
    }
}

/// One piece of CPU work. `limits`: the limits of the slide it is for when its open tightened
/// the engine's; `None`, the pool's (the engine's).
#[must_use = "a job does nothing until it is submitted or run"]
pub enum DecodeJob {
    /// Decode stored bytes with `codec`.
    Stored {
        codec: Codec,
        parts: Vec<Bytes>,
        req: DecodeReq,
        limits: Option<Arc<Limits>>,
    },
    /// Compose a derived piece from chunks that are already decoded.
    Compose {
        synth: Arc<dyn Synthesize>,
        piece: Rect,
        inputs: Vec<Arc<Chunk>>,
        limits: Option<Arc<Limits>>,
    },
}

/// Threads of the decode pool, jobs waiting for one, reads in progress, and what the jobs took.
/// The counters and histograms only grow: the work of an interval is the difference of two
/// snapshots ([`Histogram::since`]).
#[non_exhaustive]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PoolStats {
    /// Decode threads.
    pub threads: usize,
    /// Jobs queued that no thread has taken yet. A pool thread asked to help a read with its
    /// chunks counts as one until it begins.
    pub queued: usize,
    /// Reads in progress that are not parked on another read's chunk.
    pub reads: usize,
    /// How long each decode or compose took (nanoseconds), on a pool thread or on the thread
    /// of a read that ran it itself. Its `sum()` is the time the pool's slots were busy: over an
    /// interval, `threads` times the interval is all of them busy (the decodes' CPU, unless the
    /// machine has fewer cores than threads).
    pub decode: Histogram,
    /// Of those, the jobs a reading thread ran itself instead of a pool thread.
    pub caller_jobs: u64,
    /// The time of `caller_jobs` (nanoseconds).
    pub caller_ns: u64,
    /// How long each queued job waited (nanoseconds), from its submission to the start of its
    /// run: time held for room in the queue, then waiting for a thread. Long waits with the
    /// slots all busy are a pool short of threads; with them idle, jobs held for room. A pool
    /// thread that helps a read counts once, whatever the chunks it decodes; one that has not begun
    /// when the read ends does not count.
    pub wait: Histogram,
}

/// What one shard of the pool's threads measured.
#[derive(Default)]
struct PoolShard {
    decode: LiveHistogram,
    wait: LiveHistogram,
    caller_jobs: Count,
    caller_ns: Count,
}

/// Where decodes run. Cheap to clone: clones share the threads and the slots.
pub struct DecodePool {
    inner: Arc<Inner>,
}

/// The test `pool_runs_only_jobs` (invariant I4), compiled against the library: a closure is
/// not a [`DecodeJob`], so it cannot be submitted.
///
/// ```compile_fail,E0308
/// fn submit_a_closure(pool: &lamelle_core::core::exec::DecodePool) {
///     let _ = pool.submit(|| ());
/// }
/// ```
///
/// The same function with a job compiles, so the error above is the closure's:
///
/// ```
/// use lamelle_core::core::exec::{DecodeJob, DecodePool, Ticket};
///
/// fn submit_a_job(pool: &DecodePool, job: DecodeJob) -> Ticket {
///     pool.submit(job)
/// }
/// ```
#[cfg(all(doctest, feature = "testing"))]
pub struct PoolRunsOnlyJobs;

struct Inner {
    /// Dropped first, so its threads finish while [`Inner::exec`] is still alive.
    runner: Box<dyn Runner>,
    exec: Arc<Exec>,
}

struct Exec {
    threads: usize,
    slots: Slots,
    /// Reads in progress that are not parked. A hint the scheduling rule re-reads; no other
    /// memory depends on it.
    active: AtomicUsize,
    /// Reads in progress, the parked ones too.
    open: AtomicUsize,
    /// Reads that the cache serves, being painted ([`DecodePool::begin_paint`]).
    painting: AtomicUsize,
    /// What was given to a thread for local files and has not begun there: a thread that prepares
    /// something has to stop for it.
    arriving: AtomicUsize,
    /// Pool threads asked to help a read with its jobs, until they end or give their core back
    /// ([`DecodePool::help`]).
    helping: AtomicUsize,
    /// Reads in progress lately, in parts of [`LATELY`] ([`DecodePool::idle`]).
    lately: AtomicUsize,
    /// Jobs waiting for a pool thread, the oldest read's first (see [`Queued`]).
    queue: Mutex<BinaryHeap<Queued>>,
    /// The next number of a read, or of a job submitted for no read.
    next: AtomicU64,
    decoders: Arc<dyn Decoders>,
    bufs: BufPool,
    limits: Limits,
    ahead: AheadGate,
    /// What the jobs took, by thread.
    meter: Sharded<PoolShard>,
}

impl Exec {
    fn run(&self, job: DecodeJob, caller: bool) -> Result<Chunk> {
        let start = Stamp::now();
        let got = self.run_untimed(job);
        let took = start.elapsed_ns();
        let m = self.meter.here();
        m.decode.record(took);
        if caller {
            m.caller_jobs.add(1);
            m.caller_ns.add(took);
        }
        got
    }

    fn run_untimed(&self, job: DecodeJob) -> Result<Chunk> {
        match job {
            DecodeJob::Stored {
                codec,
                parts,
                req,
                limits,
            } => self
                .decoders
                .decode(&codec, &parts, &req, &self.cx(limits.as_deref())),
            DecodeJob::Compose {
                synth,
                piece,
                inputs,
                limits,
            } => synth.compose(piece, &inputs, &self.cx(limits.as_deref())),
        }
    }

    /// What a decode borrows: the pool's buffers, and the job's limits or the pool's.
    fn cx<'a>(&'a self, limits: Option<&'a Limits>) -> DecodeCx<'a> {
        DecodeCx {
            bufs: &self.bufs,
            limits: limits.unwrap_or(&self.limits),
        }
    }
}

/// How slowly the count of the reads in progress falls ([`DecodePool::idle`]). One that ended still
/// counts for this many looks at the idle cores. Of many that ended together, each look forgets one
/// in this many.
const LATELY: usize = 8;

/// The number of the reads that prepare windows nobody has asked for yet ([`ActiveRead`]). Those
/// in progress have greater ones.
const AHEAD: u64 = 0;

/// Work nobody has asked for yet, and what of it waits for an idle core.
#[derive(Default)]
struct AheadGate {
    state: Mutex<AheadState>,
    /// Those in `state.waiting`, and those about to be: read without the lock.
    waiting: AtomicUsize,
}

#[derive(Default)]
struct AheadState {
    running: usize,
    /// By the order they were begun in: the first is the nearest to the reads.
    waiting: std::collections::BTreeMap<(u64, u64), Waker>,
    next: u64,
}

/// One that waits for an idle core. Dropped before it has one, it gives its turn to the next.
struct Turn<'a> {
    exec: &'a Exec,
    place: (u64, u64),
    /// It waited, and has no core yet.
    waited: bool,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let was_woken = self.waited
            && lock(&self.exec.ahead.state)
                .waiting
                .remove(&self.place)
                .is_none();
        self.exec.ahead.waiting.fetch_sub(1, Ordering::SeqCst);
        if was_woken {
            self.exec.core_freed();
        }
    }
}

/// Something given to a thread for local files, until it begins there ([`DecodePool::arrives`]).
pub(crate) struct Arriving {
    exec: Arc<Exec>,
}

impl Drop for Arriving {
    fn drop(&mut self) {
        self.exec.arriving.fetch_sub(1, Ordering::SeqCst);
        self.exec.core_freed();
    }
}

/// A read that the cache serves, until this drops ([`DecodePool::begin_paint`]).
pub(crate) struct Painting<'a>(&'a AtomicUsize);

impl Drop for Painting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// An idle core lent to work nobody has asked for yet, until this drops.
pub(crate) struct Idle {
    exec: Arc<Exec>,
}

impl Drop for Idle {
    fn drop(&mut self) {
        lock(&self.exec.ahead.state).running -= 1;
        self.exec.core_freed();
    }
}

impl Exec {
    /// Cores in use for the reads in progress: one each, and one for each pool thread that helps.
    fn reading(&self) -> usize {
        self.active
            .load(Ordering::SeqCst)
            .saturating_add(self.helping.load(Ordering::SeqCst))
    }

    /// A core may have nothing to do: work ahead of the reads may take it.
    fn core_freed(&self) {
        if self.ahead.waiting.load(Ordering::SeqCst) == 0 {
            return;
        }
        let next = lock(&self.ahead.state).waiting.pop_first();
        if let Some((_, waker)) = next {
            waker.wake();
        }
    }
}

/// The right to run one decode. There are [`DecodePool::threads`] of them.
struct Slots {
    state: Mutex<SlotState>,
    cv: Condvar,
    total: usize,
}

struct SlotState {
    free: usize,
    /// Callers blocked in [`Slots::acquire_blocking`].
    waiting: usize,
}

/// Releases the slot it holds, including when the decode panics.
struct Hold<'a> {
    slots: &'a Slots,
}

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        self.slots.release();
    }
}

impl Slots {
    fn new(threads: usize) -> Slots {
        Slots {
            state: Mutex::new(SlotState {
                free: threads,
                waiting: 0,
            }),
            cv: Condvar::new(),
            total: threads,
        }
    }

    fn acquire_blocking(&self) -> Hold<'_> {
        let mut state = lock(&self.state);
        while state.free == 0 {
            state.waiting += 1;
            state = self.cv.wait(state).unwrap_or_else(PoisonError::into_inner);
            state.waiting -= 1;
        }
        state.free -= 1;
        Hold { slots: self }
    }

    fn try_acquire(&self) -> Option<Hold<'_>> {
        let mut state = lock(&self.state);
        if state.free == 0 {
            return None;
        }
        state.free -= 1;
        Some(Hold { slots: self })
    }

    fn release(&self) {
        let mut state = lock(&self.state);
        state.free += 1;
        debug_assert!(state.free <= self.total);
        drop(state);
        self.cv.notify_one();
    }

    fn waiters(&self) -> usize {
        lock(&self.state).waiting
    }

    /// Whether more threads wait for a slot than there are free ones.
    fn wanted(&self) -> bool {
        let state = lock(&self.state);
        state.waiting > state.free
    }

    /// Slots held: decodes running on pool threads and on callers.
    fn held(&self) -> usize {
        self.total.saturating_sub(lock(&self.state).free)
    }
}

impl DecodePool {
    /// A pool of `threads` workers. `0` is one worker per core on native targets; the browser
    /// ignores it and runs on the calling thread.
    ///
    /// # Errors
    ///
    /// A native pool fails when the OS cannot start its threads.
    pub fn new(
        threads: usize,
        decoders: Arc<dyn Decoders>,
        bufs: BufPool,
        limits: Limits,
    ) -> Result<DecodePool> {
        Ok(Self::with_runner(runner(threads)?, decoders, bufs, limits))
    }

    fn with_runner(
        runner: Box<dyn Runner>,
        decoders: Arc<dyn Decoders>,
        bufs: BufPool,
        limits: Limits,
    ) -> DecodePool {
        // A runner that reports no threads would leave every decode waiting.
        let threads = runner.threads().max(1);
        DecodePool {
            inner: Arc::new(Inner {
                runner,
                exec: Arc::new(Exec {
                    threads,
                    slots: Slots::new(threads),
                    active: AtomicUsize::new(0),
                    open: AtomicUsize::new(0),
                    painting: AtomicUsize::new(0),
                    arriving: AtomicUsize::new(0),
                    helping: AtomicUsize::new(0),
                    lately: AtomicUsize::new(0),
                    queue: Mutex::new(BinaryHeap::new()),
                    next: AtomicU64::new(AHEAD + 1),
                    decoders,
                    bufs,
                    limits,
                    ahead: AheadGate::default(),
                    meter: Sharded::default(),
                }),
            }),
        }
    }

    /// Workers of the pool, and the most decodes that run at once.
    #[inline]
    #[must_use]
    pub fn threads(&self) -> usize {
        self.inner.exec.threads
    }

    /// Reads in progress that are not parked on another read's chunk.
    #[inline]
    #[must_use]
    pub fn active(&self) -> usize {
        self.inner.exec.active.load(Ordering::Relaxed)
    }

    /// Decodes running now, on pool threads and on callers ([`fan_out`]'s measure).
    #[inline]
    #[must_use]
    pub(crate) fn busy(&self) -> usize {
        self.inner.exec.slots.held()
    }

    /// Pool threads asked to help a read with its light jobs. They leave their slots to the decodes
    /// that wait for one.
    pub(crate) fn helping(&self) -> usize {
        self.inner.exec.helping.load(Ordering::SeqCst)
    }

    /// Threads that wait for a slot.
    #[cfg(test)]
    pub(crate) fn waiting(&self) -> usize {
        self.inner.exec.slots.waiters()
    }

    /// Counts a read until the guard is dropped. Park it while the read waits for a chunk
    /// another read is producing: it is not using a core then.
    #[must_use = "dropping the guard ends the read"]
    pub fn begin_read(&self) -> ActiveRead {
        self.inner.exec.active.fetch_add(1, Ordering::Relaxed);
        self.inner.exec.open.fetch_add(1, Ordering::Relaxed);
        ActiveRead {
            seq: self.inner.exec.next.fetch_add(1, Ordering::Relaxed),
            exec: Arc::clone(&self.inner.exec),
            counted: AtomicBool::new(true),
        }
    }

    /// A read whose windows nobody has asked for yet. It is not a read in progress. It queues a job
    /// only once it has an idle core, and claims the tile before: a read may wait for that tile, so
    /// the job goes before those the reads queued meanwhile.
    pub(crate) fn begin_ahead(&self) -> ActiveRead {
        ActiveRead {
            seq: AHEAD,
            exec: Arc::clone(&self.inner.exec),
            counted: AtomicBool::new(false),
        }
    }

    /// Reads in progress, the parked ones too, and those that the cache serves.
    pub(crate) fn open(&self) -> usize {
        let exec = &self.inner.exec;
        let painting = exec.painting.load(Ordering::Relaxed);
        exec.open.load(Ordering::Relaxed).saturating_add(painting)
    }

    /// Counts a read that the cache serves, which makes nothing and still keeps a core busy, until
    /// the guard is dropped.
    #[must_use = "dropping the guard ends the read"]
    pub(crate) fn begin_paint(&self) -> Painting<'_> {
        let painting = &self.inner.exec.painting;
        painting.fetch_add(1, Ordering::Relaxed);
        Painting(painting)
    }

    /// Cores with nothing to do: no read, no window prepared ahead, no pool thread helping a read,
    /// and no job queued for them.
    ///
    /// A caller between two reads is about to use its core again. A thread given that core would
    /// make one more than there are cores, and the read it helps would wait for it: the reads count
    /// as many as lately, but never more than the threads ([`LATELY`]).
    pub(crate) fn idle(&self) -> usize {
        let exec = &self.inner.exec;
        let now = self.active().min(exec.threads).saturating_mul(LATELY);
        // a hint: looks at the same time may count as one
        let more = exec.lately.load(Ordering::Relaxed).saturating_sub(now);
        let lately = now.saturating_add(more.saturating_sub(more.div_ceil(LATELY)));
        exec.lately.store(lately, Ordering::Relaxed);
        if self.has_unbegun() {
            return 0;
        }
        let running = lock(&exec.ahead.state).running;
        let used = lately
            .div_ceil(LATELY)
            .saturating_add(exec.helping.load(Ordering::SeqCst))
            .saturating_add(exec.painting.load(Ordering::Relaxed))
            .saturating_add(running);
        // the jobs of a `Pool` read run on more cores than the one it counts for
        exec.threads.saturating_sub(used.max(self.busy()))
    }

    /// Whether a third of the cores have nothing to do once the read that asks waits: no other
    /// read, no pool thread helping one, no window prepared ahead and no queued job for them.
    pub(crate) fn leaves_cores(&self) -> bool {
        let exec = &self.inner.exec;
        let running = lock(&exec.ahead.state).running;
        let painting = exec.painting.load(Ordering::Relaxed);
        let others = exec.reading().saturating_sub(1);
        let busy = others.saturating_add(running).saturating_add(painting);
        busy.saturating_mul(3) <= exec.threads.saturating_mul(2) && self.queued() == 0
    }

    /// Counts what a thread for local files is given, until it begins: nothing is prepared meanwhile.
    pub(crate) fn arrives(&self) -> Arriving {
        self.inner.exec.arriving.fetch_add(1, Ordering::SeqCst);
        Arriving {
            exec: Arc::clone(&self.inner.exec),
        }
    }

    /// Some work is there that no thread has begun.
    fn has_unbegun(&self) -> bool {
        self.inner.exec.arriving.load(Ordering::SeqCst) > 0 || self.queued() > 0
    }

    /// The core `held` while the reads leave it, else [`DecodePool::idle_core`]: work that goes on
    /// where it is wakes no other thread.
    pub(crate) async fn keep_core(&self, held: Option<Idle>, order: u64) -> Idle {
        let exec = &self.inner.exec;
        if let Some(idle) = held {
            let running = lock(&exec.ahead.state).running;
            let used = exec.reading().saturating_add(running);
            if !self.has_unbegun() && used <= exec.threads {
                return idle;
            }
        }
        self.idle_core(order).await
    }

    /// Waits until a core has nothing to do for the reads; the least `order` is served first.
    pub(crate) async fn idle_core(&self, order: u64) -> Idle {
        let exec = &self.inner.exec;
        exec.ahead.waiting.fetch_add(1, Ordering::SeqCst);
        let mut turn = Turn {
            exec,
            place: {
                let mut state = lock(&exec.ahead.state);
                state.next += 1;
                (order, state.next)
            },
            waited: false,
        };
        poll_fn(|cx| {
            // under the lock: what frees a core meanwhile finds this waiting
            let mut state = lock(&exec.ahead.state);
            let used = exec.reading().saturating_add(state.running);
            if !self.has_unbegun() && used < exec.threads {
                state.running += 1;
                state.waiting.remove(&turn.place);
                turn.waited = false;
                // a core more is idle: one wake-up may stand for several of them
                let more = used + 1 < exec.threads;
                drop(state);
                if more {
                    exec.core_freed();
                }
                return Poll::Ready(());
            }
            state.waiting.insert(turn.place, cx.waker().clone());
            turn.waited = true;
            Poll::Pending
        })
        .await;
        Idle {
            exec: Arc::clone(exec),
        }
    }

    /// Queues `job`. A pool thread runs it, unless the caller does through [`Ticket::try_run_inline`].
    /// On the browser the job runs before this returns.
    pub fn submit(&self, job: DecodeJob) -> Ticket {
        self.submit_for(job, None)
    }

    /// Queues `job` for `read`. Pool threads run the jobs of the oldest read first: a read's
    /// later stages (composes after decodes, nested reads) do not wait behind the jobs of reads
    /// that started after it. A job for no read counts as a read that starts now.
    pub(crate) fn submit_for(&self, job: DecodeJob, read: Option<&ActiveRead>) -> Ticket {
        Ticket {
            exec: Arc::clone(&self.inner.exec),
            shared: self.queue(Work::One(job), read),
        }
    }

    /// Queues `jobs` for `read` as one job: a pool thread runs them one after another under one
    /// slot, and the batch's results come back together, in order. One hand-off for a read's
    /// decodes instead of one per chunk (a queued job, a wake and a wait each).
    pub(crate) fn submit_batch_for(
        &self,
        jobs: Vec<DecodeJob>,
        read: Option<&ActiveRead>,
    ) -> Batch {
        Batch {
            jobs: jobs.len(),
            shared: self.queue(Work::Many(jobs), read),
        }
    }

    /// Asks `helpers` pool threads to take jobs of `share`, which are `read`'s.
    pub(crate) fn help(
        &self,
        share: &Arc<Share>,
        helpers: usize,
        read: Option<&ActiveRead>,
    ) -> Vec<Helper> {
        let exec = &self.inner.exec;
        (0..helpers)
            .map(|_| Helper {
                exec: Arc::clone(exec),
                shared: self.queue(Work::Help(Arc::clone(share), Helping::begin(exec)), read),
            })
            .collect()
    }

    fn queue(&self, work: Work, read: Option<&ActiveRead>) -> Arc<Shared> {
        let shared = Shared::queued(work);
        let exec = Arc::clone(&self.inner.exec);
        let read = read.map_or_else(|| exec.next.fetch_add(1, Ordering::Relaxed), |r| r.seq);
        let job_seq = exec.next.fetch_add(1, Ordering::Relaxed);
        lock(&exec.queue).push(Queued {
            key: Reverse((read, job_seq)),
            shared: Arc::clone(&shared),
        });
        self.inner.runner.spawn(Box::new(move || run_next(&exec)));
        shared
    }

    /// Jobs queued that no thread has taken yet.
    #[must_use]
    pub fn queued(&self) -> usize {
        lock(&self.inner.exec.queue).len()
    }

    /// Threads, jobs waiting, and reads in progress.
    #[must_use]
    pub fn stats(&self) -> PoolStats {
        let m = &self.inner.exec.meter;
        PoolStats {
            decode: merged(m, |s| &s.decode),
            caller_jobs: total(m, |s| &s.caller_jobs),
            caller_ns: total(m, |s| &s.caller_ns),
            wait: merged(m, |s| &s.wait),
            threads: self.threads(),
            queued: self.queued(),
            reads: self.active(),
        }
    }

    /// Runs `job` on this thread, waiting until a slot is free.
    ///
    /// The slot is held only for the decode. This must not be called from a job, and not while
    /// the caller already holds a slot: the browser runs a submitted job inline, so a `submit`
    /// from inside here would wait for the slot this call holds.
    pub fn run_inline(&self, job: DecodeJob) -> Result<Chunk> {
        let _hold = self.inner.exec.slots.acquire_blocking();
        caught(|| self.inner.exec.run(job, true))
    }

    /// Runs `job` on this thread at once: with a slot when one is free, without one otherwise.
    /// Never waits, for a [`Mode::Here`](super::Mode::Here) read, whose decodes are copies of
    /// small chunks.
    pub(crate) fn run_now(&self, job: DecodeJob) -> Result<Chunk> {
        let _hold = self.inner.exec.slots.try_acquire();
        caught(|| self.inner.exec.run(job, true))
    }
}

impl Clone for DecodePool {
    fn clone(&self) -> DecodePool {
        DecodePool {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl fmt::Debug for DecodePool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodePool")
            .field("threads", &self.threads())
            .field("active", &self.active())
            .finish()
    }
}

/// A read in progress. Parking it takes it out of [`DecodePool::active`] for the wait; dropping
/// it ends the read. One read's park does not uncount another.
///
/// `Sync`, so a read future that holds it across an `await` stays `Send`.
#[must_use = "dropping the guard ends the read"]
pub struct ActiveRead {
    /// The order of this read among the pool's reads: its jobs run before later reads'.
    seq: u64,
    exec: Arc<Exec>,
    counted: AtomicBool,
}

/// A park in progress: the read is counted again when this drops, including on a panic.
#[must_use = "dropping the guard ends the park"]
pub struct Parked<'a> {
    read: &'a ActiveRead,
    /// This park is the one that uncounted the read.
    was: bool,
}

impl Drop for Parked<'_> {
    fn drop(&mut self) {
        if self.was {
            self.read.exec.active.fetch_add(1, Ordering::Relaxed);
            self.read.counted.store(true, Ordering::Relaxed);
        }
    }
}

impl ActiveRead {
    /// It prepares windows nobody has asked for yet ([`DecodePool::begin_ahead`]).
    pub(crate) fn is_ahead(&self) -> bool {
        self.seq == AHEAD
    }

    /// Uncounts this read until the guard drops. A nested park, or a park of a read that is
    /// already parked, changes nothing.
    pub fn parked(&self) -> Parked<'_> {
        let was = self.counted.swap(false, Ordering::Relaxed);
        if was {
            self.exec.active.fetch_sub(1, Ordering::SeqCst);
            self.exec.core_freed();
        }
        Parked { read: self, was }
    }

    /// Runs `wait` without counting this read.
    pub fn park<R>(&self, wait: impl FnOnce() -> R) -> R {
        let _parked = self.parked();
        wait()
    }
}

impl Drop for ActiveRead {
    fn drop(&mut self) {
        if !self.is_ahead() {
            self.exec.open.fetch_sub(1, Ordering::Relaxed);
        }
        if self.counted.swap(false, Ordering::Relaxed) {
            self.exec.active.fetch_sub(1, Ordering::SeqCst);
            self.exec.core_freed();
        }
    }
}

impl fmt::Debug for ActiveRead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActiveRead")
            .field("counted", &self.counted.load(Ordering::Relaxed))
            .finish()
    }
}

/// The result of a submitted job, once a pool thread or [`Ticket::try_run_inline`] has run it.
#[must_use = "dropping a ticket drops the job's result; the job still runs"]
pub struct Ticket {
    exec: Arc<Exec>,
    shared: Arc<Shared>,
}

impl Ticket {
    /// Runs the job on this thread when no pool thread has started it and a slot is free.
    /// Does not wait: false leaves the job to the pool.
    pub fn try_run_inline(&self) -> bool {
        drive(&self.exec, &self.shared, false)
    }
}

impl Future for Ticket {
    type Output = Result<Chunk>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<Chunk>> {
        Pin::into_inner(self)
            .shared
            .poll(cx)
            .map(|done| match done {
                Done::One(result) => result,
                Done::Many(_) | Done::Help(_) => Err(corrupt(
                    CorruptKind::Inconsistent,
                    "a job's ticket was given the results of several",
                )),
            })
    }
}

/// The results of a batch ([`DecodePool::submit_batch_for`]), one per job, in order. Dropping
/// it drops the results; the jobs still run.
#[must_use = "dropping a batch drops its results; the jobs still run"]
pub(crate) struct Batch {
    jobs: usize,
    shared: Arc<Shared>,
}

impl Future for Batch {
    type Output = Vec<Result<Chunk>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Vec<Result<Chunk>>> {
        let batch = Pin::into_inner(self);
        let jobs = batch.jobs;
        batch.shared.poll(cx).map(|done| match done {
            Done::Many(results) => results,
            Done::One(_) | Done::Help(_) => (0..jobs)
                .map(|_| {
                    Err(corrupt(
                        CorruptKind::Inconsistent,
                        "a batch was given the results of other jobs",
                    ))
                })
                .collect(),
        })
    }
}

/// Light jobs of one read. Its thread and the pool threads that help it take them one at a time,
/// in order: a pool thread that wakes late, or that gives its core back to another read
/// ([`Helping::leaves`]), leaves the others more of them, and nobody waits for it.
pub(crate) struct Share {
    jobs: Mutex<Enumerate<IntoIter<DecodeJob>>>,
}

impl Share {
    pub(crate) fn new(jobs: Vec<DecodeJob>) -> Arc<Share> {
        Arc::new(Share {
            jobs: Mutex::new(jobs.into_iter().enumerate()),
        })
    }

    /// The next job nobody has taken, and its place among the read's.
    pub(crate) fn take(&self) -> Option<(usize, DecodeJob)> {
        lock(&self.jobs).next()
    }
}

/// Counts a pool thread that helps a read, from when it is asked until this drops or it
/// [leaves](Helping::leaves).
struct Helping {
    exec: Arc<Exec>,
    counted: bool,
}

impl Helping {
    fn begin(exec: &Arc<Exec>) -> Helping {
        exec.helping.fetch_add(1, Ordering::SeqCst);
        Helping {
            exec: Arc::clone(exec),
            counted: true,
        }
    }

    /// Whether it gives its core back: a decode waits for a slot, as those that a read of heavy jobs
    /// sent to the pool do, or more is in progress than there are threads, so a read that came since
    /// it was asked needs a core.
    ///
    /// In the second case it is counted out in the same step: of the helpers that look at once, only
    /// as many leave as cores are needed.
    fn leaves(&mut self) -> bool {
        let exec = &self.exec;
        if exec.slots.wanted() {
            return true;
        }
        let others = exec
            .active
            .load(Ordering::SeqCst)
            .saturating_add(exec.painting.load(Ordering::Relaxed))
            .saturating_add(lock(&exec.ahead.state).running);
        let left = exec
            .helping
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |helping| {
                (others.saturating_add(helping) > exec.threads).then_some(helping.saturating_sub(1))
            })
            .is_ok();
        self.counted = !left;
        left
    }
}

impl Drop for Helping {
    fn drop(&mut self) {
        if self.counted {
            self.exec.helping.fetch_sub(1, Ordering::SeqCst);
        }
        // work ahead of the reads counts the helpers: it looks again when there is one less
        self.exec.core_freed();
    }
}

/// A pool thread asked to take jobs of a [`Share`] ([`DecodePool::help`]).
#[must_use = "dropping a helper drops the results of the jobs it took"]
pub(crate) struct Helper {
    exec: Arc<Exec>,
    shared: Arc<Shared>,
}

impl Helper {
    /// The results of the jobs it took, with their places, once it has ended: after the last job, or
    /// after the one it left at. One that has not begun took none: it leaves the queue, and nothing
    /// waits for it.
    pub(crate) async fn finish(self) -> Vec<(usize, Result<Chunk>)> {
        if self.shared.take().is_some() {
            lock(&self.exec.queue).retain(|queued| !Arc::ptr_eq(&queued.shared, &self.shared));
            self.exec.core_freed();
            return Vec::new();
        }
        match poll_fn(|cx| self.shared.poll(cx)).await {
            Done::Help(results) => results,
            Done::One(_) | Done::Many(_) => Vec::new(),
        }
    }
}

impl fmt::Debug for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = lock(&self.shared.state);
        let phase = match &state.phase {
            Phase::Queued(_) => "queued",
            Phase::Running => "running",
            Phase::Done(_) => "done",
        };
        f.debug_struct("Ticket").field("phase", &phase).finish()
    }
}

struct Shared {
    state: Mutex<State>,
    /// When it was submitted: its run records how long it waited.
    queued_at: Stamp,
}

struct State {
    phase: Phase,
    waker: Option<Waker>,
}

enum Phase {
    Queued(Work),
    Running,
    /// `None` once the future has taken the result.
    Done(Option<Done>),
}

/// What a queued entry runs: one job, a read's batch run in order under one slot, or the jobs of
/// a read it finds left to take, under one slot too.
enum Work {
    One(DecodeJob),
    Many(Vec<DecodeJob>),
    Help(Arc<Share>, Helping),
}

/// The result of a [`Work`].
enum Done {
    One(Result<Chunk>),
    Many(Vec<Result<Chunk>>),
    Help(Vec<(usize, Result<Chunk>)>),
}

impl Shared {
    fn queued(work: Work) -> Arc<Shared> {
        Arc::new(Shared {
            state: Mutex::new(State {
                phase: Phase::Queued(work),
                waker: None,
            }),
            queued_at: Stamp::now(),
        })
    }

    fn is_done(&self) -> bool {
        matches!(lock(&self.state).phase, Phase::Done(_))
    }

    fn take(&self) -> Option<Work> {
        let mut state = lock(&self.state);
        match mem::replace(&mut state.phase, Phase::Running) {
            Phase::Queued(job) => Some(job),
            phase => {
                state.phase = phase;
                None
            }
        }
    }

    fn finish(&self, result: Done) {
        let waker = {
            let mut state = lock(&self.state);
            state.phase = Phase::Done(Some(result));
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn poll(&self, cx: &mut Context<'_>) -> Poll<Done> {
        let mut state = lock(&self.state);
        if let Phase::Done(slot) = &mut state.phase {
            return Poll::Ready(
                slot.take()
                    .expect("a ticket is polled after its result was taken"),
            );
        }
        if !state
            .waker
            .as_ref()
            .is_some_and(|w| w.will_wake(cx.waker()))
        {
            state.waker = Some(cx.waker().clone());
        }
        Poll::Pending
    }
}

/// A queued job: the read it belongs to, then its own number. The heap's top is the smallest.
struct Queued {
    key: Reverse<(u64, u64)>,
    shared: Arc<Shared>,
}

impl PartialEq for Queued {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}

impl Eq for Queued {}

impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for Queued {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.key.cmp(&other.key)
    }
}

/// One run of a pool thread: the first queued job no caller has taken, oldest read first.
/// Every submit starts one run, so a job a caller ran itself leaves a run that finds the next
/// job, or none.
fn run_next(exec: &Exec) {
    loop {
        let Some(next) = lock(&exec.queue).pop() else {
            return;
        };
        if drive(exec, &next.shared, true) {
            return;
        }
        // its caller ran it: one job less is queued
        exec.core_freed();
    }
}

/// Runs `job` while holding a slot. False when the job has already started or, for a try, when
/// no slot is free.
fn drive(exec: &Exec, shared: &Shared, block: bool) -> bool {
    if shared.is_done() {
        return false;
    }
    let hold = if block {
        Some(exec.slots.acquire_blocking())
    } else {
        exec.slots.try_acquire()
    };
    let Some(hold) = hold else {
        return false;
    };
    let Some(work) = shared.take() else {
        return false;
    };
    exec.meter.here().wait.record(shared.queued_at.elapsed_ns());
    let caller = !block;
    shared.finish(match work {
        Work::One(job) => Done::One(caught(|| exec.run(job, caller))),
        // each job caught on its own: a panic fails its chunk, not the batch
        Work::Many(jobs) => Done::Many(
            jobs.into_iter()
                .map(|job| caught(|| exec.run(job, caller)))
                .collect(),
        ),
        Work::Help(share, mut helping) => {
            let mut results = Vec::new();
            while !helping.leaves()
                && let Some((place, job)) = share.take()
            {
                results.push((place, caught(|| exec.run(job, caller))));
            }
            drop(helping);
            Done::Help(results)
        }
    });
    drop(hold);
    exec.core_freed();
    true
}

/// The job's result, or the panic as [`Error::Corrupt`](crate::core::error::Error::Corrupt) of
/// kind `Panicked`. A decoder bug fails this job; the process and the other jobs go on.
fn caught(job: impl FnOnce() -> Result<Chunk>) -> Result<Chunk> {
    match panic::catch_unwind(AssertUnwindSafe(job)) {
        Ok(result) => result,
        Err(payload) => Err(panicked(payload)),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc, Condvar, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    use bytes::Bytes;

    use super::{
        super::runner::{Runner, UnitJob},
        *,
    };
    use crate::core::{
        error::{ChunkAt, CodecName, CorruptKind, Error, corrupt},
        geom::Size,
        pixel::SampleLayout,
        source::FrameInfo,
        task::block_on,
    };

    fn is_send<T: Send>() {}
    fn is_sync<T: Sync>() {}

    #[test]
    fn the_pool_can_move_between_threads() {
        is_send::<DecodePool>();
        is_sync::<DecodePool>();
        is_send::<Ticket>();
        is_sync::<Ticket>();
        is_send::<ActiveRead>();
        is_send::<DecodeJob>();
    }

    #[rstest::rstest]
    #[case::idle(true, 0, 4, true)]
    #[case::room_left(true, 3, 4, true)]
    #[case::every_thread_busy(true, 4, 4, false)]
    #[case::oversubscribed(true, 5, 4, false)]
    #[case::switched_off(false, 0, 4, false)]
    #[case::the_only_thread_is_this_read(true, 1, 1, false)]
    fn fan_out_while_threads_are_idle(
        #[case] enabled: bool,
        #[case] busy: usize,
        #[case] threads: usize,
        #[case] want: bool,
    ) {
        let tuning = Tuning {
            fan_out: enabled,
            ..Tuning::default()
        };
        assert_eq!(fan_out(busy, threads, &tuning), want);
    }

    #[rstest::rstest]
    #[case::auto_over(DecodeOn::Auto, 5, 4, false, true)]
    #[case::auto_full(DecodeOn::Auto, 4, 4, false, false)]
    #[case::auto_idle(DecodeOn::Auto, 1, 4, false, false)]
    #[case::auto_over_on_a_pool_thread(DecodeOn::Auto, 5, 4, true, false)]
    #[case::always(DecodeOn::Pool, 0, 4, false, true)]
    #[case::always_on_a_pool_thread(DecodeOn::Pool, 9, 4, true, false)]
    #[case::never(DecodeOn::Caller, 9, 4, false, false)]
    #[case::never_on_a_pool_thread(DecodeOn::Caller, 9, 4, true, false)]
    fn decodes_queue_on_the_pool_only_past_its_threads(
        #[case] on: DecodeOn,
        #[case] active: usize,
        #[case] threads: usize,
        #[case] on_pool_thread: bool,
        #[case] want: bool,
    ) {
        let tuning = Tuning {
            decode_on: on,
            ..Tuning::default()
        };
        assert_eq!(
            decode_on_pool(active, threads, &tuning, on_pool_thread),
            want
        );
    }

    fn grey(cx: &DecodeCx<'_>) -> Chunk {
        Chunk::U8 {
            size: Size { w: 1, h: 1 },
            layout: SampleLayout::GRAY8,
            data: cx.bufs.pixels_from(&[9u8]),
        }
    }

    fn stored() -> DecodeJob {
        DecodeJob::Stored {
            codec: Codec::Png,
            parts: Vec::<Bytes>::new(),
            req: DecodeReq {
                region: None,
                reduce: 0,
                expect: Size { w: 1, h: 1 },
                at: ChunkAt {
                    image: 0,
                    level: 0,
                    index: 0,
                },
            },
            limits: None,
        }
    }

    /// A decoder whose only interesting method is `decode`.
    trait OnlyDecode: Send + Sync {
        fn decode(&self, cx: &DecodeCx<'_>) -> Result<Chunk>;
    }

    impl<T: OnlyDecode> Decoders for T {
        fn probe(&self, _: &Codec, _: &[Bytes]) -> Result<FrameInfo> {
            Ok(FrameInfo {
                size: Size { w: 1, h: 1 },
                layout: SampleLayout::GRAY8,
            })
        }

        fn decode(
            &self,
            _: &Codec,
            _: &[Bytes],
            _: &DecodeReq,
            cx: &DecodeCx<'_>,
        ) -> Result<Chunk> {
            OnlyDecode::decode(self, cx)
        }

        fn can_reduce(&self, _: &Codec, _: u8) -> bool {
            false
        }

        fn heavy_pixels(&self, _: &Codec) -> u64 {
            256 * 1024
        }

        fn name(&self, _: &Codec) -> CodecName {
            CodecName::Raw
        }
    }

    struct OkDec;

    impl OnlyDecode for OkDec {
        fn decode(&self, cx: &DecodeCx<'_>) -> Result<Chunk> {
            Ok(grey(cx))
        }
    }

    struct Boom;

    impl OnlyDecode for Boom {
        fn decode(&self, _: &DecodeCx<'_>) -> Result<Chunk> {
            panic!("hostile tile");
        }
    }

    struct PanicOnce(AtomicBool);

    impl OnlyDecode for PanicOnce {
        fn decode(&self, cx: &DecodeCx<'_>) -> Result<Chunk> {
            if self.0.swap(false, Ordering::Relaxed) {
                panic!("hostile tile");
            }
            Ok(grey(cx))
        }
    }

    struct Fail;

    impl OnlyDecode for Fail {
        fn decode(&self, _: &DecodeCx<'_>) -> Result<Chunk> {
            Err(corrupt(CorruptKind::Other, "the stream is not an image"))
        }
    }

    struct Count(Arc<AtomicUsize>);

    impl OnlyDecode for Count {
        fn decode(&self, cx: &DecodeCx<'_>) -> Result<Chunk> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(grey(cx))
        }
    }

    struct Stamp;

    impl Synthesize for Stamp {
        fn pieces(&self, _: Rect, _: &mut Vec<Rect>) {}

        fn key(&self, _: Rect) -> crate::core::source::DerivedKey {
            crate::core::source::DerivedKey::Uncached
        }

        fn inputs(
            &self,
            _: Rect,
            _: &crate::core::plan::Tables<'_>,
        ) -> std::result::Result<Vec<crate::core::source::Input>, crate::core::plan::PlanError>
        {
            Ok(Vec::new())
        }

        fn compose(&self, piece: Rect, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
            assert_eq!(
                piece,
                Rect {
                    x: 1,
                    y: 2,
                    w: 3,
                    h: 4
                }
            );
            assert_eq!(got.len(), 1);
            assert!(matches!(got[0].as_ref(), Chunk::Absent));
            Ok(grey(cx))
        }
    }

    /// Counts the wake-ups of one task.
    #[derive(Default)]
    struct Woken(AtomicUsize);

    impl std::task::Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    type Queue = Arc<Mutex<Vec<Box<dyn UnitJob>>>>;

    struct Manual {
        threads: usize,
        jobs: Queue,
    }

    impl Runner for Manual {
        fn spawn(&self, job: Box<dyn UnitJob>) {
            lock(&self.jobs).push(job);
        }

        fn threads(&self) -> usize {
            self.threads
        }
    }

    fn drain(jobs: &Queue) {
        loop {
            let job = {
                let mut queue = lock(jobs);
                if queue.is_empty() {
                    break;
                }
                queue.remove(0)
            };
            job.run();
        }
    }

    fn started(threads: usize, dec: Arc<dyn Decoders>) -> DecodePool {
        DecodePool::new(threads, dec, BufPool::new(0), Limits::default()).expect("threads start")
    }

    fn queued(threads: usize, dec: Arc<dyn Decoders>) -> (DecodePool, Queue) {
        let jobs = Arc::new(Mutex::new(Vec::new()));
        let pool = DecodePool::with_runner(
            Box::new(Manual {
                threads,
                jobs: Arc::clone(&jobs),
            }),
            dec,
            BufPool::new(0),
            Limits::default(),
        );
        (pool, jobs)
    }

    fn wait_for(mut pred: impl FnMut() -> bool) {
        let start = Instant::now();
        while !pred() {
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "timed out waiting for the pool"
            );
            thread::yield_now();
        }
    }

    /// Runs the first job the runner was given.
    fn run_one(jobs: &Queue) {
        let job = lock(jobs).remove(0);
        job.run();
    }

    /// A tile prepared ahead is claimed before it is queued, and a read may wait for it: it runs
    /// before the jobs the reads queued meanwhile.
    #[test]
    fn a_tile_claimed_ahead_runs_first() {
        let (pool, jobs) = queued(2, Arc::new(OkDec));
        let ahead = pool.begin_ahead();
        let read = pool.begin_read();
        let of_read: Vec<_> = (0..8)
            .map(|_| pool.submit_for(stored(), Some(&read)))
            .collect();
        let claimed = pool.submit_for(stored(), Some(&ahead));
        run_one(&jobs);
        assert!(claimed.shared.is_done());
        assert!(!of_read.iter().any(|t| t.shared.is_done()));
        drain(&jobs);
    }

    /// A pool thread that helps a read takes the jobs left, and gives their results with their
    /// places. A job that panics fails alone.
    #[test]
    fn a_helper_takes_the_jobs_left() {
        let (pool, jobs) = queued(4, Arc::new(PanicOnce(AtomicBool::new(true))));
        let read = pool.begin_read();
        let share = Share::new((0..4).map(|_| stored()).collect());
        let helpers = pool.help(&share, 2, Some(&read));
        assert_eq!(share.take().map(|(place, _)| place), Some(0));
        drain(&jobs);
        assert!(share.take().is_none());
        let got: Vec<_> = helpers
            .into_iter()
            .flat_map(|helper| block_on(helper.finish()))
            .map(|(place, result)| (place, result.is_ok()))
            .collect();
        assert_eq!(got, [(1, false), (2, true), (3, true)]);
    }

    /// Nobody waits for a pool thread that has not begun to help, and nothing of it stays queued.
    #[test]
    fn a_helper_that_never_began_leaves_the_queue() {
        let (pool, jobs) = queued(4, Arc::new(OkDec));
        let read = pool.begin_read();
        let other = pool.submit(stored());
        let share = Share::new(vec![stored(), stored()]);
        let helpers = pool.help(&share, 2, Some(&read));
        assert_eq!(pool.queued(), 3);
        while share.take().is_some() {}
        for helper in helpers {
            assert!(block_on(helper.finish()).is_empty());
        }
        assert_eq!(pool.queued(), 1, "the job of the other read stays");
        drain(&jobs);
        assert!(block_on(other).is_ok());
        assert_eq!(pool.idle(), 3);
    }

    /// A read that begins while pool threads help another gets a core back: as many of them leave
    /// as cores are needed, and the jobs they leave are taken by the others.
    #[test]
    fn helpers_leave_the_cores_that_reads_need() {
        let (pool, jobs) = queued(4, Arc::new(OkDec));
        let read = pool.begin_read();
        let share = Share::new((0..4).map(|_| stored()).collect());
        let helpers = pool.help(&share, 3, Some(&read));
        let others = [(); 2].map(|()| pool.begin_read());
        drain(&jobs);
        let took: Vec<_> = helpers
            .into_iter()
            .map(|helper| block_on(helper.finish()).len())
            .collect();
        assert_eq!(took, [0, 0, 4]);
        assert_eq!(pool.idle(), 1, "a helper that left is counted out once");
        drop(others);
    }

    /// A read of the pool that begins during the first decode.
    #[derive(Default)]
    struct Arrives {
        pool: Mutex<Option<DecodePool>>,
        read: Mutex<Option<ActiveRead>>,
    }

    impl OnlyDecode for Arrives {
        fn decode(&self, cx: &DecodeCx<'_>) -> Result<Chunk> {
            if let Some(pool) = lock(&self.pool).take() {
                *lock(&self.read) = Some(pool.begin_read());
            }
            Ok(grey(cx))
        }
    }

    /// It leaves between two jobs, not only before the first.
    #[test]
    fn a_helper_leaves_as_soon_as_its_job_ends() {
        let dec = Arc::new(Arrives::default());
        let (pool, jobs) = queued(2, dec.clone());
        *lock(&dec.pool) = Some(pool.clone());
        let read = pool.begin_read();
        let share = Share::new((0..3).map(|_| stored()).collect());
        let helpers = pool.help(&share, 1, Some(&read));
        drain(&jobs);
        assert_eq!(share.take().map(|(place, _)| place), Some(1));
        for helper in helpers {
            assert_eq!(block_on(helper.finish()).len(), 1);
        }
        // the read holds the pool, which holds the decoder
        drop(lock(&dec.read).take());
    }

    /// A pool thread that helps a read keeps its core from the windows prepared ahead, and they are
    /// told when it ends.
    #[test]
    fn nothing_is_prepared_on_the_core_of_a_helper() {
        let (pool, _jobs) = queued(2, Arc::new(OkDec));
        let _read = pool.begin_read();
        let idle = block_on(pool.idle_core(1));
        let helping = Helping::begin(&pool.inner.exec);
        let woken = Arc::new(Woken::default());
        let waker = Waker::from(Arc::clone(&woken));
        let mut cx = Context::from_waker(&waker);
        let mut wait = Box::pin(pool.keep_core(Some(idle), 1));
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        let before = woken.0.load(Ordering::SeqCst);
        assert!(wait.as_mut().poll(&mut cx).is_pending());
        drop(helping);
        assert_eq!(woken.0.load(Ordering::SeqCst), before + 1);
        assert!(wait.as_mut().poll(&mut cx).is_ready());
    }

    /// The cores of the pool threads that help a read are not left.
    #[test]
    fn helpers_leave_no_core_to_a_read_that_waits() {
        let (pool, _jobs) = queued(3, Arc::new(OkDec));
        let _read = pool.begin_read();
        let two = [(); 2].map(|()| Helping::begin(&pool.inner.exec));
        assert!(pool.leaves_cores());
        let third = Helping::begin(&pool.inner.exec);
        assert!(!pool.leaves_cores());
        drop((two, third));
    }

    /// A caller between two reads keeps its core for a while.
    #[test]
    fn a_read_that_has_just_ended_leaves_no_idle_core() {
        let (pool, _jobs) = queued(2, Arc::new(OkDec));
        let _read = pool.begin_read();
        let other = pool.begin_read();
        assert_eq!(pool.idle(), 0);
        drop(other);
        let looks: Vec<_> = (0..=LATELY).map(|_| pool.idle()).collect();
        assert_eq!(looks[..LATELY - 1], [0; LATELY - 1]);
        assert_eq!(looks[LATELY - 1..], [1, 1]);
    }

    /// Many reads that end together are forgotten soon, also when they were more than the threads.
    #[test]
    fn a_burst_of_reads_is_soon_forgotten() {
        let (pool, _jobs) = queued(64, Arc::new(OkDec));
        let burst = [(); 256].map(|()| pool.begin_read());
        assert_eq!(pool.idle(), 0);
        drop(burst);
        let _lone = pool.begin_read();
        let looks = (1..).find(|_| pool.idle() == 63);
        assert!(looks.is_some_and(|n| n <= 48), "{looks:?} looks");
    }

    /// What uses a core, or is about to, leaves one less idle.
    #[test]
    fn cores_in_use_are_not_idle() {
        let (pool, jobs) = queued(4, Arc::new(OkDec));
        assert_eq!(pool.idle(), 4);
        let read = pool.begin_read();
        assert_eq!(pool.idle(), 3);
        let painting = pool.begin_paint();
        assert_eq!(pool.idle(), 2);
        let ahead = block_on(pool.idle_core(0));
        assert_eq!(pool.idle(), 1);
        drop((painting, ahead));
        let share = Share::new(vec![stored()]);
        let helpers = pool.help(&share, 1, Some(&read));
        assert_eq!(pool.idle(), 0, "a job waits for a thread");
        drain(&jobs);
        assert_eq!(pool.idle(), 3, "the helper has ended");
        drop(helpers);
        let reads: Vec<_> = (0..8).map(|_| pool.begin_read()).collect();
        assert_eq!(pool.idle(), 0);
        drop(reads);
    }

    /// Work that waits for a core is woken when the last job queued is dropped, its caller having
    /// run it, and what is dropped while it waits leaves nothing behind and passes its turn on.
    #[test]
    fn work_that_waits_for_a_core_is_always_woken() {
        let (pool, jobs) = queued(2, Arc::new(OkDec));
        let read = pool.begin_read();
        let ticket = pool.submit_for(stored(), Some(&read));
        assert!(ticket.try_run_inline());
        let woken = [(); 2].map(|()| Arc::new(Woken::default()));
        let wakers = woken.each_ref().map(|w| Waker::from(Arc::clone(w)));
        let count = |i: usize| woken[i].0.load(Ordering::SeqCst);
        let mut first = Box::pin(pool.idle_core(1));
        let mut second = Box::pin(pool.idle_core(2));
        for (wait, waker) in [(&mut first, &wakers[0]), (&mut second, &wakers[1])] {
            assert!(
                wait.as_mut()
                    .poll(&mut Context::from_waker(waker))
                    .is_pending()
            );
        }
        run_one(&jobs);
        assert_eq!((count(0), count(1)), (1, 0));
        drop(first);
        assert_eq!(count(1), 1, "the turn is passed on");
        let got = second.as_mut().poll(&mut Context::from_waker(&wakers[1]));
        assert!(got.is_ready());
        drop((got, second));
        assert_eq!(pool.inner.exec.ahead.waiting.load(Ordering::SeqCst), 0);
        assert!(lock(&pool.inner.exec.ahead.state).waiting.is_empty());
    }

    /// A thread that prepares something stops for a read sent to it, which has not begun: the core it
    /// holds is not kept. Once the read has begun, all that waited for the idle cores are woken.
    #[test]
    fn nothing_is_prepared_while_a_read_arrives() {
        let (pool, _jobs) = queued(2, Arc::new(OkDec));
        let mut cx = Context::from_waker(Waker::noop());
        let Poll::Ready(idle) = Box::pin(pool.idle_core(1)).as_mut().poll(&mut cx) else {
            panic!("no core is idle");
        };
        let arriving = pool.arrives();
        let woken = [(); 2].map(|()| Arc::new(Woken::default()));
        let wakers = woken.each_ref().map(|w| Waker::from(Arc::clone(w)));
        let mut waits = [
            Box::pin(pool.keep_core(Some(idle), 1)),
            Box::pin(pool.keep_core(None, 2)),
        ];
        for (wait, waker) in waits.iter_mut().zip(&wakers) {
            let got = wait.as_mut().poll(&mut Context::from_waker(waker));
            assert!(got.is_pending());
        }
        drop(arriving);
        let mut held = Vec::new();
        for (i, (wait, waker)) in waits.iter_mut().zip(&wakers).enumerate() {
            assert_eq!(woken[i].0.load(Ordering::SeqCst), 1, "{i}");
            let got = wait.as_mut().poll(&mut Context::from_waker(waker));
            assert!(got.is_ready());
            held.push(got);
        }
    }

    /// Stats: `reads` counts the reads in progress, `queued` the jobs no thread has taken.
    #[test]
    fn stats_count_reads_and_queued_jobs_apart() {
        let (pool, jobs) = queued(3, Arc::new(OkDec));
        let read = pool.begin_read();
        let other = pool.begin_read();
        let s = pool.stats();
        assert_eq!((s.threads, s.reads, s.queued), (3, 2, 0));
        let ticket = pool.submit_for(stored(), Some(&read));
        let s = pool.stats();
        assert_eq!((s.reads, s.queued), (2, 1));
        drop(other);
        run_one(&jobs);
        assert!(ticket.shared.is_done());
        let s = pool.stats();
        assert_eq!((s.reads, s.queued), (1, 0));
    }

    /// What the jobs took: every job run, by a pool thread or by its caller, in `decode`; a
    /// queued job's wait, from its submission to its run, in `wait`; the caller's runs apart.
    #[test]
    fn stats_time_the_jobs_and_their_waits() {
        let (pool, jobs) = queued(2, Arc::new(OkDec));
        let a = pool.submit(stored());
        let b = pool.submit(stored());
        thread::sleep(Duration::from_millis(2));
        run_one(&jobs);
        assert!(
            a.shared.is_done() && !b.shared.is_done(),
            "a pool thread ran a"
        );
        assert!(b.try_run_inline(), "the caller runs b");
        let _ = pool.run_inline(stored()).unwrap();
        let s = pool.stats();
        assert_eq!((s.decode.count(), s.caller_jobs, s.wait.count()), (3, 2, 2));
        assert!(s.caller_ns <= s.decode.sum());
        assert!(
            s.wait.sum() >= 4_000_000,
            "two waits of 2 ms at least: {:?}",
            s.wait
        );
    }

    /// A pool thread runs the oldest read's job first, whatever the order of submission: a
    /// read's later stage does not wait behind the jobs of reads that started after it.
    #[test]
    fn the_oldest_read_runs_first() {
        let (pool, jobs) = queued(1, Arc::new(OkDec));
        let older = pool.begin_read();
        let newer = pool.begin_read();
        let b = pool.submit_for(stored(), Some(&newer));
        let a = pool.submit_for(stored(), Some(&older));
        let loose = pool.submit(stored());
        run_one(&jobs);
        assert!(a.shared.is_done(), "the older read's job ran first");
        assert!(!b.shared.is_done() && !loose.shared.is_done());
        run_one(&jobs);
        assert!(b.shared.is_done(), "then the newer read's");
        assert!(
            !loose.shared.is_done(),
            "a job for no read is a read that starts when submitted"
        );
        run_one(&jobs);
        assert!(loose.shared.is_done());
        assert!(lock(&jobs).is_empty());
    }

    /// Eight callers on a real pool of two, each read submitting jobs for
    /// itself and for no read, running one inline, dropping tickets unawaited and its read
    /// half way: every job runs, every awaited ticket completes, the queue ends empty.
    #[test]
    fn every_queued_job_runs_under_contention() {
        let count = Arc::new(AtomicUsize::new(0));
        let pool = started(2, Arc::new(Count(Arc::clone(&count))));
        let submitted = Arc::new(AtomicUsize::new(0));
        thread::scope(|s| {
            for t in 0..8usize {
                let pool = pool.clone();
                let submitted = Arc::clone(&submitted);
                s.spawn(move || {
                    for round in 0..200usize {
                        let read = pool.begin_read();
                        let mut tickets = Vec::new();
                        for j in 0..4usize {
                            let r = if (t + j + round) % 3 == 0 {
                                None
                            } else {
                                Some(&read)
                            };
                            tickets.push(pool.submit_for(stored(), r));
                            submitted.fetch_add(1, Ordering::Relaxed);
                        }
                        if round % 2 == 0 {
                            let _ = tickets[1].try_run_inline();
                        }
                        if round % 5 == 0 {
                            drop(read);
                            tickets.truncate(2);
                        }
                        for ticket in tickets {
                            block_on(ticket).unwrap();
                        }
                    }
                });
            }
        });
        wait_for(|| count.load(Ordering::Relaxed) == submitted.load(Ordering::Relaxed));
        wait_for(|| lock(&pool.inner.exec.queue).is_empty());
    }

    /// A job its caller ran itself leaves its run to the next queued job.
    #[test]
    fn a_job_run_inline_leaves_its_run_to_the_next() {
        let (pool, jobs) = queued(1, Arc::new(OkDec));
        let older = pool.begin_read();
        let newer = pool.begin_read();
        let a = pool.submit_for(stored(), Some(&older));
        let b = pool.submit_for(stored(), Some(&newer));
        assert!(a.try_run_inline());
        run_one(&jobs);
        assert!(b.shared.is_done(), "the first run went on to the next job");
        run_one(&jobs);
        assert!(lock(&pool.inner.exec.queue).is_empty());
    }

    #[test]
    fn one_read_on_one_thread_decodes_on_its_caller() {
        let (pool, _) = queued(1, Arc::new(OkDec));
        let _read = pool.begin_read();
        let tuning = Tuning::default();
        assert_eq!(pool.active(), 1);
        assert!(!fan_out(pool.busy() + 1, pool.threads(), &tuning));
        assert!(!decode_on_pool(
            pool.active(),
            pool.threads(),
            &tuning,
            false
        ));
    }

    #[test]
    fn a_lone_read_fans_out_while_threads_are_idle() {
        let (pool, _) = queued(4, Arc::new(OkDec));
        let _read = pool.begin_read();
        let tuning = Tuning::default();
        assert!(fan_out(pool.busy() + 1, pool.threads(), &tuning));
        assert!(!decode_on_pool(
            pool.active(),
            pool.threads(),
            &tuning,
            false
        ));
    }

    #[test]
    fn more_reads_than_threads_queue_their_decodes() {
        let (pool, _) = queued(2, Arc::new(OkDec));
        let _reads: Vec<_> = (0..3).map(|_| pool.begin_read()).collect();
        assert_eq!(pool.active(), 3);
        assert!(decode_on_pool(
            pool.active(),
            pool.threads(),
            &Tuning::default(),
            false
        ));
    }

    /// Reads in progress do not stop a fan-out while slots are free (a read whose chunks
    /// others wait for decoded them alone on its thread); held slots do.
    #[test]
    fn a_fan_out_counts_decodes_running_not_reads() {
        let (pool, _) = queued(2, Arc::new(OkDec));
        let _reads: Vec<_> = (0..2).map(|_| pool.begin_read()).collect();
        let tuning = Tuning::default();
        assert_eq!(pool.busy(), 0);
        assert!(fan_out(pool.busy() + 1, pool.threads(), &tuning));
        let hold = pool.inner.exec.slots.try_acquire().unwrap();
        assert_eq!(pool.busy(), 1);
        assert!(!fan_out(pool.busy() + 1, pool.threads(), &tuning));
        drop(hold);
        assert_eq!(pool.busy(), 0);
    }

    #[test]
    fn parking_one_read_does_not_uncount_another() {
        let (pool, _) = queued(1, Arc::new(OkDec));
        assert_eq!(pool.active(), 0);
        let a = pool.begin_read();
        let b = pool.begin_read();
        assert_eq!(pool.active(), 2);
        a.park(|| {
            assert_eq!(pool.active(), 1, "the parked read is not using a core");
            b.park(|| assert_eq!(pool.active(), 0));
            assert_eq!(pool.active(), 1);
        });
        assert_eq!(pool.active(), 2);
        drop(a);
        assert_eq!(pool.active(), 1);
        drop(b);
        assert_eq!(pool.active(), 0);
    }

    #[test]
    fn a_park_that_panics_still_counts_the_read() {
        let (pool, _) = queued(1, Arc::new(OkDec));
        let read = pool.begin_read();
        let caught = panic::catch_unwind(AssertUnwindSafe(|| {
            read.park(|| panic!("wait failed"));
        }));
        assert!(caught.is_err());
        assert_eq!(pool.active(), 1);
        drop(read);
        assert_eq!(pool.active(), 0);
    }

    #[test]
    fn a_caller_runs_a_queued_job_and_the_worker_does_not() {
        let runs = Arc::new(AtomicUsize::new(0));
        let (pool, jobs) = queued(2, Arc::new(Count(Arc::clone(&runs))));
        let first = pool.submit(stored());
        let second = pool.submit(stored());
        assert!(first.try_run_inline());
        assert!(second.try_run_inline());
        assert_eq!(runs.load(Ordering::Relaxed), 2);
        drain(&jobs);
        assert_eq!(
            runs.load(Ordering::Relaxed),
            2,
            "a worker must not decode a job the caller ran"
        );
        assert!(block_on(first).is_ok());
        assert!(block_on(second).is_ok());
    }

    /// A batch is one queued job, one run of the runner: its jobs run in order, one result each.
    #[test]
    fn a_batch_is_one_queued_job_with_a_result_per_job() {
        let count = Arc::new(AtomicUsize::new(0));
        let (pool, jobs) = queued(1, Arc::new(Count(Arc::clone(&count))));
        let read = pool.begin_read();
        let batch = pool.submit_batch_for(vec![stored(), stored(), stored()], Some(&read));
        assert_eq!(lock(&jobs).len(), 1, "one run for the batch, not one a job");
        assert_eq!(pool.queued(), 1);
        run_one(&jobs);
        assert_eq!(count.load(Ordering::Relaxed), 3);
        let got = block_on(batch);
        assert_eq!(got.len(), 3);
        assert!(got.iter().all(Result::is_ok));
        assert_eq!(pool.queued(), 0);
    }

    /// A panic fails its job's result only; the batch's other jobs still decode.
    #[test]
    fn a_panic_in_a_batch_fails_its_job_only() {
        let (pool, jobs) = queued(1, Arc::new(PanicOnce(AtomicBool::new(true))));
        let batch = pool.submit_batch_for(vec![stored(), stored(), stored()], None);
        run_one(&jobs);
        let got = block_on(batch);
        assert_eq!(got.len(), 3);
        match &got[0] {
            Err(Error::Corrupt(c)) => assert_eq!(c.what, CorruptKind::Panicked),
            Ok(_) => panic!("expected a panic error, got a chunk"),
            Err(e) => panic!("{e}"),
        }
        assert!(got[1].is_ok() && got[2].is_ok());
    }

    /// A batch queues as its read: an older read's batch runs before a newer read's job.
    #[test]
    fn a_batch_runs_in_its_reads_order() {
        let (pool, jobs) = queued(1, Arc::new(OkDec));
        let older = pool.begin_read();
        let newer = pool.begin_read();
        let b = pool.submit_for(stored(), Some(&newer));
        let a = pool.submit_batch_for(vec![stored(), stored()], Some(&older));
        run_one(&jobs);
        assert!(a.shared.is_done(), "the older read's batch ran first");
        assert!(!b.shared.is_done());
        run_one(&jobs);
        assert!(b.shared.is_done());
    }

    /// A caller takes a queued batch back when no thread has started it, as a job.
    #[test]
    fn a_caller_runs_a_queued_batch_and_the_worker_does_not() {
        let count = Arc::new(AtomicUsize::new(0));
        let (pool, jobs) = queued(1, Arc::new(Count(Arc::clone(&count))));
        let batch = pool.submit_batch_for(vec![stored(), stored()], None);
        assert!(drive(&pool.inner.exec, &batch.shared, false));
        run_one(&jobs);
        assert_eq!(
            count.load(Ordering::Relaxed),
            2,
            "the worker's run found nothing"
        );
        assert_eq!(block_on(batch).len(), 2);
    }

    #[test]
    fn a_decode_error_is_the_tickets_result() {
        let (pool, _) = queued(1, Arc::new(Fail));
        let ticket = pool.submit(stored());
        assert!(ticket.try_run_inline());
        match block_on(ticket) {
            Err(Error::Corrupt(c)) => assert!(c.detail.contains("not an image"), "{c}"),
            Ok(_) => panic!("expected a corrupt error, got a chunk"),
            Err(e) => panic!("{e}"),
        }
    }

    #[test]
    fn compose_runs_as_a_job() {
        let (pool, jobs) = queued(1, Arc::new(OkDec));
        let ticket = pool.submit(DecodeJob::Compose {
            synth: Arc::new(Stamp),
            piece: Rect {
                x: 1,
                y: 2,
                w: 3,
                h: 4,
            },
            inputs: vec![Arc::new(Chunk::Absent)],
            limits: None,
        });
        assert!(ticket.try_run_inline());
        let chunk = block_on(ticket).unwrap();
        assert_eq!(chunk.size(), Some(Size { w: 1, h: 1 }));
        drain(&jobs);
    }

    #[test]
    fn two_pools_share_nothing() {
        let (alive, _) = queued(1, Arc::new(OkDec));
        let (failing, _) = queued(1, Arc::new(Boom));
        let _read = alive.begin_read();
        assert_eq!(alive.active(), 1);
        assert_eq!(failing.active(), 0);
        let bad = failing.submit(stored());
        assert!(bad.try_run_inline());
        match block_on(bad) {
            Err(Error::Corrupt(c)) => assert_eq!(c.what, CorruptKind::Panicked),
            Ok(_) => panic!("expected a panic error, got a chunk"),
            Err(e) => panic!("{e}"),
        }
        let good = alive.submit(stored());
        assert!(good.try_run_inline());
        assert!(block_on(good).is_ok());
        assert_eq!(alive.active(), 1);
        assert_eq!(failing.active(), 0);
    }

    /// Decodes that wait until [`Probe::open`], and can submit one more job from the first.
    struct Probe {
        runs: AtomicUsize,
        current: AtomicUsize,
        max: AtomicUsize,
        hold: AtomicBool,
        nest: AtomicBool,
        helped: Mutex<Option<bool>>,
        pool: Mutex<Option<DecodePool>>,
        release: Mutex<bool>,
        cv: Condvar,
        watch: Mutex<()>,
        entered: Condvar,
    }

    impl Probe {
        fn new() -> Arc<Probe> {
            Arc::new(Probe {
                runs: AtomicUsize::new(0),
                current: AtomicUsize::new(0),
                max: AtomicUsize::new(0),
                hold: AtomicBool::new(false),
                nest: AtomicBool::new(false),
                helped: Mutex::new(None),
                pool: Mutex::new(None),
                release: Mutex::new(false),
                cv: Condvar::new(),
                watch: Mutex::new(()),
                entered: Condvar::new(),
            })
        }

        fn wait_entered(&self, n: usize) {
            let start = Instant::now();
            let mut guard = lock(&self.watch);
            while self.runs.load(Ordering::Relaxed) < n {
                assert!(
                    start.elapsed() < Duration::from_secs(5),
                    "timed out waiting for {n} decodes, saw {}",
                    self.runs.load(Ordering::Relaxed)
                );
                let (next, _) = self
                    .entered
                    .wait_timeout(guard, Duration::from_millis(50))
                    .unwrap_or_else(PoisonError::into_inner);
                guard = next;
            }
        }

        fn open(&self) {
            *lock(&self.release) = true;
            self.cv.notify_all();
        }
    }

    impl OnlyDecode for Probe {
        fn decode(&self, cx: &DecodeCx<'_>) -> Result<Chunk> {
            if self.nest.swap(false, Ordering::Relaxed)
                && let Some(pool) = lock(&self.pool).clone()
            {
                let ticket = pool.submit(stored());
                *lock(&self.helped) = Some(ticket.try_run_inline());
            }
            let now = self.current.fetch_add(1, Ordering::Relaxed) + 1;
            self.max.fetch_max(now, Ordering::Relaxed);
            {
                let _guard = lock(&self.watch);
                self.runs.fetch_add(1, Ordering::Relaxed);
                self.entered.notify_all();
            }
            if self.hold.load(Ordering::Relaxed) {
                let mut release = lock(&self.release);
                while !*release {
                    release = self
                        .cv
                        .wait(release)
                        .unwrap_or_else(PoisonError::into_inner);
                }
            }
            self.current.fetch_sub(1, Ordering::Relaxed);
            Ok(grey(cx))
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "rayon parks its workers on a futex Miri does not run")]
    fn a_panicking_job_fails_its_read_not_the_process() {
        let pool = started(2, Arc::new(PanicOnce(AtomicBool::new(true))));
        match block_on(pool.submit(stored())) {
            Err(Error::Corrupt(c)) => {
                assert_eq!(c.what, CorruptKind::Panicked);
                assert!(c.detail.contains("hostile tile"), "{c}");
            }
            Ok(_) => panic!("expected a panic error, got a chunk"),
            Err(e) => panic!("{e}"),
        }
        assert!(
            block_on(pool.submit(stored())).is_ok(),
            "the pool runs the next job"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "rayon parks its workers on a futex Miri does not run")]
    fn running_decodes_never_exceed_the_pools_threads() {
        let probe = Probe::new();
        probe.hold.store(true, Ordering::Relaxed);
        let owned: Arc<Probe> = Arc::clone(&probe);
        let pool = started(2, owned);
        let tickets: Vec<_> = (0..4).map(|_| pool.submit(stored())).collect();
        probe.wait_entered(2);
        assert_eq!(probe.current.load(Ordering::Relaxed), 2);
        assert!(
            !tickets[2].try_run_inline(),
            "no free slot while both workers decode"
        );
        let extra = pool.clone();
        let helper = thread::spawn(move || extra.run_inline(stored()).unwrap());
        wait_for(|| pool.inner.exec.slots.waiters() >= 1);
        assert_eq!(
            probe.current.load(Ordering::Relaxed),
            2,
            "a caller waiting for a slot has not started a decode"
        );
        probe.open();
        helper.join().unwrap();
        for ticket in tickets {
            block_on(ticket).unwrap();
        }
        assert!(probe.max.load(Ordering::Relaxed) <= 2);
        assert_eq!(probe.runs.load(Ordering::Relaxed), 5);
    }

    /// Nor with threads that help a read: they and the read itself share the pool's threads.
    #[test]
    #[cfg_attr(miri, ignore = "rayon parks its workers on a futex Miri does not run")]
    fn a_read_and_its_helpers_never_exceed_the_pools_threads() {
        let probe = Probe::new();
        probe.hold.store(true, Ordering::Relaxed);
        let owned: Arc<Probe> = Arc::clone(&probe);
        let pool = started(2, owned);
        let share = Share::new((0..6).map(|_| stored()).collect());
        let helpers = pool.help(&share, 2, None);
        probe.wait_entered(2);
        thread::scope(|s| {
            s.spawn(|| {
                while let Some((_, job)) = share.take() {
                    pool.run_inline(job).unwrap();
                }
            });
            wait_for(|| pool.inner.exec.slots.waiters() == 1);
            assert_eq!(probe.current.load(Ordering::Relaxed), 2);
            probe.open();
        });
        for helper in helpers {
            for (_, result) in block_on(helper.finish()) {
                result.unwrap();
            }
        }
        assert_eq!(probe.max.load(Ordering::Relaxed), 2);
        assert_eq!(probe.runs.load(Ordering::Relaxed), 6);
    }

    #[test]
    #[cfg_attr(miri, ignore = "rayon parks its workers on a futex Miri does not run")]
    fn a_running_job_does_not_wait_for_the_pool() {
        let probe = Probe::new();
        let owned: Arc<Probe> = Arc::clone(&probe);
        let pool = started(1, owned);
        *lock(&probe.pool) = Some(pool.clone());
        probe.nest.store(true, Ordering::Relaxed);
        block_on(pool.submit(stored())).unwrap();
        assert_eq!(*lock(&probe.helped), Some(false));
        probe.wait_entered(2);
        assert!(probe.max.load(Ordering::Relaxed) <= 1);
        // the probe holds the pool, which holds the probe: break the cycle (LeakSanitizer)
        lock(&probe.pool).take();
    }

    #[test]
    #[cfg_attr(miri, ignore = "rayon parks its workers on a futex Miri does not run")]
    fn one_job_runs_once_however_many_callers_help() {
        let runs = Arc::new(AtomicUsize::new(0));
        let pool = started(4, Arc::new(Count(Arc::clone(&runs))));
        let ticket = pool.submit(stored());
        thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    ticket.try_run_inline();
                });
            }
        });
        block_on(ticket).unwrap();
        assert_eq!(runs.load(Ordering::Relaxed), 1);
    }

    #[test]
    #[cfg_attr(miri, ignore = "rayon parks its workers on a futex Miri does not run")]
    fn zero_threads_is_one_per_core() {
        let pool = started(0, Arc::new(OkDec));
        let cores = thread::available_parallelism().map_or(4, |n| n.get());
        assert_eq!(pool.threads(), cores);
    }
}
