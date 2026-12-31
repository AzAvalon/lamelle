//! What a stream of reads asks a store for: nothing before its first image, a bounded part of its
//! list ahead of its reader, and nothing once it is dropped.

use std::{
    pin::Pin,
    task::{Context, Poll, Waker},
    time::Duration,
};

use futures_util::Stream;
use lamelle_testkit::{
    dicom::{Dcm, RLE},
    faults::wait_for,
    slides::tiff_bytes,
};
use rstest::rstest;

use crate::{
    Order, ReadRequest, ReadStream, Slide, StoreOptions,
    api::Engine,
    store::adapter::faulty::{Fault, Faulty, counted, engine_over_late},
};

const LIMIT: Duration = Duration::from_secs(20);

/// The windows a stream of [`open`]'s slide reads at once: 8 for each request slot.
const WINDOWS: u64 = 16;

/// A slide of 32 x 32 tiles of 64 pixels in a store, whose tile cache holds 64 tiles, read with two
/// request slots: a stream reads 16 windows of one tile at once. Nothing is read ahead of them.
fn open() -> (Engine, Slide, std::sync::Arc<Faulty>) {
    let store = Faulty::new();
    store.put("grid.tif", tiff_bytes(2048, 2048, 64));
    let options: StoreOptions = counted()
        .max_requests(2)
        .readahead(crate::ByteSize::ZERO)
        .block_cache_bytes(crate::ByteSize::ZERO);
    let builder = Engine::builder().threads(2).store(options);
    let engine = builder.tile_cache(64 * 64 * 64 * 3).build().unwrap();
    let location = engine.store_location(store.clone(), "grid.tif").unwrap();
    let slide = engine.open(location).unwrap();
    (engine, slide, store)
}

/// A slide of 8 x 6 tiles of 512 pixels, 768 KiB each, in a store, with a tile cache of `cache` MiB,
/// two threads and `slots` request slots.
fn open_large(cache: u64, slots: usize) -> (Engine, Slide, std::sync::Arc<Faulty>) {
    let store = Faulty::new();
    store.put("large.tif", tiff_bytes(4096, 3072, 512));
    let options: StoreOptions = counted()
        .max_requests(slots)
        .readahead(crate::ByteSize::ZERO)
        .block_cache_bytes(crate::ByteSize::ZERO);
    let builder = Engine::builder().threads(2).store(options);
    let engine = builder.tile_cache(cache << 20).build().unwrap();
    let location = engine.store_location(store.clone(), "large.tif").unwrap();
    let slide = engine.open(location).unwrap();
    (engine, slide, store)
}

/// Windows of `side` pixels, each in the next tile, by rows and round again.
fn squares(side: u32) -> impl Iterator<Item = ReadRequest> {
    (0..96).map(move |n| ReadRequest::at_level(0, n % 8 * 512, n / 8 % 6 * 512, side, side))
}

/// Waits until no read is in progress and no chunk is claimed.
fn calm(engine: &Engine) {
    wait_for(LIMIT, "something is still held", || {
        let chunks = crate::core::source::CacheClass::Chunks;
        engine.core().cache(chunks).claimed() == 0 && engine.core().pool().open() == 0
    });
}

/// Each tile once, by rows.
fn tiles() -> impl Iterator<Item = ReadRequest> {
    (0..1024).map(|n| ReadRequest::at_level(0, n % 32 * 64, n / 32 * 64, 64, 64))
}

fn poll(reads: &mut ReadStream) -> Poll<Option<usize>> {
    Pin::new(reads)
        .poll_next(&mut Context::from_waker(Waker::noop()))
        .map(|read| read.map(|read| read.index))
}

