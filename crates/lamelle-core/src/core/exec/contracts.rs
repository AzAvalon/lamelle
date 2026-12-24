//! Each test states what the executor's rules require. A failing
//! test here is a broken rule, not a flaky test.

use std::{
    collections::BTreeMap,
    future::poll_fn,
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    task::{Context, Poll, Wake, Waker},
    thread,
    time::{Duration, Instant},
};

use bytes::Bytes;
use smallvec::smallvec;

use super::{
    Mode, ReadJob, SlideState,
    checks::{CountSpawn, Window, pixel},
    chunk, read,
};
use crate::core::{
    chunk::{Chunk, ChunkKey, ChunkKind, SlideId},
    error::{CodecName, Error, Limit, Result},
    geom::{Extent, Grid, Point, Rect, Size},
    io::{Access, Advice, Blob, BoxFut, Version},
    limits::Limits,
    owner::{Core, CoreParts},
    pixel::{PixelFormat, SampleLayout},
    plan::{self, MetaCache, PlanError, Tables},
    size::ByteSize,
    source::{
        BlobId, CacheClass, ChunkIndex, Codec, Container, DecodeCx, DecodeReq, Decoders,
        DerivedKey, FrameInfo, ImageDesc, Input, Layout, LevelSource, Loc, Metadata, Missing,
        Placed, Plane, RawLayout, SlideDesc, SlideIdentity, SpatialIndex, Synthesize,
    },
    task::{Spawn, block_on},
    tuning::Tuning,
};

// ---------- fixtures ----------

#[derive(Default)]
struct Dec {
    calls: AtomicUsize,
    threads: Mutex<Vec<String>>,
    /// Chunk index decoded at half its expected size.
    shrink: Option<u64>,
}

impl Decoders for Dec {
    fn probe(&self, _: &Codec, _: &[Bytes]) -> Result<FrameInfo> {
        panic!("probe");
    }
    fn decode(&self, _: &Codec, _: &[Bytes], req: &DecodeReq, cx: &DecodeCx<'_>) -> Result<Chunk> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.threads
            .lock()
            .unwrap()
            .push(thread::current().name().unwrap_or("").to_string());
        let d = 1u32 << req.reduce.min(3);
        let mut w = (req.expect.w / d).max(1);
        let mut h = (req.expect.h / d).max(1);
        if self.shrink == Some(req.at.index) {
            w = (w / 2).max(1);
            h = (h / 2).max(1);
        }
        let mut data = Vec::with_capacity(w as usize * h as usize * 3);
        for y in 0..h {
            for x in 0..w {
                data.extend_from_slice(&pixel(req.at.index, x, y));
            }
        }
        Ok(Chunk::U8 {
            size: Size { w, h },
            layout: SampleLayout::RGB8,
            data: cx.bufs.pixels_from(&data),
        })
    }
    fn can_reduce(&self, _: &Codec, shift: u8) -> bool {
        (1..=3).contains(&shift)
    }
    fn heavy_pixels(&self, _: &Codec) -> u64 {
        u64::MAX
    }
    fn name(&self, _: &Codec) -> CodecName {
        CodecName::Raw
    }
}

fn loc(i: u64, w: u32, h: u32) -> Loc {
    Loc {
        blob: BlobId(0),
        ranges: smallvec![i..i + 1],
        codec: 0,
        size: Size { w, h },
    }
}

/// Every chunk is at byte `index % 4096` (all at byte 0 when `tile` is 99), `tile` square. Counts
/// calls; panics when asked to.
struct Idx {
    tile: u32,
    calls: AtomicUsize,
    panic: bool,
}

impl Idx {
    fn new(tile: u32) -> Arc<Idx> {
        Arc::new(Idx {
            tile,
            calls: AtomicUsize::new(0),
            panic: false,
        })
    }
}

impl ChunkIndex for Idx {
    fn locate_many(
        &self,
        chunks: &[u64],
        _: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert!(!self.panic, "a driver index panicked");
        for &c in chunks {
            let (at, t) = if self.tile == 99 {
                (0, 4)
            } else {
                (c % 4096, self.tile)
            };
            out.push(Some(loc(at, t, t)));
        }
        Ok(())
    }
}

/// A blob of 4096 bytes. `cold`: only `get` answers. Ranges starting at `gate_at` wait for `open`.
struct Bl {
    bytes: Bytes,
    cold: bool,
    gate_at: Option<u64>,
    open: Arc<AtomicBool>,
    entered: Arc<AtomicUsize>,
    waker: Arc<Mutex<Option<Waker>>>,
    advised: AtomicUsize,
}

impl Bl {
    fn warm() -> Arc<Bl> {
        Arc::new(Bl {
            bytes: Bytes::from(vec![1u8; 4096]),
            cold: false,
            gate_at: None,
            open: Arc::new(AtomicBool::new(true)),
            entered: Arc::new(AtomicUsize::new(0)),
            waker: Arc::new(Mutex::new(None)),
            advised: AtomicUsize::new(0),
        })
    }
    fn gated(at: u64) -> Arc<Bl> {
        Arc::new(Bl {
            bytes: Bytes::from(vec![1u8; 4096]),
            cold: true,
            gate_at: Some(at),
            open: Arc::new(AtomicBool::new(false)),
            entered: Arc::new(AtomicUsize::new(0)),
            waker: Arc::new(Mutex::new(None)),
            advised: AtomicUsize::new(0),
        })
    }
    fn release(&self) {
        self.open.store(true, Ordering::SeqCst);
        if let Some(w) = self.waker.lock().unwrap().take() {
            w.wake();
        }
    }
    fn slice(&self, r: &Range<u64>) -> Option<Bytes> {
        let (s, e) = (r.start as usize, r.end as usize);
        (s <= e && e <= self.bytes.len()).then(|| self.bytes.slice(s..e))
    }
}

impl Blob for Bl {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }
    fn version(&self) -> Option<Version> {
        None
    }
    fn try_get(&self, range: Range<u64>) -> Option<Bytes> {
        if self.cold {
            return None;
        }
        self.slice(&range)
    }
    fn get<'a>(&'a self, ranges: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        let gated = self
            .gate_at
            .is_some_and(|g| ranges.iter().any(|r| r.start == g));
        Box::pin(async move {
            if gated {
                self.entered.fetch_add(1, Ordering::SeqCst);
                poll_fn(|cx| {
                    if self.open.load(Ordering::SeqCst) {
                        Poll::Ready(())
                    } else {
                        *self.waker.lock().unwrap() = Some(cx.waker().clone());
                        Poll::Pending
                    }
                })
                .await;
            }
            ranges
                .iter()
                .map(|r| {
                    self.slice(r).ok_or_else(|| {
                        crate::core::error::corrupt(
                            crate::core::error::CorruptKind::OutOfRange,
                            "range",
                        )
                    })
                })
                .collect()
        })
    }
    fn advise(&self, _: Advice) {
        self.advised.fetch_add(1, Ordering::SeqCst);
    }
}

fn meta() -> Metadata {
    Metadata {
        container: Container::Tiff,
        vendor: None,
        flavor: "fake",
        mpp: None,
        objective_power: None,
        bounds: None,
        background: [9, 8, 7],
    }
}

fn level(extent: Extent, tile: Size, layout: Layout) -> LevelSource {
    LevelSource {
        extent,
        downsample: 1.0,
        tile_hint: tile,
        layout,
        codecs: smallvec![Codec::Raw(RawLayout::Bgr { wide: false })],
        missing: Missing::Background,
        access: Access::Tiles,
        regions: None,
    }
}

fn grid_level(extent: Extent, tile: u32, index: Arc<dyn ChunkIndex>) -> LevelSource {
    let tile = Size { w: tile, h: tile };
    level(
        extent,
        tile,
        Layout::Grid {
            grid: Grid {
                extent,
                tile,
                origin: Point::default(),
                clipped_edge: true,
            },
            index,
        },
    )
}

fn slide(levels: Vec<LevelSource>, blob: Arc<dyn Blob>) -> Arc<SlideState> {
    Arc::new(SlideState {
        limits: None,
        desc: Arc::new(SlideDesc {
            identity: SlideIdentity {
                driver: "test",
                location: "fake".into(),
                versions: vec![None],
                limits: None,
            },
            meta: meta(),
            properties: BTreeMap::new(),
            images: vec![ImageDesc {
                plane: Plane::default(),
                layout: SampleLayout::RGB8,
                background: [9, 8, 7],
                levels,
            }],
            associated: Vec::new(),
            icc: None,
            blobs: vec![blob],
            profile: crate::core::io::ProfileId(0),
        }),
        id: SlideId(7),
        blocking_io: false,
        extra: std::sync::RwLock::default(),
        ahead: Default::default(),
    })
}

