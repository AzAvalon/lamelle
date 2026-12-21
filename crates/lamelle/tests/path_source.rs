//! A `Path` is always a local file, even when its text looks like a URL; text is a URL when it
//! starts with `scheme://`. Its own test binary: it changes the working directory.
use std::path::{Path, PathBuf};

use lamelle::{Engine, error::ErrorKind};
use lamelle_testkit::slides::TempDir;

#[cfg(unix)]
#[test]
fn paths_that_look_like_urls_stay_local() {
    let dir = TempDir::new("path-source");
    // `a://b/slide.tif` relative to `dir`: the directories `a:` and `b` (the empty component
    // between the slashes collapses).
    std::fs::create_dir_all(dir.0.join("a:").join("b")).unwrap();
    std::fs::write(
        dir.0.join("a:").join("b").join("slide.tif"),
        lamelle_testkit::slides::tiff_bytes(64, 64, 16),
    )
    .unwrap();
    std::env::set_current_dir(&dir.0).unwrap();
    let engine = Engine::builder().threads(1).build().unwrap();

    let path = Path::new("a://b/slide.tif");
    assert_eq!(engine.open_blocking(path).unwrap().levels()[0].width, 64);
    assert_eq!(
        engine.open_blocking(PathBuf::from(path)).unwrap().levels()[0].width,
        64
    );
    let owned = path.to_path_buf();
    assert_eq!(engine.open_blocking(&owned).unwrap().levels()[0].width, 64);
    // the same text as a string is a URL of an unknown scheme
    let err = engine.open_blocking("a://b/slide.tif").unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Caller, "{err}");
    assert!(err.to_string().contains("URL"), "{err}");
}
