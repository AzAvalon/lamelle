//! Rules of the read loop that no other test pinned: where each mode decodes, and
//! the byte limit of a caller's window (invariant I8).

use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use bytes::Bytes;

use super::{
    ReadJob,
    checks::{CountSpawn, Pattern, Window, core_of, grid_slide, pixel, state},
    read,
    read::Mode,
};
use crate::core::{
    chunk::Chunk,
    error::{CodecName, Error, Limit, Result},
    geom::Rect,
    limits::Limits,
    owner::{Core, CoreParts},
    pixel::PixelFormat,
    size::ByteSize,
    source::{Codec, DecodeCx, DecodeReq, Decoders, FrameInfo},
    task::block_on,
    tuning::Tuning,
};

/// The thread a `Caller` read runs on in [`a_caller_read_fans_heavy_chunks_out`].
const CALLER: &str = "fan-out-caller";

/// Every chunk is heavy. Records the thread of each decode. The first decode on the thread
/// named [`CALLER`] waits, up to 5 s, until a pool thread has started a decode too: a read that
/// fans out decodes on both at once; one that does not never meets a pool thread.
struct Meet {
    inner: Pattern,
    threads: Mutex<Vec<String>>,
    pool_started: Mutex<bool>,
    cv: Condvar,
}

impl Meet {
    fn new() -> Arc<Meet> {
        Arc::new(Meet {
            inner: Pattern {
                calls: AtomicUsize::new(0),
            },
            threads: Mutex::new(Vec::new()),
            pool_started: Mutex::new(false),
            cv: Condvar::new(),
        })
    }

    fn threads(&self) -> Vec<String> {
        self.threads.lock().unwrap().clone()
    }
}

impl Decoders for Meet {
    fn probe(&self, c: &Codec, p: &[Bytes]) -> Result<FrameInfo> {
        self.inner.probe(c, p)
    }

    fn decode(&self, c: &Codec, p: &[Bytes], req: &DecodeReq, cx: &DecodeCx<'_>) -> Result<Chunk> {
        let name = thread::current().name().unwrap_or("").to_string();
        let first_on_caller = {
            let mut threads = self.threads.lock().unwrap();
            let first = name == CALLER && !threads.iter().any(|t| t == CALLER);
            threads.push(name.clone());
            first
        };
        if name.starts_with("lamelle-") {
            *self.pool_started.lock().unwrap() = true;
            self.cv.notify_all();
        } else if first_on_caller {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut started = self.pool_started.lock().unwrap();
            while !*started {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                started = self.cv.wait_timeout(started, left).unwrap().0;
            }
        }
        self.inner.decode(c, p, req, cx)
    }

    fn can_reduce(&self, c: &Codec, s: u8) -> bool {
        self.inner.can_reduce(c, s)
    }

    fn heavy_pixels(&self, _: &Codec) -> u64 {
        1
    }

    fn name(&self, _: &Codec) -> CodecName {
        CodecName::Raw
    }
}

fn whole(slide: &Arc<super::SlideState>, w: u32, h: u32) -> ReadJob<'_> {
    ReadJob {
        slide,
        image: 0,
        level: 0,
        rect: Rect::new(0, 0, w, h),
        reduce: 0,
        cache: true,
    }
}

