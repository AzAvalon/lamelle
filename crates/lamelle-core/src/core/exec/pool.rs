//! The decode pool. A job is a stored decode or a compose: pure CPU, with no fetch and no look
//! at a cache. The pool has no `install` and no `scope`, and it never runs a whole read.
//!
//! A `Caller` read asks [`fan_out`] and [`decode_on_pool`], then:
//! - queues its jobs in bounded batches when [`decode_on_pool`] is true: one pool thread runs
//!   each batch in order, one hand-off a batch, not one a chunk;
//! - otherwise, when [`fan_out`] is true (a pool thread is idle), queues all but one heavy job, runs one with
//!   [`DecodePool::run_inline`], and [`Ticket::try_run_inline`] on the rest before it awaits;
//! - otherwise runs each job with [`DecodePool::run_inline`].
//!
//! `Pool` mode queues every job. Pool threads and a caller that runs a job share one set of
//! slots, so together they never exceed [`DecodePool::threads`]. Older reads get a bounded
//! head start, so a long scan cannot continually jump ahead of a waiting viewer. A
//! job does not call back into the pool: it would wait for a slot this run already holds.

use std::{
    collections::BTreeMap,
    fmt, mem,
    panic::{self, AssertUnwindSafe},
    pin::Pin,
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Waker},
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
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PoolStats {
    /// Decode threads.
    pub threads: usize,
    /// Admitted jobs not yet started, including the unstarted jobs of a running batch.
    pub queued: usize,
    /// Maximum number of admitted, unstarted jobs, including batch tails.
    pub queue_limit: usize,
    /// Submissions waiting for room, one per single job or batch.
    pub waiting: usize,
    /// Reads in progress that are not parked on another read's chunk.
    pub reads: usize,
    /// How long each decode or compose took (nanoseconds), on a pool thread or on the thread
    /// of a read that ran it itself. Its `sum()` is the time the pool's slots were busy: over an
    /// interval, `threads` times the interval is all of them busy (the decodes' CPU, unless the
    /// machine has fewer cores than threads).
    pub decode: Histogram,
    /// Of those, the jobs a reading thread ran itself instead of a pool thread, and their time
    /// (nanoseconds).
    pub caller_jobs: u64,
    pub caller_ns: u64,
    /// How long each queued job waited (nanoseconds), from its submission to the start of its
    /// run: time held for room in the queue, then waiting for a thread. Long waits with the
    /// slots all busy are a pool short of threads; with them idle, jobs held for room.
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
    /// Admission and dispatch share the same oldest-read order.
    queue: Mutex<Ready>,
    /// The next number of a read, or of a job submitted for no read.
    next: AtomicU64,
    decoders: Arc<dyn Decoders>,
    bufs: BufPool,
    limits: Limits,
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
                    queue: Mutex::new(Ready::default()),
                    next: AtomicU64::new(0),
                    decoders,
                    bufs,
                    limits,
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

    /// Counts a read until the guard is dropped. Park it while the read waits for a chunk
    /// another read is producing: it is not using a core then.
    #[must_use = "dropping the guard ends the read"]
    pub fn begin_read(&self) -> ActiveRead {
        self.inner.exec.active.fetch_add(1, Ordering::Relaxed);
        ActiveRead {
            seq: self.inner.exec.next.fetch_add(1, Ordering::Relaxed),
            exec: Arc::clone(&self.inner.exec),
            counted: AtomicBool::new(true),
        }
    }

    /// Queues `job`. A pool thread runs it, unless the caller does through [`Ticket::try_run_inline`].
    /// Blocks for queue space on native targets. Async reads use `admit_for` instead.
    /// On the browser the job runs before this returns.
    pub fn submit(&self, job: DecodeJob) -> Ticket {
        self.submit_for(job, None)
    }

    /// Queues `job` for `read` with the same bounded priority as async admission.
    pub(crate) fn submit_for(&self, job: DecodeJob, read: Option<&ActiveRead>) -> Ticket {
        #[cfg(not(target_arch = "wasm32"))]
        return crate::core::task::block_on(self.admit_for(job, read));
        #[cfg(target_arch = "wasm32")]
        match std::pin::pin!(self.admit_for(job, read))
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(ticket) => ticket,
            Poll::Pending => unreachable!("the inline runner drains each submission"),
        }
    }

    /// Wait on the submitting future, without occupying a runner or a decode slot.
    pub(crate) async fn admit_for(&self, job: DecodeJob, read: Option<&ActiveRead>) -> Ticket {
        Ticket {
            exec: Arc::clone(&self.inner.exec),
            shared: self.queue(Work::One(job), read).await,
        }
    }

    /// One hand-off per bounded batch. Keep the rest on the submitting future, in order.
    pub(crate) async fn submit_batch_for(
        &self,
        jobs: Vec<DecodeJob>,
        read: Option<&ActiveRead>,
    ) -> Vec<Result<Chunk>> {
        let limit = self.inner.exec.capacity();
        if jobs.is_empty() {
            return Vec::new();
        }
        if jobs.len() <= limit {
            return self.batch(jobs, read).await.await;
        }
        let mut out = Vec::with_capacity(jobs.len());
        let mut jobs = jobs.into_iter();
        while jobs.len() != 0 {
            let part = jobs.by_ref().take(limit).collect();
            out.extend(self.batch(part, read).await.await);
        }
        out
    }

    async fn batch(&self, jobs: Vec<DecodeJob>, read: Option<&ActiveRead>) -> Batch {
        Batch {
            jobs: jobs.len(),
            shared: self.queue(Work::Many(jobs), read).await,
        }
    }

    async fn queue(&self, work: Work, read: Option<&ActiveRead>) -> Arc<Shared> {
        let exec = Arc::clone(&self.inner.exec);
        let read = read.map_or_else(|| exec.next.fetch_add(1, Ordering::Relaxed), |r| r.seq);
        let submitted = exec.next.fetch_add(1, Ordering::Relaxed);
        let key = (read.max(submitted.saturating_sub(HEAD_START)), submitted);
        let weight = match &work {
            Work::One(_) => 1,
            Work::Many(jobs) => jobs.len(),
        };
        let shared = Shared::queued(work, key);
        let mut admission = Admission {
            exec: &exec,
            key,
            registered: false,
        };
        let spawn = std::future::poll_fn(|cx| admission.poll(cx, &shared, weight)).await;
        drop(admission);
        if spawn {
            self.inner.runner.spawn(Box::new(move || run_next(&exec)));
        }
        shared
    }

    /// Admitted jobs not yet started. At most eight per worker across the pool.
    #[must_use]
    pub fn queued(&self) -> usize {
        lock(&self.inner.exec.queue).jobs
    }

    /// Threads, jobs waiting, and reads in progress.
    #[must_use]
    pub fn stats(&self) -> PoolStats {
        let m = &self.inner.exec.meter;
        let (queued, waiting) = {
            let q = lock(&self.inner.exec.queue);
            (q.jobs, q.waiting.len())
        };
        PoolStats {
            decode: merged(m, |s| &s.decode),
            caller_jobs: total(m, |s| &s.caller_jobs),
            caller_ns: total(m, |s| &s.caller_ns),
            wait: merged(m, |s| &s.wait),
            threads: self.threads(),
            queued,
            queue_limit: self.inner.exec.capacity(),
            waiting,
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

    /// Runs `job` on this thread when a slot is free now; gives it back otherwise (boxed: a
    /// job is larger than a result). Never waits: a [`Mode::Here`](super::Mode::Here) read
    /// submits a job given back and awaits it.
    pub(crate) fn try_run_now(
        &self,
        job: DecodeJob,
    ) -> std::result::Result<Result<Chunk>, Box<DecodeJob>> {
        match self.inner.exec.slots.try_acquire() {
            Some(_hold) => Ok(caught(|| self.inner.exec.run(job, true))),
            None => Err(Box::new(job)),
        }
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
    /// Starting priority, bounded at submission by `HEAD_START`.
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
    /// Uncounts this read until the guard drops. A nested park, or a park of a read that is
    /// already parked, changes nothing.
    pub fn parked(&self) -> Parked<'_> {
        let was = self.counted.swap(false, Ordering::Relaxed);
        if was {
            self.exec.active.fetch_sub(1, Ordering::Relaxed);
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
        if self.counted.swap(false, Ordering::Relaxed) {
            self.exec.active.fetch_sub(1, Ordering::Relaxed);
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
        try_inline(&self.exec, &self.shared)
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
                Done::Many(_) => Err(corrupt(
                    CorruptKind::Inconsistent,
                    "a job's ticket was given a batch's results",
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
            Done::One(_) => (0..jobs)
                .map(|_| {
                    Err(corrupt(
                        CorruptKind::Inconsistent,
                        "a batch was given one job's result",
                    ))
                })
                .collect(),
        })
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
    key: Key,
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

/// What a queued entry runs: one job, or a read's batch run in order under one slot.
enum Work {
    One(DecodeJob),
    Many(Vec<DecodeJob>),
}

/// The result of a [`Work`].
enum Done {
    One(Result<Chunk>),
    Many(Vec<Result<Chunk>>),
}

impl Shared {
    fn queued(work: Work, key: Key) -> Arc<Shared> {
        Arc::new(Shared {
            key,
            state: Mutex::new(State {
                phase: Phase::Queued(work),
                waker: None,
            }),
            queued_at: Stamp::now(),
        })
    }

    #[cfg(test)]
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

/// Bound overtaking in sequence numbers (read starts and submissions). Once a
/// request has waited this many events, no new submission can precede it.
const HEAD_START: u64 = 32;

/// Effective read priority, then submission number.
type Key = (u64, u64);

#[derive(Default)]
struct Ready {
    entries: BTreeMap<Key, Arc<Shared>>,
    /// Includes the unstarted tail of a running batch.
    jobs: usize,
    /// Spawned runs not yet matched to entries. Caller help leaves a reusable run.
    runs: usize,
    waiting: BTreeMap<Key, (usize, Waker)>,
}

impl Ready {
    fn next(&self, capacity: usize) -> Option<Waker> {
        let (_, (weight, waker)) = self.waiting.first_key_value()?;
        (*weight <= capacity - self.jobs).then(|| waker.clone())
    }
}

impl Exec {
    /// A small backlog per worker to amortize hand-offs for short decodes.
    fn capacity(&self) -> usize {
        self.threads.saturating_mul(8)
    }

    fn started(&self) {
        let mut queue = lock(&self.queue);
        queue.jobs -= 1;
        let wake = queue.next(self.capacity());
        drop(queue);
        if let Some(waker) = wake {
            waker.wake();
        }
    }
}

/// Only the weight and waker enter the wait list; the submitter owns the inputs.
struct Admission<'a> {
    exec: &'a Exec,
    key: Key,
    registered: bool,
}

impl Admission<'_> {
    fn poll(&mut self, cx: &Context<'_>, shared: &Arc<Shared>, weight: usize) -> Poll<bool> {
        let mut queue = lock(&self.exec.queue);
        let capacity = self.exec.capacity();
        let older = queue
            .waiting
            .first_key_value()
            .is_some_and(|(&key, _)| key < self.key);
        if weight > capacity - queue.jobs || older {
            queue.waiting.insert(self.key, (weight, cx.waker().clone()));
            self.registered = true;
            return Poll::Pending;
        }
        if self.registered {
            queue.waiting.remove(&self.key);
            self.registered = false;
        }
        queue.jobs += weight;
        queue.entries.insert(self.key, Arc::clone(shared));
        let spawn = queue.runs < queue.entries.len();
        if spawn {
            queue.runs += 1;
        }
        let wake = queue.next(capacity);
        drop(queue);
        if let Some(waker) = wake {
            waker.wake();
        }
        Poll::Ready(spawn)
    }
}

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        if self.registered {
            let mut queue = lock(&self.exec.queue);
            queue.waiting.remove(&self.key);
            let wake = queue.next(self.exec.capacity());
            drop(queue);
            if let Some(waker) = wake {
                waker.wake();
            }
        }
    }
}

/// Select only once a slot is available: a caller can still help while we wait.
fn run_next(exec: &Exec) {
    let hold = exec.slots.acquire_blocking();
    let next = {
        let mut queue = lock(&exec.queue);
        queue.runs -= 1;
        queue.entries.pop_first()
    };
    if let Some((_, shared)) = next {
        drive(exec, &shared, hold, false);
    }
}

fn try_inline(exec: &Exec, shared: &Shared) -> bool {
    let Some(hold) = exec.slots.try_acquire() else {
        return false;
    };
    if lock(&exec.queue).entries.remove(&shared.key).is_none() {
        return false;
    }
    drive(exec, shared, hold, true);
    true
}

fn drive(exec: &Exec, shared: &Shared, hold: Hold<'_>, caller: bool) {
    let run = |job| {
        exec.started();
        exec.meter.here().wait.record(shared.queued_at.elapsed_ns());
        caught(|| exec.run(job, caller))
    };
    let done = match shared.take().expect("only the entry's owner runs it") {
        Work::One(job) => Done::One(run(job)),
        Work::Many(jobs) => Done::Many(jobs.into_iter().map(run).collect()),
    };
    drop(hold);
    shared.finish(done);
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
        wait_for(|| pool.queued() == 0);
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
        assert_eq!(pool.queued(), 0);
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

    /// A batch is one hand-off, but every unstarted job counts.
    #[test]
    fn a_batch_counts_each_job_with_one_run() {
        let count = Arc::new(AtomicUsize::new(0));
        let (pool, jobs) = queued(1, Arc::new(Count(Arc::clone(&count))));
        let read = pool.begin_read();
        let batch = block_on(pool.batch(vec![stored(), stored(), stored()], Some(&read)));
        assert_eq!(lock(&jobs).len(), 1, "one run for the batch, not one a job");
        assert_eq!(pool.queued(), 3);
        run_one(&jobs);
        assert_eq!(count.load(Ordering::Relaxed), 3);
        let got = block_on(batch);
        assert_eq!(got.len(), 3);
        assert!(got.iter().all(Result::is_ok));
        assert_eq!(pool.queued(), 0);
        assert_eq!(pool.stats().wait.count(), 3);
    }

    #[test]
    fn oversized_batches_advance_one_bounded_part_at_a_time() {
        let (pool, jobs) = queued(1, Arc::new(OkDec));
        let limit = pool.inner.exec.capacity();
        let input = (0..2 * limit + 1).map(|_| stored()).collect();
        let mut batch = std::pin::pin!(pool.submit_batch_for(input, None));
        let mut cx = Context::from_waker(Waker::noop());
        for count in [limit, limit, 1] {
            assert!(batch.as_mut().poll(&mut cx).is_pending());
            assert_eq!(pool.queued(), count);
            assert_eq!(lock(&jobs).len(), 1);
            run_one(&jobs);
            assert_eq!(pool.queued(), 0);
        }
        let results = block_on(batch);
        assert_eq!(results.len(), 2 * limit + 1);
        assert!(results.iter().all(Result::is_ok));
        assert_eq!(pool.busy(), 0);
    }

    #[test]
    fn a_running_batch_keeps_its_unstarted_tail_charged() {
        let probe = Probe::new();
        probe.hold.store(true, Ordering::Relaxed);
        let (pool, jobs) = queued(1, probe.clone());
        let limit = pool.inner.exec.capacity();
        let batch = block_on(pool.batch((0..limit).map(|_| stored()).collect(), None));
        thread::scope(|scope| {
            scope.spawn(|| run_one(&jobs));
            probe.wait_entered(1);
            let queued = pool.queued();
            let mut next = std::pin::pin!(pool.admit_for(stored(), None));
            let mut cx = Context::from_waker(Waker::noop());
            let admitted = next.as_mut().poll(&mut cx);
            let full = pool.queued();
            probe.open();
            assert_eq!(queued, limit - 1);
            assert!(admitted.is_ready());
            assert_eq!(full, limit);
        });
        assert_eq!(block_on(batch).len(), limit);
        drain(&jobs);
        assert_eq!(probe.runs.load(Ordering::Relaxed), limit + 1);
        assert_eq!((pool.queued(), pool.busy()), (0, 0));
    }

    #[test]
    fn an_old_scan_cannot_keep_passing_a_waiting_viewer() {
        let (pool, jobs) = queued(1, Arc::new(OkDec));
        let scan = pool.begin_read();
        let viewer = pool.submit(stored());
        for _ in 0..=HEAD_START {
            let _scan_job = pool.submit_for(stored(), Some(&scan));
            run_one(&jobs);
            if viewer.shared.is_done() {
                break;
            }
        }
        assert!(viewer.shared.is_done());
        drain(&jobs);
        assert_eq!(pool.queued(), 0);
    }

    #[test]
    fn admission_prioritizes_old_reads_and_unregisters_cancelled_waiters() {
        struct Signal(AtomicBool);
        impl std::task::Wake for Signal {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let (pool, jobs) = queued(1, Arc::new(OkDec));
        let oldest = pool.begin_read();
        let older = pool.begin_read();
        let limit = pool.inner.exec.capacity();
        let tickets: Vec<_> = (0..limit).map(|_| pool.submit(stored())).collect();
        let mut newer = std::pin::pin!(pool.admit_for(stored(), None));
        let mut old = std::pin::pin!(pool.admit_for(stored(), Some(&older)));
        let mut cancelled = Box::pin(pool.admit_for(stored(), Some(&oldest)));
        let mut cx = Context::from_waker(Waker::noop());
        let signal = Arc::new(Signal(AtomicBool::new(false)));
        let waker = Waker::from(signal.clone());
        let mut old_cx = Context::from_waker(&waker);
        assert!(newer.as_mut().poll(&mut cx).is_pending());
        assert!(old.as_mut().poll(&mut old_cx).is_pending());
        assert!(cancelled.as_mut().poll(&mut cx).is_pending());
        assert_eq!(pool.queued(), limit);
        assert_eq!(pool.busy(), 0);
        assert!(tickets[0].try_run_inline());
        assert_eq!(pool.queued(), limit - 1);
        assert!(!signal.0.load(Ordering::Relaxed));
        drop(cancelled);
        assert!(signal.0.load(Ordering::Relaxed));
        assert!(newer.as_mut().poll(&mut cx).is_pending());
        let first = block_on(old);
        assert_eq!(lock(&jobs).len(), limit, "reuse the caller's run");
        run_one(&jobs);
        assert!(first.shared.is_done());
        let last = block_on(newer);
        drain(&jobs);
        block_on(last).unwrap();
        assert_eq!(pool.stats().decode.count(), limit as u64 + 2);
        assert_eq!(pool.queued(), 0);
        assert_eq!(pool.busy(), 0);
        assert!(lock(&pool.inner.exec.queue).waiting.is_empty());
    }

    /// A panic fails its job's result only; the batch's other jobs still decode.
    #[test]
    fn a_panic_in_a_batch_fails_its_job_only() {
        let (pool, jobs) = queued(1, Arc::new(PanicOnce(AtomicBool::new(true))));
        let batch = block_on(pool.batch(vec![stored(), stored(), stored()], None));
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
        let a = block_on(pool.batch(vec![stored(), stored()], Some(&older)));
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
        let batch = block_on(pool.batch(vec![stored(), stored()], None));
        assert!(try_inline(&pool.inner.exec, &batch.shared));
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
