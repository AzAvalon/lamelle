//! "Claims resolve": a claim ends when it is published, when it fails, and when it is
//! dropped, whatever ends the read that holds it: a panic, a `Pool` read dropped half way, a
//! producer whose waiters all left, a nested read. There is no wait deadline, so a `Caller` read
//! waiting on a claim nobody resolves would wait forever. Each test waits for its readers with a
//! deadline of its own: a claim left open fails the test instead of hanging it.
//!
//! Also here: the pool runs the oldest read's jobs first, which holds only while each read
//! passes its number to `submit_for`.

use std::{
    collections::{BTreeSet, HashSet},
    future::poll_fn,
    ops::Range,
    panic::{AssertUnwindSafe, catch_unwind},
    pin::pin,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc,
    },
    task::{Context, Poll, Waker},
    thread,
    time::{Duration, Instant},
};

use bytes::Bytes;

use super::{
    Mode, ReadJob, SlideState,
    checks::{Fixed, Pattern, Queue, Window, grid_slide, pixel, state},
    meter::Budget,
    pool::DecodeJob,
    produce::awaited_visits,
    read, whole,
};
use crate::core::{
    buf::PoolBuf,
    cache::{Claim, Claimed, Outcome},
    chunk::{Chunk, ChunkKey, ChunkKind, SlideId},
    error::{ChunkAt, CodecName, Error, ErrorKind, Limit, Result, refuses_reduce},
    geom::{Extent, Rect, Size},
    io::{Access, Blob, BoxFut, ToFetch, Version},
    limits::Limits,
    owner::{Core, CoreParts},
    pixel::{PixelFormat, SampleLayout},
    plan::{Need, PlanError, Tables},
    source::{
        BlobId, CacheClass, ChunkIndex, Codec, DecodeCx, DecodeReq, Decoders, DerivedKey,
        FrameInfo, FrameRule, Input, J2kColor, Layout, LevelSource, Loc, Missing, RawLayout,
        Synthesize,
    },
    task::{Spawn, block_on},
    test_rng::Rng,
    tuning::Tuning,
};

/// How long a test waits for a read that must end.
const DEADLINE: Duration = Duration::from_secs(20);

/// The pixels of a heavy chunk, for a [`Dec`] that finds the 4 x 4 chunks of [`slide`] light, and
/// two of them enough work to share.
const LIGHT: u64 = 17;

/// Runs each spawned future on a thread of its own, detached.
pub(super) struct Threads;

impl Spawn for Threads {
    fn spawn(&self, fut: BoxFut<'static, ()>) {
        thread::spawn(move || block_on(fut));
    }

    fn spawn_blocking(&self, fut: BoxFut<'static, ()>) {
        self.spawn(fut);
    }
}

/// A blob that never answers `try_get`, so every chunk is fetched with `get`. A fetch of a
/// gated offset waits until that offset is opened. Once its wait is over, a fetch panics while
/// `panics` is above zero, or every `chaos`-th fetch panics when `chaos` is set.
pub(super) struct Ctl {
    len: u64,
    gated: Mutex<HashSet<u64>>,
    wakers: Mutex<Vec<Waker>>,
    entered: AtomicUsize,
    pub(super) panics: AtomicUsize,
    chaos: AtomicUsize,
    pub(super) gets: AtomicUsize,
    /// What [`Blob::store_waits`] answers.
    pub(super) store_waits: AtomicU64,
    /// What it says of ranges on disk ([`Blob::to_fetch`]).
    pub(super) on_disk: AtomicU64,
    /// Run when a fetch that waits is dropped.
    given_up: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// A fetch that waits for the gates of its blob.
struct Waits<'a>(&'a Ctl);

impl Drop for Waits<'_> {
    fn drop(&mut self) {
        let given_up = self.0.given_up.lock().unwrap().take();
        if let Some(given_up) = given_up {
            given_up();
        }
    }
}

impl Ctl {
    pub(super) fn new(len: u64) -> Arc<Ctl> {
        Arc::new(Ctl {
            len,
            gated: Mutex::new(HashSet::new()),
            wakers: Mutex::new(Vec::new()),
            entered: AtomicUsize::new(0),
            panics: AtomicUsize::new(0),
            chaos: AtomicUsize::new(0),
            gets: AtomicUsize::new(0),
            store_waits: AtomicU64::new(0),
            on_disk: AtomicU64::new(0),
            given_up: Mutex::new(None),
        })
    }

    pub(super) fn gate(&self, at: u64) {
        self.gated.lock().unwrap().insert(at);
    }

    pub(super) fn open(&self, at: u64) {
        self.gated.lock().unwrap().remove(&at);
        for w in self.wakers.lock().unwrap().drain(..) {
            w.wake();
        }
    }

    pub(super) fn wait_entered(&self, n: usize) {
        until(
            || self.entered.load(Ordering::SeqCst) >= n,
            "no fetch started",
        );
    }
}

impl Blob for Ctl {
    fn store_waits(&self) -> u64 {
        self.store_waits.load(Ordering::Relaxed)
    }

    fn to_fetch(&self, _: &[Range<u64>]) -> ToFetch {
        ToFetch {
            bytes: 0,
            on_disk: self.on_disk.load(Ordering::Relaxed),
        }
    }

    fn len(&self) -> u64 {
        self.len
    }

    fn version(&self) -> Option<Version> {
        None
    }

    fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
        None
    }

    fn get<'a>(&'a self, ranges: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        if ranges.is_empty() {
            return Box::pin(async { Ok(Vec::new()) });
        }
        self.entered.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let waits = Waits(self);
            poll_fn(|cx| {
                let gated = self.gated.lock().unwrap();
                if ranges.iter().any(|r| gated.contains(&r.start)) {
                    self.wakers.lock().unwrap().push(cx.waker().clone());
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            })
            .await;
            std::mem::forget(waits);
            let n = self.gets.fetch_add(1, Ordering::SeqCst);
            let chaos = self.chaos.load(Ordering::SeqCst);
            let armed = self
                .panics
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |p| p.checked_sub(1))
                .is_ok();
            if armed || (chaos > 0 && n.is_multiple_of(chaos)) {
                panic!("a fetch panicked");
            }
            Ok(ranges
                .iter()
                .map(|r| Bytes::from(vec![7u8; (r.end - r.start) as usize]))
                .collect())
        })
    }
}

/// `Pattern`'s pixels, with chosen decodes that panic once, every `chaos`-th decode panicking
/// or failing (each one is slow then, so that others begin meanwhile), chunks stored but not there,
/// chunks whose decode blocks until released, and the order of decodes.
pub(super) struct Dec {
    pattern: Pattern,
    pub(super) panic_once: Mutex<BTreeSet<u64>>,
    pub(super) absent: Mutex<BTreeSet<u64>>,
    pub(super) order: Mutex<Vec<u64>>,
    block: BTreeSet<u64>,
    released: Mutex<BTreeSet<u64>>,
    cv: Condvar,
    chaos: AtomicUsize,
    n: AtomicUsize,
    heavy: u64,
}

impl Dec {
    pub(super) fn new() -> Arc<Dec> {
        Dec::with(BTreeSet::new(), u64::MAX)
    }

    /// Decodes of the chunks in `block` wait for [`Dec::release`]; chunks of `heavy` pixels
    /// or more are worth a pool hand-off.
    pub(super) fn with(block: BTreeSet<u64>, heavy: u64) -> Arc<Dec> {
        Arc::new(Dec {
            pattern: Pattern {
                calls: AtomicUsize::new(0),
            },
            panic_once: Mutex::new(BTreeSet::new()),
            absent: Mutex::new(BTreeSet::new()),
            order: Mutex::new(Vec::new()),
            block,
            released: Mutex::new(BTreeSet::new()),
            cv: Condvar::new(),
            chaos: AtomicUsize::new(0),
            n: AtomicUsize::new(0),
            heavy,
        })
    }

    pub(super) fn release(&self, index: u64) {
        self.released.lock().unwrap().insert(index);
        self.cv.notify_all();
    }

    pub(super) fn decoded(&self) -> Vec<u64> {
        self.order.lock().unwrap().clone()
    }
}

impl Decoders for Dec {
    fn probe(&self, c: &Codec, p: &[Bytes]) -> Result<FrameInfo> {
        self.pattern.probe(c, p)
    }

    fn decode(&self, c: &Codec, p: &[Bytes], req: &DecodeReq, cx: &DecodeCx<'_>) -> Result<Chunk> {
        let index = req.at.index;
        self.order.lock().unwrap().push(index);
        if self.block.contains(&index) {
            let mut released = self.released.lock().unwrap();
            while !released.contains(&index) {
                released = self.cv.wait(released).unwrap();
            }
        }
        if self.panic_once.lock().unwrap().remove(&index) {
            panic!("a decode panicked");
        }
        if self.absent.lock().unwrap().contains(&index) {
            return Ok(Chunk::Absent);
        }
        let chaos = self.chaos.load(Ordering::SeqCst);
        if chaos > 0 {
            thread::sleep(Duration::from_micros(50));
            match self.n.fetch_add(1, Ordering::SeqCst) % chaos {
                0 => panic!("a decode panicked"),
                1 => {
                    return Err(crate::core::error::corrupt(
                        crate::core::error::CorruptKind::Inconsistent,
                        "a decode failed",
                    ));
                }
                _ => {}
            }
        }
        self.pattern.decode(c, p, req, cx)
    }

    fn can_reduce(&self, c: &Codec, s: u8) -> bool {
        self.pattern.can_reduce(c, s)
    }

    fn heavy_pixels(&self, _: &Codec) -> u64 {
        self.heavy
    }

    fn name(&self, _: &Codec) -> CodecName {
        CodecName::Raw
    }
}

/// Level 1: one piece per 4 x 4 cell of level 0, made by a nested read of that cell. Its
/// compose panics once for the cells in `panic_once`; its `inputs` panics while
/// `inputs_panics` is above zero, after `inputs_gate` is opened.
pub(super) struct Nest {
    panic_once: Mutex<BTreeSet<u64>>,
    inputs_panics: AtomicUsize,
    inputs_gate: Mutex<bool>,
    inputs_cv: Condvar,
    inputs_entered: AtomicUsize,
    chaos: AtomicUsize,
    n: AtomicUsize,
    /// The cells whose key was asked, in order: by the plan of a read, then by its claims.
    keyed: Mutex<Vec<u64>>,
}

