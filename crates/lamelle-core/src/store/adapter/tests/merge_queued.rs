//! Merging of queued object-store requests: with two request slots and no readahead,
//! concurrent reads queue and are merged; every read still gets its pixels, and a merged request
//! that fails fails only the reads that sent it: the requests it took along are sent again
//! alone. A store always merges the requests
//! that wait for a slot.

use std::time::Duration;

use lamelle_testkit::slides::{hash, tiff_bytes, write_tiff};
use rstest::rstest;

use crate::{
    api::{Engine, Slide},
    core::error::{Error, Result},
    store::adapter::faulty::{Fault, Faulty, counted, engine_over},
};

/// 16 threads reading 96 neighbouring regions of `remote`: (region index, its hash or error).
fn read_all(remote: &Slide, regions: &[(i64, i64)]) -> Vec<(usize, Result<u64>)> {
    std::thread::scope(|scope| {
        let hs: Vec<_> = (0..16)
            .map(|t| {
                let remote = remote.clone();
                scope.spawn(move || {
                    (t..regions.len())
                        .step_by(16)
                        .map(|i| {
                            let (x, y) = regions[i];
                            let r = remote.read(crate::ReadRequest::at_level(0, x, y, 200, 200));
                            (i, r.map(|img| hash(img.as_bytes())))
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    })
}

/// Whether `e` is the store's error.
fn is_storage(e: &Error) -> bool {
    match e {
        Error::Storage(_) => true,
        Error::Shared(e) => matches!(&**e, Error::Storage(_)),
        _ => false,
    }
}

/// Requests queued behind the 2 slots merge; `fault` on `times` of them (none: 0): a read gets
/// its exact pixels or the store's error, at most one read fails per failed request, and every
/// region read again gets its exact pixels.
#[rstest]
#[case::no_fault(None, 0)]
#[case::one_error(Some(Fault::Fail), 1)]
#[case::three_errors(Some(Fault::Fail), 3)]
#[case::one_short_body(Some(Fault::Short(10)), 1)]
#[timeout(Duration::from_secs(300))]
fn queued_requests_merge_and_reads_stay_exact(#[case] fault: Option<Fault>, #[case] times: usize) {
    let name = format!("grid-{fault:?}-{times}.tif");
    let store = Faulty::new();
    store.put(&name, tiff_bytes(2000, 1500, 64));
    // readahead would serve this small file from a few chunks: no requests left to queue; the
    // requests are what is tested: no hedges
    let opts = counted().max_requests(2).readahead(false);
    let engine: Engine = engine_over("b", store.clone(), opts);
    let (p, _dir) = write_tiff("merge-queued", 2000, 1500, 64);
    let local = engine.open(p.as_path()).unwrap();
    let remote = engine.open(format!("mem://b/{name}").as_str()).unwrap();
    let regions: Vec<(i64, i64)> = (0..96).map(|i| ((i % 12) * 160, (i / 12) * 170)).collect();
    let want = |i: usize| {
        let (x, y) = regions[i];
        let img = local
            .read(crate::ReadRequest::at_level(0, x, y, 200, 200))
            .unwrap();
        hash(img.as_bytes())
    };
    engine.clear();
    if let Some(f) = fault {
        // past the first requests: some wait in the queue by then
        store.arm(Fault::Slow(Duration::ZERO), 4);
        store.arm(f, times);
    }
    let got = read_all(&remote, &regions);
    store.disarm();
    assert_eq!(got.len(), regions.len());
    let failed = got.iter().filter(|(_, r)| r.is_err()).count();
    assert!(
        failed <= times,
        "{failed} reads failed for {times} failed requests"
    );
    for (i, r) in &got {
        match r {
            Ok(h) => assert_eq!(*h, want(*i), "{:?}", regions[*i]),
            Err(e) => assert!(is_storage(e), "{e}"),
        }
    }
    for (i, r) in read_all(&remote, &regions) {
        assert_eq!(r.unwrap(), want(i), "{:?} read again", regions[i]);
    }
}
