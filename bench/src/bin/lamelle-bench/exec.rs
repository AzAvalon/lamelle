//! Runs a workload on open slides: every session on `inflight` reader threads, the views of a
//! session one after the other (a view ends when its last tile is read), every read timed.
//!
//! The reader threads ([`Readers`]) are made once per process, before the engine and the slides
//! are opened, and read every pass and every repeat of a pass, as a tile server's request
//! threads do. Threads started per pass would each take a fresh jemalloc arena (the lowest one
//! no live thread uses): the memory a pass freed stays in the arena of its finished readers, and
//! threads the library starts between passes (an object store's DNS lookups) could take that
//! arena first, so the next pass's readers fault every page in again.

use std::{
    any::Any,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    sync::{
        Arc, Barrier, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use lamelle::ReadRequest;
use lamelle_bench::{Backend, Region};

/// What a run of a workload measured.
#[derive(Debug, Default)]
pub struct Outcome {
    /// Latency of every read (ms).
    pub latency_ms: Vec<f64>,
    /// Every read of the blocking API: (session, view, index in the view, ms), for `run
    /// --dump` (the async runner leaves it empty).
    pub reads: Vec<(usize, usize, usize, f64)>,
    /// Completion time of every view (ms), for sessions of several views.
    pub view_ms: Vec<f64>,
    pub errors: usize,
    pub first_error: Option<String>,
    /// Bytes the reads produced (the library's native pixel format).
    pub bytes_out: u64,
    /// From `start` to the end of the last read (s).
    pub wall_s: f64,
    /// From `opened` (the first read can start) to the end of the first read (s).
    pub first_read_s: f64,
    /// The deadline stopped the run before every tile was read.
    pub truncated: bool,
    /// The kernel thread ids of the readers that read, sorted (the blocking API).
    pub reader_tids: Vec<i64>,
}

/// The reads of a run: session → views → (slide, region).
pub type Sessions = Vec<Vec<Vec<(usize, Region)>>>;

/// Work given to every reader: called with the reader's index.
type Job = Arc<dyn Fn(usize) + Send + Sync>;

/// Reader threads that live as long as the run: [`run`] hands every pass's reads to the same
/// threads. Pinning is the process's (`--cpus`, set before they start), inherited.
pub struct Readers {
    jobs: Vec<mpsc::Sender<Job>>,
    done: mpsc::Receiver<thread::Result<()>>,
    threads: Vec<JoinHandle<()>>,
}

impl Readers {
    /// Starts `n` reader threads (at least one), idle until [`run`] gives them reads.
    pub fn new(n: usize) -> Readers {
        let (done_tx, done) = mpsc::channel();
        let (mut jobs, mut threads) = (Vec::new(), Vec::new());
        for i in 0..n.max(1) {
            let (tx, rx) = mpsc::channel::<Job>();
            let done_tx = done_tx.clone();
            let t = thread::Builder::new()
                .name(format!("bench-reader-{i}"))
                .spawn(move || {
                    for job in rx {
                        let res = catch_unwind(AssertUnwindSafe(|| job(i)));
                        // the job's slides are let go before the pass is over
                        drop(job);
                        if done_tx.send(res).is_err() {
                            break;
                        }
                    }
                })
                .expect("bench reader thread");
            jobs.push(tx);
            threads.push(t);
        }
        Readers {
            jobs,
            done,
            threads,
        }
    }

    /// How many reader threads.
    pub fn len(&self) -> usize {
        self.jobs.len()
    }

    /// Runs `job(i)` on every reader `i` and returns when all have finished; a panic of a
    /// reader is raised again here.
    fn run_on_all(&self, job: &Job) {
        for tx in &self.jobs {
            tx.send(job.clone()).expect("bench reader gone");
        }
        let mut panic = None;
        for _ in 0..self.jobs.len() {
            if let Err(p) = self.done.recv().expect("bench reader gone") {
                panic.get_or_insert(p);
            }
        }
        if let Some(p) = panic {
            resume_unwind(p);
        }
    }
}

impl Drop for Readers {
    fn drop(&mut self) {
        // closing the channels ends the readers' loops
        self.jobs.clear();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// What the readers of one [`run`] share.
struct Shared {
    slides: Vec<Arc<dyn Backend>>,
    sessions: Arc<Sessions>,
    inflight: usize,
    start: Instant,
    stop_at: Instant,
    first: AtomicU64,
    truncated: AtomicBool,
    bytes: AtomicU64,
    latency: Mutex<Vec<f64>>,
    read_log: Mutex<Vec<(usize, usize, usize, f64)>>,
    views: Mutex<Vec<f64>>,
    errors: Mutex<(usize, Option<String>)>,
    /// A read panicked: every reader stops reading and still meets the others at the end of
    /// each view, so none waits there for a reader that is gone; the panic is raised again
    /// once all have finished.
    abort: AtomicBool,
    panic: Mutex<Option<Box<dyn Any + Send>>>,
    /// The threads that read (kernel thread ids), for the record of a pass.
    tids: Mutex<Vec<i64>>,
    /// Per session: the barrier at the end of a view, the next read of every view, the end of
    /// the last view.
    states: Vec<(Barrier, Vec<AtomicUsize>, Mutex<Instant>)>,
}

/// Reads `sessions` (session → views → (slide, region)) on `slides`, each session with
/// `inflight` reads in flight, on `readers` (reader `s * inflight + k` reads for session `s`;
/// readers past the last session stay idle), calling the library one region at a time; no read starts
/// after `deadline`. A panic of a read is raised again here once every reader has stopped.
pub fn run(
    readers: &Readers,
    slides: &[Arc<dyn Backend>],
    sessions: &Arc<Sessions>,
    inflight: usize,
    deadline: Duration,
) -> Outcome {
    let inflight = inflight.max(1);
    assert!(
        sessions.len() * inflight <= readers.len(),
        "{} sessions of {inflight} reads in flight on {} readers",
        sessions.len(),
        readers.len()
    );
    let start = Instant::now();
    let shared = Arc::new(Shared {
        slides: slides.to_vec(),
        sessions: sessions.clone(),
        inflight,
        start,
        stop_at: start + deadline,
        first: AtomicU64::new(u64::MAX),
        truncated: AtomicBool::new(false),
        bytes: AtomicU64::new(0),
        latency: Mutex::new(Vec::new()),
        read_log: Mutex::new(Vec::new()),
        views: Mutex::new(Vec::new()),
        errors: Mutex::new((0, None)),
        abort: AtomicBool::new(false),
        panic: Mutex::new(None),
        tids: Mutex::new(Vec::new()),
        states: sessions
            .iter()
            .map(|s| {
                (
                    Barrier::new(inflight),
                    s.iter().map(|_| AtomicUsize::new(0)).collect(),
                    Mutex::new(start),
                )
            })
            .collect(),
    });
    let job: Job = {
        let shared = shared.clone();
        Arc::new(move |reader| read_session(&shared, reader))
    };
    readers.run_on_all(&job);
    drop(job);
    let sh = &*shared;
    if let Some(p) = sh.panic.lock().unwrap().take() {
        resume_unwind(p);
    }
    let (errors, first_error) = std::mem::take(&mut *sh.errors.lock().unwrap());
    let first = sh.first.load(Ordering::Relaxed);
    let mut tids = std::mem::take(&mut *sh.tids.lock().unwrap());
    tids.sort_unstable();
    Outcome {
        latency_ms: std::mem::take(&mut *sh.latency.lock().unwrap()),
        reads: std::mem::take(&mut *sh.read_log.lock().unwrap()),
        view_ms: std::mem::take(&mut *sh.views.lock().unwrap()),
        errors,
        first_error,
        bytes_out: sh.bytes.load(Ordering::Relaxed),
        wall_s: start.elapsed().as_secs_f64(),
        first_read_s: if first == u64::MAX {
            0.0
        } else {
            first as f64 * 1e-9
        },
        truncated: sh.truncated.load(Ordering::Relaxed),
        reader_tids: tids,
    }
}

/// Runs `read`, a call into the library; a panic is kept for the caller of [`run`] and stops
/// every reader ([`Shared::abort`]): `None` then.
fn guarded<T>(sh: &Shared, read: impl FnOnce() -> T) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(read)) {
        Ok(v) => Some(v),
        Err(p) => {
            sh.abort.store(true, Ordering::Relaxed);
            sh.panic.lock().unwrap().get_or_insert(p);
            None
        }
    }
}

/// The bytes or the error of a read, into the totals.
fn tally(sh: &Shared, res: Result<usize, String>, count: usize) {
    match res {
        Ok(n) => {
            sh.bytes.fetch_add(n as u64, Ordering::Relaxed);
        }
        Err(e) => {
            let mut er = sh.errors.lock().unwrap();
            er.0 += count;
            er.1.get_or_insert(e);
        }
    }
}

/// Whether a reader may start another read: not past the deadline (which marks the run
/// truncated), and no read panicked.
fn may_read(sh: &Shared) -> bool {
    if sh.abort.load(Ordering::Relaxed) {
        return false;
    }
    if Instant::now() >= sh.stop_at {
        sh.truncated.store(true, Ordering::Relaxed);
        return false;
    }
    true
}

/// One reader's share of [`run`]: its session's views, one call at a time.
fn read_session(sh: &Shared, reader: usize) {
    let s_idx = reader / sh.inflight;
    let (Some(session), Some((barrier, next, last_view_end))) =
        (sh.sessions.get(s_idx), sh.states.get(s_idx))
    else {
        return;
    };
    sh.tids.lock().unwrap().push(gettid());
    let mut mine = Vec::new();
    let mut log = Vec::new();
    for (v_idx, (view, next)) in session.iter().zip(next).enumerate() {
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(&(slide, r)) = view.get(i) else {
                break;
            };
            if !may_read(sh) {
                break;
            }
            let t = Instant::now();
            let Some(res) = guarded(sh, || sh.slides[slide].try_read(&r)) else {
                break;
            };
            let done = Instant::now();
            let ms = (done - t).as_secs_f64() * 1e3;
            mine.push(ms);
            log.push((s_idx, v_idx, i, ms));
            sh.first
                .fetch_min((done - sh.start).as_nanos() as u64, Ordering::Relaxed);
            tally(sh, res, 1);
        }
        if barrier.wait().is_leader() && session.len() > 1 {
            let now = Instant::now();
            let mut last = last_view_end.lock().unwrap();
            sh.views
                .lock()
                .unwrap()
                .push((now - *last).as_secs_f64() * 1e3);
            *last = now;
        }
    }
    sh.latency.lock().unwrap().extend(mine);
    sh.read_log.lock().unwrap().extend(log);
}

/// The kernel's id of the calling thread.
fn gettid() -> i64 {
    // SAFETY: gettid takes no argument and cannot fail
    i64::from(unsafe { libc::gettid() })
}

/// The `q` quantile (0..1) of `v`, sorted in place; 0 when empty.
pub fn quantile(v: &mut [f64], q: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_unstable_by(f64::total_cmp);
    v[((q * v.len() as f64) as usize).min(v.len() - 1)]
}

/// The runtime of [`run_async`]: `workers` threads, made once per process like [`Readers`].
pub fn async_runtime(workers: usize) -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers.max(1))
        .thread_name("bench-async")
        .build()
        .expect("bench runtime")
}

