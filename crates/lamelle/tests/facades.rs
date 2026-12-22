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
    // Level 2 is 4x downsampled. Only the origin is scaled: 31/4 is rounded down to 7.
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
    // a negative origin is rounded down too, and `has_data` places its window at the same pixel
    let one_before = ReadRequest::builder()
        .location_level0(-1, 0)
        .size(1, 1)
        .level(2)
        .build();
    assert!(!sync.has_data(one_before)?);
    assert!(!slide.has_data(one_before).await?);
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
    assert_eq!(a.has_data(region()).await?, b.has_data(region())?);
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

/// A level-0 origin lands where the same point is in the pixels the read is made of: a reduced
/// read divides it by the level's downsample times `2^reduce`. `has_data` places its window as
/// the read does, and refuses another image than the main one.
#[test]
fn level0_origins_and_has_data_follow_reduce() -> lamelle::Result<()> {
    let dir = TempDir::new("level0-reduce");
    let path = dir.0.join("slide.svs");
    let bytes = lamelle_testkit::deepzoom17::aperio_jpeg_at(
        usize::MAX,
        u32::MAX,
        u32::MAX,
        &[(1024, 1024), (256, 256)],
    );
    std::fs::write(&path, bytes).unwrap();
    let engine = Engine::builder().threads(1).build()?;
    let slide = engine.open_blocking(&path)?;
    assert_eq!(slide.levels()[1].downsample, 4.0);
    let at = |x: i64, y: i64| {
        ReadRequest::builder()
            .level(1)
            .location(x, y)
            .size(8, 8)
            .reduce(1)
            .build()
    };
    let at0 = |x0: i64, y0: i64| {
        ReadRequest::builder()
            .level(1)
            .location_level0(x0, y0)
            .size(8, 8)
            .reduce(1)
            .build()
    };
    // level 0 (128, 128) is level 1 (32, 32), reduced once (16, 16)
    let expected = slide.read(at(16, 16))?;
    assert_ne!(expected, slide.read(at(32, 32))?);
    assert_eq!(slide.read(at0(128, 128))?, expected);

    // the reduced level is 128 px wide: a window past it holds no data
    assert!(slide.has_data(at(120, 120))?);
    assert!(!slide.has_data(at(128, 0))?);
    assert!(slide.has_data(at0(1016, 0))?);
    assert!(!slide.has_data(at0(1024, 0))?);
    let other = ReadRequest::builder()
        .level(0)
        .location(0, 0)
        .size(8, 8)
        .image(1)
        .build();
    // an image the slide does not have
    assert!(slide.has_data(other).is_err());
    Ok(())
}

/// Every setting given to the builder reads back; the ones left out are core's defaults.
#[cfg(feature = "deepzoom")]
#[test]
fn deepzoom_options_read_back() {
    use lamelle::{
        DeepZoomOptions,
        deepzoom::{LevelSelection, ResizeFilter},
    };

    let defaults = DeepZoomOptions::builder().tile_size(254).build();
    assert_eq!(
        (
            defaults.tile_size(),
            defaults.overlap(),
            defaults.limit_bounds(),
            defaults.level_selection(),
            defaults.resize_filter(),
            defaults.pixel_format(),
            defaults.reduced_decode(),
            defaults.composed_levels(),
        ),
        (
            254,
            0,
            false,
            LevelSelection::default(),
            ResizeFilter::default(),
            PixelFormat::Rgb8,
            false,
            false,
        )
    );
    let partial = DeepZoomOptions::builder().overlap(2).limit_bounds(true);
    let set = partial
        .clone()
        .tile_size(512)
        .level_selection(LevelSelection::Finer)
        .resize_filter(ResizeFilter::Bilinear)
        .pixel_format(PixelFormat::Rgba8)
        .reduced_decode(true)
        .composed_levels(true)
        .build();
    assert!(format!("{partial:?}").contains("overlap"));
    assert_eq!(
        (
            set.tile_size(),
            set.overlap(),
            set.limit_bounds(),
            set.level_selection(),
            set.resize_filter(),
            set.pixel_format(),
            set.reduced_decode(),
            set.composed_levels(),
        ),
        (
            512,
            2,
            true,
            LevelSelection::Finer,
            ResizeFilter::Bilinear,
            PixelFormat::Rgba8,
            true,
            true,
        )
    );
}

