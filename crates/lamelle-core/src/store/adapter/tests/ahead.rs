//! What a scan of a slide in a store asks for and decodes before its reads, by the amount of
//! [`StoreOptions::readahead`](crate::StoreOptions::readahead).

use std::{
    ops::Range,
    pin::pin,
    sync::{
        Arc, Barrier,
        atomic::{AtomicI64, Ordering},
    },
    task::{Context, Waker},
    time::{Duration, Instant},
};

use lamelle_testkit::{
    faults::wait_for,
    slides::{pixel, tiff_bytes},
};
use rstest::rstest;

use crate::{
    ByteSize, Location, ReadRequest, Slide, StoreOptions,
    api::Engine,
    core::{task::block_on, tuning::Tuning},
    store::{
        DiskCache,
        adapter::faulty::{Fault, Faulty, counted, engine_over, engine_over_unprefetched},
    },
};

const SIDE: i64 = 256;
/// Windows in a column of the slide.
const ROWS: i64 = 16;
/// The chunks of one window.
const CHUNKS: u64 = 16;

/// How the slide is opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum By {
    Url,
    /// The client of the caller.
    Client,
    /// The directory of the caller, of which nothing tells that it is in a store.
    Dir,
}

/// [`scan_by`] a URL.
fn scan(readahead: ByteSize, look_ahead: bool, windows: i64) -> (Engine, Slide, Arc<Faulty>) {
    scan_by(By::Url, readahead, look_ahead, windows)
}

/// The slide in a store that takes 3 ms to answer, and the first `windows` windows of its columns
/// read one after the other. The rows of a column are far apart in the file: its own readahead brings
/// few of them.
fn scan_by(
    by: By,
    readahead: ByteSize,
    look_ahead: bool,
    windows: i64,
) -> (Engine, Slide, Arc<Faulty>) {
    let store = Faulty::new();
    store.put("grid.tif", tiff_bytes(2048, 4096, 64));
    store.sticky(Some(Fault::Slow(Duration::from_millis(3))));
    let tuning = Tuning {
        look_ahead,
        ..Tuning::default()
    };
    // blocks of 64 KiB: the slide takes hundreds of them
    let opts = counted()
        .readahead(readahead)
        .max_block_bytes(ByteSize::kib(64));
    let builder = Engine::builder().threads(2).store(opts).tuning(tuning);
    let engine = builder.build().unwrap();
    let location = match by {
        By::Url => {
            let client = engine.remotes().with_client("mem://b", store.clone());
            client.unwrap();
            "mem://b/grid.tif".into()
        }
        By::Client => engine.store_location(store.clone(), "grid.tif").unwrap(),
        By::Dir => match engine.store_location(store.clone(), "grid.tif").unwrap() {
            Location::Store(dir, path) => Location::Dir(dir, path),
            other => panic!("{other:?}"),
        },
    };
    let slide = engine.open(location).unwrap();
    for n in 0..windows {
        let (x, y) = (n / ROWS * SIDE, n % ROWS * SIDE);
        let window = ReadRequest::at_level(0, x, y, 256, 256);
        let got = slide.read(window).unwrap();
        for (dx, dy) in [(0, 0), (255, 255)] {
            let at = usize::try_from((dy * SIDE + dx) * 3).unwrap();
            assert_eq!(got.as_bytes()[at..][..3], pixel(x + dx, y + dy));
        }
    }
    (engine, slide, store)
}

/// With an amount of 0, a scan sends the requests it sends without the look-ahead: those of its
/// reads. The requests of one read may reach the store in any order.
#[test]
fn no_amount_asks_for_nothing_ahead() {
    let ranges = |look_ahead: bool| -> Vec<Range<u64>> {
        let (.., store) = scan(ByteSize::ZERO, look_ahead, 40);
        let mut ranges = store.ranges();
        ranges.sort_by_key(|r| (r.start, r.end));
        ranges
    };
    assert_eq!(ranges(true), ranges(false));
}

/// With an amount of 0, only the windows read are decoded. With any other, those that come next are
/// too, although nobody reads them. So it is with a client of the caller, not with a directory.
#[rstest]
#[case::none(ByteSize::ZERO, false)]
#[case::default(StoreOptions::default().readahead, true)]
#[case::raised(ByteSize::mib(16), true)]
fn windows_are_prepared_unless_the_amount_is_none(
    #[case] readahead: ByteSize,
    #[case] prepared: bool,
    #[values(By::Url, By::Client, By::Dir)] by: By,
) {
    let prepared = prepared && by != By::Dir;
    const READ: u64 = 40;
    let (engine, slide, _) = scan_by(by, readahead, true, 40);
    let end = Instant::now() + Duration::from_secs(20);
    while prepared && engine.stats().tiles.entries <= READ * CHUNKS {
        assert!(Instant::now() < end, "nothing was prepared");
        std::thread::sleep(Duration::from_millis(1));
    }
    if !prepared {
        assert_eq!(engine.stats().tiles.entries, READ * CHUNKS);
    }
    drop(slide);
}

