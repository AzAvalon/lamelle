//! Open traces (`StoreOptions::open_traces`): the first open of a slide records what it read;
//! the next one fetches it at once and reads the same pixels; a replaced object is traced
//! again.

use std::path::{Path, PathBuf};

use lamelle_testkit::slides::tiff_bytes;

use crate::store::{
    StoreOptions,
    adapter::faulty::{Faulty, engine_over},
};

/// A scratch directory of its own per test, emptied.
fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lamelle-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The traces of `dir` that name `what`.
fn traces_kept(dir: &Path, what: &str) -> usize {
    let Ok(uid_dirs) = std::fs::read_dir(dir) else {
        return 0;
    };
    uid_dirs
        .filter_map(|d| std::fs::read_dir(d.ok()?.path()).ok())
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.ok()?.path()).ok())
        .filter(|t| t.contains(what))
        .count()
}

#[test]
fn opens_are_recorded_and_replayed() {
    let traces = scratch("open-traces");
    let store = Faulty::new();
    store.put("store/grid.tif", tiff_bytes(4000, 3000, 64));
    let opts = StoreOptions::default()
        .hedge(false)
        .open_traces(Some(traces.clone()));
    let engine = engine_over("b", store.clone(), opts);
    let open = || {
        engine.clear();
        let before = engine.stats().store.map_or(0, |s| s.requests);
        let slide = engine.open("mem://b/store/grid.tif").unwrap();
        let requests = engine.stats().store.unwrap().requests - before;
        let img = slide
            .read(crate::ReadRequest::at_level(0, 1000, 700, 600, 400))
            .unwrap();
        (requests, img.as_bytes().to_vec())
    };
    let (r1, h1) = open();
    // one object: its trace, no slide trace
    assert_eq!(traces_kept(&traces, "grid.tif"), 1);
    let (r2, h2) = open();
    assert_eq!(h2, h1, "the same pixels");
    assert!(
        r2 <= r1,
        "a replayed open sends at most the first one's requests: {r2} > {r1}"
    );
    assert_eq!(
        traces_kept(&traces, "grid.tif"),
        1,
        "a replayed trace is not written again"
    );

    // a replaced object (another size): traced again, its pixels read right
    store.put("store/grid.tif", tiff_bytes(3900, 3000, 64));
    let (_, h3) = open();
    assert_eq!(h3, h1, "the region holds the same pixels in the new object");
    assert_eq!(traces_kept(&traces, "grid.tif"), 2);
    std::fs::remove_dir_all(&traces).unwrap();
}

/// A replayed open of an object whose trace says what the parse reads starts those fetches
/// before the parse asks: with the blocks cleared, its requests are fewer or as many, and the
/// parse waits on them instead of sending its own one after the other.
#[test]
fn a_trace_in_memory_serves_the_next_open() {
    let store = Faulty::new();
    store.put("grid.tif", tiff_bytes(4000, 3000, 64));
    let engine = engine_over("b", store.clone(), StoreOptions::default().hedge(false));
    let open = || {
        engine.clear();
        let gets = store.gets();
        let s = engine.open("mem://b/grid.tif").unwrap();
        let img = s
            .read(crate::ReadRequest::at_level(0, 10, 20, 300, 200))
            .unwrap();
        (store.gets() - gets, img.as_bytes().to_vec())
    };
    let (first, a) = open();
    let (again, b) = open();
    assert_eq!(a, b);
    assert!(again <= first, "{again} > {first}");
}

/// A failed open saves no trace.
#[test]
fn a_failed_open_saves_no_trace() {
    let traces = scratch("failed-open");
    let store = Faulty::new();
    store.put("bad.tif", b"II*\0garbage, not a TIFF".to_vec());
    let opts = StoreOptions::default()
        .hedge(false)
        .open_traces(Some(traces.clone()));
    let engine = engine_over("b", store, opts);
    assert!(engine.open("mem://b/bad.tif").is_err());
    assert_eq!(traces_kept(&traces, "bad.tif"), 0);
    std::fs::remove_dir_all(&traces).unwrap();
}
