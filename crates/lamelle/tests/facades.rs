//! Exercise only the API an application can import, including with no default features.
use std::sync::Arc;

use lamelle::{Engine, Error, Location, MemBlob, MemDir, Region, Slide, blocking};

#[tokio::test]
async fn both_facades_share_the_global_engine_and_read_the_same_pixels() -> lamelle::Result<()> {
    let engine = Engine::builder().threads(2).build()?;
    assert!(Engine::set_global(engine).is_ok());
    assert!(blocking::Engine::set_global(blocking::Engine::builder().threads(1).build()?).is_err());
    assert_eq!(blocking::Engine::default().stats().pool.threads, 2);

    let fixture = lamelle_testkit::corpus::synthetic()
        .into_iter()
        .find(|s| s.name == "vmu-three-columns")
        .unwrap();
    let mut dir = MemDir::new();
    for (name, data) in fixture.files {
        dir.insert(&name, Arc::new(MemBlob::new(data)))?;
    }
    let dir = Arc::new(dir);
    let location = || Location::Dir(dir.clone(), fixture.open.clone());
    let a = Slide::open(location()).await?;
    let b = blocking::Slide::open(location())?;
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