fn core(
    dec: Arc<dyn Decoders>,
    spawn: Arc<dyn Spawn>,
    limits: Limits,
    tuning: Tuning,
    cache: u64,
) -> Core {
    Core::new(CoreParts {
        limits,
        chunk_cache: cache,
        metadata_cache: 1 << 20,
        derived_cache: 1 << 20,
        threads: 2,
        decoders: dec,
        spawner: spawn,
        tuning,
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

/// Reads on a new thread; the result arrives on the channel.
fn read_on_thread(
    core: &Core,
    slide: &Arc<SlideState>,
    level: u16,
    rect: Rect,
    mode: Mode,
) -> mpsc::Receiver<Result<Vec<u8>>> {
    let (tx, rx) = mpsc::channel();
    let (core, slide) = (core.clone(), Arc::clone(slide));
    thread::spawn(move || {
        let mut w = Window::new(PixelFormat::Rgb8, rect.w, rect.h);
        let r = block_on(read(&core, job(&slide, level, rect), &mut w, mode)).map(|()| w.buf);
        tx.send(r).ok();
    });
    rx
}

fn key(level: u16, kind: ChunkKind, index: u64) -> ChunkKey {
    ChunkKey {
        slide: SlideId(7),
        image: 0,
        level,
        kind,
        index,
    }
}

fn solid(w: u32, h: u32) -> Chunk {
    Chunk::U8 {
        size: Size { w, h },
        layout: SampleLayout::RGB8,
        data: crate::core::buf::PoolBuf::detached(vec![5u8; w as usize * h as usize * 3]),
    }
}

/// One executor thread: one helper thread with a small local executor.
struct Task {
    fut: Mutex<Option<BoxFut<'static, ()>>>,
    tx: mpsc::Sender<Arc<Task>>,
}

impl Wake for Task {
    fn wake(self: Arc<Self>) {
        let tx = self.tx.clone();
        tx.send(self).ok();
    }
}

struct OneThread {
    tx: Mutex<mpsc::Sender<Arc<Task>>>,
}

impl OneThread {
    fn new() -> Arc<OneThread> {
        let (tx, rx) = mpsc::channel::<Arc<Task>>();
        thread::spawn(move || {
            while let Ok(task) = rx.recv() {
                let waker = Waker::from(Arc::clone(&task));
                let mut cx = Context::from_waker(&waker);
                let mut slot = task.fut.lock().unwrap();
                if let Some(mut fut) = slot.take()
                    && fut.as_mut().poll(&mut cx).is_pending()
                {
                    *slot = Some(fut);
                }
            }
        });
        Arc::new(OneThread { tx: Mutex::new(tx) })
    }
}

impl Spawn for OneThread {
    fn spawn(&self, fut: BoxFut<'static, ()>) {
        let tx = self.tx.lock().unwrap().clone();
        let task = Arc::new(Task {
            fut: Mutex::new(Some(fut)),
            tx: tx.clone(),
        });
        tx.send(task).ok();
    }
    fn spawn_blocking(&self, fut: BoxFut<'static, ()>) {
        self.spawn(fut);
    }
}

/// A derived level: one piece per 4x4 cell, keyed `Chunk(cell)`. Cell 0 is made from stored
/// chunk 0 of level 0; every other cell from a nested read of level 0. `read_rect` overrides the
/// nested read's rectangle; `stored` overrides cell 0's stored input location.
struct Mixed {
    read_rect: Option<Rect>,
    stored: Option<Loc>,
}

impl Synthesize for Mixed {
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
        let x0 = rect.x.div_euclid(4);
        let x1 = (rect.x + i64::from(rect.w) + 3).div_euclid(4);
        for cx in x0.max(0)..x1 {
            out.push(Rect::new(cx * 4, 0, 4, 4));
        }
    }
    fn key(&self, piece: Rect) -> DerivedKey {
        DerivedKey::Chunk(u64::try_from(piece.x / 4).unwrap_or(0))
    }
    fn inputs(&self, piece: Rect, _: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError> {
        if piece.x == 0 {
            return Ok(vec![Input::Stored {
                level: 0,
                kind: ChunkKind::Pixels { reduce: 0 },
                index: 0,
                loc: self.stored.clone().unwrap_or_else(|| loc(0, 4, 4)),
            }]);
        }
        Ok(vec![Input::Read {
            level: 0,
            rect: self.read_rect.unwrap_or(piece),
            alpha: false,
            reduce: 0,
            fallback: false,
        }])
    }
    fn compose(&self, piece: Rect, _: &[Arc<Chunk>], _: &DecodeCx<'_>) -> Result<Chunk> {
        Ok(solid(piece.w, piece.h))
    }
}

fn mixed_slide(m: Mixed, blob: Arc<dyn Blob>) -> Arc<SlideState> {
    let extent = Extent { w: 64, h: 64 };
    slide(
        vec![
            grid_level(extent, 4, Idx::new(4)),
            level(extent, Size { w: 4, h: 4 }, Layout::Derived(Arc::new(m))),
        ],
        blob,
    )
}

/// A `Pool` producer only awaits. Here a producer waits for another read's
/// claim with a blocking `block_on`; on a one-thread spawner the other producer never runs.
#[test]
fn pool_producer_must_not_block_its_executor() {
    let dec = Arc::new(Dec::default());
    let blob = Bl::gated(0);
    let extent = Extent { w: 8, h: 4 };
    let s = slide(
        vec![grid_level(extent, 4, Idx::new(4))],
        Arc::clone(&blob) as Arc<dyn Blob>,
    );
    let c = core(
        dec,
        OneThread::new(),
        Limits::default(),
        Tuning::default(),
        32 << 20,
    );
    // read 1 owns chunk 0 and waits in its fetch
    let r1 = read_on_thread(&c, &s, 0, Rect::new(0, 0, 4, 4), Mode::Pool);
    let t = Instant::now();
    while blob.entered.load(Ordering::SeqCst) == 0 {
        assert!(t.elapsed() < Duration::from_secs(5));
        thread::yield_now();
    }
    // read 2 owns chunk 1, needs chunk 0
    let r2 = read_on_thread(&c, &s, 0, Rect::new(0, 0, 8, 4), Mode::Pool);
    thread::sleep(Duration::from_millis(200));
    blob.release();
    let a = r1.recv_timeout(Duration::from_secs(5));
    let b = r2.recv_timeout(Duration::from_secs(5));
    assert!(
        a.is_ok() && b.is_ok(),
        "deadlock: read 1 {:?}, read 2 {:?}",
        a.map(|r| r.is_ok()),
        b.map(|r| r.is_ok())
    );
}

/// In `Pool` mode every decode is submitted. A nested read's decodes run on the
/// producer's thread instead.
#[test]
fn pool_mode_nested_decodes_run_on_the_pool() {
    let dec = Arc::new(Dec::default());
    let s = mixed_slide(
        Mixed {
            read_rect: None,
            stored: None,
        },
        Bl::warm(),
    );
    let spawn = CountSpawn::new();
    let c = core(
        Arc::clone(&dec) as Arc<dyn Decoders>,
        spawn.clone(),
        Limits::default(),
        Tuning::default(),
        32 << 20,
    );
    let mut w = Window::new(PixelFormat::Rgb8, 8, 4);
    block_on(read(
        &c,
        job(&s, 1, Rect::new(0, 0, 8, 4)),
        &mut w,
        Mode::Pool,
    ))
    .unwrap();
    let names = dec.threads.lock().unwrap().clone();
    assert!(!names.is_empty());
    assert!(
        names.iter().all(|n| n.starts_with("lamelle-")),
        "decodes off the pool in Pool mode: {names:?}"
    );
    spawn.join();
}

/// Invariant I8: a nested read allocates its output only after `Limits::read_bytes`.
#[test]
fn nested_read_checks_read_bytes() {
    let dec = Arc::new(Dec::default());
    let s = mixed_slide(
        Mixed {
            read_rect: Some(Rect::new(0, 0, 64, 64)),
            stored: None,
        },
        Bl::warm(),
    );
    let limits = Limits {
        read_bytes: ByteSize::bytes(4096),
        ..Limits::default()
    };
    let spawn = CountSpawn::new();
    let c = core(dec, spawn.clone(), limits, Tuning::default(), 32 << 20);
    let mut w = Window::new(PixelFormat::Rgb8, 4, 4);
    let r = block_on(read(
        &c,
        job(&s, 1, Rect::new(4, 0, 4, 4)),
        &mut w,
        Mode::Caller,
    ));
    assert!(
        matches!(
            r,
            Err(Error::LimitExceeded {
                limit: Limit::ReadBytes,
                ..
            })
        ),
        "a 64x64 nested read (12 KiB) passed read_bytes = 4096: {r:?}"
    );
    spawn.join();
}

/// `chunk` returns the chunk; it does not depend on the cache keeping it.
#[test]
fn chunk_works_without_a_cache() {
    let dec = Arc::new(Dec::default());
    let s = slide(
        vec![grid_level(Extent { w: 8, h: 8 }, 4, Idx::new(4))],
        Bl::warm(),
    );
    let spawn = CountSpawn::new();
    let c = core(dec, spawn.clone(), Limits::default(), Tuning::default(), 0);
    let r = block_on(chunk(&c, &s, 0, 0, 1, Mode::Caller));
    assert!(r.is_ok(), "read_tile with no chunk cache: {:?}", r.err());
    spawn.join();
}

/// Every waiter learns the outcome: a `Pool` read whose producer dies (a panic in driver
/// code run by the producer) must end, not wait forever.
#[test]
fn pool_read_ends_when_its_producer_dies() {
    let dec = Arc::new(Dec::default());
    let idx = Arc::new(Idx {
        tile: 4,
        calls: AtomicUsize::new(0),
        panic: true,
    });
    let s = slide(vec![grid_level(Extent { w: 8, h: 8 }, 4, idx)], Bl::warm());
    let spawn = CountSpawn::new();
    let c = core(dec, spawn, Limits::default(), Tuning::default(), 32 << 20);
    let rx = read_on_thread(&c, &s, 0, Rect::new(0, 0, 4, 4), Mode::Pool);
    let got = rx.recv_timeout(Duration::from_secs(5));
    assert!(
        got.is_ok(),
        "the Pool read never ended after its producer panicked"
    );
}

/// A read waiting for another read's chunk is not
/// counted in `active` (`parked`).
#[test]
fn a_waiting_read_is_not_active() {
    let dec = Arc::new(Dec::default());
    let s = slide(
        vec![grid_level(Extent { w: 4, h: 4 }, 4, Idx::new(4))],
        Bl::warm(),
    );
    let spawn = CountSpawn::new();
    let c = core(
        dec,
        spawn.clone(),
        Limits::default(),
        Tuning::default(),
        32 << 20,
    );
    let crate::core::cache::Claimed::Mine(claim) =
        c.cache(CacheClass::Chunks)
            .claim(key(0, ChunkKind::Pixels { reduce: 0 }, 0))
    else {
        panic!("first claim");
    };
    let rx = read_on_thread(&c, &s, 0, Rect::new(0, 0, 4, 4), Mode::Caller);
    thread::sleep(Duration::from_millis(200));
    let active = c.pool().active();
    drop(claim.publish(Ok(solid(4, 4))));
    rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    assert_eq!(
        active, 0,
        "a read parked on another read's chunk was counted"
    );
    spawn.join();
}

/// There is no watchdog. A `Caller` read waits for another read's claim for as
/// long as it stays open, and takes the chunk over once the claim is dropped.
#[test]
fn a_caller_read_waits_until_the_claim_resolves() {
    let dec = Arc::new(Dec::default());
    let s = slide(
        vec![grid_level(Extent { w: 4, h: 4 }, 4, Idx::new(4))],
        Bl::warm(),
    );
    let spawn = CountSpawn::new();
    let c = core(
        dec,
        spawn.clone(),
        Limits::default(),
        Tuning::default(),
        32 << 20,
    );
    let crate::core::cache::Claimed::Mine(claim) =
        c.cache(CacheClass::Chunks)
            .claim(key(0, ChunkKind::Pixels { reduce: 0 }, 0))
    else {
        panic!("first claim");
    };
    let rx = read_on_thread(&c, &s, 0, Rect::new(0, 0, 4, 4), Mode::Caller);
    assert!(
        rx.recv_timeout(Duration::from_millis(300)).is_err(),
        "the read finished while the claim was open"
    );
    drop(claim);
    let got = rx.recv_timeout(Duration::from_secs(5)).expect("no answer");
    assert!(
        got.is_ok(),
        "the abandoned claim was not taken over: {got:?}"
    );
    spawn.join();
}

/// Hostile geometry: a 1-pixel read costs memory in proportion to its chunk row, not to
/// the read (`split_bands` indexes rows from 0).
#[test]
fn band_split_is_bounded_by_the_read() {
    let dec = Arc::new(Dec::default());
    let extent = Extent { w: 1, h: 1 << 40 };
    let s = slide(vec![grid_level(extent, 1, Idx::new(1))], Bl::warm());
    let spawn = CountSpawn::new();
    let c = core(
        dec,
        spawn.clone(),
        Limits::default(),
        Tuning::default(),
        32 << 20,
    );
    let time = |y: i64| {
        let t = Instant::now();
        let mut w = Window::new(PixelFormat::Rgb8, 1, 1);
        block_on(read(
            &c,
            job(&s, 0, Rect::new(0, y, 1, 1)),
            &mut w,
            Mode::Caller,
        ))
        .unwrap();
        t.elapsed()
    };
    let near = time(0);
    let far = time(1 << 23);
    eprintln!("1x1 read at row 0: {near:?}; at row 2^23: {far:?}");
    assert!(
        far < near * 20 + Duration::from_millis(20),
        "a 1x1 read at row 2^23 took {far:?} (row 0: {near:?})"
    );
    spawn.join();
}

/// `warm_read_resolves_nothing`: a read whose chunks are all cached
/// does not call `locate_many`, also when it spans several bands.
#[test]
fn warm_multi_band_read_locates_nothing() {
    let dec = Arc::new(Dec::default());
    let idx = Idx::new(4);
    let s = slide(
        vec![grid_level(
            Extent { w: 4, h: 16 },
            4,
            Arc::clone(&idx) as Arc<dyn ChunkIndex>,
        )],
        Bl::warm(),
    );
    let spawn = CountSpawn::new();
    let tuning = Tuning {
        band_bytes: 48,
        ..Tuning::default()
    };
    let c = core(dec, spawn.clone(), Limits::default(), tuning, 32 << 20);
    let rect = Rect::new(0, 0, 4, 16);
    let mut w = Window::new(PixelFormat::Rgb8, 4, 16);
    block_on(read(&c, job(&s, 0, rect), &mut w, Mode::Caller)).unwrap();
    let before = idx.calls.load(Ordering::SeqCst);
    block_on(read(&c, job(&s, 0, rect), &mut w, Mode::Caller)).unwrap();
    let after = idx.calls.load(Ordering::SeqCst);
    assert_eq!(after, before, "a warm multi-band read called locate_many");
    spawn.join();
}

/// Invariant I3: no read waits while it holds a claim whose inputs are complete. Cell 0
/// has its input decoded; the read then waits inside the nested read of cell 1 (its chunk is
/// claimed by "another read", this test) without having published cell 0.
#[test]
fn composable_piece_is_published_before_a_wait() {
    let dec = Arc::new(Dec::default());
    let s = mixed_slide(
        Mixed {
            read_rect: None,
            stored: None,
        },
        Bl::warm(),
    );
    let spawn = CountSpawn::new();
    let tuning = Tuning::default();
    let c = core(dec, spawn.clone(), Limits::default(), tuning, 32 << 20);
    let crate::core::cache::Claimed::Mine(claim) =
        c.cache(CacheClass::Chunks)
            .claim(key(0, ChunkKind::Pixels { reduce: 0 }, 1))
    else {
        panic!("first claim");
    };
    let rx = read_on_thread(&c, &s, 1, Rect::new(0, 0, 8, 4), Mode::Caller);
    thread::sleep(Duration::from_millis(300));
    let cell0 = c
        .cache(CacheClass::Chunks)
        .get(&key(1, ChunkKind::Derived { variant: 0 }, 0));
    drop(claim.publish(Ok(solid(4, 4))));
    rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    assert!(
        cell0.is_some(),
        "cell 0 (inputs complete) was not published before the read waited"
    );
    spawn.join();
}

/// Invariant I9 in both modes (the executor tests pass in both modes): a warm
/// `Pool` read spawns nothing.
#[test]
fn warm_pool_read_spawns_nothing() {
    let dec = Arc::new(Dec::default());
    let s = slide(
        vec![grid_level(Extent { w: 8, h: 8 }, 4, Idx::new(4))],
        Bl::warm(),
    );
    let spawn = CountSpawn::new();
    let c = core(
        dec,
        spawn.clone(),
        Limits::default(),
        Tuning::default(),
        32 << 20,
    );
    let rect = Rect::new(0, 0, 8, 8);
    let mut w = Window::new(PixelFormat::Rgb8, 8, 8);
    block_on(read(&c, job(&s, 0, rect), &mut w, Mode::Pool)).unwrap();
    let n = spawn.n.load(Ordering::SeqCst);
    block_on(read(&c, job(&s, 0, rect), &mut w, Mode::Pool)).unwrap();
    assert_eq!(
        spawn.n.load(Ordering::SeqCst),
        n,
        "a warm Pool read spawned a producer"
    );
    spawn.join();
}

/// A decoded chunk smaller than its paint is
/// clipped to the chunk (background elsewhere); the read does not fail.
#[test]
fn a_smaller_chunk_is_clipped_not_an_error() {
    let dec = Arc::new(Dec {
        shrink: Some(0),
        ..Dec::default()
    });
    let s = slide(
        vec![grid_level(Extent { w: 4, h: 4 }, 4, Idx::new(4))],
        Bl::warm(),
    );
    let spawn = CountSpawn::new();
    let c = core(
        dec,
        spawn.clone(),
        Limits::default(),
        Tuning::default(),
        32 << 20,
    );
    let mut w = Window::new(PixelFormat::Rgb8, 4, 4);
    let r = block_on(read(
        &c,
        job(&s, 0, Rect::new(0, 0, 4, 4)),
        &mut w,
        Mode::Caller,
    ));
    assert!(
        r.is_ok(),
        "a 2x2 chunk in a 4x4 cell failed the read: {r:?}"
    );
    assert_eq!(&w.buf[0..3], &pixel(0, 0, 0));
    assert_eq!(&w.buf[3 * 3..3 * 3 + 3], &[9, 8, 7]);
    spawn.join();
}

/// Every `Loc` is validated against `Limits` before any fetch. A stored input
/// of a synthesizer is not.
#[rstest::rstest]
#[case::tile_bytes(16, u64::MAX >> 40, 0..64, Limit::TileBytes)]
#[case::decode_pixels(1 << 20, 4, 0..1, Limit::DecodePixels)]
fn stored_input_locations_are_checked(
    #[case] tile_bytes: u64,
    #[case] decode_pixels: u64,
    #[case] range: Range<u64>,
    #[case] want: Limit,
) {
    let limits = Limits {
        tile_bytes: ByteSize::bytes(tile_bytes),
        decode_pixels: decode_pixels.min(Limits::default().decode_pixels),
        ..Limits::default()
    };
    let bad = Loc {
        blob: BlobId(0),
        ranges: smallvec![range],
        codec: 0,
        size: Size { w: 4, h: 4 },
    };
    {
        let dec = Arc::new(Dec::default());
        let s = mixed_slide(
            Mixed {
                read_rect: None,
                stored: Some(bad),
            },
            Bl::warm(),
        );
        let spawn = CountSpawn::new();
        let c = core(dec, spawn.clone(), limits, Tuning::default(), 32 << 20);
        let mut w = Window::new(PixelFormat::Rgb8, 4, 4);
        let r = block_on(read(
            &c,
            job(&s, 1, Rect::new(0, 0, 4, 4)),
            &mut w,
            Mode::Caller,
        ));
        assert!(
            matches!(r, Err(Error::LimitExceeded { limit, .. }) if limit == want),
            "{want:?}: a stored input passed its limit: {r:?}"
        );
        spawn.join();
    }
}

/// Hostile input: planning a placed level costs time linear in its items, not quadratic.
#[test]
fn plan_placed_is_not_quadratic() {
    let n: u32 = 1 << 14;
    let items: Arc<[Placed]> = (0..n)
        .map(|i| Placed {
            dst: Rect::new(i64::from(i % 128), i64::from(i / 128), 1, 1),
            src: Point::default(),
            chunk: u64::from(i),
        })
        .collect();
    let extent = Extent { w: 128, h: 128 };
    let lvl = level(
        extent,
        Size { w: 1, h: 1 },
        Layout::Placed {
            spatial: SpatialIndex::new(Arc::clone(&items)),
            items,
            index: Idx::new(1),
        },
    );
    let s = slide(vec![lvl], Bl::warm());
    let dec = Dec::default();
    let grid = slide(vec![grid_level(extent, 1, Idx::new(1))], Bl::warm());
    let rect = Rect::new(0, 0, 128, 128);
    let t = Instant::now();
    let p = plan::plan(
        &grid.desc,
        SlideId(7),
        0,
        0,
        rect,
        0,
        &dec,
        &Limits::default(),
    )
    .unwrap();
    let grid_t = t.elapsed();
    assert_eq!(p.steps.len(), n as usize);
    let t = Instant::now();
    let p = plan::plan(&s.desc, SlideId(7), 0, 0, rect, 0, &dec, &Limits::default()).unwrap();
    let placed_t = t.elapsed();
    assert_eq!(p.steps.len(), n as usize);
    eprintln!("{n} chunks: grid plan {grid_t:?}, placed plan {placed_t:?}");
    assert!(
        placed_t < grid_t * 50 + Duration::from_millis(50),
        "placed plan of {n} items took {placed_t:?}, grid {grid_t:?}"
    );
}

/// `MetaCache::new(0)` says it keeps nothing.
#[test]
fn a_metadata_cache_of_zero_keeps_nothing() {
    let cache = MetaCache::new(0);
    let blobs: Vec<Arc<dyn Blob>> = vec![Bl::warm()];
    let limits = Limits::default();
    let t = Tables::new(&blobs, &cache, SlideId(1), &limits);
    t.remember(BlobId(0), 0..8, Bytes::from_static(&[0; 8]));
    assert_eq!(cache.usage().0, 0, "a cache of 0 bytes kept a table");
}

/// Two chunks whose bytes are the same range (a writer that stores one blank tile once
/// and points every empty tile at it) are each fetched and decoded; an executor keeping one
/// slot per range of each tile.
#[test]
fn chunks_sharing_one_range_both_read() {
    let dec = Arc::new(Dec::default());
    let s = slide(
        vec![grid_level(
            Extent { w: 8, h: 4 },
            4,
            Arc::new(Idx {
                tile: 99,
                calls: AtomicUsize::new(0),
                panic: false,
            }),
        )],
        Bl::warm(),
    );
    let spawn = CountSpawn::new();
    let c = core(
        dec,
        spawn.clone(),
        Limits::default(),
        Tuning::default(),
        32 << 20,
    );
    let mut w = Window::new(PixelFormat::Rgb8, 8, 4);
    let r = block_on(read(
        &c,
        job(&s, 0, Rect::new(0, 0, 8, 4)),
        &mut w,
        Mode::Caller,
    ));
    assert!(r.is_ok(), "two chunks at one range: {r:?}");
    spawn.join();
}

/// Dropping a `Pool` read ends its producer. Here a multi-band read is dropped after its first
/// bands, while its producer waits in the third band's fetch; once that fetch ends, the producer
/// must stop instead of awaiting an ack forever, holding the slide and the core. The fetch is
/// gated, so the read cannot finish before it is dropped, however fast the producer runs.
#[test]
fn a_dropped_multi_band_pool_read_frees_its_producer() {
    // one 4 x 4 tile per band (48 bytes of RGB); tile 2 is at byte 2
    let blob = Bl::gated(2);
    let s = slide(
        vec![grid_level(Extent { w: 4, h: 16 }, 4, Idx::new(4))],
        Arc::clone(&blob) as Arc<dyn Blob>,
    );
    let spawn = CountSpawn::new();
    let tuning = Tuning {
        band_bytes: 48,
        ..Tuning::default()
    };
    let c = core(
        Arc::new(Dec::default()),
        spawn.clone(),
        Limits::default(),
        tuning,
        32 << 20,
    );
    let base = Arc::strong_count(&s);
    {
        let mut w = Window::new(PixelFormat::Rgb8, 4, 16);
        let mut fut = std::pin::pin!(read(
            &c,
            job(&s, 0, Rect::new(0, 0, 4, 16)),
            &mut w,
            Mode::Pool
        ));
        let mut cx = Context::from_waker(Waker::noop());
        // poll (each poll takes the bands ready and acks them) until the producer waits in the
        // gated fetch: the bands before it are then taken
        let t = Instant::now();
        while blob.entered.load(Ordering::SeqCst) == 0 {
            assert!(
                fut.as_mut().poll(&mut cx).is_pending(),
                "the read ended before its gated band"
            );
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "the producer never reached the gated band"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }
    // the read is gone: its producer ends its fetch, then must stop
    blob.release();
    let t = Instant::now();
    while Arc::strong_count(&s) != base {
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "the producer of a dropped read still holds the slide"
        );
        thread::sleep(Duration::from_millis(1));
    }
    spawn.join();
}

/// A blob of 4096 bytes that counts its fetches and never answers from memory.
struct CountBlob {
    gets: AtomicUsize,
    bytes: Bytes,
}

impl Blob for CountBlob {
    fn len(&self) -> u64 {
        self.bytes.len() as u64
    }
    fn version(&self) -> Option<Version> {
        None
    }
    fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
        None
    }
    fn get<'a>(&'a self, ranges: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        let out = ranges
            .iter()
            .map(|r| self.bytes.slice(r.start as usize..r.end as usize))
            .collect();
        Box::pin(std::future::ready(Ok(out)))
    }
}

/// Needs `wants` once, then locates every chunk.
struct NeedIdx {
    wants: Vec<Range<u64>>,
    calls: AtomicUsize,
}

impl ChunkIndex for NeedIdx {
    fn locate_many(
        &self,
        chunks: &[u64],
        _: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(PlanError::Need(plan::Need {
                wants: self.wants.iter().map(|r| (BlobId(0), r.clone())).collect(),
            }));
        }
        for &c in chunks {
            out.push(Some(loc(c, 4, 4)));
        }
        Ok(())
    }
}