/// Nothing is asked for before the first poll, and a reader that stops finds the store quiet with
/// most of the list unread.
#[rstest]
fn a_reader_that_stops_stops_the_reads(#[values(Order::Unordered, Order::Ordered)] order: Order) {
    let (engine, slide, store) = open();
    let opened = store.gets();
    let mut reads = slide.read_stream(tiles(), order);
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(store.gets(), opened);
    assert!(reads.next_blocking().is_some());
    wait_for(LIMIT, "the requests did not end", || {
        let quiet = store.flying() == 0;
        std::thread::sleep(Duration::from_millis(50));
        quiet && store.flying() == 0 && engine.stats().pool.reads == 0
    });
    let read = engine.stats().tiles.misses;
    assert!(read <= WINDOWS, "{read} tiles read");
    let rest = std::iter::from_fn(|| reads.next_blocking()).count();
    assert_eq!(rest, 1023);
}

/// Each case is held back by one of the limits only, for a tile cache of 16 MiB: the windows of a few
/// request slots, the tiles in the cache's budget, the images of three windows (one more than the
/// threads) in that budget, of more windows in a quarter of it, and one window whatever it takes.
#[rstest]
#[case::windows(4, 16, 32)]
#[case::tiles(16, 16, 21)]
#[case::few_images(16, 1024, 3)]
#[case::images(16, 512, 5)]
#[case::one_large_image(16, 2048, 1)]
fn what_a_stream_holds_is_bounded(
    #[case] slots: usize,
    #[case] side: u32,
    #[case] windows: usize,
    #[values(0, 16)] cache: u64,
    #[values(Order::Unordered, Order::Ordered)] order: Order,
) {
    let (_engine, slide, store) = open_large(cache, slots);
    // the first limit is met before the second one when the windows are all in a few tiles
    let list = squares(side).take(48).map(|r| match windows {
        32 => ReadRequest::at_level(0, 0, 0, side, side),
        _ => r,
    });
    store.sticky(Some(Fault::Hang));
    let mut reads = slide.read_stream(list, order);
    assert_eq!(poll(&mut reads), Poll::Pending);
    let (held, images, _) = reads.held();
    assert_eq!(held, windows);
    assert_eq!(
        images,
        windows as u64 * u64::from(side) * u64::from(side) * 3
    );
    store.release();
    let read = std::iter::from_fn(|| reads.next_blocking()).filter(|read| read.image.is_ok());
    assert_eq!(read.count(), 48);
    assert_eq!(reads.held(), (0, 0, 0));
}

/// Windows of one row over many small tiles count for these tiles, not for their small images.
#[test]
fn a_window_over_many_tiles_counts_for_them() {
    let store = Faulty::new();
    store.put("rows.tif", tiff_bytes(4352, 2048, 16));
    let options: StoreOptions = counted()
        .max_requests(16)
        .readahead(crate::ByteSize::ZERO)
        .block_cache_bytes(crate::ByteSize::ZERO);
    let engine = Engine::builder().threads(2).store(options);
    let engine = engine.tile_cache(16 << 20).build().unwrap();
    let location = engine.store_location(store.clone(), "rows.tif").unwrap();
    let slide = engine.open(location).unwrap();
    store.sticky(Some(Fault::Hang));
    let list = (0..128).map(|n| ReadRequest::at_level(0, 0, 16 * n, 4352, 1));
    let mut reads = slide.read_stream(list, Order::Ordered);
    assert_eq!(poll(&mut reads), Poll::Pending);
    let row = 4352 * 16 * 3;
    let windows = (16 << 20) / row;
    let (held, _, tiles) = reads.held();
    assert_eq!((held as u64, tiles), (windows, windows * row));
    store.release();
    assert_eq!(std::iter::from_fn(|| reads.next_blocking()).count(), 128);
    assert_eq!(reads.held(), (0, 0, 0));
}

