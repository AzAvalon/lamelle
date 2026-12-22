//! Object-store reads when the store misbehaves: errors, short and long bodies, answers for
//! another range, requests that hang or are dropped. A failed request fails the reads that need
//! it, cleanly, and nothing else: no cached block, readahead chunk or decoded tile keeps its
//! damage for the reads after it.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use lamelle_testkit::slides::{pixel, tiff_bytes};
use rstest::rstest;

use crate::{
    api::{Engine, Image, Slide},
    core::error::{Error, Result},
    store::adapter::faulty::{Fault, Faulty, counted, engine_over},
};

/// The slide of every test: 2000 x 1500, 64 px tiles, 9 MB (several blocks of 1 MiB).
const W: u32 = 2000;
const H: u32 = 1500;

/// A faulty store holding the slide at `name`, an engine reading it (no hedges: a second
/// request would hide the faults), the slide opened from it (no fault yet).
fn opened(name: &str) -> (Arc<Faulty>, Engine, Slide) {
    let store = Faulty::new();
    store.put(name, tiff_bytes(W, H, 64));
    let engine = engine_over("b", store.clone(), counted());
    let s = engine.open(url(name).as_str()).unwrap();
    (store, engine, s)
}

fn url(name: &str) -> String {
    format!("mem://b/{name}")
}

fn read(s: &Slide, x: i64, y: i64, w: u32, h: u32) -> Result<Image> {
    s.read(crate::ReadRequest::at_level(0, x, y, w, h))
}

/// Every pixel of a region read at (`x`, `y`) of level 0 is the slide's.
fn assert_exact(img: &Image, x: i64, y: i64, what: &str) {
    let w = i64::from(img.width());
    for j in 0..i64::from(img.height()) {
        for i in 0..w {
            let at = usize::try_from((j * w + i) * 3).unwrap();
            assert_eq!(
                img.as_bytes()[at..at + 3],
                pixel(x + i, y + j),
                "{what}: pixel ({}, {})",
                x + i,
                y + j
            );
        }
    }
}

/// The region read fails with the store's error, naming the object.
fn assert_storage_error(r: &Result<Image>, name: &str, what: &str) {
    match r {
        Err(Error::Storage(e)) => assert!(e.location.ends_with(name), "{what}: {}", e.location),
        Err(e @ Error::Shared(_)) => {
            // shared by the reads of a tile, and by those of a table before them
            let mut inner = e;
            while let Error::Shared(e) = inner {
                inner = e;
            }
            match inner {
                Error::Storage(e) => assert!(e.location.ends_with(name), "{what}: {}", e.location),
                other => panic!("{what}: {other}"),
            }
        }
        other => panic!("{what}: {:?}", other.as_ref().map(Image::width)),
    }
}

/// A fault on one request (`times` 1, a transient one) or on every request (`times` 0) while
/// a region is read: the read gets its exact pixels or the store's error, never other pixels;
/// once the store is fixed, the next read of the same region (memory caches kept) and every
/// read after it get exact pixels.
#[rstest]
#[case::error(Fault::Fail)]
#[case::short_body(Fault::Short(1000))]
#[case::long_body(Fault::Long(1000))]
// an answer for another range than the one asked is refused
#[case::other_range(Fault::Shift(3))]
#[timeout(Duration::from_secs(60))]
fn a_failed_request_does_not_poison_later_reads(
    #[case] fault: Fault,
    #[values(1, 0)] times: usize,
) {
    let name = format!("poison/{fault:?}-{times}.tif");
    let (store, engine, s) = opened(&name);
    let (x, y, w, h) = (700, 650, 300, 200);
    engine.clear();
    match times {
        0 => store.sticky(Some(fault)),
        n => store.arm(fault, n),
    }
    let first = read(&s, x, y, w, h);
    store.disarm();
    if times == 0 {
        // every request fails: so does the read
        assert_storage_error(&first, &name, "every request failing");
    } else if let Ok(img) = &first {
        assert_exact(img, x, y, "read through a transient fault");
    } else {
        assert_storage_error(&first, &name, "read through a transient fault");
    }
    // the store answers again: the same read (caches kept), then from a clean slate
    let again = read(&s, x, y, w, h).unwrap();
    assert_exact(&again, x, y, "read again");
    let around = read(&s, x - 200, y - 100, w + 400, h + 200).unwrap();
    assert_exact(&around, x - 200, y - 100, "neighbours read after");
    engine.clear();
    let fresh = read(&s, x, y, w, h).unwrap();
    assert_exact(&fresh, x, y, "read from a clean slate");
}