/// I8: a `Need` is checked against `tile_table_bytes` before it is fetched; and two
/// identical wants in one `Need` are not an error.
#[rstest::rstest]
#[case::over_the_limit(vec![0..4096], 1024, false)]
#[case::twice_under_a_limit_for_once(vec![0..8, 0..8], 12, true)]
#[case::twice_the_same_range(vec![0..8, 0..8], 1 << 30, true)]
fn need_is_checked_before_it_is_fetched(
    #[case] wants: Vec<Range<u64>>,
    #[case] table_bytes: u64,
    #[case] ok: bool,
) {
    let blob = Arc::new(CountBlob {
        gets: AtomicUsize::new(0),
        bytes: Bytes::from(vec![1u8; 4096]),
    });
    let idx = Arc::new(NeedIdx {
        wants,
        calls: AtomicUsize::new(0),
    });
    let s = slide(
        vec![grid_level(Extent { w: 4, h: 4 }, 4, idx)],
        Arc::clone(&blob) as Arc<dyn Blob>,
    );
    let spawn = CountSpawn::new();
    let limits = Limits {
        tile_table_bytes: ByteSize::bytes(table_bytes),
        ..Limits::default()
    };
    let c = core(
        Arc::new(Dec::default()),
        spawn.clone(),
        limits,
        Tuning::default(),
        32 << 20,
    );
    let mut w = Window::new(PixelFormat::Rgb8, 4, 4);
    let r = block_on(read(
        &c,
        job(&s, 0, Rect::new(0, 0, 4, 4)),
        &mut w,
        Mode::Caller,
    ));
    if ok {
        assert!(r.is_ok(), "two identical wants: {r:?}");
    } else {
        assert!(
            matches!(
                r,
                Err(Error::LimitExceeded {
                    limit: Limit::TileTableBytes,
                    ..
                })
            ),
            "{r:?}"
        );
        assert_eq!(
            blob.gets.load(Ordering::SeqCst),
            0,
            "a 4 KiB table range was fetched before tile_table_bytes = 1024 was checked"
        );
    }
    spawn.join();
}