/// [`run`] through the async API of lamelle: every session as `inflight` tasks
/// on `rt` (made by [`async_runtime`]; reads awaited, no thread per read in flight), the views
/// of a session one after the other. Slides of another library fail every read.
pub fn run_async(
    rt: &tokio::runtime::Runtime,
    slides: &[Arc<dyn Backend>],
    sessions: &[Vec<Vec<(usize, Region)>>],
    inflight: usize,
    deadline: Duration,
) -> Outcome {
    let inflight = inflight.max(1);
    let slides: Vec<Option<lamelle::Slide>> =
        slides.iter().map(|s| s.as_lamelle().cloned()).collect();
    let slides = Arc::new(slides);
    let start = Instant::now();
    let stop_at = start + deadline;
    let first = Arc::new(AtomicU64::new(u64::MAX));
    let truncated = Arc::new(AtomicBool::new(false));
    let bytes = Arc::new(AtomicU64::new(0));
    let latency = Arc::new(Mutex::new(Vec::new()));
    let views = Arc::new(Mutex::new(Vec::new()));
    let errors = Arc::new(Mutex::new((0usize, None::<String>)));
    rt.block_on(async {
        let mut tasks = Vec::new();
        for session in sessions {
            let session = Arc::new(session.clone());
            let barrier = Arc::new(tokio::sync::Barrier::new(inflight));
            let next: Arc<Vec<AtomicUsize>> =
                Arc::new(session.iter().map(|_| AtomicUsize::new(0)).collect());
            let last_view_end = Arc::new(Mutex::new(start));
            for _ in 0..inflight {
                let (session, barrier, next, last_view_end) = (
                    session.clone(),
                    barrier.clone(),
                    next.clone(),
                    last_view_end.clone(),
                );
                let (slides, first, truncated, bytes) = (
                    slides.clone(),
                    first.clone(),
                    truncated.clone(),
                    bytes.clone(),
                );
                let (latency, views, errors) = (latency.clone(), views.clone(), errors.clone());
                tasks.push(tokio::spawn(async move {
                    let mut mine = Vec::new();
                    for (view, next) in session.iter().zip(next.iter()) {
                        while let Some(&(slide, r)) = view.get(next.fetch_add(1, Ordering::Relaxed))
                        {
                            if Instant::now() >= stop_at {
                                truncated.store(true, Ordering::Relaxed);
                                break;
                            }
                            let t = Instant::now();
                            let res = match &slides[slide] {
                                Some(s) => s
                                    .read_async(ReadRequest::at_level(
                                        r.level as usize,
                                        r.x,
                                        r.y,
                                        r.w,
                                        r.h,
                                    ))
                                    .await
                                    .map(|i| i.as_bytes().len())
                                    .map_err(|e| e.to_string()),
                                None => Err("not a lamelle slide".to_string()),
                            };
                            let done = Instant::now();
                            mine.push((done - t).as_secs_f64() * 1e3);
                            first.fetch_min((done - start).as_nanos() as u64, Ordering::Relaxed);
                            match res {
                                Ok(n) => {
                                    bytes.fetch_add(n as u64, Ordering::Relaxed);
                                }
                                Err(e) => {
                                    let mut er = errors.lock().unwrap();
                                    er.0 += 1;
                                    er.1.get_or_insert(e);
                                }
                            }
                        }
                        if barrier.wait().await.is_leader() && session.len() > 1 {
                            let now = Instant::now();
                            let mut last = last_view_end.lock().unwrap();
                            views
                                .lock()
                                .unwrap()
                                .push((now - *last).as_secs_f64() * 1e3);
                            *last = now;
                        }
                    }
                    latency.lock().unwrap().extend(mine);
                }));
            }
        }
        for t in tasks {
            t.await.expect("bench task");
        }
    });
    let (errors, first_error) = std::mem::take(&mut *errors.lock().unwrap());
    let first = first.load(Ordering::Relaxed);
    let latency_ms = std::mem::take(&mut *latency.lock().unwrap());
    let view_ms = std::mem::take(&mut *views.lock().unwrap());
    Outcome {
        latency_ms,
        reads: Vec::new(),
        view_ms,
        errors,
        first_error,
        bytes_out: bytes.load(Ordering::Relaxed),
        wall_s: start.elapsed().as_secs_f64(),
        first_read_s: if first == u64::MAX {
            0.0
        } else {
            first as f64 * 1e-9
        },
        truncated: truncated.load(Ordering::Relaxed),
        reader_tids: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        sync::{Arc, Mutex},
        thread::ThreadId,
        time::Duration,
    };

    use lamelle_bench::{Backend, LevelInfo, Library, Region};

    use super::{Readers, Sessions, run};

    /// A slide whose reads note the thread that made them.
    #[derive(Default)]
    struct Spy(Mutex<Vec<ThreadId>>);

    impl Backend for Spy {
        fn library(&self) -> Library {
            Library::Lamelle
        }
        fn levels(&self) -> Vec<LevelInfo> {
            Vec::new()
        }
        fn mpp(&self) -> Option<f64> {
            None
        }
        fn try_read(&self, _: &Region) -> Result<usize, String> {
            self.0.lock().unwrap().push(std::thread::current().id());
            // long enough that every reader of a session gets reads
            std::thread::sleep(Duration::from_millis(2));
            Ok(1)
        }
        fn try_read_rgb(&self, _: &Region) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }
    }

    fn region() -> Region {
        Region {
            level: 0,
            x0: 0,
            y0: 0,
            x: 0,
            y: 0,
            w: 1,
            h: 1,
            dz: None,
        }
    }

    /// Two sessions of 3 reads in flight, 2 views of 12 reads each.
    fn sessions() -> Arc<Sessions> {
        let view = vec![(0, region()); 12];
        Arc::new(vec![vec![view.clone(), view]; 2])
    }

    fn threads_of_a_pass(readers: &Readers) -> HashSet<ThreadId> {
        let spy = Arc::new(Spy::default());
        let slides: Vec<Arc<dyn Backend>> = vec![spy.clone()];
        let o = run(readers, &slides, &sessions(), 3, Duration::from_secs(60));
        assert_eq!((o.latency_ms.len(), o.errors), (48, 0));
        assert_eq!(o.view_ms.len(), 4);
        // the pass let its slides go
        assert_eq!(Arc::strong_count(&spy), 2);
        spy.0.lock().unwrap().iter().copied().collect()
    }

    #[test]
    fn every_pass_reads_on_the_same_threads() {
        let readers = Readers::new(6);
        let passes: Vec<_> = (0..3).map(|_| threads_of_a_pass(&readers)).collect();
        assert_eq!(passes[0].len(), 6, "every reader read");
        assert!(!passes[0].contains(&std::thread::current().id()));
        assert_eq!(passes[1], passes[0]);
        assert_eq!(passes[2], passes[0]);
    }

    #[test]
    fn readers_past_the_sessions_stay_idle() {
        let readers = Readers::new(8);
        assert_eq!(threads_of_a_pass(&readers).len(), 6);
    }

    #[test]
    fn a_reader_panic_reaches_the_caller_and_the_readers_stay() {
        struct Boom;
        impl Backend for Boom {
            fn library(&self) -> Library {
                Library::Lamelle
            }
            fn levels(&self) -> Vec<LevelInfo> {
                Vec::new()
            }
            fn mpp(&self) -> Option<f64> {
                None
            }
            fn try_read(&self, _: &Region) -> Result<usize, String> {
                panic!("boom")
            }
            fn try_read_rgb(&self, _: &Region) -> Result<Vec<u8>, String> {
                Ok(Vec::new())
            }
        }
        let readers = Readers::new(6);
        let slides: Vec<Arc<dyn Backend>> = vec![Arc::new(Boom)];
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(&readers, &slides, &sessions(), 3, Duration::from_secs(60))
        }));
        assert!(r.is_err());
        assert_eq!(threads_of_a_pass(&readers).len(), 6);
    }

    /// One reader's panic: its session's other readers stop at the end of the view instead
    /// of waiting there for it forever, and the panic reaches the caller.
    #[test]
    fn one_reader_panic_does_not_hang_its_siblings() {
        /// Panics on the fifth read only.
        #[derive(Default)]
        struct Once(std::sync::atomic::AtomicUsize);
        impl Backend for Once {
            fn library(&self) -> Library {
                Library::Lamelle
            }
            fn levels(&self) -> Vec<LevelInfo> {
                Vec::new()
            }
            fn mpp(&self) -> Option<f64> {
                None
            }
            fn try_read(&self, _: &Region) -> Result<usize, String> {
                std::thread::sleep(Duration::from_millis(1));
                if self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 4 {
                    panic!("boom");
                }
                Ok(1)
            }
            fn try_read_rgb(&self, _: &Region) -> Result<Vec<u8>, String> {
                Ok(Vec::new())
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let readers = Readers::new(6);
            let slides: Vec<Arc<dyn Backend>> = vec![Arc::new(Once::default())];
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run(&readers, &slides, &sessions(), 3, Duration::from_secs(60))
            }));
            // the readers are still there for the next pass
            let again = threads_of_a_pass(&readers).len();
            let _ = tx.send((r.is_err(), again));
        });
        let (panicked, again) = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("the run hung after a reader's panic");
        assert!(panicked);
        assert_eq!(again, 6);
    }
}