impl Nest {
    pub(super) fn new() -> Arc<Nest> {
        Arc::new(Nest {
            panic_once: Mutex::new(BTreeSet::new()),
            inputs_panics: AtomicUsize::new(0),
            inputs_gate: Mutex::new(true),
            inputs_cv: Condvar::new(),
            inputs_entered: AtomicUsize::new(0),
            chaos: AtomicUsize::new(0),
            n: AtomicUsize::new(0),
            keyed: Mutex::new(Vec::new()),
        })
    }

    fn cell(piece: Rect) -> u64 {
        u64::try_from(piece.x / 4).unwrap()
    }

    fn open_inputs(&self) {
        *self.inputs_gate.lock().unwrap() = true;
        self.inputs_cv.notify_all();
    }
}

impl Synthesize for Nest {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        let x1 = rect.x + i64::from(rect.w);
        let mut x = rect.x.div_euclid(4) * 4;
        while x < x1 {
            if x >= 0 && rect.y < 4 && rect.y + i64::from(rect.h) > 0 {
                out.push(Rect::new(x, 0, 4, 4));
            }
            x += 4;
        }
    }

    fn key(&self, piece: Rect) -> DerivedKey {
        let cell = Nest::cell(piece);
        self.keyed.lock().unwrap().push(cell);
        DerivedKey::Chunk(cell)
    }

    fn inputs(&self, piece: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        self.inputs_entered.fetch_add(1, Ordering::SeqCst);
        if self
            .inputs_panics
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
        {
            let mut open = self.inputs_gate.lock().unwrap();
            while !*open {
                open = self.inputs_cv.wait(open).unwrap();
            }
            panic!("inputs panicked");
        }
        Ok(vec![Input::Read {
            level: 0,
            rect: piece,
            alpha: false,
            reduce: 0,
            fallback: false,
        }])
    }

    fn compose(&self, piece: Rect, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        if self.panic_once.lock().unwrap().remove(&Nest::cell(piece)) {
            panic!("a compose panicked");
        }
        let chaos = self.chaos.load(Ordering::SeqCst);
        if chaos > 0 && self.n.fetch_add(1, Ordering::SeqCst).is_multiple_of(chaos) {
            panic!("a compose panicked");
        }
        let Some(Chunk::U8 { data, .. }) = got.first().map(Arc::as_ref) else {
            panic!("a nested read gives pixels");
        };
        Ok(Chunk::U8 {
            size: piece.size(),
            layout: SampleLayout::RGB8,
            data: cx.bufs.pixels_from(data),
        })
    }
}

/// A slide of `cols` x 1 chunks of 4 x 4 pixels over `blob`; with `nest`, a level 1 of the
/// same size made by it.
pub(super) fn slide(cols: u32, blob: Arc<Ctl>, nest: Option<Arc<Nest>>) -> Arc<SlideState> {
    let (mut desc, _) = grid_slide(cols, 1, 4);
    desc.blobs = vec![blob];
    if let Some(nest) = nest {
        desc.images[0].levels.push(LevelSource {
            extent: Extent {
                w: u64::from(cols) * 4,
                h: 4,
            },
            downsample: 1.0,
            tile_hint: Size { w: 4, h: 4 },
            layout: Layout::Derived(nest),
            codecs: smallvec::smallvec![Codec::Raw(RawLayout::Bgr { wide: false })],
            missing: Missing::Background,
            access: Access::Tiles,
            regions: None,
        });
    }
    state(desc)
}

pub(super) fn core(dec: Arc<dyn Decoders>, spawner: Arc<dyn Spawn>, threads: usize) -> Core {
    Core::new(CoreParts {
        limits: Limits::default(),
        chunk_cache: 32 << 20,
        metadata_cache: 1 << 20,
        derived_cache: 1 << 20,
        threads,
        decoders: dec,
        spawner,
        tuning: Tuning::default(),
    })
    .unwrap()
}

fn job(slide: &Arc<SlideState>, level: u16, rect: Rect) -> ReadJob<'_> {
    ReadJob {
        slide,
        image: 0,
        level,
        rect,
        reduce: 0,
        cache: true,
    }
}

fn pixels(index: u64) -> ChunkKey {
    ChunkKey {
        slide: SlideId(1),
        image: 0,
        level: 0,
        kind: ChunkKind::Pixels { reduce: 0 },
        index,
    }
}

fn piece(cell: u64) -> ChunkKey {
    ChunkKey {
        slide: SlideId(1),
        image: 0,
        level: 1,
        kind: ChunkKind::Derived { variant: 0 },
        index: cell,
    }
}

pub(super) type Answer = mpsc::Receiver<thread::Result<Result<Vec<u8>>>>;

/// Reads `rect` of `level` on a thread of its own; the answer, or the panic, comes on the
/// channel.
pub(super) fn read_on_thread(
    core: &Core,
    slide: &Arc<SlideState>,
    level: u16,
    rect: Rect,
    mode: Mode,
) -> Answer {
    let (tx, rx) = mpsc::channel();
    let (core, slide) = (core.clone(), Arc::clone(slide));
    thread::spawn(move || {
        let got = catch_unwind(AssertUnwindSafe(|| {
            let mut window = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
            block_on(read(&core, job(&slide, level, rect), &mut window, mode)).map(|()| window.buf)
        }));
        tx.send(got).ok();
    });
    rx
}

pub(super) fn until(done: impl Fn() -> bool, what: &str) {
    let end = Instant::now() + DEADLINE;
    while !done() {
        assert!(Instant::now() < end, "{what}");
        thread::sleep(Duration::from_millis(1));
    }
}

/// Waits until some read waits on the open claim of `key`.
fn wait_listener(core: &Core, class: CacheClass, key: &ChunkKey) {
    until(
        || core.cache(class).listeners(key) > 0,
        "nobody waits on the claim",
    );
}

pub(super) fn is_tile(buf: &[u8], index: u64) -> bool {
    (0..4u32).all(|y| {
        (0..4u32).all(|x| {
            let at = ((y * 4 + x) * 3) as usize;
            buf[at..at + 3] == pixel(index, x, y)
        })
    })
}

/// The read's result; a panic of the read is `None`.
pub(super) fn ended(rx: &Answer) -> Option<Result<Vec<u8>>> {
    rx.recv_timeout(DEADLINE)
        .expect("a read waited on a claim nobody resolved")
        .ok()
}

/// Fetches started once the owner holds its claims for good: a `Here` read whose first fetch
/// waits gives its claims up, and the producer that takes them again fetches a second time.
fn owner_fetches(mode: Mode) -> usize {
    if mode == Mode::Here { 2 } else { 1 }
}

pub(super) fn no_claims(core: &Core) {
    until(
        || {
            core.cache(CacheClass::Chunks).claimed() == 0
                && core.cache(CacheClass::Derived).claimed() == 0
        },
        "a claim stayed open",
    );
}

/// A decode that panics is caught where it ran and published as an error: the `Caller` read
/// waiting on the chunk learns of it, claims the chunk again and decodes it. The owner's read
/// fails. The owner decodes on its own thread (`Caller`) or on a pool thread (`Pool`).
#[test]
fn a_panicking_decode_fails_its_claim_for_every_waiter() {
    for owner_mode in [Mode::Caller, Mode::Pool, Mode::Lane, Mode::Here] {
        let blob = Ctl::new(16);
        blob.gate(0);
        let dec = Dec::new();
        dec.panic_once.lock().unwrap().insert(0);
        let core = core(dec.clone(), Arc::new(Threads), 2);
        let s = slide(1, Arc::clone(&blob), None);
        let owner = read_on_thread(&core, &s, 0, Rect::new(0, 0, 4, 4), owner_mode);
        blob.wait_entered(owner_fetches(owner_mode));
        let waiter = read_on_thread(&core, &s, 0, Rect::new(0, 0, 4, 4), Mode::Caller);
        wait_listener(&core, CacheClass::Chunks, &pixels(0));
        blob.open(0);
        let owned = ended(&owner).expect("the read caught the panic");
        assert!(owned.is_err(), "{owner_mode:?}: the panic failed the read");
        let got = ended(&waiter)
            .expect("no panic")
            .expect("the waiter decoded it");
        assert!(is_tile(&got, 0), "{owner_mode:?}");
        assert_eq!(dec.decoded(), vec![0, 0], "{owner_mode:?}");
        no_claims(&core);
    }
}

/// A panic that unwinds a read while it holds claims (here, in its fetch) drops them on the
/// way: the `Caller` read waiting on one of them takes it over. The owner reads on its own
/// thread (`Caller`), which the panic unwinds, or through a producer task (`Pool`), which gives
/// the read the panic as an error.
#[test]
fn a_read_unwound_by_a_panic_abandons_its_claims() {
    for owner_mode in [Mode::Caller, Mode::Pool, Mode::Lane, Mode::Here] {
        let blob = Ctl::new(16);
        blob.gate(0);
        blob.panics.store(1, Ordering::SeqCst);
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let s = slide(2, Arc::clone(&blob), None);
        // the owner claims chunks 0 and 1 and fetches both in one batch, held at the gate
        let owner = read_on_thread(&core, &s, 0, Rect::new(0, 0, 8, 4), owner_mode);
        blob.wait_entered(owner_fetches(owner_mode));
        let waiter = read_on_thread(&core, &s, 0, Rect::new(4, 0, 4, 4), Mode::Caller);
        wait_listener(&core, CacheClass::Chunks, &pixels(1));
        // the owner's fetch resumes and panics
        blob.open(0);
        match (owner_mode, ended(&owner)) {
            // a `Lane` read runs where it is polled, here the owner's thread, as a `Caller` read
            (Mode::Caller | Mode::Lane, None) => {}
            // a producer's panic is the read's error; a `Here` read whose fetch waits has one
            (Mode::Pool | Mode::Here, Some(Err(e))) => {
                assert_eq!(e.kind(), ErrorKind::Internal, "{owner_mode:?}: {e}");
            }
            (mode, other) => panic!("{mode:?}: the owner ended with {other:?}"),
        }
        let got = ended(&waiter)
            .expect("no panic")
            .expect("the waiter took over");
        assert!(is_tile(&got, 1), "{owner_mode:?}");
        no_claims(&core);
    }
}