// ---------- cached chunks, placed plans and table bytes ----------

#[cfg(test)]
mod tables {
    use super::*;

    /// I9 in `Pool` mode for `chunk` (read_tile): a cached chunk starts no producer, as
    /// `pool_drive` does (`warm_pool_read_spawns_nothing`).
    #[test]
    fn warm_pool_chunk_spawns_nothing() {
        let dec = Arc::new(Dec::default());
        let s = slide(
            vec![grid_level(Extent { w: 8, h: 8 }, 4, Idx::new(4))],
            Bl::warm(),
        );
        let spawn = CountSpawn::new();
        let c = core(
            dec,
            spawn.clone(),
            Limits::default(),
            Tuning::default(),
            32 << 20,
        );
        block_on(chunk(&c, &s, 0, 0, 0, Mode::Caller)).unwrap();
        let n = spawn.n.load(Ordering::SeqCst);
        block_on(chunk(&c, &s, 0, 0, 0, Mode::Pool)).unwrap();
        spawn.join();
        assert_eq!(
            spawn.n.load(Ordering::SeqCst),
            n,
            "a warm Pool chunk spawned a producer"
        );
    }

    fn placed_plan_time(items: Vec<Placed>, extent: Extent, rect: Rect) -> Duration {
        let n = items.len();
        let items: Arc<[Placed]> = items.into();
        let lvl = level(
            extent,
            Size { w: 1, h: 1 },
            Layout::Placed {
                spatial: SpatialIndex::new(Arc::clone(&items)),
                items,
                index: Idx::new(1),
            },
        );
        let s = slide(vec![lvl], Bl::warm());
        let dec = Dec::default();
        let t = Instant::now();
        let p = plan::plan(&s.desc, SlideId(7), 0, 0, rect, 0, &dec, &Limits::default()).unwrap();
        let took = t.elapsed();
        assert_eq!(p.steps.len(), n);
        took
    }