/// A `Caller` read of heavy chunks, alone on a pool with idle threads, fans out. It
/// queues all but one chunk, decodes that one itself, and a pool thread decodes another at the
/// same time.
#[test]
fn a_caller_read_fans_heavy_chunks_out() {
    let (desc, _) = grid_slide(2, 1, 8);
    let dec = Meet::new();
    let spawn = CountSpawn::new();
    let core = core_of(Arc::clone(&dec) as Arc<dyn Decoders>, Arc::clone(&spawn));
    let slide = state(desc);
    let reader = {
        let (core, slide) = (core.clone(), Arc::clone(&slide));
        thread::Builder::new()
            .name(CALLER.into())
            .spawn(move || {
                let mut window = Window::new(PixelFormat::Rgb8, 16, 8);
                block_on(read(&core, whole(&slide, 16, 8), &mut window, Mode::Caller))
                    .map(|()| window.buf)
            })
            .unwrap()
    };
    let buf = reader.join().unwrap().unwrap();
    assert_eq!(&buf[8 * 3..9 * 3], &pixel(1, 0, 0));
    let threads = dec.threads();
    assert_eq!(threads.len(), 2, "{threads:?}");
    assert!(
        threads.iter().any(|t| t == CALLER),
        "the caller decodes one chunk itself: {threads:?}"
    );
    assert!(
        threads.iter().any(|t| t.starts_with("lamelle-")),
        "the other one is a pool job: {threads:?}"
    );
    assert_eq!(spawn.n.load(Ordering::SeqCst), 0);
}

/// In `Pool` mode every decode is a pool job, also when the pool is idle and one job
/// could run on the producer.
#[test]
fn a_pool_read_decodes_only_on_the_pool() {
    for chunks in [1, 2] {
        let (desc, _) = grid_slide(chunks, 1, 8);
        let dec = Meet::new();
        let spawn = CountSpawn::new();
        let core = core_of(Arc::clone(&dec) as Arc<dyn Decoders>, Arc::clone(&spawn));
        let slide = state(desc);
        let mut window = Window::new(PixelFormat::Rgb8, 8 * chunks, 8);
        block_on(read(
            &core,
            whole(&slide, 8 * chunks, 8),
            &mut window,
            Mode::Pool,
        ))
        .unwrap();
        spawn.join();
        let threads = dec.threads();
        assert_eq!(threads.len(), chunks as usize);
        assert!(
            threads.iter().all(|t| t.starts_with("lamelle-")),
            "{chunks} chunks decoded on {threads:?}"
        );
    }
}

fn limited(limits: Limits, spawn: Arc<CountSpawn>) -> (Core, Arc<Pattern>) {
    let dec = Arc::new(Pattern {
        calls: AtomicUsize::new(0),
    });
    let core = Core::new(CoreParts {
        limits,
        chunk_cache: 32 << 20,
        metadata_cache: 1 << 20,
        derived_cache: 1 << 20,
        threads: 2,
        decoders: Arc::clone(&dec) as Arc<dyn Decoders>,
        spawner: spawn,
        tuning: Tuning::default(),
    })
    .unwrap();
    (core, dec)
}

/// Invariant I8: a caller's window is checked against `read_bytes` before anything is planned,
/// spawned or decoded. A window of exactly the limit is read; one row more is refused, in both
/// modes.
#[test]
fn a_read_past_read_bytes_is_refused_before_it_starts() {
    let (desc, _) = grid_slide(2, 2, 8);
    let slide = state(desc);
    let limits = Limits {
        read_bytes: ByteSize::bytes(16 * 8 * 3),
        ..Limits::default()
    };
    for mode in [Mode::Caller, Mode::Pool] {
        let spawn = CountSpawn::new();
        let (core, dec) = limited(limits, Arc::clone(&spawn));
        let mut over = Window::new(PixelFormat::Rgb8, 16, 9);
        let err = block_on(read(&core, whole(&slide, 16, 9), &mut over, mode)).unwrap_err();
        assert!(
            matches!(
                err,
                Error::LimitExceeded {
                    limit: Limit::ReadBytes,
                    ..
                }
            ),
            "{mode:?}: {err}"
        );
        assert_eq!(dec.calls.load(Ordering::SeqCst), 0, "{mode:?}");
        assert_eq!(spawn.n.load(Ordering::SeqCst), 0, "{mode:?}");
        let mut at = Window::new(PixelFormat::Rgb8, 16, 8);
        block_on(read(&core, whole(&slide, 16, 8), &mut at, mode)).unwrap();
        spawn.join();
        assert_eq!(&at.buf[0..3], &pixel(0, 0, 0), "{mode:?}");
    }
}