/// The first request of an open (its first block, which also gives the size) failing: the open
/// asks for the size alone (HEAD) and the slide reads its exact pixels. A short first block is
/// refused too (the adapter checks it against the object's size).
#[rstest]
#[case::error(Fault::Fail)]
#[case::long_body(Fault::Long(10))]
#[case::short_body(Fault::Short(100))]
// the bytes from 3 on for a first block asked from 0: refused (it would be cached at 0)
#[case::other_range(Fault::Shift(3))]
fn an_open_whose_first_request_fails(#[case] fault: Fault) {
    let name = format!("open/{fault:?}.tif");
    let store = Faulty::new();
    store.put(&name, tiff_bytes(W, H, 64));
    store.arm(fault, 1);
    let engine = engine_over("b", store.clone(), counted());
    let s = engine.open(url(&name).as_str()).unwrap();
    assert_eq!(store.heads(), 1, "HEAD requests");
    assert_eq!(
        (s.levels()[0].width, s.levels()[0].height),
        (u64::from(W), u64::from(H))
    );
    let img = read(&s, 30, 1400, 100, 100).unwrap();
    assert_exact(&img, 30, 1400, "after the open");
}

#[test]
fn a_missing_object_is_not_found() {
    let engine = engine_over("b", Faulty::new(), counted());
    match engine.open(url("missing/slide.tif").as_str()) {
        Err(Error::NotFound { path }) => assert!(path.ends_with("missing/slide.tif"), "{path}"),
        other => panic!("{:?}", other.map(|s| s.levels().len())),
    }
}

/// An empty object: no first byte to ask for; the open tells its size from a HEAD and fails as
/// a file of no known format.
#[test]
fn an_empty_object_is_an_unknown_format() {
    let store = Faulty::new();
    store.put("empty/slide.tif", Vec::new());
    let engine = engine_over("b", store.clone(), counted());
    let r = engine.open(url("empty/slide.tif").as_str());
    assert!(
        matches!(&r, Err(Error::UnknownFormat { location }) if location.ends_with("empty/slide.tif")),
        "{:?}",
        r.map(|s| s.levels().len())
    );
    assert_eq!(store.heads(), 1);
}

