//! What a store measures of its requests (`StoreStats`): each GET timed and sized, the requests
//! in the air and those waiting for a slot, the bytes the reads asked for and those fetched
//! again, what speculation brought and what the reads made of it, reads and GETs given up.

use std::{
    pin::pin,
    task::{Context, Waker},
    time::{Duration, Instant},
};

use lamelle_testkit::slides::tiff_bytes;

use crate::{
    ReadRequest,
    api::Engine,
    store::{
        StoreStats,
        adapter::faulty::{Fault, Faulty, counted, engine_over},
    },
};

/// The engine's store figures (none before its first slide of a store).
fn stats(engine: &Engine) -> StoreStats {
    engine.stats().store.unwrap_or_default()
}

/// Waits until `done` holds; fails past a minute.
fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < end, "{what}: not within a minute");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Waits for active GETs and requests waiting for slots to drain.
fn settle(engine: &Engine, store: &Faulty) {
    wait_for("the store at rest", || {
        let s = stats(engine);
        store.flying() == 0 && s.waiting == 0 && s.in_flight == 0
    });
}

/// Every GET is timed and sized once it is answered: as many as the requests counted, as many
/// bytes; none in the air at rest; the reads' bytes asked for counted.
#[test]
fn gets_are_timed_and_sized() {
    let store = Faulty::new();
    store.put("grid.tif", tiff_bytes(2000, 1500, 64));
    let engine = engine_over("b", store.clone(), counted().readahead(false));
    let s = engine.open("mem://b/grid.tif").unwrap();
    s.read(ReadRequest::at_level(0, 900, 700, 300, 200))
        .unwrap();
    settle(&engine, &store);
    let st = stats(&engine);
    assert!(st.requests > 0);
    assert_eq!(st.service.count(), st.requests);
    assert_eq!(st.sizes.count(), st.requests);
    assert_eq!(st.sizes.sum(), st.bytes_requested);
    assert!(st.service.sum() > 0);
    assert_eq!(
        (st.in_flight, st.waiting, st.failed, st.cancelled),
        (0, 0, 0, 0)
    );
    assert!(st.peak_in_flight >= 1);
    assert_eq!(st.in_flight_bytes, 0);
    assert!(st.peak_in_flight_bytes > 0);
    assert!(st.io_busy_ns > 0, "the I/O runtime ran the GETs");
    // the tiles' bytes at least (25 tiles of 12 KiB), and the tables'
    assert!(st.bytes_asked >= 25 * 12_288, "{}", st.bytes_asked);
    assert_eq!(st.bytes_refetched, 0, "each byte fetched once");
}

/// The bytes an open object fetches again: none the first time; the same read once the
/// caches are emptied fetches its blocks again, every byte of them counted; another open of
/// the object starts afresh.
#[test]
fn bytes_fetched_again_are_counted() {
    let store = Faulty::new();
    store.put("grid.tif", tiff_bytes(2000, 1500, 64));
    let engine = engine_over("b", store.clone(), counted().readahead(false));
    let region = || ReadRequest::at_level(0, 900, 700, 300, 200);
    let s = engine.open("mem://b/grid.tif").unwrap();
    s.read(region()).unwrap();
    let first = stats(&engine);
    assert_eq!(first.bytes_refetched, 0);
    engine.clear();
    s.read(region()).unwrap();
    let again = stats(&engine);
    let fetched = again.bytes_requested - first.bytes_requested;
    assert!(fetched > 0);
    assert_eq!(again.bytes_refetched - first.bytes_refetched, fetched);
    drop(s);
    engine.clear();
    let other = engine.open("mem://b/grid.tif").unwrap();
    other.read(region()).unwrap();
    assert_eq!(stats(&engine).bytes_refetched, again.bytes_refetched);
}

/// Readahead's blocks: those a read took count as used, once each; those left unread count as
/// unused when they leave the cache, and then every block speculation brought is one or the
/// other.
#[test]
fn prefetched_blocks_are_used_or_unused() {
    let store = Faulty::new();
    store.put("scan.tif", tiff_bytes(2048, 2048, 64));
    let engine = engine_over("b", store.clone(), counted());
    let s = engine.open("mem://b/scan.tif").unwrap();
    // a scan of rows of tiles, stored row after row: readahead follows it
    for y in (0..1024).step_by(64) {
        for x in (0..2048).step_by(512) {
            s.read(ReadRequest::at_level(0, x, y, 512, 64)).unwrap();
        }
    }
    settle(&engine, &store);
    let st = stats(&engine);
    assert!(st.prefetched_bytes > 0, "readahead fetched nothing: {st:?}");
    assert!(st.prefetch_used_bytes > 0, "no prefetched block read");
    assert!(st.prefetch_used_bytes + st.prefetch_unused_bytes <= st.prefetched_bytes);
    // A GET is over before its blocks are in the cache: those of the last one may arrive after
    // the cache was emptied, so it is emptied until none is left.
    wait_for("every prefetched block used or unused", || {
        engine.clear();
        let st = stats(&engine);
        st.prefetch_used_bytes + st.prefetch_unused_bytes == st.prefetched_bytes
    });
}

