//! Exercise only the API an application can import, including with no default features.
use lamelle_testkit::slides::TempDir;

use lamelle::{ByteSize, Engine, Error, PixelFormat, ReadRequest, Slide, blocking};

#[test]
fn cache_capacities_keep_exact_units() -> lamelle::Result<()> {
    let engine = Engine::builder()
        .threads(1)
        .tile_cache(ByteSize::mib(3))
        .metadata_cache(ByteSize::bytes(123_456))
        .deepzoom_cache(ByteSize::bytes(0))
        .build()?;
    let stats = engine.stats();
    assert_eq!(stats.tiles.budget, 3 * 1024 * 1024);
    assert_eq!(stats.metadata.budget, 123_456);
    assert_eq!(stats.deepzoom.budget, 0);
    assert_eq!(
        ByteSize::mib(u32::MAX).as_bytes(),
        u64::from(u32::MAX) << 20
    );
    Ok(())
}

#[tokio::test]
async fn both_origins_select_known_level_two_pixels() -> lamelle::Result<()> {
    use lamelle_testkit::slides::{StripDir, strip_pixel, strip_tiff_bytes};

    let levels = [
        StripDir::new(600, 400),
        StripDir {
            subfile: Some(1),
            mark: 1,
            ..StripDir::new(300, 200)
        },
        StripDir {
            subfile: Some(1),
            mark: 2,
            ..StripDir::new(150, 100)
        },
    ];
    let dir = TempDir::new("origins");
    let path = dir.0.join("levels.tif");
    std::fs::write(&path, strip_tiff_bytes(&levels)).unwrap();
    let engine = Engine::builder().threads(1).build()?;
    let slide = engine.open(&path).await?;
    let sync = engine.open_blocking(&path)?;
    let window = ReadRequest::builder().level(2).size(3, 2);
    let local = window.location(7, 9).build();
    // Level 2 is 4x downsampled. Only the origin is scaled, truncating 31/4 to 7.
    let full = ReadRequest::builder()
        .location_level0(31, 36)
        .size(3, 2)
        .level(2)
        .build();
    let expected: Vec<_> = (9..11)
        .flat_map(|y| (7..10).flat_map(move |x| strip_pixel(&levels[2], x, y)))
        .collect();
    for request in [local, full] {
        let image = slide.read(request).await?;
        assert_eq!(
            (image.width(), image.height(), image.format()),
            (3, 2, PixelFormat::Rgb8)
        );
        assert_eq!(image.as_bytes(), expected);
        assert_eq!(sync.read(request)?, image);
    }
    let padded = ReadRequest::builder()
        .location(-1, 0)
        .level(2)
        .size(2, 1)
        .pixel_format(PixelFormat::Rgba8)
        .build();
    assert_eq!(sync.read(padded)?.as_bytes(), &[0, 0, 0, 0, 0, 0, 2, 255]);
    Ok(())
}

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
    let region = || {
        ReadRequest::builder()
            .location(7, 9)
            .level(0)
            .size(32, 24)
            .build()
    };
    assert_eq!(a.read(region()).await?, b.read(region())?);
    assert_eq!(
        a.has_data(0, 7, 9, 32, 24).await?,
        b.has_data(0, 7, 9, 32, 24)?
    );
    assert_eq!(a.icc_profile().await?, b.icc_profile()?);
    let name = &a.associated().first().unwrap().name;
    assert_eq!(a.read_associated(name).await?, b.read_associated(name)?);

    let invalid = || {
        ReadRequest::builder()
            .location(0, 0)
            .level(a.levels().len())
            .size(1, 1)
            .build()
    };
    assert!(matches!(
        a.read(invalid()).await,
        Err(Error::InvalidRequest(_))
    ));
    assert!(matches!(b.read(invalid()), Err(Error::InvalidRequest(_))));

    #[cfg(feature = "deepzoom")]
    {
        let options = lamelle::DeepZoomOptions::builder().tile_size(254).build();
        let az = lamelle::DeepZoom::new(&a, options)?;
        let bz = blocking::DeepZoom::new(&b, options)?;
        assert_eq!(az.level_dimensions(), bz.level_dimensions());
        let top = az.level_count() - 1;
        let before = a.engine().stats().reads;
        assert_eq!(az.tile(top, 0, 0).await?, bz.tile(top, 0, 0)?);
        assert_eq!(a.stats().reads, 2);
        assert_eq!(b.stats().reads, 2);
        let after = a.engine().stats().reads;
        assert_eq!(after.latency.since(&before.latency).count(), 2);
        assert_eq!(after.pixels, a.stats().pixels + b.stats().pixels);
        assert_eq!(a.thumbnail(24, 24).await?, b.thumbnail(24, 24)?);
    }
    Ok(())
}