    fn column(n: u32) -> Duration {
        let items: Vec<Placed> = (0..n)
            .map(|i| Placed {
                dst: Rect::new(0, i64::from(i), 1, 1),
                src: Point::default(),
                chunk: u64::from(i),
            })
            .collect();
        placed_plan_time(
            items,
            Extent {
                w: 1,
                h: u64::from(n),
            },
            Rect::new(0, 0, 1, n),
        )
    }

    /// Hostile input: `any_overlap` sweeps along x, so items that share their x range (one column,
    /// or full-width rows) all stay "open" and each item is compared with every earlier one. Four
    /// times the items should cost about four times the time, not sixteen. The square layout of
    /// `plan_placed_is_not_quadratic` is printed for comparison.
    #[test]
    fn plan_placed_column_is_not_quadratic() {
        let n: u32 = 1 << 14;
        let square: Vec<Placed> = (0..n)
            .map(|i| Placed {
                dst: Rect::new(i64::from(i % 128), i64::from(i / 128), 1, 1),
                src: Point::default(),
                chunk: u64::from(i),
            })
            .collect();
        let sq = placed_plan_time(square, Extent { w: 128, h: 128 }, Rect::new(0, 0, 128, 128));
        let small = column(n / 4);
        let big = column(n);
        eprintln!(
            "square of {n} {sq:?}; column of {} {small:?}; column of {n} {big:?}",
            n / 4
        );
        assert!(
            big < small * 8 + Duration::from_millis(20),
            "a column of {n} placed items took {big:?}, of {} items {small:?}",
            n / 4
        );
    }

    /// Two pieces; each asks for 400 table bytes of its own before naming its inputs (none).
    struct TwoTables;

    impl Synthesize for TwoTables {
        fn pieces(&self, _: Rect, out: &mut Vec<Rect>) {
            out.push(Rect::new(0, 0, 4, 4));
            out.push(Rect::new(4, 0, 4, 4));
        }
        fn key(&self, _: Rect) -> DerivedKey {
            DerivedKey::Uncached
        }
        fn inputs(
            &self,
            piece: Rect,
            t: &Tables<'_>,
        ) -> std::result::Result<Vec<Input>, PlanError> {
            let at = if piece.x == 0 { 0 } else { 400 };
            t.bytes(BlobId(0), at..at + 400)?;
            Ok(Vec::new())
        }
        fn compose(&self, piece: Rect, _: &[Arc<Chunk>], _: &DecodeCx<'_>) -> Result<Chunk> {
            Ok(solid(piece.w, piece.h))
        }
    }

    /// The pinned and parsed table bytes of a slide are bounded by `tile_table_bytes`.
    /// A read that needs 800 bytes of tables passes a limit of 1,000. `satisfy` pins each range
    /// and `remember`s it in the metadata cache, and `Tables::within` adds both: the first
    /// range counts twice and the second pin sees 1,200.
    #[test]
    fn table_bytes_are_counted_once() {
        let s = slide(
            vec![level(
                Extent { w: 8, h: 4 },
                Size { w: 4, h: 4 },
                Layout::Derived(Arc::new(TwoTables)),
            )],
            Bl::gated(9999),
        );
        let limits = Limits {
            tile_table_bytes: ByteSize::bytes(1000),
            ..Limits::default()
        };
        let c = core(
            Arc::new(Dec::default()),
            CountSpawn::new(),
            limits,
            Tuning::default(),
            32 << 20,
        );
        let mut w = Window::new(PixelFormat::Rgb8, 8, 4);
        let got = block_on(read(
            &c,
            job(&s, 0, Rect::new(0, 0, 8, 4)),
            &mut w,
            Mode::Caller,
        ));
        assert!(
            got.is_ok(),
            "800 bytes of tables under a limit of 1,000: {got:?}"
        );
    }

    /// One piece per 4x4 cell, each asking for one table byte at its own offset.
    struct OneNeed;

