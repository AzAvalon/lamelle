//! Hedged requests (`StoreOptions::hedge`): a GET that does not answer gets a second one, which
//! answers; the read returns the right pixels without waiting for the first. A second request that
//! fails does not fail a read the first one would have answered. The latencies are the engine's
//! own, so the tests need no turns.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use lamelle_testkit::slides::tiff_bytes;
use rstest::rstest;

use crate::{
    ByteSize,
    api::Engine,
    core::error::Result,
    store::{
        StoreOptions,
        adapter::faulty::{Fault, Faulty, engine_over},
    },
};

/// The hedges an engine's store sent.
fn hedges(engine: &Engine) -> u64 {
    engine.stats().store.map_or(0, |s| s.hedges)
}

/// A store holding the slide, an engine with hedges on, and a read of one region from a fresh
/// open (no cache): its bytes. After 100 of them every request size has a p95 to hedge at.
fn warmed(name: &str) -> (Arc<Faulty>, Engine, impl Fn() -> Result<Vec<u8>>) {
    // without readahead: a prefetch nobody waits for would take the faults armed for a read's
    // own request, and its hedge would come after the read
    warmed_with(
        name,
        StoreOptions::default()
            .hedge(true)
            .readahead(ByteSize::ZERO),
    )
}

/// [`warmed`], with the store settings `opts`.
fn warmed_with(
    name: &str,
    opts: StoreOptions,
) -> (Arc<Faulty>, Engine, impl Fn() -> Result<Vec<u8>>) {
    let store = Faulty::new();
    store.put(name, tiff_bytes(2000, 1500, 64));
    let engine = engine_over("b", store.clone(), opts);
    let (e, url) = (engine.clone(), format!("mem://b/{name}"));
    let read = move || {
        e.clear();
        let slide = e.open(url.as_str())?;
        Ok(slide
            .read(crate::ReadRequest::at_level(0, 900, 700, 300, 200))?
            .as_bytes()
            .to_vec())
    };
    let want = read().unwrap();
    for _ in 0..100 {
        assert_eq!(read().unwrap(), want);
    }
    (store, engine, read)
}

#[rstest]
#[timeout(Duration::from_secs(120))]
fn a_request_that_does_not_answer_is_hedged() {
    let (store, engine, read) = warmed("grid.tif");
    let want = read().unwrap();
    let hedged = hedges(&engine);
    for _ in 0..20 {
        assert_eq!(read().unwrap(), want);
    }
    assert_eq!(hedges(&engine), hedged, "no hedge while they answer");
    let won = engine.stats().store.unwrap().hedges_won;
    // the next ranged GET does not answer for 5 s: its hedge does
    store.arm(Fault::Slow(Duration::from_secs(5)), 1);
    let t = Instant::now();
    assert_eq!(read().unwrap(), want);
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "waited {:?}",
        t.elapsed()
    );
    assert!(hedges(&engine) > hedged);
    assert_eq!(engine.stats().store.unwrap().hedges_won - won, 1);
}

/// The first request slow, its hedge (the same range) failing at once: the read still gets its
/// exact pixels, and the next read is not affected.
#[rstest]
#[timeout(Duration::from_secs(120))]
fn a_failed_hedge_does_not_fail_the_read() {
    let (store, engine, read) = warmed("failed-hedge.tif");
    let want = read().unwrap();
    // opened first: the slow request is the read's, not the open's (which has a fallback)
    let s = engine.open("mem://b/failed-hedge.tif").unwrap();
    engine.clear();
    let hedged = hedges(&engine);
    // the first large request slow, its hedge (the same range) failing
    store.faults_from(1 << 20);
    store.arm(Fault::Slow(Duration::from_secs(2)), 1);
    store.fail_repeats(true);
    let got = s
        .read(crate::ReadRequest::at_level(0, 900, 700, 300, 200))
        .map(|img| img.as_bytes().to_vec());
    store.fail_repeats(false);
    assert!(hedges(&engine) > hedged, "the slow request was hedged");
    // the hedge's error does not win: the slow request answers the read
    assert_eq!(engine.stats().store.unwrap().failed, 0);
    let repeated = store
        .ranges()
        .iter()
        .filter(|r| r.end - r.start >= 1 << 20)
        .count();
    assert!(repeated >= 2, "the slow range was asked twice");
    assert_eq!(got.unwrap(), want);
    // and a read after it is not affected
    assert_eq!(read().unwrap(), want);
}