/// Every setting given to the request builder reads back; the ones left out are the defaults,
/// and only the origin given is `Some`.
#[test]
fn read_request_reads_back() {
    let defaults = ReadRequest::builder()
        .level(2)
        .location(-3, 5)
        .size(7, 9)
        .build();
    assert_eq!(
        (
            defaults.level(),
            defaults.size(),
            defaults.location(),
            defaults.location_level0(),
            defaults.pixel_format(),
            defaults.image(),
            defaults.reduce(),
        ),
        (2, (7, 9), Some((-3, 5)), None, PixelFormat::Rgb8, 0, 0)
    );
    let set = ReadRequest::builder()
        .location_level0(40, 60)
        .size(1, 2)
        .level(1)
        .pixel_format(PixelFormat::Rgba8)
        .image(3)
        .reduce(2)
        .build();
    assert_eq!(
        (
            set.level(),
            set.size(),
            set.location(),
            set.location_level0(),
            set.pixel_format(),
            set.image(),
            set.reduce(),
        ),
        (1, (1, 2), None, Some((40, 60)), PixelFormat::Rgba8, 3, 2)
    );
}

/// Options left out of the builder keep the engine's settings, as the default does; the ones
/// given read back and apply to the open.
#[test]
fn open_options_read_back_and_apply() -> lamelle::Result<()> {
    use lamelle::{
        OpenOptions,
        builders::{OpenOptionsBuilder, open_options_builder},
        config::Limits,
    };

    let none = OpenOptions::builder().build();
    assert_eq!(none, OpenOptions::default());
    assert_eq!((none.limits(), none.mmap()), (None, None));

    let mut limits = Limits::DEFAULT;
    limits.read_bytes = ByteSize::bytes(16);
    let partial: OpenOptionsBuilder<open_options_builder::SetMmap> =
        OpenOptions::builder().mmap(false);
    assert!(format!("{partial:?}").contains("mmap"));
    let set = partial.clone().limits(limits).build();
    assert_eq!((set.limits(), set.mmap()), (Some(limits), Some(false)));
    assert_eq!(partial.build().limits(), None);

    let dir = TempDir::new("open-options");
    let path = dir.0.join("slide.tif");
    std::fs::write(&path, lamelle_testkit::slides::tiff_bytes(64, 64, 16)).unwrap();
    let engine = Engine::builder().threads(1).build()?;
    let request = ReadRequest::builder()
        .level(0)
        .location(0, 0)
        .size(8, 8)
        .build();
    assert!(
        engine
            .open_with_blocking(&path, none)?
            .read(request)
            .is_ok()
    );
    let tight = engine.open_with_blocking(&path, set)?;
    assert!(matches!(
        tight.read(request),
        Err(Error::LimitExceeded { .. })
    ));
    Ok(())
}

#[test]
fn non_exhaustive_values_build_with_their_constructors() {
    use lamelle::metadata::{Color, Plane, SampleLayout, SampleType};

    let plane = Plane::new(1, 2, 3, 4);
    assert_eq!(
        (plane.scene, plane.z, plane.channel, plane.time),
        (1, 2, 3, 4)
    );
    assert_eq!(Plane::new(0, 0, 0, 0), Plane::default());

    let layout = SampleLayout::new(3, SampleType::U16, Color::Rgb);
    assert_eq!(
        (layout.channels, layout.sample, layout.color),
        (3, SampleType::U16, Color::Rgb)
    );
}