/// Windows that fail, are outside the slide, are empty or are too large for any image count for
/// what they take, and what the others hold is not forgotten.
#[test]
fn a_window_that_fails_leaves_the_count_right() {
    let (_engine, slide, store) = open_large(16, 16);
    let absurd = ReadRequest::at_level(0, 0, 0, u32::MAX, u32::MAX);
    let mut list = vec![absurd];
    list.extend(squares(512).take(8));
    list.extend([
        absurd,
        ReadRequest::at_level(9, 0, 0, 512, 512),
        ReadRequest::at_level(0, -9000, 0, 512, 512),
        ReadRequest::at_level(0, 0, 0, 0, 0),
    ]);
    let total = list.len();
    store.sticky(Some(Fault::Hang));
    let mut reads = slide.read_stream(list, Order::Ordered);
    let first = reads.next_blocking().unwrap();
    assert!(first.index == 0 && first.image.is_err());
    assert_eq!(poll(&mut reads), Poll::Pending);
    let (held, images, _) = reads.held();
    assert_eq!((held, images), (5, 5 * 512 * 512 * 3));
    store.release();
    assert_eq!(
        std::iter::from_fn(|| reads.next_blocking()).count(),
        total - 1
    );
    assert_eq!(reads.held(), (0, 0, 0));
}

/// A stream dropped while its requests are on their way, or wait for a slot: no other is sent, and
/// nothing waits for those that hang.
#[rstest]
fn a_dropped_stream_sends_nothing_more(#[values(Order::Unordered, Order::Ordered)] order: Order) {
    let (engine, slide, store) = open_large(16, 2);
    // the tables are read, and one tile
    slide
        .read(ReadRequest::at_level(0, 3584, 2560, 16, 16))
        .unwrap();
    store.sticky(Some(Fault::Hang));
    let mut reads = slide.read_stream(squares(16), order);
    assert_eq!(poll(&mut reads), Poll::Pending);
    wait_for(LIMIT, "no request hangs", || store.hanging() == 2);
    let sent = store.gets();
    drop(reads);
    calm(&engine);
    store.release();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(store.gets(), sent);
    assert_eq!(engine.stats().tiles.entries, 1, "tiles decoded for nobody");
}

/// A read, or a stream, dropped while its short requests are on their way: they end, and the next read
/// of the same tiles finds their bytes. Nothing that was not sent is, nor what is read ahead.
#[rstest]
fn the_requests_of_a_dropped_read_end(#[values(false, true)] stream: bool) {
    let store = Faulty::new();
    store.put("large.tif", tiff_bytes(4096, 3072, 512));
    let never = Duration::from_secs(3600);
    let engine = engine_over_late("b", store.clone(), counted().max_requests(2), never);
    let slide = engine.open("mem://b/large.tif").unwrap();
    slide
        .read(ReadRequest::at_level(0, 3584, 2560, 16, 16))
        .unwrap();
    calm(&engine);
    wait_for(LIMIT, "what is read ahead", || store.flying() == 0);
    store.sticky(Some(Fault::Hang));
    // not the first tile: the open read its bytes, and it may be ready at once
    let list: Vec<_> = squares(16).skip(1).take(24).collect();
    let mut reads = slide.read_stream(list.clone(), Order::Ordered);
    let mut read = Box::pin(slide.read_async(ReadRequest::at_level(0, 0, 0, 512, 3072)));
    let mut cx = Context::from_waker(Waker::noop());
    if stream {
        assert_eq!(poll(&mut reads), Poll::Pending);
    } else {
        assert!(read.as_mut().poll(&mut cx).is_pending());
    }
    wait_for(LIMIT, "no request hangs", || store.hanging() == 2);
    let (sent, asked) = (store.gets(), store.ranges());
    drop((reads, read));
    calm(&engine);
    assert_eq!(store.flying(), 2);
    store.release();
    wait_for(LIMIT, "the requests do not end", || store.flying() == 0);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(store.gets(), sent);
    store.sticky(None);
    for r in list {
        assert!(slide.read(r).is_ok());
    }
    let later = store.ranges().split_off(asked.len());
    let again = |r: &std::ops::Range<u64>| asked.iter().any(|a| a.start < r.end && r.start < a.end);
    assert!(!later.iter().any(again), "{later:?} after {asked:?}");
}