/// With one request slot held by a request that hangs, another open waits for it: counted as
/// waiting, then its wait recorded once it has its slot.
#[test]
fn a_request_waiting_for_a_slot_is_counted_and_timed() {
    let store = Faulty::new();
    store.put("a.tif", tiff_bytes(500, 500, 64));
    store.put("b.tif", tiff_bytes(500, 500, 64));
    let engine = engine_over(
        "b",
        store.clone(),
        counted().readahead(false).max_requests(1),
    );
    store.arm(Fault::Hang, 1);
    let e = engine.clone();
    let a = std::thread::spawn(move || e.open("mem://b/a.tif").map(|_| ()));
    wait_for("the first open's GET hung", || store.hanging() == 1);
    let e = engine.clone();
    let b = std::thread::spawn(move || e.open("mem://b/b.tif").map(|_| ()));
    wait_for("the other open waiting", || stats(&engine).waiting == 1);
    assert_eq!(stats(&engine).in_flight, 1);
    std::thread::sleep(Duration::from_millis(20));
    store.release();
    a.join().unwrap().unwrap();
    b.join().unwrap().unwrap();
    let st = stats(&engine);
    assert_eq!((st.waiting, st.in_flight, st.peak_in_flight), (0, 0, 1));
    // the other open's wait, and those of the requests after it, one slot taking turns
    assert!(st.slot_wait.count() >= 1, "{:?}", st.slot_wait);
    assert!(
        st.slot_wait.sum() >= 20_000_000,
        "waited 20 ms at least: {:?}",
        st.slot_wait
    );
}

/// Hold the cold tile's producer while a second read joins it. Only a later read is a hit.
#[test]
fn joined_reads_share_a_producer_but_not_an_outcome() {
    use crate::core::task::block_on;

    let store = Faulty::new();
    store.put("grid.tif", tiff_bytes(2000, 1500, 64));
    let engine = engine_over("b", store.clone(), counted().readahead(false));
    let slide = engine.open("mem://b/grid.tif").unwrap();
    // Load the tile table before holding the pixel GET.
    slide.read(ReadRequest::at_level(0, 0, 0, 64, 64)).unwrap();
    let before = engine.stats();
    let request = ReadRequest::at_level(0, 896, 704, 64, 64);
    store.arm(Fault::Hang, 1);
    let mut first = pin!(slide.read_async(request));
    let mut second = pin!(slide.read_async(request));
    let mut cx = Context::from_waker(Waker::noop());
    wait_for("tile GET", || {
        assert!(first.as_mut().poll(&mut cx).is_pending());
        store.hanging() == 1
    });
    assert!(second.as_mut().poll(&mut cx).is_pending());
    store.release();
    assert_eq!(block_on(first).unwrap(), block_on(second).unwrap());
    let joined = engine.stats();
    assert_eq!(joined.tiles.misses - before.tiles.misses, 1);
    assert_eq!(joined.tiles.hits, before.tiles.hits);
    assert_eq!(joined.reads.latency.since(&before.reads.latency).count(), 2);
    slide.read(request).unwrap();
    assert_eq!(engine.stats().tiles.hits - joined.tiles.hits, 1);
}

/// An async read dropped before its result counts as cancelled (its GET goes on for the chunks
/// other reads may claim); a GET that fails counts as failed, and its read too. The limiter's
/// own tests count a GET given up.
#[test]
fn dropped_reads_and_failed_gets_are_counted() {
    let store = Faulty::new();
    store.put("grid.tif", tiff_bytes(2000, 1500, 64));
    let engine = engine_over("b", store.clone(), counted().readahead(false));
    let s = engine.open("mem://b/grid.tif").unwrap();
    let (reads, gets) = (engine.stats().reads, stats(&engine));
    store.arm(Fault::Hang, 1);
    {
        let mut read = pin!(s.read_async(ReadRequest::at_level(0, 900, 700, 300, 200)));
        let mut cx = Context::from_waker(Waker::noop());
        wait_for("the read's GET hung", || {
            assert!(read.as_mut().poll(&mut cx).is_pending());
            store.hanging() == 1
        });
    }
    assert_eq!(engine.stats().reads.cancelled - reads.cancelled, 1);
    assert_eq!(s.stats().cancelled, 1);
    store.release();
    settle(&engine, &store);
    let request = ReadRequest::at_level(0, 0, 0, 16, 8);
    s.read(request).unwrap();
    s.clone().read(request).unwrap();
    assert!(s.read(ReadRequest::at_level(99, 0, 0, 16, 8)).is_err());
    let totals = s.stats();
    assert_eq!(
        (totals.reads, totals.pixels, totals.failed, totals.cancelled),
        (2, 256, 1, 1)
    );
    let reads = engine.stats().reads;
    assert_eq!(
        (
            reads.latency.count(),
            reads.pixels,
            reads.failed,
            reads.cancelled
        ),
        (2, 256, 1, 1)
    );
    // a GET that fails (no retries in memory): the read fails, the GET counted failed
    store.faults_from(0);
    store.sticky(Some(Fault::Fail));
    engine.clear();
    assert!(s.read(ReadRequest::at_level(0, 0, 0, 64, 64)).is_err());
    store.disarm();
    let st = stats(&engine);
    assert!(st.failed > gets.failed, "{st:?}");
    assert_eq!(engine.stats().reads.failed - reads.failed, 1);
}