#[tokio::test]
async fn engines_and_slides_debug_without_their_internals() -> lamelle::Result<()> {
    let dir = TempDir::new("debug");
    let path = dir.0.join("slide.tif");
    std::fs::write(&path, lamelle_testkit::slides::tiff_bytes(64, 64, 16)).unwrap();
    let engine = Engine::builder().threads(1).build()?;
    let shown = format!("{engine:?}");
    assert!(
        shown.starts_with("Engine") && shown.contains("limits"),
        "{shown}"
    );

    let slide: Slide = engine.open(&path).await?;
    let shown = format!("{slide:?}");
    assert!(
        shown.starts_with("Slide") && shown.contains("levels: 1"),
        "{shown}"
    );

    let blocking: blocking::Slide = engine.open_blocking(&path)?;
    let shown = format!("{blocking:?}");
    assert!(
        shown.starts_with("Slide") && shown.contains("vendor"),
        "{shown}"
    );
    Ok(())
}

/// The async handles and the futures of their calls are `Send` on native targets, so an
/// application can run them on an executor with several threads. Compiled, never called.
#[allow(dead_code, reason = "a check of the compiler")]
fn async_calls_are_send(
    engine: &Engine,
    slide: &Slide,
    request: ReadRequest,
    options: lamelle::OpenOptions,
    out: &mut (dyn lamelle::output::Sink + Send),
) {
    fn send<T: Send>(_: T) {}
    fn shared<T: Send + Sync + Clone + 'static>() {}
    shared::<Engine>();
    shared::<Slide>();
    shared::<blocking::Slide>();
    send(Slide::open("slide.svs"));
    send(engine.open("slide.svs"));
    send(engine.open_with("slide.svs", options));
    send(slide.read(request));
    send(slide.read_into(request, out));
    send(slide.has_data(request));
    send(slide.read_associated("label"));
    send(slide.data_regions(0));
    send(slide.image_data_regions(0, 0));
    send(slide.icc_profile());
}

/// [`async_calls_are_send`] for the calls of the feature `deepzoom`.
#[cfg(feature = "deepzoom")]
#[allow(dead_code, reason = "a check of the compiler")]
fn deepzoom_calls_are_send(slide: &Slide, dz: &lamelle::DeepZoom) {
    fn send<T: Send>(_: T) {}
    fn shared<T: Send + Sync + Clone + 'static>() {}
    shared::<lamelle::DeepZoom>();
    shared::<blocking::DeepZoom>();
    send(slide.thumbnail(8, 8));
    send(dz.tile(0, 0, 0));
    send(dz.thumbnail(8, 8));
}

/// [`async_calls_are_send`] for the calls of the feature `object-store`.
#[cfg(feature = "object-store")]
#[allow(dead_code, reason = "a check of the compiler")]
fn store_calls_are_send(
    engine: &Engine,
    store: &std::sync::Arc<dyn lamelle::object_store::ObjectStore>,
    options: lamelle::OpenOptions,
) {
    fn send<T: Send>(_: T) {}
    send(Slide::open_store(store.clone(), "slide.svs"));
    send(engine.open_store(store.clone(), "slide.svs"));
    send(engine.open_store_with(store.clone(), "slide.svs", options));
}

/// When the default engine cannot start its threads, `Slide::open` returns the error. The test
/// runs itself again in a process that may start no thread. A user without that limit (root)
/// can start them all the same, and then there is nothing to check.
#[cfg(target_os = "linux")]
#[test]
fn open_returns_the_error_of_a_default_engine_that_cannot_start() {
    const NAME: &str = "open_returns_the_error_of_a_default_engine_that_cannot_start";
    const CHILD: &str = "LAMELLE_TEST_NO_THREADS";

    if std::env::var_os(CHILD).is_some() {
        if std::thread::Builder::new().spawn(|| ()).is_ok() {
            return;
        }
        let missing = blocking::Slide::open("no-such-slide.svs");
        // a missing slide is `NotFound` once the engine runs: this is the engine's own error
        assert!(matches!(missing, Err(Error::Io(_))), "{missing:?}");
        let again = blocking::Slide::open("no-such-slide.svs");
        assert!(matches!(again, Err(Error::Io(_))), "{again:?}");
        return;
    }
    let status = std::process::Command::new("bash")
        .args([
            "-c",
            "ulimit -u 1 && exec \"$0\" --exact \"$1\" --test-threads=1",
        ])
        .arg(std::env::current_exe().unwrap())
        .arg(NAME)
        .env(CHILD, "1")
        .status()
        .unwrap();
    assert!(status.success(), "{status}");
}