/// A tile that another read waits for is brought to its end by the stream that is dropped.
#[test]
fn a_dropped_stream_ends_what_another_read_waits_for() {
    let (engine, slide, store) = open_large(16, 2);
    // the tables are read, and one tile
    slide
        .read(ReadRequest::at_level(0, 3584, 2560, 16, 16))
        .unwrap();
    store.sticky(Some(Fault::Hang));
    let mut reads = slide.read_stream(squares(16).take(1), Order::Ordered);
    assert_eq!(poll(&mut reads), Poll::Pending);
    wait_for(LIMIT, "no request hangs", || store.hanging() == 1);
    let sent = store.gets();
    let chunks = engine.core().cache(crate::core::source::CacheClass::Chunks);
    assert_eq!(chunks.waiters(), 0);
    let other = {
        let slide = slide.clone();
        std::thread::spawn(move || slide.read(ReadRequest::at_level(0, 0, 0, 16, 16)))
    };
    wait_for(LIMIT, "the other read does not wait", || {
        chunks.waiters() == 1
    });
    drop(reads);
    std::thread::sleep(Duration::from_millis(50));
    store.release();
    assert!(other.join().unwrap().is_ok());
    assert_eq!(store.gets(), sent, "the tile is asked for once");
    calm(&engine);
}

/// The requests of a window read in bands are its own: dropped, it sends none for the bands to come.
#[test]
fn a_dropped_large_window_sends_nothing_for_its_later_bands() {
    let store = Faulty::new();
    store.put("large.tif", tiff_bytes(4096, 3072, 512));
    let options: StoreOptions = counted().max_requests(1).readahead(crate::ByteSize::ZERO);
    let builder = Engine::builder().threads(2).store(options);
    let engine = builder.tile_cache(16 << 20).build().unwrap();
    let location = engine.store_location(store.clone(), "large.tif").unwrap();
    let slide = engine.open(location).unwrap();
    store.sticky(Some(Fault::Hang));
    let whole = ReadRequest::at_level(0, 0, 0, 4096, 3072);
    let mut reads = slide.read_stream([whole], Order::Ordered);
    assert_eq!(poll(&mut reads), Poll::Pending);
    wait_for(LIMIT, "no request hangs", || store.hanging() == 1);
    let sent = store.gets();
    drop(reads);
    calm(&engine);
    store.release();
    wait_for(LIMIT, "the request does not end", || store.flying() == 0);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(store.gets(), sent);
}

/// A stream dropped while its windows read the table of their tiles, which a DICOM file without
/// offsets needs all of its frames for.
#[test]
fn a_stream_dropped_before_its_table_is_read_sends_nothing_more() {
    let store = Faulty::new();
    let slide = Dcm {
        tile: (128, 128),
        total: (1024, 1024),
        frames: 64,
        ..Dcm::new(RLE)
    };
    store.put("a.dcm", slide.bytes());
    let options: StoreOptions = counted()
        .max_requests(1)
        .readahead(crate::ByteSize::ZERO)
        .block_cache_bytes(crate::ByteSize::ZERO);
    let engine = Engine::builder().threads(2).store(options).build().unwrap();
    let location = engine.store_location(store.clone(), "a.dcm").unwrap();
    let slide = engine.open(location).unwrap();
    store.sticky(Some(Fault::Hang));
    let list = (0..8).map(|n| ReadRequest::at_level(0, 0, 128 * n, 16, 16));
    let mut reads = slide.read_stream(list, Order::Ordered);
    assert_eq!(poll(&mut reads), Poll::Pending);
    wait_for(LIMIT, "no request hangs", || store.hanging() == 1);
    let sent = store.gets();
    drop(reads);
    calm(&engine);
    store.release();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(store.gets(), sent);
    assert_eq!(engine.stats().tiles.entries, 0, "tiles decoded for nobody");
}