/// A panic in a compose job is published as the piece's error; the waiter composes it again.
/// A panic in `Synthesize::inputs` unwinds the owner while it holds the piece's claim; the
/// waiter takes the piece over.
#[test]
fn a_panicking_synthesis_resolves_the_piece_claim() {
    for in_inputs in [false, true] {
        let blob = Ctl::new(16);
        let nest = Nest::new();
        if in_inputs {
            *nest.inputs_gate.lock().unwrap() = false;
            nest.inputs_panics.store(1, Ordering::SeqCst);
        } else {
            blob.gate(0);
            nest.panic_once.lock().unwrap().insert(0);
        }
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let s = slide(1, Arc::clone(&blob), Some(Arc::clone(&nest)));
        let owner = read_on_thread(&core, &s, 1, Rect::new(0, 0, 4, 4), Mode::Caller);
        if in_inputs {
            until(
                || nest.inputs_entered.load(Ordering::SeqCst) > 0,
                "inputs not asked",
            );
        } else {
            blob.wait_entered(1);
        }
        let waiter = read_on_thread(&core, &s, 1, Rect::new(0, 0, 4, 4), Mode::Caller);
        wait_listener(&core, CacheClass::Chunks, &piece(0));
        if in_inputs {
            nest.open_inputs();
            assert!(ended(&owner).is_none(), "the owner was unwound");
        } else {
            blob.open(0);
            assert!(
                ended(&owner).is_some_and(|r| r.is_err()),
                "the compose's panic failed the owner's read"
            );
        }
        let got = ended(&waiter)
            .expect("no panic")
            .expect("the waiter made it");
        assert!(is_tile(&got, 0), "inputs {in_inputs}");
        no_claims(&core);
    }
}

/// A `Pool` read dropped half way, its producer dropped with it mid-fetch (a runtime that
/// shuts down drops its tasks): every claim the producer held is abandoned, and the `Caller`
/// read waiting on one takes it over.
#[test]
fn a_pool_read_dropped_half_way_resolves_its_claims() {
    let blob = Ctl::new(16);
    blob.gate(0);
    let queue = Queue::new();
    let core = core(Dec::new(), queue.clone(), 2);
    let s = slide(2, Arc::clone(&blob), None);
    let mut window = Window::new(PixelFormat::Rgb8, 8, 4);
    let mut cx = Context::from_waker(Waker::noop());
    {
        let mut reading = pin!(read(
            &core,
            job(&s, 0, Rect::new(0, 0, 8, 4)),
            &mut window,
            Mode::Pool
        ));
        assert!(reading.as_mut().poll(&mut cx).is_pending());
        let mut producer = queue.take();
        assert!(
            producer.as_mut().poll(&mut cx).is_pending(),
            "held at the gate"
        );
        assert_eq!(core.cache(CacheClass::Chunks).claimed(), 2);
        let waiter = read_on_thread(&core, &s, 0, Rect::new(4, 0, 4, 4), Mode::Caller);
        wait_listener(&core, CacheClass::Chunks, &pixels(1));
        drop(producer);
        let got = ended(&waiter)
            .expect("no panic")
            .expect("the waiter took over");
        assert!(is_tile(&got, 1));
        // the read learns that its producer is gone
        match reading.as_mut().poll(&mut cx) {
            Poll::Ready(Err(_)) => {}
            other => panic!("the read without a producer: {other:?}"),
        }
    }
    blob.open(0);
    no_claims(&core);
}

/// A producer whose read was dropped keeps only the chunks someone still waits on: it ends,
/// and leaves no claim open, whether a `Caller` read waits on one of its chunks or nobody does.
#[test]
fn a_producer_whose_waiters_left_resolves_its_claims() {
    for with_waiter in [false, true] {
        let blob = Ctl::new(16);
        blob.gate(0);
        let queue = Queue::new();
        let core = core(Dec::new(), queue.clone(), 2);
        let s = slide(2, Arc::clone(&blob), None);
        let mut window = Window::new(PixelFormat::Rgb8, 8, 4);
        let mut cx = Context::from_waker(Waker::noop());
        let mut producer = {
            let mut reading = pin!(read(
                &core,
                job(&s, 0, Rect::new(0, 0, 8, 4)),
                &mut window,
                Mode::Pool
            ));
            assert!(reading.as_mut().poll(&mut cx).is_pending());
            let mut producer = queue.take();
            assert!(producer.as_mut().poll(&mut cx).is_pending());
            producer
            // the read and its waiters are dropped here
        };
        let waiter =
            with_waiter.then(|| read_on_thread(&core, &s, 0, Rect::new(4, 0, 4, 4), Mode::Caller));
        if with_waiter {
            wait_listener(&core, CacheClass::Chunks, &pixels(1));
        }
        blob.open(0);
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            block_on(producer.as_mut());
            tx.send(()).ok();
        });
        rx.recv_timeout(DEADLINE).expect("the producer ended");
        if let Some(waiter) = waiter {
            let got = ended(&waiter)
                .expect("no panic")
                .expect("the waiter's chunk");
            assert!(is_tile(&got, 1));
        }
        no_claims(&core);
    }
}

/// A nested read inside a `Pool` read: the piece of level 1 and the chunk of level 0 its nested
/// read claimed are both abandoned when the producer is dropped mid-fetch. The `Caller` reads
/// waiting on each take them over.
#[test]
fn a_nested_read_of_a_dropped_pool_read_resolves_its_claims() {
    let blob = Ctl::new(16);
    blob.gate(0);
    let queue = Queue::new();
    let core = core(Dec::new(), queue.clone(), 2);
    let s = slide(1, Arc::clone(&blob), Some(Nest::new()));
    let mut window = Window::new(PixelFormat::Rgb8, 4, 4);
    let mut cx = Context::from_waker(Waker::noop());
    let mut reading = Box::pin(read(
        &core,
        job(&s, 1, Rect::new(0, 0, 4, 4)),
        &mut window,
        Mode::Pool,
    ));
    assert!(reading.as_mut().poll(&mut cx).is_pending());
    let mut producer = queue.take();
    assert!(producer.as_mut().poll(&mut cx).is_pending());
    assert_eq!(
        core.cache(CacheClass::Chunks).claimed(),
        2,
        "piece and chunk"
    );
    let on_piece = read_on_thread(&core, &s, 1, Rect::new(0, 0, 4, 4), Mode::Caller);
    let on_chunk = read_on_thread(&core, &s, 0, Rect::new(0, 0, 4, 4), Mode::Caller);
    wait_listener(&core, CacheClass::Chunks, &piece(0));
    wait_listener(&core, CacheClass::Chunks, &pixels(0));
    drop(producer);
    drop(reading);
    blob.open(0);
    for rx in [on_piece, on_chunk] {
        let got = ended(&rx).expect("no panic").expect("the waiter took over");
        assert!(is_tile(&got, 0));
    }
    no_claims(&core);
}

/// Stress: reads of both modes and both levels on several threads while fetches and decodes
/// panic or fail and `Pool` reads are dropped after one poll. Every read ends (with pixels or
/// an error), no claim stays open, and once the faults stop every read is right. With more
/// readers than threads, whose decodes queue; and with idle threads, which help the readers with
/// their light chunks (16 pixels each, under the 17 of a heavy one).
#[rstest::rstest]
#[case::more_readers_than_threads(2, u64::MAX)]
#[case::threads_that_help(32, LIGHT)]
fn claims_resolve_under_panics_failures_and_drops(#[case] pool_threads: usize, #[case] heavy: u64) {
    let blob = Ctl::new(64);
    let dec = Dec::with(BTreeSet::new(), heavy);
    let nest = Nest::new();
    blob.chaos.store(9, Ordering::SeqCst);
    dec.chaos.store(7, Ordering::SeqCst);
    nest.chaos.store(5, Ordering::SeqCst);
    let core = core(dec.clone(), Arc::new(Threads), pool_threads);
    let s = slide(4, Arc::clone(&blob), Some(Arc::clone(&nest)));
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let threads = 6;
    let rounds = 170;
    for t in 0..threads {
        let (core, s, tx, stop) = (core.clone(), Arc::clone(&s), tx.clone(), Arc::clone(&stop));
        thread::spawn(move || {
            let mut rng = Rng::new(17 + t);
            for _ in 0..rounds {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let level = u16::try_from(rng.below(2)).unwrap();
                let x = rng.range_i64(-2, 15);
                let w = 1 + u32::try_from(rng.below(12)).unwrap();
                let rect = Rect::new(x, rng.range_i64(-1, 1), w, 4);
                let mode = match rng.below(4) {
                    0 => Mode::Caller,
                    1 => Mode::Pool,
                    2 => Mode::Here,
                    _ => Mode::Lane,
                };
                let mut window = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
                let drop_early = mode != Mode::Caller && rng.below(4) == 0;
                let _ = catch_unwind(AssertUnwindSafe(|| {
                    let mut reading = pin!(read(&core, job(&s, level, rect), &mut window, mode));
                    if drop_early {
                        let mut cx = Context::from_waker(Waker::noop());
                        let _ = reading.as_mut().poll(&mut cx);
                    } else {
                        let _ = block_on(reading);
                    }
                }));
                if rng.below(16) == 0 {
                    core.cache(CacheClass::Chunks).clear();
                }
            }
            tx.send(()).ok();
        });
    }
    drop(tx);
    for _ in 0..threads {
        if rx.recv_timeout(Duration::from_secs(120)).is_err() {
            stop.store(true, Ordering::SeqCst);
            panic!("a read waited on a claim nobody resolved");
        }
    }
    blob.chaos.store(0, Ordering::SeqCst);
    dec.chaos.store(0, Ordering::SeqCst);
    nest.chaos.store(0, Ordering::SeqCst);
    no_claims(&core);
    core.cache(CacheClass::Chunks).clear();
    for level in [0, 1] {
        for mode in [Mode::Caller, Mode::Pool, Mode::Lane, Mode::Here] {
            let got = ended(&read_on_thread(
                &core,
                &s,
                level,
                Rect::new(0, 0, 16, 4),
                mode,
            ))
            .expect("no panic")
            .expect("no fault left");
            for i in 0..4u64 {
                let tile: Vec<u8> = (0..4)
                    .flat_map(|y| {
                        let at = (y * 16 + i as usize * 4) * 3;
                        got[at..at + 12].to_vec()
                    })
                    .collect();
                assert!(is_tile(&tile, i), "level {level} chunk {i} {mode:?}");
            }
        }
    }
    no_claims(&core);
}