    impl Synthesize for OneNeed {
        fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
            let x0 = rect.x.div_euclid(4);
            let x1 = (rect.x + i64::from(rect.w) + 3).div_euclid(4);
            for cx in x0.max(0)..x1 {
                out.push(Rect::new(cx * 4, 0, 4, 4));
            }
        }
        fn key(&self, _: Rect) -> DerivedKey {
            DerivedKey::Uncached
        }
        fn inputs(
            &self,
            piece: Rect,
            t: &Tables<'_>,
        ) -> std::result::Result<Vec<Input>, PlanError> {
            let at = u64::try_from(piece.x).unwrap_or(0);
            t.bytes(BlobId(0), at..at + 1)?;
            Ok(Vec::new())
        }
        fn compose(&self, piece: Rect, _: &[Arc<Chunk>], _: &DecodeCx<'_>) -> Result<Chunk> {
            Ok(solid(piece.w, piece.h))
        }
    }

    /// One piece per 4x4 cell, made by a nested read of level 1 at the same place.
    struct ReadsBelow;

    impl Synthesize for ReadsBelow {
        fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
            OneNeed.pieces(rect, out);
        }
        fn key(&self, _: Rect) -> DerivedKey {
            DerivedKey::Uncached
        }
        fn inputs(
            &self,
            piece: Rect,
            _: &Tables<'_>,
        ) -> std::result::Result<Vec<Input>, PlanError> {
            Ok(vec![Input::Read {
                level: 1,
                rect: piece,
                alpha: false,
                reduce: 0,
                fallback: false,
            }])
        }
        fn compose(&self, piece: Rect, _: &[Arc<Chunk>], _: &DecodeCx<'_>) -> Result<Chunk> {
            Ok(solid(piece.w, piece.h))
        }
    }

    // A read of four pieces, each made by a nested read that needs one round, does not cost
    // four `plan_rounds`: each nested read keeps its own `Tables`, so its own rounds, and it
    // passes at `plan_rounds = 2` (see `nine_nested_reads_each_one_round_under_default_limits`).

    /// A one-chunk read whose index first needs `n` distinct table bytes in one round.
    fn need_read_time(n: u64) -> Duration {
        let blob = Arc::new(CountBlob {
            gets: AtomicUsize::new(0),
            bytes: Bytes::from(vec![1u8; n as usize + 8]),
        });
        let idx = Arc::new(NeedIdx {
            wants: (0..n).map(|i| i..i + 1).collect(),
            calls: AtomicUsize::new(0),
        });
        let s = slide(vec![grid_level(Extent { w: 4, h: 4 }, 4, idx)], blob);
        let c = core(
            Arc::new(Dec::default()),
            CountSpawn::new(),
            Limits::default(),
            Tuning::default(),
            256 << 20,
        );
        let mut w = Window::new(PixelFormat::Rgb8, 4, 4);
        let t = Instant::now();
        block_on(read(
            &c,
            job(&s, 0, Rect::new(0, 0, 4, 4)),
            &mut w,
            Mode::Caller,
        ))
        .unwrap();
        t.elapsed()
    }

    /// Hostile input: one need round names `n` table ranges (one need
    /// per round, all missing bytes). `satisfy` de-duplicates them; with `Vec::contains`
    /// that would be quadratic in `n`: 16 times the wants should cost about 16 times the
    /// time, not 256.
    #[test]
    fn one_need_round_is_linear_in_its_wants() {
        let small = need_read_time(1 << 12);
        let big = need_read_time(1 << 16);
        eprintln!("4,096 wants {small:?}, 65,536 wants {big:?}");
        assert!(
            big < small * 40 + Duration::from_millis(100),
            "16x the wants took {big:?} against {small:?}"
        );
    }

    /// Every 4x4 cell of a derived level is made by a nested read of level 0 at the same place.
    struct AllReads;

    impl Synthesize for AllReads {
        fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
            OneNeed.pieces(rect, out);
        }
        fn key(&self, piece: Rect) -> DerivedKey {
            DerivedKey::Chunk(u64::try_from(piece.x / 4).unwrap_or(0))
        }
        fn inputs(
            &self,
            piece: Rect,
            _: &Tables<'_>,
        ) -> std::result::Result<Vec<Input>, PlanError> {
            Ok(vec![Input::Read {
                level: 0,
                rect: piece,
                alpha: false,
                reduce: 0,
                fallback: false,
            }])
        }
        fn compose(&self, piece: Rect, _: &[Arc<Chunk>], _: &DecodeCx<'_>) -> Result<Chunk> {
            Ok(solid(piece.w, piece.h))
        }
    }

    /// Invariant I3, the case `composable_piece_is_published_before_a_wait` does not cover: cell 0
    /// gets its input from a nested read too. `fill_reads` runs every pending nested read in one
    /// pass, so after cell 0's nested read completes the read goes on into cell 1's nested read,
    /// which waits for chunk 1 of level 0 (claimed by this test), with cell 0 complete and
    /// unpublished.
    #[test]
    fn a_piece_completed_by_a_nested_read_is_published_before_the_next_wait() {
        let extent = Extent { w: 64, h: 64 };
        let s = slide(
            vec![
                grid_level(extent, 4, Idx::new(4)),
                level(
                    extent,
                    Size { w: 4, h: 4 },
                    Layout::Derived(Arc::new(AllReads)),
                ),
            ],
            Bl::warm(),
        );
        let spawn = CountSpawn::new();
        let tuning = Tuning::default();
        let c = core(
            Arc::new(Dec::default()),
            spawn.clone(),
            Limits::default(),
            tuning,
            32 << 20,
        );
        let crate::core::cache::Claimed::Mine(claim) =
            c.cache(CacheClass::Chunks)
                .claim(key(0, ChunkKind::Pixels { reduce: 0 }, 1))
        else {
            panic!("first claim");
        };
        let rx = read_on_thread(&c, &s, 1, Rect::new(0, 0, 8, 4), Mode::Caller);
        thread::sleep(Duration::from_millis(300));
        let cell0 = c
            .cache(CacheClass::Chunks)
            .get(&key(1, ChunkKind::Derived { variant: 0 }, 0));
        drop(claim.publish(Ok(solid(4, 4))));
        rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        assert!(
            cell0.is_some(),
            "cell 0 (completed by its nested read) was not published before the read waited"
        );
        spawn.join();
    }
}

// ---------- nested reads, one per pass ----------

#[cfg(test)]
mod nested_reads {
    use super::*;

    fn cells_along_x(rect: Rect, out: &mut Vec<Rect>) {
        let x0 = rect.x.div_euclid(4);
        let x1 = (rect.x + i64::from(rect.w) + 3).div_euclid(4);
        for cx in x0.max(0)..x1 {
            out.push(Rect::new(cx * 4, 0, 4, 4));
        }
    }

    /// Every 4x4 cell is made by a nested read of level 0 at the same place. Compose sleeps
    /// `sleep` and records the most composes running at once.
    struct NestedCells {
        sleep: Duration,
        now: AtomicUsize,
        most: AtomicUsize,
        composed: AtomicUsize,
    }

    impl NestedCells {
        fn new(sleep: Duration) -> Arc<NestedCells> {
            Arc::new(NestedCells {
                sleep,
                now: AtomicUsize::new(0),
                most: AtomicUsize::new(0),
                composed: AtomicUsize::new(0),
            })
        }
    }

    impl Synthesize for NestedCells {
        fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
            cells_along_x(rect, out);
        }
        fn key(&self, _: Rect) -> DerivedKey {
            DerivedKey::Uncached
        }
        fn inputs(
            &self,
            piece: Rect,
            _: &Tables<'_>,
        ) -> std::result::Result<Vec<Input>, PlanError> {
            Ok(vec![Input::Read {
                level: 0,
                rect: piece,
                alpha: false,
                reduce: 0,
                fallback: false,
            }])
        }
        fn compose(&self, piece: Rect, _: &[Arc<Chunk>], _: &DecodeCx<'_>) -> Result<Chunk> {
            let n = self.now.fetch_add(1, Ordering::SeqCst) + 1;
            self.most.fetch_max(n, Ordering::SeqCst);
            if !self.sleep.is_zero() {
                thread::sleep(self.sleep);
            }
            self.now.fetch_sub(1, Ordering::SeqCst);
            self.composed.fetch_add(1, Ordering::SeqCst);
            Ok(solid(piece.w, piece.h))
        }
    }

    fn nested_slide(cells: u32, synth: Arc<NestedCells>) -> Arc<SlideState> {
        let extent = Extent {
            w: u64::from(cells) * 4,
            h: 4,
        };
        slide(
            vec![
                grid_level(extent, 4, Idx::new(4)),
                level(extent, Size { w: 4, h: 4 }, Layout::Derived(synth)),
            ],
            Bl::warm(),
        )
    }

    // Invariant I3: with one nested read per pass, each compose is a batch of one, awaited
    // before the next nested read may wait, so the composes of a derived read run one at a
    // time (8 composes of 60 ms: at most 1 at once).

    fn nested_read_time(cells: u32) -> Duration {
        let synth = NestedCells::new(Duration::ZERO);
        let s = nested_slide(cells, synth);
        let spawn = CountSpawn::new();
        let c = core(
            Arc::new(Dec::default()),
            spawn.clone(),
            Limits::default(),
            Tuning::default(),
            64 << 20,
        );
        let mut w = Window::new(PixelFormat::Rgb8, cells * 4, 4);
        let t = Instant::now();
        block_on(read(
            &c,
            job(&s, 1, Rect::new(0, 0, cells * 4, 4)),
            &mut w,
            Mode::Caller,
        ))
        .unwrap();
        let took = t.elapsed();
        spawn.join();
        took
    }

    /// One nested read per pass: every pass rescans every item (expand, locate, fetch,
    /// decode, compose, fill_reads collects every pending input), so `k` nested pieces cost
    /// `k` passes of `O(k)`.
    #[test]
    fn a_read_of_many_nested_pieces_is_not_quadratic() {
        let small = nested_read_time(1 << 10);
        let big = nested_read_time(1 << 13);
        eprintln!("1,024 nested pieces {small:?}, 8,192 {big:?}");
        assert!(
            big < small * 20 + Duration::from_millis(100),
            "8x the pieces took {big:?} against {small:?}"
        );
    }

    /// One piece per 4x4 cell, each asking for one table byte at its own offset (as
    /// `need_read_time`).
    struct OneByte;

    impl Synthesize for OneByte {
        fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
            cells_along_x(rect, out);
        }
        fn key(&self, _: Rect) -> DerivedKey {
            DerivedKey::Uncached
        }
        fn inputs(
            &self,
            piece: Rect,
            t: &Tables<'_>,
        ) -> std::result::Result<Vec<Input>, PlanError> {
            let at = u64::try_from(piece.x).unwrap_or(0);
            t.bytes(BlobId(0), at..at + 1)?;
            Ok(Vec::new())
        }
        fn compose(&self, piece: Rect, _: &[Arc<Chunk>], _: &DecodeCx<'_>) -> Result<Chunk> {
            Ok(solid(piece.w, piece.h))
        }
    }

    /// One piece per 4x4 cell, a nested read of level 1 at the same place.
    struct ReadsOneByte;

    impl Synthesize for ReadsOneByte {
        fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
            cells_along_x(rect, out);
        }
        fn key(&self, _: Rect) -> DerivedKey {
            DerivedKey::Uncached
        }
        fn inputs(
            &self,
            piece: Rect,
            _: &Tables<'_>,
        ) -> std::result::Result<Vec<Input>, PlanError> {
            Ok(vec![Input::Read {
                level: 1,
                rect: piece,
                alpha: false,
                reduce: 0,
                fallback: false,
            }])
        }
        fn compose(&self, piece: Rect, _: &[Arc<Chunk>], _: &DecodeCx<'_>) -> Result<Chunk> {
            Ok(solid(piece.w, piece.h))
        }
    }

    /// With default limits, a derived read of 9 pieces whose
    /// nested reads each need one (different) round of tables, as a composed Deep Zoom level
    /// over NDPI on a store would (NDPI asks for the offsets of the blocks in view),
    /// passes: each nested read keeps its own count of rounds, so 9 nested reads of one round
    /// each stay under `plan_rounds` (8).
    #[test]
    fn nine_nested_reads_each_one_round_under_default_limits() {
        let extent = Extent { w: 36, h: 4 };
        let tile = Size { w: 4, h: 4 };
        let s = slide(
            vec![
                grid_level(extent, 4, Idx::new(4)),
                level(extent, tile, Layout::Derived(Arc::new(OneByte))),
                level(extent, tile, Layout::Derived(Arc::new(ReadsOneByte))),
            ],
            Bl::gated(9999),
        );
        let spawn = CountSpawn::new();
        let c = core(
            Arc::new(Dec::default()),
            spawn.clone(),
            Limits::default(),
            Tuning::default(),
            32 << 20,
        );
        let mut w = Window::new(PixelFormat::Rgb8, 36, 4);
        let got = block_on(read(
            &c,
            job(&s, 2, Rect::new(0, 0, 36, 4)),
            &mut w,
            Mode::Caller,
        ));
        spawn.join();
        eprintln!("{got:?}");
        assert!(
            got.is_ok(),
            "9 legitimate rounds under plan_rounds = 8: {got:?}"
        );
    }
}

