//! `Slide::open_store` with a disk cache and open traces on: a caller's clients keep nothing
//! on disk and are not traced, so two clients whose objects share a path, a length and a
//! version tag are never served each other's bytes. A test binary of its own: it sets the
//! global engine.

use std::{path::PathBuf, sync::Arc};

use lamelle::{Engine, ReadRequest, blocking::Slide, config::DiskCache, config::StoreOptions};
use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as ObjPath};

/// A 64 x 64 RGB slide of 16-pixel tiles whose pixels `px` gives: the same length for any
/// `px`.
fn slide(px: impl Fn(u32, u32) -> [u8; 3]) -> Vec<u8> {
    let mut w = lamelle_testkit::tiff::W::classic();
    let e = w.rgb_tiled(64, 64, 16, px);
    let d = w.ifd(&e);
    w.set_first(d);
    w.finish()
}

/// A store in memory holding `bytes` at `key`, its first object: tag "0" in every such store.
fn store_with(key: &str, bytes: Vec<u8>) -> Arc<dyn ObjectStore> {
    let mem = Arc::new(InMemory::new());
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(mem.put(&ObjPath::from(key), bytes.into()))
        .unwrap();
    mem
}

#[test]
fn callers_clients_stay_off_the_disk_tier_and_traces() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("open-store-disk-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = StoreOptions::default()
        .disk_cache(Some(DiskCache::new(dir.join("bytes"))))
        .open_traces(Some(dir.join("traces")));
    let engine = Engine::builder().store(store).build().unwrap();
    assert!(
        Engine::set_global(engine).is_ok(),
        "the global engine was in use"
    );

    let a = slide(lamelle_testkit::tiff::px);
    let b = slide(|x, y| [255 - x as u8, y as u8, 7]);
    assert_eq!(a.len(), b.len());
    assert_ne!(a, b);
    let r = || {
        ReadRequest::builder()
            .location(0, 0)
            .level(0)
            .size(64, 64)
            .build()
    };
    let first = Slide::open_store(store_with("s/slide.tif", a), "s/slide.tif").unwrap();
    let pa = first.read(r()).unwrap();
    Engine::global().clear();
    let second = Slide::open_store(store_with("s/slide.tif", b), "s/slide.tif").unwrap();
    let pb = second.read(r()).unwrap();
    assert_ne!(pa, pb, "the second store was served the first one's bytes");
    assert_eq!(pb.as_bytes()[..3], [255, 0, 7]);
    let st = Engine::global().stats().store.unwrap();
    assert_eq!((st.disk_bytes, st.disk_hits), (0, 0));
    assert_eq!(walk(&dir.join("traces")), 0, "trace files written");
}

/// The regular files under `p`, 0 when it does not exist.
fn walk(p: &std::path::Path) -> usize {
    let Ok(d) = std::fs::read_dir(p) else {
        return 0;
    };
    d.flatten()
        .map(|e| {
            let p = e.path();
            if p.is_dir() { walk(&p) } else { 1 }
        })
        .sum()
}
