//! Exercise only the API an application can import, including with no default features.
use lamelle_testkit::slides::TempDir;

use lamelle::{Engine, Error, Region, Slide, blocking};

#[cfg(unix)]
#[test]
fn local_paths_preserve_non_utf8_names() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let dir = TempDir::new("non-utf8");
    // The core requires a UTF-8 basename to resolve companions, not a UTF-8 parent.
    let parent = dir.0.join(OsStr::from_bytes(b"slides-\xff"));
    std::fs::create_dir(&parent).unwrap();
    let path = parent.join("slide.tif");
    std::fs::write(&path, lamelle_testkit::slides::tiff_bytes(64, 64, 16)).unwrap();
    let engine = Engine::builder().threads(1).build().unwrap();
    assert_eq!(engine.open_blocking(path).unwrap().levels()[0].width, 64);
}

#[tokio::test]
async fn both_facades_share_the_global_engine_and_read_the_same_pixels() -> lamelle::Result<()> {
    let engine = Engine::builder().threads(2).build()?;
    assert!(Engine::set_global(engine).is_ok());
    assert!(Engine::set_global(Engine::builder().threads(1).build()?).is_err());

    let fixture = lamelle_testkit::corpus::synthetic()
        .into_iter()
        .find(|s| s.name == "vmu-three-columns")
        .unwrap();
    let dir = TempDir::new("facades");
    let path = fixture.write_to(&dir.0).unwrap();
    let a = Slide::open(&path).await?;
    let b = blocking::Slide::open(&path)?;
    assert_eq!(a.engine().stats().pool.threads, 2);
    assert_eq!(b.engine().stats().pool.threads, 2);

    let custom = Engine::builder().threads(1).build()?;
    let sync = custom.open_with_blocking(&path, Default::default())?;
    let asynchronous = sync.engine().open_with(&path, Default::default()).await?;
    assert_eq!(asynchronous.engine().stats().pool.threads, 1);
    let reopened = asynchronous.engine().open_blocking(&path)?;
    assert_eq!(reopened.engine().stats().pool.threads, 1);
    assert_eq!(a.levels(), b.levels());
    let region = || Region::level(0, 7, 9, 32, 24);
    assert_eq!(a.read(region()).await?, b.read(region())?);
    assert_eq!(
        a.has_data(0, 7, 9, 32, 24).await?,
        b.has_data(0, 7, 9, 32, 24)?
    );
    assert_eq!(a.icc_profile().await?, b.icc_profile()?);
    let name = &a.associated().first().unwrap().name;
    assert_eq!(a.read_associated(name).await?, b.read_associated(name)?);

    let invalid = || Region::level(a.levels().len(), 0, 0, 1, 1);
    assert!(matches!(
        a.read(invalid()).await,
        Err(Error::InvalidRequest(_))
    ));
    assert!(matches!(b.read(invalid()), Err(Error::InvalidRequest(_))));

    #[cfg(feature = "deepzoom")]
    {
        let az = lamelle::DeepZoom::new(&a, Default::default())?;
        let bz = blocking::DeepZoom::new(&b, Default::default())?;
        assert_eq!(az.level_dimensions(), bz.level_dimensions());
        let top = az.level_count() - 1;
        assert_eq!(az.tile(top, 0, 0).await?, bz.tile(top, 0, 0)?);
        assert_eq!(a.thumbnail(24, 24).await?, b.thumbnail(24, 24)?);
    }
    Ok(())
}