/// A lone read of light chunks decodes them on several threads: the decodes of two of its chunks
/// are under way at once, neither ending before the other has begun.
#[rstest::rstest]
fn a_lone_read_decodes_light_chunks_at_once(#[values(Mode::Caller, Mode::Lane)] mode: Mode) {
    let dec = Dec::with(BTreeSet::from([0, 1]), LIGHT);
    let core = core(dec.clone(), Arc::new(Threads), 4);
    let s = slide(4, Ctl::new(64), None);
    let rx = read_on_thread(&core, &s, 0, Rect::new(0, 0, 16, 4), mode);
    until(
        || [0, 1].iter().all(|i| dec.decoded().contains(i)),
        "one thread decodes the chunks one after the other",
    );
    dec.release(0);
    dec.release(1);
    let got = ended(&rx).expect("no panic").expect("the read");
    for i in 0..4u64 {
        let tile: Vec<u8> = (0..4)
            .flat_map(|y| {
                let at = (y * 16 + i as usize * 4) * 3;
                got[at..at + 12].to_vec()
            })
            .collect();
        assert!(is_tile(&tile, i), "chunk {i}");
    }
    no_claims(&core);
}

/// One decode job for chunk `index` of a 4 x 4 grid.
pub(super) fn decode_job(index: u64) -> DecodeJob {
    DecodeJob::Stored {
        codec: Codec::Raw(RawLayout::Bgr { wide: false }),
        parts: vec![Bytes::from_static(&[7])],
        req: DecodeReq {
            region: None,
            reduce: 0,
            expect: Size { w: 4, h: 4 },
            at: ChunkAt {
                image: 0,
                level: 0,
                index,
            },
        },
        limits: None,
    }
}

/// Oldest read first, end to end. Read A starts, then read B; B's decodes are queued
/// before A's (A's fetch waits at a gate), while the pool's one thread is busy. Once it is free
/// it runs A's decode first: A's jobs carry A's read number. A read that queued its jobs
/// without its number (`submit_for(job, None)`) would see them run after B's. A reads as a
/// `Pool` producer, and as a `Caller` and a `Lane` read whose decodes queue on the pool because
/// more reads run than the pool has threads (a `Here` read queues none).
#[test]
fn the_oldest_reads_decodes_run_first() {
    for a_mode in [Mode::Pool, Mode::Caller, Mode::Lane] {
        let blob = Ctl::new(64);
        blob.gate(0);
        let dec = Dec::with(BTreeSet::from([99]), u64::MAX);
        let core = core(dec.clone(), Arc::new(Threads), 1);
        let s = slide(5, Arc::clone(&blob), None);
        // the pool's one thread is busy until the test releases it
        let blocker = core.pool().submit(decode_job(99));
        until(
            || dec.decoded() == vec![99u64],
            "the pool thread took the blocker",
        );
        let a = read_on_thread(&core, &s, 0, Rect::new(0, 0, 4, 4), a_mode);
        blob.wait_entered(1);
        let b = read_on_thread(&core, &s, 0, Rect::new(4, 0, 16, 4), Mode::Pool);
        until(|| core.pool().queued() == 4, "B queued its four decodes");
        blob.open(0);
        until(|| core.pool().queued() == 5, "A queued its decode");
        dec.release(99);
        block_on(blocker).unwrap();
        for rx in [a, b] {
            ended(&rx).expect("no panic").expect("the read");
        }
        assert_eq!(
            dec.decoded(),
            vec![99, 0, 1, 2, 3, 4],
            "{a_mode:?}: A started first, its decode runs first"
        );
    }
}

/// An associated image is a read in progress as any other: its decodes run before those of the
/// reads that started after it, which queued theirs first.
#[test]
fn an_associated_image_decodes_before_the_reads_after_it() {
    for mode in [Mode::Pool, Mode::Caller, Mode::Lane] {
        let blob = Ctl::new(64);
        blob.gate(0);
        let dec = Dec::with(BTreeSet::from([99]), u64::MAX);
        let core = core(dec.clone(), Arc::new(Threads), 1);
        // the pool's one thread is busy until the test releases it
        let blocker = core.pool().submit(decode_job(99));
        until(
            || dec.decoded() == vec![99u64],
            "the pool thread took the blocker",
        );
        let (tx, rx) = mpsc::channel();
        let reader = (core.clone(), slide(1, Arc::clone(&blob), None));
        thread::spawn(move || {
            let (core, slide) = reader;
            let image = &slide.desc.images[0].levels[0];
            tx.send(block_on(whole(&core, &slide, image, mode)).map(drop))
                .ok();
        });
        blob.wait_entered(1);
        let s = slide(5, Arc::clone(&blob), None);
        let after = read_on_thread(&core, &s, 0, Rect::new(4, 0, 16, 4), Mode::Pool);
        until(|| core.pool().queued() == 4, "the read queued its decodes");
        blob.open(0);
        until(|| core.pool().queued() == 5, "the image queued its decode");
        dec.release(99);
        block_on(blocker).unwrap();
        ended(&after).expect("no panic").expect("the read");
        rx.recv_timeout(DEADLINE).expect("it ends").expect("image");
        assert_eq!(dec.decoded(), vec![99, 0, 1, 2, 3, 4], "{mode:?}");
    }
}

/// Mutation W05: a `Caller` read that waits on another read's claim takes the chunk that read
/// publishes: it does not claim the chunk and decode it again. With a cache of 0 bytes nothing
/// is kept, so the outcome the waiter learns is the only way it gets the chunk.
#[test]
fn a_caller_waiter_takes_the_published_chunk() {
    let blob = Ctl::new(16);
    let slide = slide(2, Arc::clone(&blob), None);
    let dec = Dec::with(BTreeSet::from([0]), u64::MAX);
    let core = Core::new(CoreParts {
        limits: Limits::default(),
        chunk_cache: 0,
        metadata_cache: 1 << 20,
        derived_cache: 1 << 20,
        threads: 2,
        decoders: Arc::clone(&dec) as Arc<dyn Decoders>,
        spawner: Arc::new(Threads),
        tuning: Tuning::default(),
    })
    .unwrap();
    let rect = Rect::new(0, 0, 4, 4);
    let owner = read_on_thread(&core, &slide, 0, rect, Mode::Caller);
    until(|| dec.decoded() == [0], "the owner's decode did not start");
    let waiter = read_on_thread(&core, &slide, 0, rect, Mode::Caller);
    wait_listener(&core, CacheClass::Chunks, &pixels(0));
    dec.release(0);
    for rx in [&owner, &waiter] {
        let got = ended(rx).expect("no panic").expect("the read");
        assert!(is_tile(&got, 0));
    }
    assert_eq!(dec.decoded(), [0], "decoded once");
    no_claims(&core);
}

/// Two stored inputs of one derived piece, chunks 0 and 1 of level 0.
struct Pair;

impl Synthesize for Pair {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        if !rect.is_empty() {
            out.push(Rect::new(0, 0, 4, 4));
        }
    }

    fn key(&self, _: Rect) -> DerivedKey {
        DerivedKey::Chunk(0)
    }

    fn inputs(&self, _: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        Ok((0..2u64)
            .map(|i| Input::Stored {
                level: 0,
                kind: ChunkKind::Pixels { reduce: 0 },
                index: i,
                loc: Loc {
                    blob: BlobId(0),
                    ranges: smallvec::smallvec![i * 4..i * 4 + 4],
                    codec: 0,
                    size: Size { w: 4, h: 4 },
                },
            })
            .collect())
    }

    fn compose(&self, piece: Rect, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        let Some(Chunk::U8 { data, .. }) = got.first().map(Arc::as_ref) else {
            panic!("pixels");
        };
        Ok(Chunk::U8 {
            size: piece.size(),
            layout: SampleLayout::RGB8,
            data: cx.bufs.pixels_from(data),
        })
    }
}

/// Mutation W10 (the failure state at the inputs): when one stored input of a piece fails its
/// decode, the inputs decoded with it are still published before the read fails: kept for the next
/// read and told to their waiters, not abandoned.
#[test]
fn a_failed_input_does_not_drop_the_inputs_decoded_with_it() {
    for mode in [Mode::Caller, Mode::Pool, Mode::Lane, Mode::Here] {
        let blob = Ctl::new(16);
        let (mut desc, _) = grid_slide(2, 1, 4);
        desc.blobs = vec![blob];
        desc.images[0].levels.push(LevelSource {
            extent: Extent { w: 8, h: 4 },
            downsample: 1.0,
            tile_hint: Size { w: 4, h: 4 },
            layout: Layout::Derived(Arc::new(Pair)),
            codecs: smallvec::smallvec![Codec::Raw(RawLayout::Bgr { wide: false })],
            missing: Missing::Background,
            access: Access::Tiles,
            regions: None,
        });
        let slide = state(desc);
        let dec = Dec::new();
        dec.panic_once.lock().unwrap().insert(0);
        let core = core(Arc::clone(&dec) as Arc<dyn Decoders>, Arc::new(Threads), 2);
        let got = ended(&read_on_thread(
            &core,
            &slide,
            1,
            Rect::new(0, 0, 4, 4),
            mode,
        ));
        assert!(matches!(got, Some(Err(_))), "{mode:?}: the read fails");
        assert!(
            core.cache(CacheClass::Chunks).get(&pixels(1)).is_some(),
            "{mode:?}: input 1 was decoded and is kept"
        );
        no_claims(&core);
    }
}

/// A location of no bytes: what an iSyntax tile without the codeblocks of a band gives. Its
/// decoder makes the chunk from nothing.
fn no_bytes() -> Loc {
    Loc {
        blob: BlobId(0),
        ranges: smallvec::SmallVec::new(),
        codec: 0,
        size: Size { w: 4, h: 4 },
    }
}

/// Two pieces, cells 0 and 1 of level 1, each made from the same stored input: chunk 0 of
/// level 0, whose location holds no bytes.
struct SharedBare;

impl Synthesize for SharedBare {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        for cell in 0..2 {
            let piece = Rect::new(cell * 4, 0, 4, 4);
            if rect.intersect(&piece).is_some_and(|r| !r.is_empty()) {
                out.push(piece);
            }
        }
    }

    fn key(&self, piece: Rect) -> DerivedKey {
        DerivedKey::Chunk(u64::try_from(piece.x / 4).unwrap())
    }

    fn inputs(&self, _: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        Ok(vec![Input::Stored {
            level: 0,
            kind: ChunkKind::Pixels { reduce: 0 },
            index: 0,
            loc: no_bytes(),
        }])
    }

    fn compose(&self, piece: Rect, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        let Some(Chunk::U8 { data, .. }) = got.first().map(Arc::as_ref) else {
            panic!("pixels");
        };
        Ok(Chunk::U8 {
            size: piece.size(),
            layout: SampleLayout::RGB8,
            data: cx.bufs.pixels_from(data),
        })
    }
}