// ---------- nested pieces at scale ----------

#[cfg(test)]
mod nested_pieces {
    use super::*;

    fn cells(rect: Rect, out: &mut Vec<Rect>) {
        let x0 = rect.x.div_euclid(4);
        let x1 = (rect.x + i64::from(rect.w) + 3).div_euclid(4);
        for cx in x0.max(0)..x1 {
            out.push(Rect::new(cx * 4, 0, 4, 4));
        }
    }

    /// One piece per 4x4 cell. Inputs: a nested read of level 0 at the cell, preceded (or
    /// followed) by stored chunk `16 + cell` of level 0 when `stored` is set. Compose sleeps,
    /// counts, and fails for cell `fail_at`.
    struct Nested {
        sleep: Duration,
        keyed: bool,
        stored: Option<bool>,
        fail_at: Option<i64>,
        composed: AtomicUsize,
    }

    impl Nested {
        fn new(keyed: bool) -> Nested {
            Nested {
                sleep: Duration::ZERO,
                keyed,
                stored: None,
                fail_at: None,
                composed: AtomicUsize::new(0),
            }
        }
    }

    impl Synthesize for Nested {
        fn pieces(&self, rect: Rect, out: &mut Vec<Rect>) {
            cells(rect, out);
        }
        fn key(&self, piece: Rect) -> DerivedKey {
            if self.keyed {
                DerivedKey::Chunk(u64::try_from(piece.x / 4).unwrap_or(0))
            } else {
                DerivedKey::Uncached
            }
        }
        fn inputs(
            &self,
            piece: Rect,
            _: &Tables<'_>,
        ) -> std::result::Result<Vec<Input>, PlanError> {
            let read = Input::Read {
                level: 0,
                rect: piece,
                alpha: false,
                reduce: 0,
                fallback: false,
            };
            let Some(first) = self.stored else {
                return Ok(vec![read]);
            };
            let cell = u64::try_from(piece.x / 4).unwrap_or(0);
            let stored = Input::Stored {
                level: 0,
                kind: ChunkKind::Pixels { reduce: 0 },
                index: 16 + cell,
                loc: loc(1000 + cell, 4, 4),
            };
            Ok(if first {
                vec![stored, read]
            } else {
                vec![read, stored]
            })
        }
        fn compose(&self, piece: Rect, _: &[Arc<Chunk>], _: &DecodeCx<'_>) -> Result<Chunk> {
            if !self.sleep.is_zero() {
                thread::sleep(self.sleep);
            }
            self.composed.fetch_add(1, Ordering::SeqCst);
            if self.fail_at == Some(piece.x / 4) {
                return Err(crate::core::error::corrupt(
                    crate::core::error::CorruptKind::Inconsistent,
                    "this compose fails",
                ));
            }
            Ok(solid(piece.w, piece.h))
        }
    }

    /// Level 0: a grid of 4x4 tiles, `w` x 64. Level 1: derived from `synth`.
    fn two_levels(w: u64, synth: Arc<Nested>, blob: Arc<dyn Blob>) -> Arc<SlideState> {
        let extent = Extent { w, h: 64 };
        slide(
            vec![
                grid_level(extent, 4, Idx::new(4)),
                level(extent, Size { w: 4, h: 4 }, Layout::Derived(synth)),
            ],
            blob,
        )
    }

    fn piece(cell: u64) -> ChunkKey {
        key(1, ChunkKind::Derived { variant: 0 }, cell)
    }

    fn timed(cells_n: u32, mode: Mode) -> Duration {
        let s = two_levels(
            u64::from(cells_n) * 4,
            Arc::new(Nested::new(false)),
            Bl::warm(),
        );
        let spawn = CountSpawn::new();
        let c = core(
            Arc::new(Dec::default()),
            spawn.clone(),
            Limits::default(),
            Tuning::default(),
            256 << 20,
        );
        let mut w = Window::new(PixelFormat::Rgb8, cells_n * 4, 4);
        let t = Instant::now();
        block_on(read(
            &c,
            job(&s, 1, Rect::new(0, 0, cells_n * 4, 4)),
            &mut w,
            mode,
        ))
        .unwrap();
        let took = t.elapsed();
        spawn.join();
        took
    }

    /// Larger than `a_read_of_many_nested_pieces_is_not_quadratic`: 8x the pieces cost about 8x the
    /// time, in both modes.
    #[test]
    fn nested_pieces_scale_linearly() {
        for mode in [Mode::Caller, Mode::Pool] {
            let a = timed(1 << 13, mode);
            let b = timed(1 << 16, mode);
            eprintln!("{mode:?}: 8,192 nested pieces {a:?}, 65,536 {b:?}");
            assert!(
                b < a * 14 + Duration::from_millis(100),
                "{mode:?}: 8x the pieces took {b:?} against {a:?}"
            );
        }
    }

    /// The scan left in `compose_some(.., Some(i))`: 262,144 pieces. Ignored: run by hand.
    #[test]
    #[ignore = "timing record, run by hand"]
    fn nested_pieces_262144() {
        let a = timed(1 << 15, Mode::Caller);
        let b = timed(1 << 18, Mode::Caller);
        eprintln!("Caller: 32,768 nested pieces {a:?}, 262,144 {b:?}");
    }

    /// I3 in `Pool` mode (`a_piece_completed_by_a_nested_read_is_published_before_the_next_wait` is
    /// `Caller` only): cell 0 is completed by its nested read and is published before cell 1's
    /// nested read waits for chunk 1 of level 0, claimed by the test.
    #[test]
    fn pool_mode_publishes_a_nested_piece_before_the_next_wait() {
        let s = two_levels(64, Arc::new(Nested::new(true)), Bl::warm());
        let spawn = CountSpawn::new();
        let c = core(
            Arc::new(Dec::default()),
            spawn.clone(),
            Limits::default(),
            Tuning::default(),
            32 << 20,
        );
        let crate::core::cache::Claimed::Mine(claim) =
            c.cache(CacheClass::Chunks)
                .claim(key(0, ChunkKind::Pixels { reduce: 0 }, 1))
        else {
            panic!("first claim");
        };
        let rx = read_on_thread(&c, &s, 1, Rect::new(0, 0, 8, 4), Mode::Pool);
        thread::sleep(Duration::from_millis(300));
        let cell0 = c.cache(CacheClass::Chunks).get(&piece(0));
        drop(claim.publish(Ok(solid(4, 4))));
        rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        spawn.join();
        assert!(cell0.is_some(), "Pool: cell 0 unpublished during the wait");
    }