/// A request that hangs holds up the reads of its bytes only: a region elsewhere in the object
/// is read meanwhile; once it answers, the read waiting for it gets its exact pixels.
#[rstest]
#[timeout(Duration::from_secs(60))]
fn a_hung_request_holds_up_only_the_reads_of_its_bytes() {
    let (store, _engine, s) = opened("hang/slide.tif");
    // the tile table (at the end of the file) read first: the reads below share it
    read(&s, 0, 1499, 1, 1).unwrap();
    store.arm(Fault::Hang, 1);
    // 4 MB in: a block of its own
    let held = {
        let s = s.clone();
        std::thread::spawn(move || read(&s, 10, 650, 200, 100))
    };
    let t = Instant::now();
    while store.hanging() == 0 {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "the request was not sent"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    // 8 MB further: other blocks
    let other = read(&s, 1500, 1350, 300, 120).unwrap();
    assert_exact(&other, 1500, 1350, "read while another request hangs");
    assert!(!held.is_finished(), "the read of the hung bytes waits");
    store.release();
    let img = held.join().unwrap().unwrap();
    assert_exact(&img, 10, 650, "read once the request answered");
}

/// Reads dropped while their request is in flight (an async caller's timeout) leave nothing
/// behind: the same region read again gets its exact pixels without waiting for them.
#[rstest]
#[timeout(Duration::from_secs(60))]
fn reads_dropped_mid_request_leave_nothing_behind() {
    let (store, engine, s) = opened("dropped/slide.tif");
    engine.clear();
    store.sticky(Some(Fault::Slow(Duration::from_millis(1500))));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let dropped = rt.block_on(async {
        tokio::time::timeout(
            Duration::from_millis(100),
            s.read_async(crate::ReadRequest::at_level(0, 400, 300, 256, 256)),
        )
        .await
    });
    assert!(dropped.is_err(), "the read was dropped by its timeout");
    store.disarm();
    let t = Instant::now();
    let img = rt
        .block_on(s.read_async(crate::ReadRequest::at_level(0, 400, 300, 256, 256)))
        .unwrap();
    assert_exact(&img, 400, 300, "read again after a dropped read");
    assert!(
        t.elapsed() < Duration::from_secs(5),
        "waited {:?}",
        t.elapsed()
    );
}

/// Readers sharing blocks while one request fails: only the reads that wait for that request may
/// fail, each with its error, every other read gets its exact pixels, and every region read
/// again does.
#[rstest]
#[timeout(Duration::from_secs(120))]
fn one_failed_request_fails_the_reads_waiting_for_it(#[values(0, 3, 9)] nth: usize) {
    let name = format!("shared/slide-{nth}.tif");
    let (store, engine, s) = opened(&name);
    engine.clear();
    // the requests before it answer, then one fails
    store.arm(Fault::Slow(Duration::ZERO), nth);
    store.arm(Fault::Fail, 1);
    // overlapping regions: neighbouring readers share blocks and tiles
    let regions: Vec<(i64, i64)> = (0..12).map(|i| ((i % 4) * 300, (i / 4) * 450)).collect();
    let got: Vec<Result<Image>> = std::thread::scope(|scope| {
        let hs: Vec<_> = regions
            .iter()
            .map(|&(x, y)| {
                let s = s.clone();
                scope.spawn(move || read(&s, x, y, 400, 300))
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for (&(x, y), r) in regions.iter().zip(&got) {
        match r {
            Ok(img) => assert_exact(img, x, y, "concurrent read"),
            Err(_) => assert_storage_error(r, &name, "failed read"),
        }
    }
    for &(x, y) in &regions {
        assert_exact(&read(&s, x, y, 400, 300).unwrap(), x, y, "read again");
    }
}

/// Objects without an ETag cannot be told apart by version: each open reads the object as it is
/// now, a replaced one (another size) with its new size and pixels.
#[test]
fn objects_without_an_etag_are_read_afresh_by_each_open() {
    let store = Faulty::new();
    store.set_etag(None);
    store.put("noetag/slide.tif", tiff_bytes(W, H, 64));
    let engine = engine_over("b", store.clone(), counted());
    let a = engine.open(url("noetag/slide.tif").as_str()).unwrap();
    assert_exact(&read(&a, 5, 5, 100, 100).unwrap(), 5, 5, "first open");
    store.put("noetag/slide.tif", tiff_bytes(W - 100, H, 32));
    let b = engine.open(url("noetag/slide.tif").as_str()).unwrap();
    assert_eq!(
        (b.levels()[0].width, b.levels()[0].height),
        (u64::from(W) - 100, u64::from(H))
    );
    assert_exact(&read(&b, 5, 5, 100, 100).unwrap(), 5, 5, "second open");
    assert_exact(
        &read(&b, 1800, 1400, 100, 100).unwrap(),
        1800,
        1400,
        "second open, last tiles",
    );
}
