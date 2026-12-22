//! `Slide::open_store`: slides in an object store the caller built read the pixels of the same
//! files on disk, slides of several files included.

use std::{path::PathBuf, sync::Arc};

use lamelle::{
    ByteSize, Error, OpenOptions, ReadRequest,
    blocking::Slide,
    config::Limits,
    object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as ObjPath},
};

fn scratch(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("open-store-{}", std::process::id()))
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A store in memory holding `files` under `prefix`.
fn store_of(prefix: &str, files: &[(String, Vec<u8>)]) -> Arc<dyn ObjectStore> {
    let mem = Arc::new(InMemory::new());
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    for (rel, bytes) in files {
        let p = ObjPath::parse(format!("{prefix}/{rel}")).unwrap();
        rt.block_on(mem.put(&p, bytes.clone().into())).unwrap();
    }
    mem
}

#[test]
fn custom_engine_opens_the_same_store_in_both_modes() -> lamelle::Result<()> {
    let files = vec![(
        "slide.tif".into(),
        lamelle_testkit::slides::tiff_bytes(64, 64, 16),
    )];
    let store = store_of("b", &files);
    let engine = lamelle::Engine::builder().threads(1).build()?;
    let path = "b/slide.tif";
    let slide = engine.open_store_blocking(store.clone(), path)?;
    let region = || {
        ReadRequest::builder()
            .location(0, 0)
            .level(0)
            .size(32, 32)
            .build()
    };
    let expected = slide.read(region())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        let other = engine.open_store(store, path).await?;
        assert_eq!(other.read(region()).await?, expected);
        assert_eq!(other.engine().stats().pool.threads, 1);
        Ok::<_, Error>(())
    })?;
    assert!(engine.stats().store.unwrap().requests > 0);
    Ok(())
}

#[test]
fn store_opens_take_options_of_one_slide() -> lamelle::Result<()> {
    let files = vec![(
        "slide.tif".into(),
        lamelle_testkit::slides::tiff_bytes(64, 64, 16),
    )];
    let store = store_of("b", &files);
    let engine = lamelle::Engine::builder().threads(1).build()?;
    let mut limits = Limits::DEFAULT;
    limits.read_bytes = ByteSize::bytes(16 * 16 * 3);
    let options = OpenOptions::builder().limits(limits).build();
    let window = |side| {
        ReadRequest::builder()
            .location(0, 0)
            .level(0)
            .size(side, side)
            .build()
    };
    let slide = engine.open_store_with_blocking(store.clone(), "b/slide.tif", options.clone())?;
    let small = slide.read(window(16))?;
    assert!(matches!(
        slide.read(window(17)),
        Err(Error::LimitExceeded { .. })
    ));
    // the engine's own limits still hold for its other slides
    let other = engine.open_store_blocking(store.clone(), "b/slide.tif")?;
    other.read(window(17))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        let slide = engine
            .open_store_with(store, "b/slide.tif", options)
            .await?;
        assert_eq!(slide.read(window(16)).await?, small);
        assert!(matches!(
            slide.read(window(17)).await,
            Err(Error::LimitExceeded { .. })
        ));
        Ok(())
    })
}