/// An iSyntax hang (claims resolve): two pieces of one read share a stored
/// input whose location holds no bytes. The first piece claims it, the second waits on that
/// claim. The input must still be fetched (nothing) and decoded, so its claim is published;
/// left unfetched, the read waited on its own claim forever.
#[test]
fn an_input_of_no_bytes_shared_by_two_pieces_is_decoded_once() {
    for mode in [Mode::Caller, Mode::Pool, Mode::Lane, Mode::Here] {
        let (mut desc, _) = grid_slide(2, 1, 4);
        desc.images[0].levels.push(LevelSource {
            extent: Extent { w: 8, h: 4 },
            downsample: 1.0,
            tile_hint: Size { w: 4, h: 4 },
            layout: Layout::Derived(Arc::new(SharedBare)),
            codecs: smallvec::smallvec![Codec::Raw(RawLayout::Bgr { wide: false })],
            missing: Missing::Background,
            access: Access::Tiles,
            regions: None,
        });
        let slide = state(desc);
        let dec = Dec::new();
        let core = core(Arc::clone(&dec) as Arc<dyn Decoders>, Arc::new(Threads), 2);
        let got = ended(&read_on_thread(
            &core,
            &slide,
            1,
            Rect::new(0, 0, 8, 4),
            mode,
        ))
        .expect("no panic")
        .expect("the read");
        for cell in 0..2 {
            let row = |y: usize| &got[y * 24 + cell * 12..y * 24 + cell * 12 + 12];
            let one: Vec<u8> = (0..4).flat_map(|y| row(y).to_vec()).collect();
            assert!(is_tile(&one, 0), "{mode:?}: piece {cell} is input 0");
        }
        assert_eq!(dec.decoded(), [0], "{mode:?}: the input is decoded once");
        no_claims(&core);
    }
}

/// Four tiles of 4 x 4 pixels, whose streams may each declare 32 pixels, under a level of two
/// pieces of 4 x 4 made by `synth`.
fn over_tiles(synth: Arc<dyn Synthesize>) -> Arc<SlideState> {
    over_tiles_of(None, synth)
}

/// [`over_tiles`], the tiles in `blob` when there is one.
fn over_tiles_of(blob: Option<Arc<Ctl>>, synth: Arc<dyn Synthesize>) -> Arc<SlideState> {
    let (mut desc, _) = grid_slide(4, 1, 4);
    if let Some(blob) = blob {
        desc.blobs = vec![blob];
    }
    desc.images[0].levels[0].codecs = smallvec::smallvec![Codec::J2k {
        color: J2kColor::Rgb,
        frame: FrameRule::Within(Size { w: 4, h: 8 }),
    }];
    desc.images[0].levels.push(LevelSource {
        extent: Extent { w: 8, h: 4 },
        downsample: 1.0,
        tile_hint: Size { w: 4, h: 4 },
        layout: Layout::Derived(synth),
        codecs: smallvec::smallvec![Codec::Raw(RawLayout::Bgr { wide: false })],
        missing: Missing::Background,
        access: Access::Tiles,
        regions: None,
    });
    state(desc)
}

/// The two pieces of [`SharedBare`], each a copy of the first of the inputs listed for its cell.
struct Listed(fn(i64) -> Vec<Input>);

impl Synthesize for Listed {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        SharedBare.pieces(rect, out);
    }

    fn key(&self, piece: Rect) -> DerivedKey {
        SharedBare.key(piece)
    }

    fn inputs(&self, piece: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        Ok((self.0)(piece.x / 4))
    }

    fn compose(&self, piece: Rect, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        SharedBare.compose(piece, got, cx)
    }
}

/// The pieces of a level, each a copy of the tile of level 0 that `tile` names for its cell. The
/// first is listed once byte 8 of the file is read.
struct Late {
    tile: fn(u64) -> u64,
}

impl Synthesize for Late {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        SharedBare.pieces(rect, out);
    }

    fn key(&self, piece: Rect) -> DerivedKey {
        SharedBare.key(piece)
    }

    fn inputs(
        &self,
        piece: Rect,
        tables: &Tables<'_>,
    ) -> std::result::Result<Vec<Input>, PlanError> {
        let cell = u64::try_from(piece.x / 4).unwrap();
        if cell == 0 {
            tables.bytes(BlobId(0), 8..9)?;
        }
        let index = (self.tile)(cell);
        let mut loc = no_bytes();
        loc.ranges.push(index..index + 1);
        Ok(vec![Input::Stored {
            level: 0,
            kind: ChunkKind::Pixels { reduce: 0 },
            index,
            loc,
        }])
    }

    fn compose(&self, piece: Rect, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk> {
        SharedBare.compose(piece, got, cx)
    }
}

/// A detached read, and its producer.
type Begun<'a> = (BoxFut<'a, Result<Option<Vec<u8>>>>, BoxFut<'static, ()>);

/// A detached read of `rect` of `level`, and its producer, polled once.
fn begun<'a>(
    core: &'a Core,
    queue: &Queue,
    slide: &'a Arc<SlideState>,
    level: u16,
    rect: Rect,
) -> Begun<'a> {
    let mut cx = Context::from_waker(Waker::noop());
    let job = job(slide, level, rect);
    let mut reading: BoxFut<'a, _> = Box::pin(read::read_within(
        core,
        job,
        PixelFormat::Rgb8,
        Mode::Pool,
        holding(u64::MAX),
    ));
    assert!(reading.as_mut().poll(&mut cx).is_pending());
    let mut producer = queue.take();
    assert!(producer.as_mut().poll(&mut cx).is_pending());
    (reading, producer)
}

/// The first read makes a piece from a tile that the second one makes, and the second waits for that
/// piece. Dropped together while the tile does not come, both end: neither waits for the other.
#[test]
fn two_dropped_reads_do_not_wait_for_each_other() {
    let blob = Ctl::new(16);
    blob.gate(0);
    blob.gate(8);
    let slide = over_tiles_of(Some(Arc::clone(&blob)), Arc::new(Late { tile: |_| 0 }));
    let queue = Queue::new();
    let core = core(Dec::new(), queue.clone(), 2);
    let (one, mut first) = begun(&core, &queue, &slide, 1, Rect::new(0, 0, 4, 4));
    let (two, mut second) = begun(&core, &queue, &slide, 1, Rect::new(0, 0, 8, 4));
    // the first piece can be listed now
    blob.open(8);
    let mut cx = Context::from_waker(Waker::noop());
    assert!(first.as_mut().poll(&mut cx).is_pending());
    let chunks = core.cache(CacheClass::Chunks);
    assert_eq!(
        (chunks.listeners(&piece(0)), chunks.listeners(&pixels(0))),
        (1, 1),
        "each waits for the other"
    );
    drop((one, two));
    let mut ended = [false; 2];
    for _ in 0..4 {
        for (end, producer) in ended.iter_mut().zip([&mut first, &mut second]) {
            *end = *end || producer.as_mut().poll(&mut cx).is_ready();
        }
    }
    assert_eq!(ended, [true; 2]);
    no_claims(&core);
}

/// A dropped read does not wait for the bytes of a read nested in it.
#[test]
fn a_dropped_read_ends_while_its_nested_read_waits() {
    let blob = Ctl::new(16);
    blob.gate(0);
    let slide = slide(1, blob, Some(Nest::new()));
    let queue = Queue::new();
    let core = core(Dec::new(), queue.clone(), 2);
    let (reading, mut producer) = begun(&core, &queue, &slide, 1, Rect::new(0, 0, 4, 4));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(producer.as_mut().poll(&mut cx).is_pending());
    drop(reading);
    assert!(producer.as_mut().poll(&mut cx).is_ready());
    no_claims(&core);
}

/// A read that comes for the piece of a dropped read, as this one gives it up, is told to make the
/// piece itself, not that it failed.
#[test]
fn a_piece_given_up_with_its_nested_read_did_not_fail() {
    let blob = Ctl::new(16);
    blob.gate(0);
    let slide = over_tiles_of(
        Some(Arc::clone(&blob)),
        Arc::new(Listed(|x| vec![window(x)])),
    );
    let queue = Queue::new();
    let core = core(Dec::new(), queue.clone(), 2);
    let (reading, mut producer) = begun(&core, &queue, &slide, 1, Rect::new(0, 0, 4, 4));
    let (told, waiter) = mpsc::channel();
    let comes = core.clone();
    *blob.given_up.lock().unwrap() = Some(Box::new(move || {
        let claimed = comes.cache(CacheClass::Chunks).claim(piece(0));
        told.send(claimed).unwrap();
    }));
    drop(reading);
    let mut cx = Context::from_waker(Waker::noop());
    assert!(producer.as_mut().poll(&mut cx).is_ready());
    let Ok(Claimed::Theirs(waiter)) = waiter.try_recv() else {
        panic!("the dropped read had the piece");
    };
    assert!(matches!(block_on(waiter), Outcome::Abandoned));
    no_claims(&core);
}

/// A dropped read goes on for the piece another read waits for. It does not hold the read that makes
/// the tile of its other piece, which nobody needs.
#[test]
fn a_dropped_read_waits_for_what_is_still_needed_alone() {
    let blob = Ctl::new(16);
    blob.gate(1);
    let slide = over_tiles_of(
        Some(Arc::clone(&blob)),
        Arc::new(Late { tile: |cell| cell }),
    );
    let queue = Queue::new();
    let core = core(Dec::new(), queue.clone(), 2);
    let tile_0 = claim_of(&core, pixels(0));
    let (other, mut makes_tile_1) = begun(&core, &queue, &slide, 0, Rect::new(4, 0, 4, 4));
    let (both, mut makes_pieces) = begun(&core, &queue, &slide, 1, Rect::new(0, 0, 8, 4));
    let needed = read_on_thread(&core, &slide, 1, Rect::new(0, 0, 4, 4), Mode::Caller);
    wait_listener(&core, CacheClass::Chunks, &piece(0));
    drop((both, other));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(makes_pieces.as_mut().poll(&mut cx).is_pending());
    assert!(makes_tile_1.as_mut().poll(&mut cx).is_ready());
    tile_0.publish(Ok(tile(0))).expect("a chunk of its size");
    let end = Instant::now() + DEADLINE;
    while makes_pieces.as_mut().poll(&mut cx).is_pending() {
        assert!(Instant::now() < end, "the piece is not made");
        thread::sleep(Duration::from_millis(1));
    }
    let got = ended(&needed).expect("no panic").expect("the read");
    assert!(is_tile(&got, 0));
    no_claims(&core);
}