/// A window read in bands whose caller does not come for the next one is no read in progress: the
/// other reads of the engine have its cores.
#[test]
fn a_large_window_that_waits_for_its_caller_is_not_reading() {
    let (engine, slide, _store) = open_large(16, 16);
    let whole = ReadRequest::at_level(0, 0, 0, 4096, 3072);
    let mut reads = slide.read_stream([whole], Order::Ordered);
    assert_eq!(poll(&mut reads), Poll::Pending);
    wait_for(LIMIT, "it goes on reading", || {
        engine.stats().tiles.misses > 0 && engine.core().pool().open() == 0
    });
    let read = engine.stats().tiles.misses;
    assert!(read < 48, "{read} tiles read");
    assert!(reads.next_blocking().unwrap().image.is_ok());
    calm(&engine);
}

/// In order, images wait for a first window that is late, no more than the bound of them, and all
/// come once it does. Out of order, the others are given.
#[test]
fn a_late_window_holds_back_only_what_follows() {
    let (engine, slide, store) = open();
    store.arm(Fault::Hang, 1);
    let mut reads = slide.read_stream(tiles(), Order::Ordered);
    assert_eq!(poll(&mut reads), Poll::Pending);
    wait_for(LIMIT, "no request hangs", || store.hanging() == 1);
    let mut read = 0;
    wait_for(LIMIT, "the other windows were not read", || {
        assert_eq!(poll(&mut reads), Poll::Pending);
        std::thread::sleep(Duration::from_millis(50));
        let before = std::mem::replace(&mut read, engine.stats().reads.latency.count());
        read == before && store.flying() <= 1
    });
    // the first of the windows read at once is the late one
    assert!(read < WINDOWS, "{read} windows wait");
    store.release();
    let all: Vec<usize> = std::iter::from_fn(|| reads.next_blocking())
        .map(|read| {
            assert!(read.image.is_ok());
            read.index
        })
        .collect();
    assert_eq!(all, (0..1024).collect::<Vec<_>>());
}

/// Four windows in each tile, far apart in the list, and a cache of a few tiles: when no order is
/// asked for, the windows of a tile are read together and it is decoded once. In the list's order
/// it has left the cache each time.
#[test]
fn windows_over_the_same_tiles_are_read_together() {
    let decoded = |order| {
        let (engine, slide, _store) = open();
        let list = (0..4096).map(|n| {
            // the four corners of the tiles, one corner after the other
            let (corner, tile) = (n / 1024, n % 1024);
            let (x, y) = (tile % 32 * 64 + corner % 2 * 32, tile / 32 * 64);
            ReadRequest::at_level(0, x, y + corner / 2 * 32, 32, 32)
        });
        let mut reads = slide.read_stream(list, order);
        let read = std::iter::from_fn(|| reads.next_blocking()).filter(|read| read.image.is_ok());
        assert_eq!(read.count(), 4096);
        engine.stats().tiles.misses
    };
    let (unordered, ordered) = (decoded(Order::Unordered), decoded(Order::Ordered));
    assert!(unordered < 1200, "{unordered} tiles decoded");
    assert!(
        ordered > 2048,
        "{ordered} tiles decoded in the list's order"
    );
}

/// A stream dropped while its requests are on their way leaves no read and no claim, and the same
/// windows are read afterwards.
#[test]
fn a_stream_dropped_midway_leaves_no_claim() {
    let (engine, slide, store) = open();
    store.sticky(Some(Fault::Slow(Duration::from_millis(5))));
    for order in [Order::Unordered, Order::Ordered] {
        let mut reads = slide.read_stream(tiles(), order);
        for _ in 0..3 {
            assert!(reads.next_blocking().is_some());
        }
        drop(reads);
        wait_for(LIMIT, "something is still held", || {
            let claimed = engine
                .core()
                .cache(crate::core::source::CacheClass::Chunks)
                .claimed();
            claimed == 0 && engine.stats().pool.reads == 0 && slide.handles() == 1
        });
    }
    store.sticky(None);
    let mut reads = slide.read_stream(tiles(), Order::Ordered);
    let read = std::iter::from_fn(|| reads.next_blocking()).filter(|read| read.image.is_ok());
    assert_eq!(read.count(), 1024);
}