#[test]
fn slides_of_a_callers_store_read_as_on_disk() {
    let mut compared = 0;
    let mut several = 0;
    for s in lamelle_testkit::corpus::synthetic() {
        let dir = scratch(s.name);
        let path = s.write_to(&dir).unwrap();
        let Ok(on_disk) = Slide::open(&path) else {
            continue;
        };
        // a DICOM series is opened by its directory, which a store has no object for
        if s.open.is_empty() || !s.files.iter().any(|(p, _)| *p == s.open) {
            continue;
        }
        let store = store_of("bucket/slides", &s.files);
        let slide = Slide::open_store(store, &format!("/bucket/slides/{}", s.open))
            .unwrap_or_else(|e| panic!("{}: {e}", s.name));
        assert_eq!(slide.levels(), on_disk.levels(), "{}", s.name);
        assert_eq!(slide.properties(), on_disk.properties(), "{}", s.name);
        several += usize::from(s.files.len() > 1);
        for (level, l) in on_disk.levels().iter().enumerate() {
            let w = u32::try_from(l.width.min(300)).unwrap();
            let h = u32::try_from(l.height.min(200)).unwrap();
            let r = || {
                ReadRequest::builder()
                    .location(1, 1)
                    .level(level)
                    .size(w, h)
                    .build()
            };
            match (on_disk.read(r()), slide.read(r())) {
                (Ok(want), Ok(got)) => {
                    assert!(got == want, "{} level {level}", s.name);
                    compared += 1;
                }
                (Err(_), Err(_)) => {}
                (want, got) => panic!("{} level {level}: {got:?} against {want:?}", s.name),
            }
        }
    }
    assert!(compared > 20, "{compared} levels compared");
    assert!(several > 0, "no slide of several files");
}

#[test]
fn a_missing_object_or_no_name_fails() {
    let store = store_of("b", &[("x.svs".into(), vec![1, 2, 3])]);
    assert!(matches!(
        Slide::open_store(Arc::clone(&store), "b/none.svs"),
        Err(Error::NotFound { .. })
    ));
    assert!(matches!(
        Slide::open_store(Arc::clone(&store), "b/"),
        Err(Error::InvalidRequest(_))
    ));
    assert!(matches!(
        Slide::open_store(store, "b/x.svs"),
        Err(Error::UnknownFormat { .. })
    ));
}

/// Opens of one client share its back-end: a second open of the same object reads the header
/// from the block cache and asks the store only whether the object changed; another client
/// of the same objects shares nothing.
#[test]
fn opens_of_one_client_share_its_back_end() {
    let s = lamelle_testkit::corpus::synthetic()
        .into_iter()
        .find(|s| s.name == "tiff-aperio")
        .unwrap();
    let store = store_of("b", &s.files);
    // Keep counters local: unrelated parallel tests also open stores on the global engine.
    let engine = lamelle::Engine::builder().threads(1).build().unwrap();
    let requests = || {
        engine
            .stats()
            .store
            .map_or((0, 0), |st| (st.requests, st.bytes_requested))
    };
    let path = format!("b/{}", s.open);
    let r = || {
        ReadRequest::builder()
            .location(0, 0)
            .level(0)
            .size(64, 64)
            .build()
    };
    let first = engine
        .open_store_blocking(Arc::clone(&store), &path)
        .unwrap();
    let want = first.read(r()).unwrap();
    let (n0, b0) = requests();
    assert!(n0 > 0 && b0 > 0);
    drop(first);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        let again = engine.open_store(Arc::clone(&store), &path).await.unwrap();
        assert_eq!(again.read(r()).await.unwrap(), want);
    });
    let (n1, b1) = requests();
    // one conditional request for the open, answered "not modified": no byte fetched
    assert!(n1 - n0 <= 1, "{} requests", n1 - n0);
    assert_eq!(b1, b0, "bytes fetched again");
    // another client of the same bytes: its own back-end, the bytes fetched again
    let other = store_of("b", &s.files);
    let third = engine.open_store_blocking(other, &path).unwrap();
    assert_eq!(third.read(r()).unwrap(), want);
    assert!(requests().1 > b1);
}

/// An object key is taken as it is: a `\` in it is part of the name, not a separator (the
/// paths of a `MemDir` are the ones normalised).
#[test]
fn object_keys_keep_their_backslashes() {
    let s = lamelle_testkit::corpus::synthetic()
        .into_iter()
        .find(|s| s.name == "tiff-aperio")
        .unwrap();
    let bytes = s.files[0].1.clone();
    let store = store_of("b", &[("we\\ird.svs".into(), bytes)]);
    let slide = Slide::open_store(store, "b/we\\ird.svs").unwrap();
    assert_eq!(slide.info().flavor, "aperio");
}