/// Slides read at once, each by a reader of its own, all have their next windows prepared: the readers
/// of the others say nothing of what a slide's own ones lose. When the reads alone fill the request
/// slots, no slide has.
#[rstest]
#[case::slots_are_left(4, 64)]
#[case::more_slides_than_slots(12, 8)]
fn slides_read_at_once_are_prepared_while_slots_are_left(
    #[case] slides: usize,
    #[case] slots: usize,
) {
    let store = Faulty::new();
    let names: Vec<String> = (0..slides).map(|n| format!("{n}.tif")).collect();
    for name in &names {
        store.put(name, tiff_bytes(2048, 4096, 64));
    }
    store.sticky(Some(Fault::Slow(Duration::from_millis(10))));
    let opts = counted()
        .max_block_bytes(ByteSize::kib(64))
        .max_requests(slots);
    let engine = engine_over("b", store, opts);
    let slides: Vec<Slide> = names
        .iter()
        .map(|name| engine.open(format!("mem://b/{name}")).unwrap())
        .collect();
    let together = Barrier::new(slides.len());
    std::thread::scope(|threads| {
        for slide in &slides {
            threads.spawn(|| {
                together.wait();
                for n in 0..40 {
                    let window =
                        ReadRequest::at_level(0, n / ROWS * SIDE, n % ROWS * SIDE, 256, 256);
                    slide.read(window).unwrap();
                }
            });
        }
    });
    for (name, slide) in names.iter().zip(&slides) {
        let ahead = &slide.state().ahead;
        if slides.len() < slots {
            wait_for(Duration::from_secs(20), name, || ahead.has_ready());
        } else {
            assert!(ahead.names_nothing(), "{name}");
        }
    }
}

/// A scan whose first columns are in the disk cache, with a reader for each core, is prepared once it
/// comes to those that are not. A row of tiles is longer than what the file's own readahead takes for
/// near: the reads of the first column that is not there all wait.
#[test]
fn a_scan_that_leaves_the_disk_cache_is_prepared() {
    const SIDE: i64 = 128;
    const ROWS: i64 = 2048 / SIDE;
    const READ: i64 = 24 * ROWS;
    let dir = std::env::temp_dir().join(format!("lamelle-part-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = Faulty::new();
    store.put("grid.tif", tiff_bytes(8192, 2048, 64));
    store.sticky(Some(Fault::Slow(Duration::from_millis(3))));
    let opts = counted()
        .max_block_bytes(ByteSize::kib(64))
        .disk_cache(Some(DiskCache::new(dir.join("cache"))));
    let engine = engine_over_unprefetched("b", store, opts);
    let slide = engine.open("mem://b/grid.tif").unwrap();
    // sixteen columns of windows, in one read: no scan
    let first = ReadRequest::at_level(0, 0, 0, 2048, 2048);
    slide.read(first).unwrap();
    wait_for(Duration::from_secs(60), "the columns on disk", || {
        engine
            .stats()
            .store
            .is_some_and(|s| s.disk_bytes >= 2048 * 2048 * 3)
    });
    engine.clear();
    let next = AtomicI64::new(0);
    std::thread::scope(|threads| {
        for _ in 0..2 {
            threads.spawn(|| {
                loop {
                    let n = next.fetch_add(1, Ordering::Relaxed);
                    if n >= READ {
                        break;
                    }
                    let (x, y) = (n / ROWS * SIDE, n % ROWS * SIDE);
                    let window = ReadRequest::at_level(0, x, y, 128, 128);
                    slide.read(window).unwrap();
                }
            });
        }
    });
    // four tiles to a window
    let read = u64::try_from(READ).unwrap() * 4;
    wait_for(Duration::from_secs(20), "windows prepared", || {
        engine.stats().tiles.entries > read
    });
    drop((slide, engine));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A read that waits for the store counts as one at work, which decides where the other reads decode.
/// It leaves its core only on a slide whose next windows may take it: not with an amount of 0.
#[rstest]
#[case::none(ByteSize::ZERO, 1)]
#[case::default(StoreOptions::default().readahead, 0)]
#[case::raised(ByteSize::mib(16), 0)]
fn a_waiting_read_leaves_its_core_unless_the_amount_is_none(
    #[case] readahead: ByteSize,
    #[case] at_work: usize,
) {
    let store = Faulty::new();
    store.put("grid.tif", tiff_bytes(2048, 4096, 64));
    let engine = engine_over("b", store.clone(), counted().readahead(readahead));
    let slide = engine.open("mem://b/grid.tif").unwrap();
    // the tile table is loaded before a request of a tile is held
    slide.read(ReadRequest::at_level(0, 0, 0, 64, 64)).unwrap();
    store.arm(Fault::Hang, 1);
    let mut read = pin!(slide.read_async(ReadRequest::at_level(0, 1024, 3072, 64, 64)));
    let mut cx = Context::from_waker(Waker::noop());
    wait_for(Duration::from_secs(60), "the request of the tile", || {
        assert!(read.as_mut().poll(&mut cx).is_pending());
        store.hanging() == 1
    });
    assert_eq!(engine.stats().pool.reads, at_work);
    store.release();
    block_on(read).unwrap();
}