/// Hedges off: a slow request is waited for, and no second one is sent.
#[rstest]
#[timeout(Duration::from_secs(60))]
fn no_hedge_when_they_are_off() {
    let store = Faulty::new();
    store.put("off.tif", tiff_bytes(2000, 1500, 64));
    // without readahead: the GETs of a read then depend on the read alone, not on prefetches
    // nobody waits for
    let opts = StoreOptions::default()
        .hedge(false)
        .readahead(ByteSize::ZERO);
    let engine = engine_over("b", store.clone(), opts);
    let read = || {
        engine.clear();
        let s = engine.open("mem://b/off.tif").unwrap();
        s.read(crate::ReadRequest::at_level(0, 900, 700, 300, 200))
            .unwrap();
    };
    for _ in 0..100 {
        read();
    }
    let gets = store.gets();
    read();
    let normal = store.gets() - gets;
    store.arm(Fault::Slow(Duration::from_millis(300)), 1);
    let gets = store.gets();
    let t = Instant::now();
    read();
    assert!(t.elapsed() >= Duration::from_millis(300));
    assert_eq!(hedges(&engine), 0);
    assert_eq!(
        store.gets() - gets,
        normal,
        "no second request for the slow one"
    );
}

/// A hedge never queues: with one request slot, held by the slow request itself, the read
/// waits for it and no second request is sent.
#[rstest]
#[timeout(Duration::from_secs(120))]
fn no_hedge_without_a_free_request_slot() {
    let opts = StoreOptions::default()
        .hedge(true)
        .readahead(ByteSize::ZERO)
        .max_requests(1);
    let (store, engine, read) = warmed_with("one-slot.tif", opts);
    let want = read().unwrap();
    let hedged = hedges(&engine);
    store.arm(Fault::Slow(Duration::from_millis(500)), 1);
    let t = Instant::now();
    assert_eq!(read().unwrap(), want);
    assert!(t.elapsed() >= Duration::from_millis(500));
    assert_eq!(hedges(&engine), hedged, "no slot free: no hedge");
}

/// A hedge is one more request, counted once: the requests the store counts stay the GETs the
/// object store was sent.
#[rstest]
#[timeout(Duration::from_secs(120))]
fn a_hedge_is_counted_once() {
    let (store, engine, read) = warmed("counted.tif");
    let want = read().unwrap();
    let requests = || engine.stats().store.map_or(0, |s| s.requests);
    let (requests_before, gets, hedged) = (requests(), store.gets(), hedges(&engine));
    store.arm(Fault::Slow(Duration::from_secs(5)), 1);
    assert_eq!(read().unwrap(), want);
    assert!(hedges(&engine) > hedged, "the slow request was hedged");
    assert_eq!(requests() - requests_before, store.gets() - gets);
}

/// A hedge holds its request slot while it is sent: with two slots, a slow request and its
/// hedge take both, and a third request (another slide's open) waits for one of them; the
/// store never has more than `max_requests` GETs at once (a hedge that gave its slot back before
/// it was sent would pass every other test).
#[rstest]
#[timeout(Duration::from_secs(120))]
fn a_hedge_holds_its_request_slot() {
    let opts = StoreOptions::default()
        .hedge(true)
        .readahead(ByteSize::ZERO)
        .max_requests(2);
    let (store, engine, read) = warmed_with("two-slots.tif", opts);
    store.put("other.tif", tiff_bytes(2000, 1500, 64));
    let want = read().unwrap();
    assert!(store.most_flying() <= 2);
    let hedged = hedges(&engine);
    // the open's first block slow, its hedge slow too, but less: both in the air for a second
    store.arm(Fault::Slow(Duration::from_secs(3)), 1);
    store.arm(Fault::Slow(Duration::from_secs(1)), 1);
    let first = std::thread::spawn(read);
    let t = Instant::now();
    while hedges(&engine) == hedged {
        assert!(t.elapsed() < Duration::from_secs(5), "no hedge sent");
        std::thread::sleep(Duration::from_millis(1));
    }
    // the hedge's GET reaches the store: the slow request and its hedge take both slots
    while store.flying() < 2 {
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "the hedge never reached the store"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let other = engine.open("mem://b/other.tif").unwrap();
    other
        .read(crate::ReadRequest::at_level(0, 0, 0, 64, 64))
        .unwrap();
    assert_eq!(first.join().unwrap().unwrap(), want);
    // two at once, never more: the counter saw the hedge beside its request (a counter that
    // never counted would pass `<= 2`)
    assert_eq!(
        store.most_flying(),
        2,
        "GETs at once with two request slots"
    );
}