/// Tile `index` of level 0, as the input of a piece.
fn stored(index: i64) -> Input {
    Input::Stored {
        level: 0,
        kind: ChunkKind::Pixels { reduce: 0 },
        index: u64::try_from(index).unwrap(),
        loc: no_bytes(),
    }
}

/// The window of tile `index` of level 0, read for a piece.
fn window(index: i64) -> Input {
    Input::Read {
        level: 0,
        rect: Rect::new(index * 4, 0, 4, 4),
        alpha: false,
        reduce: 0,
        fallback: false,
    }
}

/// What a read holds for a stored chunk does not depend on who decodes it. Whichever chunks another
/// read is making, and whether that read makes them or gives them up, the read is served when it
/// may hold what it holds alone, and refused when it may hold one pixel less.
#[test]
fn a_read_holds_the_chunks_another_read_makes() {
    // the level, the chunks another read makes, and the pixels the read holds: four tiles whose
    // streams may each declare 32 pixels, or two pieces of 16 pixels and the one tile that both
    // are made from
    for (level, shared, holds) in [
        (0, 0..0, 128),
        (0, 0..2, 128),
        (0, 0..4, 128),
        (1, 0..0, 64),
        (1, 0..1, 64),
    ] {
        // a `Here` read claims its chunks twice, and finds in the cache those made in between
        for mode in [Mode::Caller, Mode::Pool, Mode::Lane] {
            for (made, held) in [
                (true, holds),
                (true, holds - 1),
                (false, holds),
                (false, holds - 1),
            ] {
                let case = format!("level {level}, {shared:?} {made}, {mode:?}, {held}");
                let got = read_beside(level, shared.clone(), made, mode, held);
                if held == holds {
                    assert!(got.is_ok(), "{case}: {got:?}");
                    continue;
                }
                let e = got.expect_err(&case);
                assert!(
                    matches!(
                        e,
                        Error::LimitExceeded {
                            limit: Limit::DecodePixels,
                            ..
                        }
                    ),
                    "{case}: {e:?}"
                );
            }
        }
    }
}

/// A read of a whole level that may hold `held` pixels, while another read has the claims of the
/// chunks `shared` of level 0. The other read ends once this one waits for them all, or is
/// refused: it publishes the chunks (`made`) or gives them up.
fn read_beside(
    level: u16,
    shared: Range<u64>,
    made: bool,
    mode: Mode,
    held: u64,
) -> Result<Option<Vec<u8>>> {
    let slide = over_tiles(Arc::new(SharedBare));
    let core = core(Dec::new(), Arc::new(Threads), 2);
    let cache = core.cache(CacheClass::Chunks);
    let claims: Vec<(u64, Claim)> = shared
        .map(|index| match cache.claim(pixels(index)) {
            Claimed::Mine(claim) => (index, claim),
            _ => panic!("the claim of chunk {index}"),
        })
        .collect();
    let (tx, rx) = mpsc::channel();
    let reader = (core.clone(), Arc::clone(&slide));
    let reading = thread::spawn(move || {
        let (core, slide) = reader;
        let rect = Rect::new(0, 0, if level == 0 { 16 } else { 8 }, 4);
        let job = job(&slide, level, rect);
        let got = block_on(read::read_within(
            &core,
            job,
            PixelFormat::Rgb8,
            mode,
            holding(held),
        ));
        tx.send(got).ok();
    });
    for (index, _) in &claims {
        // a read that may not hold them all does not wait
        until(
            || cache.listeners(&pixels(*index)) > 0 || reading.is_finished(),
            "nobody waits on the claim",
        );
    }
    for (index, claim) in claims {
        if made {
            claim.publish(Ok(tile(index))).expect("a chunk of its size");
        }
    }
    let got = rx
        .recv_timeout(DEADLINE)
        .expect("a read waited on a claim nobody resolved");
    no_claims(&core);
    got
}

/// A read that may not hold all its chunks is refused before it decodes any, also when another
/// read has some of them: it counts those too before it starts.
#[test]
fn a_read_past_its_limit_decodes_nothing_beside_another() {
    let dec = Dec::new();
    let slide = slide(4, Ctl::new(4), None);
    let core = core(Arc::clone(&dec) as Arc<dyn Decoders>, Arc::new(Threads), 2);
    let _others = [pixels(0), pixels(1)].map(|key| claim_of(&core, key));
    let mut got = pin!(read::read_within(
        &core,
        job(&slide, 0, Rect::new(0, 0, 16, 4)),
        PixelFormat::Rgb8,
        Mode::Lane,
        holding(63),
    ));
    let Poll::Ready(got) = got.as_mut().poll(&mut Context::from_waker(Waker::noop())) else {
        panic!("the read waits");
    };
    assert!(!served(&got, "one pixel short"));
    assert_eq!(dec.decoded(), [0u64; 0]);
}

/// Finds its chunks through `tables` tables, one after the other, as a tree is read. The entries
/// that a call misses in a table are one range, from the first of them to the last.
struct Tree {
    tables: u64,
    /// The size of a chunk is known without looking for it.
    sized: bool,
    calls: AtomicUsize,
    rounds: AtomicUsize,
}

impl ChunkIndex for Tree {
    fn locate_many(
        &self,
        chunks: &[u64],
        t: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        for table in 1..=self.tables {
            let at = table * 100;
            let missed = |chunk: &&u64| t.bytes(BlobId(0), at + **chunk..at + **chunk + 1).is_err();
            let missed: Vec<u64> = chunks.iter().filter(missed).copied().collect();
            if let (Some(first), Some(last)) = (missed.iter().min(), missed.iter().max()) {
                self.rounds.fetch_add(1, Ordering::SeqCst);
                return Err(PlanError::Need(Need {
                    wants: smallvec::smallvec![(BlobId(0), at + first..at + last + 1)],
                }));
            }
        }
        out.extend(chunks.iter().map(|&chunk| {
            Some(Loc {
                blob: BlobId(0),
                ranges: smallvec::smallvec![chunk..chunk + 1],
                codec: 0,
                size: Size { w: 4, h: 4 },
            })
        }));
        Ok(())
    }

    fn sized(&self, _: u64) -> Option<(u16, Size)> {
        self.sized.then_some((0, Size { w: 4, h: 4 }))
    }
}