    /// I3 with a mixed piece: each cell needs a stored chunk and a nested read (both orders).
    /// Cells 0 and 2 complete; cell 1's nested read waits for chunk 1 of level 0. Cell 0 must be
    /// in the cache while the read waits, and nothing of cell 2 yet (its nested read is after).
    #[test]
    fn mixed_piece_is_published_before_the_next_wait() {
        for stored_first in [true, false] {
            for mode in [Mode::Caller, Mode::Pool] {
                let synth = Arc::new(Nested {
                    stored: Some(stored_first),
                    ..Nested::new(true)
                });
                let s = two_levels(64, synth, Bl::warm());
                let spawn = CountSpawn::new();
                let tuning = Tuning::default();
                let c = core(
                    Arc::new(Dec::default()),
                    spawn.clone(),
                    Limits::default(),
                    tuning,
                    32 << 20,
                );
                let crate::core::cache::Claimed::Mine(claim) = c
                    .cache(CacheClass::Chunks)
                    .claim(key(0, ChunkKind::Pixels { reduce: 0 }, 1))
                else {
                    panic!("first claim");
                };
                let rx = read_on_thread(&c, &s, 1, Rect::new(0, 0, 12, 4), mode);
                thread::sleep(Duration::from_millis(300));
                let cell0 = c.cache(CacheClass::Chunks).get(&piece(0));
                drop(claim.publish(Ok(solid(4, 4))));
                rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
                spawn.join();
                assert!(
                    cell0.is_some(),
                    "{mode:?} stored first {stored_first}: cell 0 unpublished during the wait"
                );
                for cell in 0..3 {
                    assert!(c.cache(CacheClass::Chunks).get(&piece(cell)).is_some());
                }
            }
        }
    }

    /// Cancellation: a dropped `Pool` read whose pieces have no waiter abandons them.
    /// 64 nested pieces, compose 10 ms each; the read is dropped after 60 ms. Records how many
    /// composes ran after the drop.
    #[test]
    fn a_dropped_pool_read_stops_its_nested_reads() {
        let synth = Arc::new(Nested {
            sleep: Duration::from_millis(10),
            ..Nested::new(false)
        });
        let s = two_levels(256, Arc::clone(&synth), Bl::warm());
        let spawn = CountSpawn::new();
        let c = core(
            Arc::new(Dec::default()),
            spawn.clone(),
            Limits::default(),
            Tuning::default(),
            32 << 20,
        );
        let mut w = Window::new(PixelFormat::Rgb8, 256, 4);
        let mut reading = Box::pin(read(
            &c,
            job(&s, 1, Rect::new(0, 0, 256, 4)),
            &mut w,
            Mode::Pool,
        ));
        assert!(
            reading
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        thread::sleep(Duration::from_millis(60));
        let at_drop = synth.composed.load(Ordering::SeqCst);
        drop(reading);
        let t = Instant::now();
        spawn.join();
        let done = synth.composed.load(Ordering::SeqCst);
        eprintln!(
            "{at_drop} composed at the drop, {done} in all; producer ran {:?} after the drop",
            t.elapsed()
        );
        assert!(
            done < at_drop + 8,
            "a dropped read went on with {} nested pieces nobody waits for",
            done - at_drop
        );
    }

    /// A compose that fails inside `fill_reads`: every claim of the read is resolved after it
    /// returns (a new claim of any piece is `Mine`, not `Theirs`), and records which pieces
    /// reached the cache.
    #[test]
    fn a_failed_nested_compose_leaves_no_claim_open() {
        for mode in [Mode::Caller, Mode::Pool] {
            let synth = Arc::new(Nested {
                fail_at: Some(1),
                ..Nested::new(true)
            });
            let s = two_levels(64, Arc::clone(&synth), Bl::warm());
            let spawn = CountSpawn::new();
            let c = core(
                Arc::new(Dec::default()),
                spawn.clone(),
                Limits::default(),
                Tuning::default(),
                32 << 20,
            );
            let mut w = Window::new(PixelFormat::Rgb8, 16, 4);
            let got = block_on(read(&c, job(&s, 1, Rect::new(0, 0, 16, 4)), &mut w, mode));
            spawn.join();
            assert!(got.is_err(), "{mode:?}: {got:?}");
            let cached: Vec<bool> = (0..4)
                .map(|cell| c.cache(CacheClass::Chunks).get(&piece(cell)).is_some())
                .collect();
            eprintln!(
                "{mode:?}: {got:?}; composed {}, cached {cached:?}",
                synth.composed.load(Ordering::SeqCst)
            );
            for cell in [1, 2, 3] {
                match c.cache(CacheClass::Chunks).claim(piece(cell)) {
                    crate::core::cache::Claimed::Mine(_) => {}
                    crate::core::cache::Claimed::Hit(_) => {}
                    crate::core::cache::Claimed::Theirs(_) => {
                        panic!("{mode:?}: the claim of cell {cell} is still open")
                    }
                }
            }
        }
    }
    /// I3 for a piece that is not the first item: cells 0 and 1 complete by their nested reads,
    /// cell 2's waits for chunk 2 of level 0. Cells 0 and 1 must be in the cache during the wait.
    #[test]
    fn every_completed_nested_piece_is_published_before_the_next_wait() {
        for mode in [Mode::Caller, Mode::Pool] {
            let s = two_levels(64, Arc::new(Nested::new(true)), Bl::warm());
            let spawn = CountSpawn::new();
            let tuning = Tuning::default();
            let c = core(
                Arc::new(Dec::default()),
                spawn.clone(),
                Limits::default(),
                tuning,
                32 << 20,
            );
            let crate::core::cache::Claimed::Mine(claim) =
                c.cache(CacheClass::Chunks)
                    .claim(key(0, ChunkKind::Pixels { reduce: 0 }, 2))
            else {
                panic!("first claim");
            };
            let rx = read_on_thread(&c, &s, 1, Rect::new(0, 0, 16, 4), mode);
            thread::sleep(Duration::from_millis(300));
            let early: Vec<bool> = (0..2)
                .map(|cell| c.cache(CacheClass::Chunks).get(&piece(cell)).is_some())
                .collect();
            drop(claim.publish(Ok(solid(4, 4))));
            rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
            spawn.join();
            assert_eq!(
                early,
                vec![true, true],
                "{mode:?}: cells 0 and 1 during the wait"
            );
        }
    }

    /// Nested pieces at 65,536 and 262,144, both modes. Ignored: run by hand in an optimised build.
    #[test]
    #[ignore = "timing record, run by hand"]
    fn nested_pieces_65536_and_262144() {
        for mode in [Mode::Caller, Mode::Pool] {
            let a = timed(1 << 13, mode);
            let b = timed(1 << 16, mode);
            let d = timed(1 << 18, mode);
            eprintln!("{mode:?}: 8,192 {a:?}, 65,536 {b:?}, 262,144 {d:?}");
        }
    }

    /// utime + stime of this process, in clock ticks.
    fn cpu_ticks() -> u64 {
        let s = std::fs::read_to_string("/proc/self/stat").unwrap();
        let rest = &s[s.rfind(')').unwrap() + 2..];
        let f: Vec<&str> = rest.split_whitespace().collect();
        f[11].parse::<u64>().unwrap() + f[12].parse::<u64>().unwrap()
    }

    /// A dropped `Pool` read abandons only what no one waits for. Piece 3 has a
    /// waiter (the test) and still needs its nested read when the read is dropped: the producer
    /// must still produce it, and must not spin.
    #[test]
    fn a_dropped_pool_read_runs_the_nested_read_another_waits_for() {
        let synth = Arc::new(Nested {
            sleep: Duration::from_millis(100),
            ..Nested::new(true)
        });
        let s = two_levels(16, Arc::clone(&synth), Bl::warm());
        let spawn = CountSpawn::new();
        let c = core(
            Arc::new(Dec::default()),
            spawn.clone(),
            Limits::default(),
            Tuning::default(),
            32 << 20,
        );
        let mut w = Window::new(PixelFormat::Rgb8, 16, 4);
        let mut reading = Box::pin(read(
            &c,
            job(&s, 1, Rect::new(0, 0, 16, 4)),
            &mut w,
            Mode::Pool,
        ));
        assert!(
            reading
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        thread::sleep(Duration::from_millis(30));
        let crate::core::cache::Claimed::Theirs(mut waiter) =
            c.cache(CacheClass::Chunks).claim(piece(3))
        else {
            panic!("the producer owns piece 3");
        };
        drop(reading);
        let (t, cpu0) = (Instant::now(), cpu_ticks());
        let mut got = None;
        while t.elapsed() < Duration::from_secs(3) {
            if let Poll::Ready(o) =
                std::pin::Pin::new(&mut waiter).poll(&mut Context::from_waker(Waker::noop()))
            {
                got = Some(o);
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let (waited, cpu) = (t.elapsed(), cpu_ticks() - cpu0);
        drop(waiter);
        spawn.join();
        let what = match &got {
            None => "no answer",
            Some(crate::core::cache::Outcome::Ready(_)) => "ready",
            Some(crate::core::cache::Outcome::Failed(_)) => "failed",
            Some(crate::core::cache::Outcome::Abandoned) => "abandoned",
        };
        eprintln!(
            "piece 3 {what} after {waited:?}; {cpu} CPU ticks meanwhile; composed {}",
            synth.composed.load(Ordering::SeqCst)
        );
        assert_eq!(what, "ready", "piece 3, which the test waits for");
    }
}