/// The chunks that other reads make are located with those of the read, in the same rounds: a
/// read that waits for many chunks reads the tables as often as a read alone. A round for each
/// of them would pass [`Limits::plan_rounds`], and refuse a valid read. When their size is known,
/// they are located only if the other reads give them up: all together, so as often once more.
#[test]
fn a_read_locates_the_chunks_it_waits_for_with_its_own() {
    for (tables, others, made, sized, times) in [
        (1, 0, true, false, 1),
        (1, 9, true, false, 1),
        (1, 20, true, false, 1),
        (1, 20, false, false, 1),
        (3, 9, true, false, 1),
        (3, 20, false, false, 1),
        (3, 9, true, true, 1),
        (3, 20, true, true, 0),
        (3, 20, false, true, 1),
        (3, 9, false, true, 2),
    ] {
        let case = format!("{tables} tables, {others} others, {made}, {sized}");
        let (mut desc, _) = grid_slide(20, 1, 4);
        let index = Arc::new(Tree {
            tables,
            sized,
            calls: AtomicUsize::new(0),
            rounds: AtomicUsize::new(0),
        });
        let Layout::Grid { grid, .. } = desc.images[0].levels[0].layout else {
            panic!("a level that is not a grid");
        };
        desc.images[0].levels[0].layout = Layout::Grid {
            grid,
            index: Arc::clone(&index) as Arc<dyn ChunkIndex>,
        };
        desc.blobs = vec![Ctl::new(1000)];
        let slide = state(desc);
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let claims: Vec<Claim> = (0..others)
            .map(|chunk| claim_of(&core, pixels(chunk)))
            .collect();
        let mut got = pin!(read::read_within(
            &core,
            job(&slide, 0, Rect::new(0, 0, 80, 4)),
            PixelFormat::Rgb8,
            Mode::Lane,
            holding(20 * 16),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        let mut end = got.as_mut().poll(&mut cx);
        assert_eq!(end.is_pending(), others > 0, "{case}: {end:?}");
        for (chunk, claim) in (0..).zip(claims) {
            if made {
                claim.publish(Ok(tile(chunk))).expect("a chunk of its size");
            }
        }
        if end.is_pending() {
            end = got.as_mut().poll(&mut cx);
        }
        assert!(matches!(end, Poll::Ready(Ok(_))), "{case}: {end:?}");
        let rounds = index.rounds.load(Ordering::SeqCst);
        assert_eq!(rounds as u64, times * tables, "{case}");
        // one call after each round, and none for each chunk the read takes over
        let calls = index.calls.load(Ordering::SeqCst) as u64;
        assert_eq!(calls, times * (tables + 1), "{case}");
    }
}

/// Chunks of 4 x 4 pixels whose size is known without looking for them, and the chunks each call
/// looked for, in order.
struct Known(Mutex<Vec<Vec<u64>>>);

impl ChunkIndex for Known {
    fn locate_many(
        &self,
        chunks: &[u64],
        _: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        let mut asked = chunks.to_vec();
        asked.sort_unstable();
        self.0.lock().unwrap().push(asked);
        out.extend(chunks.iter().map(|&chunk| {
            Some(Loc {
                blob: BlobId(0),
                ranges: smallvec::smallvec![chunk..chunk + 1],
                codec: 0,
                size: Size { w: 4, h: 4 },
            })
        }));
        Ok(())
    }

    fn sized(&self, _: u64) -> Option<(u16, Size)> {
        Some((0, Size { w: 4, h: 4 }))
    }
}

/// A chunk that another read makes is counted by its size, without looking for it, when the index
/// knows that size. When the other read gives its chunks up, one call finds them all. The read is
/// refused, as when it is alone, if it may hold one pixel less than all its chunks.
#[test]
fn a_chunk_of_known_size_is_looked_for_only_to_make_it() {
    for (made, held) in [(true, 320), (false, 320), (true, 319)] {
        let case = format!("{made}, {held}");
        let (mut desc, _) = grid_slide(20, 1, 4);
        let index = Arc::new(Known(Mutex::new(Vec::new())));
        let Layout::Grid { grid, .. } = desc.images[0].levels[0].layout else {
            panic!("a level that is not a grid");
        };
        desc.images[0].levels[0].layout = Layout::Grid {
            grid,
            index: Arc::clone(&index) as Arc<dyn ChunkIndex>,
        };
        desc.blobs = vec![Ctl::new(1000)];
        let slide = state(desc);
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let claims = [0, 1, 2].map(|chunk| claim_of(&core, pixels(chunk)));
        let mut got = pin!(read::read_within(
            &core,
            job(&slide, 0, Rect::new(0, 0, 80, 4)),
            PixelFormat::Rgb8,
            Mode::Lane,
            holding(held),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        let mut end = got.as_mut().poll(&mut cx);
        let mut looked_for = vec![(3..20).collect::<Vec<u64>>()];
        if held < 320 {
            let Poll::Ready(end) = end else {
                panic!("{case}: the read waits");
            };
            assert!(!served(&end, &case));
            assert_eq!(*index.0.lock().unwrap(), looked_for, "{case}");
            continue;
        }
        assert!(end.is_pending(), "{case}: {end:?}");
        for (chunk, claim) in (0..).zip(claims) {
            if made {
                claim.publish(Ok(tile(chunk))).expect("a chunk of its size");
            }
        }
        end = got.as_mut().poll(&mut cx);
        assert!(matches!(end, Poll::Ready(Ok(_))), "{case}: {end:?}");
        if !made {
            looked_for.push(vec![0, 1, 2]);
        }
        assert_eq!(*index.0.lock().unwrap(), looked_for, "{case}");
    }
}

/// A chunk the read waited for is held to its end. Another read makes the first of two pieces and
/// gives up the second. This one then makes the second, and holds the 16 pixels of each and the
/// 32 of the input.
#[test]
fn a_chunk_waited_for_is_held_while_the_read_goes_on() {
    for (held, enough) in [(64, true), (63, false)] {
        let slide = over_tiles(Arc::new(SharedBare));
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let claims = [0, 1].map(|cell| claim_of(&core, piece(cell)));
        let mut got = pin!(read::read_within(
            &core,
            job(&slide, 1, Rect::new(0, 0, 8, 4)),
            PixelFormat::Rgb8,
            Mode::Lane,
            holding(held),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(got.as_mut().poll(&mut cx).is_pending(), "the read waits");
        let [first, second] = claims;
        first.publish(Ok(tile(0))).expect("a piece of its size");
        drop(second);
        let Poll::Ready(got) = got.as_mut().poll(&mut cx) else {
            panic!("{held}: the read still waits");
        };
        assert_eq!(served(&got, "two pieces"), enough, "{held}");
    }
}

/// A read that meets a chunk another read makes claims from the other end of its window: that read
/// claims in the same order, and two reads started together make a part of the window each. What it
/// claimed is still made in the order of the window. This holds for stored chunks (level 0) and for
/// composed ones (level 1).
#[test]
fn a_read_that_meets_another_claims_from_the_other_end() {
    for (level, theirs, claimed) in [
        (0, 0..0, None),
        (0, 0..1, None),
        (0, 0..3, None),
        (1, 0..0, Some([0, 1, 2, 3, 4, 5])),
        (1, 0..1, Some([0, 5, 4, 3, 2, 1])),
        // each tile met turns the read round
        (1, 0..3, Some([0, 5, 4, 3, 2, 1])),
        (1, 0..6, Some([0, 5, 1, 4, 2, 3])),
    ] {
        let case = format!("level {level}, {theirs:?}");
        let (dec, nest) = (Dec::new(), Nest::new());
        let slide = slide(6, Ctl::new(6), Some(Arc::clone(&nest)));
        let core = core(Arc::clone(&dec) as Arc<dyn Decoders>, Arc::new(Threads), 2);
        let key = if level == 0 { pixels } else { piece };
        let claims: Vec<Claim> = theirs
            .clone()
            .map(|index| claim_of(&core, key(index)))
            .collect();
        let mut got = pin!(read::read_within(
            &core,
            job(&slide, level, Rect::new(0, 0, 24, 4)),
            PixelFormat::Rgb8,
            Mode::Lane,
            holding(u64::MAX),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        let end = got.as_mut().poll(&mut cx);
        assert_eq!(end.is_pending(), !theirs.is_empty(), "{case}: {end:?}");
        let made: Vec<u64> = (theirs.end..6).collect();
        assert_eq!(dec.decoded(), made, "{case}: in the order of the window");
        if let Some(claimed) = claimed {
            // the plan asked for the six keys first, in the order of the window
            assert_eq!(nest.keyed.lock().unwrap()[6..], claimed, "{case}");
        }
        for (index, claim) in theirs.zip(claims) {
            claim.publish(Ok(tile(index))).expect("a chunk of its size");
        }
        if end.is_pending() {
            let end = got.as_mut().poll(&mut cx);
            assert!(matches!(end, Poll::Ready(Ok(_))), "{case}: {end:?}");
        }
    }
}

/// A read looks twice at each chunk it waits for, to locate it and to count it, however many waits
/// follow, and whether the other read makes the chunk or gives it up.
#[test]
fn a_read_looks_at_the_chunks_it_waits_for_once() {
    for made in [true, false] {
        let (desc, _) = grid_slide(100, 1, 4);
        let slide = state(desc);
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let claims: Vec<Claim> = (0..100)
            .map(|chunk| claim_of(&core, pixels(chunk)))
            .collect();
        let before = awaited_visits();
        let mut got = pin!(read::read_within(
            &core,
            job(&slide, 0, Rect::new(0, 0, 400, 4)),
            PixelFormat::Rgb8,
            Mode::Lane,
            holding(u64::MAX),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(got.as_mut().poll(&mut cx).is_pending(), "the read waits");
        for (chunk, claim) in (0..).zip(claims) {
            if made {
                claim.publish(Ok(tile(chunk))).expect("a chunk of its size");
            }
        }
        let end = got.as_mut().poll(&mut cx);
        assert!(matches!(end, Poll::Ready(Ok(_))), "{made}: {end:?}");
        assert_eq!(awaited_visits() - before, 200, "{made}");
    }
}

/// A chunk that another read makes and the level does not store counts as the piece that
/// rebuilds it. A reduced read that the level refuses for such a chunk counts nothing: it gets
/// that refusal, which its caller answers with a read at full size, and not one of its limit.
#[test]
fn a_missing_chunk_another_read_makes_counts_as_it_is_rebuilt() {
    let derived = || Missing::Derive(Arc::new(SharedBare));
    // what stands for the chunks that are not stored, the reduction, what the read may hold, and
    // whether it waits
    for (missing, reduce, held, waits) in [
        (derived(), 0, 64, true),
        (derived(), 0, 63, false),
        (derived(), 1, 0, true),
        (Missing::BackgroundNoReduce, 1, 0, true),
        (Missing::Background, 0, 0, true),
    ] {
        let case = format!("reduce {reduce}, {held}");
        let (mut desc, _) = grid_slide(4, 1, 4);
        let Layout::Grid { grid, .. } = desc.images[0].levels[0].layout else {
            panic!("a level that is not a grid");
        };
        desc.images[0].levels[0].layout = Layout::Grid {
            grid,
            index: Arc::new(Fixed {
                locs: vec![None; 4],
            }),
        };
        desc.images[0].levels[0].missing = missing;
        let slide = state(desc);
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let claims = [0, 1, 2, 3].map(|index| {
            claim_of(
                &core,
                ChunkKey {
                    kind: ChunkKind::Pixels { reduce },
                    ..pixels(index)
                },
            )
        });
        let window = 16 >> reduce;
        let mut got = pin!(read::read_within(
            &core,
            ReadJob {
                reduce,
                ..job(&slide, 0, Rect::new(0, 0, window, 4 >> reduce))
            },
            PixelFormat::Rgb8,
            Mode::Lane,
            holding(held),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        let end = got.as_mut().poll(&mut cx);
        assert_eq!(end.is_pending(), waits, "{case}: {end:?}");
        drop(claims);
        if waits && reduce > 0 {
            let Poll::Ready(Err(e)) = got.as_mut().poll(&mut cx) else {
                panic!("{case}: the read is not refused");
            };
            assert!(refuses_reduce(&e), "{case}: {e:?}");
        }
    }
}

/// The budget of a read that may hold `held` pixels at once, and decode any number.
fn holding(held: u64) -> Budget {
    Budget {
        work: u64::MAX,
        held,
    }
}

/// The pixels of chunk `index` of a level of 4 x 4 tiles.
fn tile(index: u64) -> Chunk {
    Chunk::U8 {
        size: Size { w: 4, h: 4 },
        layout: SampleLayout::RGB8,
        data: PoolBuf::detached((0..16).flat_map(|i| pixel(index, i % 4, i / 4)).collect()),
    }
}

/// A chunk whose claim was given up while the read waited for it, and which is cached when the
/// read asks for it again, is held once, as one that the read waited for to the end.
#[test]
fn a_chunk_waited_for_then_found_in_the_cache_is_held_once() {
    for (held, served) in [(64, true), (63, false)] {
        let (desc, _) = grid_slide(4, 1, 4);
        let slide = state(desc);
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let cache = core.cache(CacheClass::Chunks);
        let claim = |index| match cache.claim(pixels(index)) {
            Claimed::Mine(claim) => claim,
            _ => panic!("the claim of chunk {index}"),
        };
        let given_up = claim(1);
        // polled here, so nothing of the read runs between the two claims of the chunk
        let mut got = pin!(read::read_within(
            &core,
            job(&slide, 0, Rect::new(0, 0, 16, 4)),
            PixelFormat::Rgb8,
            Mode::Lane,
            holding(held),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        let first = got.as_mut().poll(&mut cx);
        assert_eq!(
            first.is_pending(),
            served,
            "{held}: a read that is served waits"
        );
        if !served {
            continue;
        }
        drop(given_up);
        claim(1).publish(Ok(tile(1))).expect("a chunk of its size");
        let Poll::Ready(got) = got.as_mut().poll(&mut cx) else {
            panic!("the read still waits");
        };
        got.expect("the read");
    }
}

fn claim_of(core: &Core, key: ChunkKey) -> Claim {
    match core.cache(CacheClass::Chunks).claim(key) {
        Claimed::Mine(claim) => claim,
        _ => panic!("the claim of {key:?}"),
    }
}

/// Whether the read ended with its pixels. Any end but the refusal of its budget fails the test.
fn served(got: &Result<Option<Vec<u8>>>, case: &str) -> bool {
    match got {
        Ok(_) => true,
        Err(Error::LimitExceeded {
            limit: Limit::DecodePixels,
            ..
        }) => false,
        Err(e) => panic!("{case}: {e:?}"),
    }
}

/// A read counts what each stream it decodes may declare, each piece it composes, and each
/// window it reads for a piece: with one pixel less it is refused.
#[test]
fn a_read_counts_all_it_decodes_and_composes() {
    let two = |inputs| over_tiles(Arc::new(Listed(inputs)));
    for (what, slide, level, w, work) in [
        ("four tiles", two(|_| vec![]), 0, 16, 4 * 32),
        (
            "two pieces of a tile",
            two(|x| vec![stored(x)]),
            1,
            8,
            2 * (16 + 32),
        ),
        (
            "two pieces of a window",
            two(|x| vec![window(x)]),
            1,
            8,
            2 * (16 + 16 + 32),
        ),
    ] {
        for mode in [Mode::Caller, Mode::Pool, Mode::Lane, Mode::Here] {
            for (work, enough) in [(work, true), (work - 1, false)] {
                let case = format!("{what}, {mode:?}, {work}");
                let core = core(Dec::new(), Arc::new(Threads), 2);
                let budget = Budget {
                    work,
                    held: u64::MAX,
                };
                let got = block_on(read::read_within(
                    &core,
                    job(&slide, level, Rect::new(0, 0, w, 4)),
                    PixelFormat::Rgb8,
                    mode,
                    budget,
                ));
                assert_eq!(served(&got, &case), enough, "{case}");
            }
        }
    }
}

/// A piece gives back what its inputs hold once it is composed, and holds the windows read for it
/// until then. The first piece here is composed before the read waits for the tile of the second.
#[test]
fn a_piece_holds_its_inputs_until_it_is_composed() {
    let one_tile_each = |x| vec![stored(x)];
    let both = |x| match x {
        0 => vec![stored(0), window(2)],
        _ => vec![stored(1), window(0), window(3)],
    };
    let two_windows = |x| vec![window(2 * x), window(2 * x + 1)];
    for (what, inputs, w, holds) in [
        // both pieces, and one tile at a time
        (
            "tiles",
            one_tile_each as fn(i64) -> Vec<Input>,
            8,
            2 * 16 + 32,
        ),
        // both pieces, the tile and the window of the first with the tile that is read from; once
        // the first is composed, the second needs as much
        ("tiles and windows", both, 8, 2 * 16 + 32 + 32),
        // the piece, its first window, and the tile the second is read from
        ("windows", two_windows, 4, 16 + 16 + 32),
    ] {
        for (held, enough) in [(holds, true), (holds - 1, false)] {
            let case = format!("{what}, {held}");
            let slide = over_tiles(Arc::new(Listed(inputs)));
            let core = core(Dec::new(), Arc::new(Threads), 2);
            let claim = claim_of(&core, pixels(1));
            let mut got = pin!(read::read_within(
                &core,
                job(&slide, 1, Rect::new(0, 0, w, 4)),
                PixelFormat::Rgb8,
                Mode::Lane,
                holding(held),
            ));
            let mut cx = Context::from_waker(Waker::noop());
            let first = got.as_mut().poll(&mut cx);
            assert!(first.is_pending() || !enough, "{case}: it waits");
            claim.publish(Ok(tile(1))).expect("a chunk of its size");
            let end = if first.is_pending() {
                got.as_mut().poll(&mut cx)
            } else {
                first
            };
            let Poll::Ready(end) = end else {
                panic!("{case}: the read still waits");
            };
            assert_eq!(served(&end, &case), enough, "{case}");
        }
    }
}

/// A `Here` read that has to wait gives its chunks to a producer. What it had counted for them is
/// counted once: the two pieces, made from a tile that another read decodes.
#[test]
fn a_read_that_hands_its_chunks_over_counts_them_once() {
    for (work, enough) in [(2 * 16, true), (2 * 16 - 1, false)] {
        let case = format!("{work}");
        let slide = over_tiles(Arc::new(Listed(|_| vec![stored(0)])));
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let claim = claim_of(&core, pixels(0));
        let budget = Budget {
            work,
            held: u64::MAX,
        };
        let mut got = pin!(read::read_within(
            &core,
            job(&slide, 1, Rect::new(0, 0, 8, 4)),
            PixelFormat::Rgb8,
            Mode::Here,
            budget,
        ));
        let mut cx = Context::from_waker(Waker::noop());
        let first = got.as_mut().poll(&mut cx);
        assert!(first.is_pending() || !enough, "{case}: it waits");
        claim.publish(Ok(tile(0))).expect("a chunk of its size");
        let end = match first {
            Poll::Ready(end) => end,
            Poll::Pending => block_on(got),
        };
        assert_eq!(served(&end, &case), enough, "{case}");
    }
}

/// A read past its own budget says nothing of the piece it was making: the reads waiting for it
/// are told that it was given up, not that it failed.
#[test]
fn a_refusal_of_one_read_is_not_told_to_the_others() {
    let slide = over_tiles(Arc::new(Listed(|x| vec![window(x), window(x + 1)])));
    let core = core(Dec::new(), Arc::new(Threads), 2);
    let claim = claim_of(&core, pixels(0));
    let mut got = pin!(read::read_within(
        &core,
        job(&slide, 1, Rect::new(0, 0, 4, 4)),
        PixelFormat::Rgb8,
        Mode::Lane,
        // the piece and its first window, but not the tile the second is read from
        holding(16 + 16 + 32 - 1),
    ));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(got.as_mut().poll(&mut cx).is_pending(), "the read waits");
    let Claimed::Theirs(waiter) = core.cache(CacheClass::Chunks).claim(piece(0)) else {
        panic!("the read has the piece");
    };
    claim.publish(Ok(tile(0))).expect("a chunk of its size");
    let Poll::Ready(got) = got.as_mut().poll(&mut cx) else {
        panic!("the read still waits");
    };
    assert!(!served(&got, "one pixel short"));
    let outcome = block_on(waiter);
    assert!(matches!(outcome, Outcome::Abandoned), "the piece failed");
}

/// The error of a chunk that another read had first is shared when the chunk is a step of the
/// read. The error of a piece, or of what a piece is made from, is given as it is.
#[test]
fn an_error_after_a_wait_is_shared_for_a_stored_step_alone() {
    for (what, key, level, shared) in [
        ("a step", pixels(0), 0, true),
        ("an input", pixels(0), 1, false),
        ("a piece", piece(0), 1, false),
    ] {
        let dec = Dec::new();
        let slide = if key == piece(0) {
            let nest = Nest::new();
            nest.panic_once.lock().unwrap().insert(0);
            slide(2, Ctl::new(16), Some(nest))
        } else {
            dec.panic_once.lock().unwrap().insert(0);
            over_tiles(Arc::new(Listed(|x| vec![stored(x)])))
        };
        let core = core(dec, Arc::new(Threads), 2);
        let given_up = claim_of(&core, key);
        let mut got = pin!(read::read_within(
            &core,
            job(&slide, level, Rect::new(0, 0, 4, 4)),
            PixelFormat::Rgb8,
            Mode::Lane,
            holding(u64::MAX),
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(got.as_mut().poll(&mut cx).is_pending(), "{what}: it waits");
        drop(given_up);
        let Poll::Ready(got) = got.as_mut().poll(&mut cx) else {
            panic!("{what}: the read still waits");
        };
        let e = got.expect_err(what);
        assert_eq!(matches!(e, Error::Shared(_)), shared, "{what}: {e:?}");
    }
}

/// The same flaw on a step of the read itself: a stored chunk whose location holds no bytes is
/// decoded, as `read::whole` decodes one, not left unfetched with its claim open.
#[test]
fn a_stored_chunk_of_no_bytes_is_decoded() {
    for mode in [Mode::Caller, Mode::Pool, Mode::Lane, Mode::Here] {
        let (mut desc, _) = grid_slide(1, 1, 4);
        let Layout::Grid { grid, .. } = &desc.images[0].levels[0].layout else {
            panic!("a grid");
        };
        desc.images[0].levels[0].layout = Layout::Grid {
            grid: *grid,
            index: Arc::new(Fixed {
                locs: vec![Some(no_bytes())],
            }),
        };
        let slide = state(desc);
        let dec = Dec::new();
        let core = core(Arc::clone(&dec) as Arc<dyn Decoders>, Arc::new(Threads), 2);
        let got = ended(&read_on_thread(
            &core,
            &slide,
            0,
            Rect::new(0, 0, 4, 4),
            mode,
        ))
        .expect("no panic")
        .expect("the read");
        assert!(is_tile(&got, 0), "{mode:?}: chunk 0's pixels");
        assert_eq!(dec.decoded(), [0], "{mode:?}");
        no_claims(&core);
    }
}

/// A `Lane` read waits on a chunk while three owners of it are dropped in
/// turn. An abandoned claim is not a failure: the waiter claims it again, uncounted, and reads.
#[test]
fn a_waiter_outlives_three_dropped_owners() {
    for owner_mode in [Mode::Pool, Mode::Lane, Mode::Here] {
        let blob = Ctl::new(16);
        blob.gate(0);
        let core = core(Dec::new(), Arc::new(Threads), 2);
        let s = slide(2, Arc::clone(&blob), None);
        let mut cx = Context::from_waker(Waker::noop());
        let rect = Rect::new(0, 0, 4, 4);
        let mut ww = Window::new(PixelFormat::Rgb8, 4, 4);
        let mut w = Box::pin(read(&core, job(&s, 0, rect), &mut ww, Mode::Lane));
        let mut res = None;
        for _ in 0..3 {
            let mut ow = Window::new(PixelFormat::Rgb8, 4, 4);
            let mut owner = Box::pin(read(&core, job(&s, 0, rect), &mut ow, owner_mode));
            let _ = owner.as_mut().poll(&mut cx);
            thread::sleep(Duration::from_millis(50));
            if let Poll::Ready(r) = w.as_mut().poll(&mut cx) {
                res = Some(r);
                break;
            }
            drop(owner);
            thread::sleep(Duration::from_millis(50));
        }
        blob.open(0);
        let r = match res {
            Some(r) => r,
            None => block_on(w.as_mut()),
        };
        assert!(r.is_ok(), "owner {owner_mode:?}: the waiter got {r:?}");
        drop(w);
        no_claims(&core);
    }
}
