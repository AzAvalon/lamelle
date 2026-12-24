//! Calls of the public API on every slide of the synthetic corpus:
//! associated images in another pixel format, slides of files the application reads (`ReadAt`
//! in a `MemDir`), and the main file of a set of files.

use std::sync::Arc;

use lamelle_core::{
    Engine, Location, MemDir, PixelFormat, ReadAt, ReadAtBlob, ReadRequest, Slide, slide_path,
};
use lamelle_testkit::slides::TempDir;

/// Bytes read for the library by the application: a reader of its own.
struct Reader(Vec<u8>);

impl ReadAt for Reader {
    fn len(&self) -> u64 {
        u64::try_from(self.0.len()).unwrap()
    }
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()> {
        let src = usize::try_from(offset)
            .ok()
            .and_then(|o| self.0.get(o..)?.get(..buf.len()))
            .ok_or(std::io::ErrorKind::UnexpectedEof)?;
        buf.copy_from_slice(src);
        Ok(())
    }
}

/// An engine of two threads.
fn engine() -> Engine {
    Engine::builder().threads(2).build().unwrap()
}

/// Windows of `level` of a `w` x `h` level: inside, across each edge, outside, empty.
fn windows(w: u64, h: u64) -> Vec<(i64, i64, u64, u64)> {
    let (wi, hi) = (i64::try_from(w).unwrap(), i64::try_from(h).unwrap());
    let mut out = vec![
        (0, 0, w, h),
        (0, 0, 1, 1),
        (wi - 1, hi - 1, 1, 1),
        (wi / 2, hi / 2, 7, 5),
        (-10, -10, 11, 11),
        (-10, -10, 10, 10),
        (wi, 0, 5, 5),
        (0, hi, 5, 5),
        (wi - 3, hi - 3, 100, 100),
        (0, 0, 0, 5),
        (3, 3, 5, 0),
        (i64::MAX - 1, i64::MAX - 1, u64::MAX, u64::MAX),
        (i64::MIN, i64::MIN, u64::MAX, u64::MAX),
    ];
    // a grid of 4 x 4 windows over the level, so sparse levels show their holes
    for j in 0..4 {
        for i in 0..4 {
            out.push((wi * i / 4, hi * j / 4, w.div_ceil(4), h.div_ceil(4)));
        }
    }
    out
}

/// `has_data` answers every window of every level without failing, and a window with data
/// lies in a level with data: the whole level has data when any of its windows has. A level
/// past the last is refused.
#[test]
fn has_data_of_a_window_is_within_its_level() {
    let engine = engine();
    let mut compared = 0;
    for s in lamelle_testkit::corpus::synthetic() {
        let dir = TempDir::new(&format!("has-data-{}", s.name));
        let path = s.write_to(&dir).unwrap();
        let Ok(opened) = engine.open(&path) else {
            continue;
        };
        for (level, l) in opened.levels().iter().enumerate() {
            let Ok(whole) = opened.has_data(level, 0, 0, l.width, l.height) else {
                continue;
            };
            for (x, y, w, h) in windows(l.width, l.height) {
                let got = opened.has_data(level, x, y, w, h);
                if let Ok(true) = got {
                    assert!(whole, "{} level {level} ({x}, {y}, {w}, {h})", s.name);
                }
                compared += 1;
            }
        }
        let levels = opened.levels().len();
        assert!(opened.has_data(levels, 0, 0, 1, 1).is_err());
    }
    assert!(compared > 1000, "{compared} windows compared");
}

/// Associated images convert to RGB, RGBA and BGRA; BGRA is RGBA with red and blue swapped.
#[test]
fn associated_images_convert_between_formats() {
    let engine = engine();
    let mut compared = 0;
    for s in lamelle_testkit::corpus::synthetic() {
        let dir = TempDir::new(&format!("assoc-{}", s.name));
        let path = s.write_to(&dir).unwrap();
        let Ok(opened) = engine.open(&path) else {
            continue;
        };
        for info in opened.associated() {
            let name = info.name.as_str();
            let Ok(rgba) = opened
                .read_associated(name)
                .and_then(|i| i.into_format(PixelFormat::Rgba8))
            else {
                continue;
            };
            let rgb = opened
                .read_associated(name)
                .unwrap()
                .into_format(PixelFormat::Rgb8)
                .unwrap();
            assert_eq!((rgb.width(), rgb.height()), (rgba.width(), rgba.height()));
            let bgra = opened
                .read_associated(name)
                .unwrap()
                .into_format(PixelFormat::Bgra8)
                .unwrap();
            let swapped: Vec<u8> = rgba
                .as_bytes()
                .chunks(4)
                .flat_map(|p| [p[2], p[1], p[0], p[3]])
                .collect();
            assert_eq!(bgra.as_bytes(), swapped);
            compared += 1;
        }
    }
    assert!(compared > 0, "no associated image compared");
}

/// Converting an image: no copy when the format is the same, RGBA back to RGB is the image,
/// and a pair of formats RGB does not convert to is refused.
#[test]
fn images_convert_between_formats() {
    let s = lamelle_testkit::corpus::synthetic()
        .into_iter()
        .find(|s| s.name == "tiff-aperio")
        .unwrap();
    let dir = TempDir::new("convert");
    let slide = engine().open(s.write_to(&dir).unwrap()).unwrap();
    let rgb = slide.read(ReadRequest::at_level(0, 0, 0, 33, 17)).unwrap();
    let rgba = rgb.clone().into_format(PixelFormat::Rgba8).unwrap();
    assert_eq!(rgba.as_bytes().len(), 33 * 17 * 4);
    assert!(rgba.as_bytes().chunks(4).all(|p| p[3] == 255));
    let back = rgba.into_format(PixelFormat::Rgb8).unwrap();
    assert_eq!(back, rgb);
    assert_eq!(rgb.clone().into_format(PixelFormat::Rgb8).unwrap(), rgb);
    for f in [PixelFormat::Gray8, PixelFormat::Gray16, PixelFormat::Rgb16] {
        assert!(rgb.clone().into_format(f).is_err(), "{f:?}");
    }
    let bgra = rgb.clone().into_format(PixelFormat::Bgra8).unwrap();
    assert!(bgra.into_format(PixelFormat::Rgb8).is_err());
}

/// A slide whose files the application reads (`ReadAt` in a `MemDir`) reads the pixels of the
/// same files on disk, at the path `slide_path` picks.
#[test]
fn slides_of_readers_read_as_files_on_disk() {
    let engine = engine();
    let mut compared = 0;
    for s in lamelle_testkit::corpus::synthetic() {
        let dir = TempDir::new(&format!("files-{}", s.name));
        let path = s.write_to(&dir).unwrap();
        let mut mem = MemDir::new();
        for (rel, bytes) in &s.files {
            mem.insert(rel, Arc::new(ReadAtBlob::new(Reader(bytes.clone()))))
                .unwrap();
        }
        let paths: Vec<&str> = s.files.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(mem.slide_path(), slide_path(paths), "{}", s.name);
        assert_eq!(mem.len(), s.files.len());
        let Ok(on_disk) = engine.open(&path) else {
            continue;
        };
        let open = mem.slide_path().unwrap_or_else(|| s.open.clone());
        let of_readers = engine
            .open(Location::Dir(Arc::new(mem), open.clone()))
            .unwrap_or_else(|e| panic!("{}: {open}: {e}", s.name));
        assert_eq!(of_readers.levels(), on_disk.levels(), "{}", s.name);
        for (level, l) in on_disk.levels().iter().enumerate() {
            let w = u32::try_from(l.width.min(300)).unwrap();
            let h = u32::try_from(l.height.min(200)).unwrap();
            let r = || ReadRequest::at_level(level, 0, 0, w, h);
            let (want, got) = (on_disk.read(r()), of_readers.read(r()));
            match (&want, &got) {
                (Ok(want), Ok(got)) => {
                    assert!(got == want, "{} level {level}", s.name);
                    compared += 1;
                }
                (Err(_), Err(_)) => {}
                _ => panic!("{} level {level}: {got:?} against {want:?}", s.name),
            }
        }
    }
    assert!(compared > 20, "{compared} levels compared");
}

/// A single reader opens as `Location::Blob`; paths given with `./`, `/` or `\` are the same
/// file; a path that leaves the directory is refused.
#[test]
fn readers_open_alone_and_paths_are_normalised() {
    let s = lamelle_testkit::corpus::synthetic()
        .into_iter()
        .find(|s| s.name == "tiff-aperio")
        .unwrap();
    let bytes = s.files[0].1.clone();
    let slide = Slide::open(Location::Blob(Arc::new(ReadAtBlob::new(Reader(
        bytes.clone(),
    )))))
    .unwrap();
    assert_eq!(slide.info().flavor, "aperio");
    let mut mem = MemDir::new();
    mem.insert(
        "./a/b.svs",
        Arc::new(ReadAtBlob::new(Reader(bytes.clone()))),
    )
    .unwrap();
    mem.insert("/c\\d.svs", Arc::new(ReadAtBlob::new(Reader(bytes))))
        .unwrap();
    assert_eq!(mem.paths().collect::<Vec<_>>(), ["a/b.svs", "c/d.svs"]);
    for bad in ["", "/", "a/../b", "a//b"] {
        assert!(
            mem.insert(bad, Arc::new(ReadAtBlob::new(Reader(Vec::new()))))
                .is_err(),
            "{bad:?}"
        );
    }
    let mem = Arc::new(mem);
    let a = Slide::open(Location::Dir(mem.clone(), "a/b.svs".into())).unwrap();
    let c = Slide::open(Location::Dir(mem, "c/d.svs".into())).unwrap();
    let r = || ReadRequest::at_level(0, 5, 5, 40, 30);
    assert_eq!(a.read(r()).unwrap(), c.read(r()).unwrap());
}

/// The hidden tuning switches change where and how reads decode, never the pixels.
#[test]
fn tuning_changes_no_pixel() {
    use lamelle_core::tuning::{DecodeOn, RegionDecode, Tuning};
    let base = engine();
    let tunings = [
        Tuning {
            fan_out: false,
            ..Tuning::default()
        },
        Tuning {
            decode_on: DecodeOn::Pool,
            ..Tuning::default()
        },
        Tuning {
            decode_on: DecodeOn::Caller,
            recycle: false,
            ..Tuning::default()
        },
        Tuning {
            band_bytes: 0,
            ..Tuning::default()
        },
        Tuning {
            region_decode: RegionDecode::Off,
            ..Tuning::default()
        },
        Tuning {
            region_decode: RegionDecode::Always,
            decode_on: DecodeOn::Pool,
            ..Tuning::default()
        },
        Tuning {
            band_bytes: 1,
            fan_out: false,
            decode_on: DecodeOn::Pool,
            recycle: false,
            region_decode: RegionDecode::Always,
            look_ahead: false,
        },
    ];
    let engines: Vec<Engine> = tunings
        .iter()
        .map(|t| {
            Engine::builder()
                .threads(3)
                .tile_cache(0)
                .tuning(*t)
                .build()
                .unwrap()
        })
        .collect();
    let mut compared = 0;
    for s in lamelle_testkit::corpus::synthetic() {
        let dir = TempDir::new(&format!("tuning-{}", s.name));
        let path = s.write_to(&dir).unwrap();
        let Ok(want_slide) = base.open(&path) else {
            continue;
        };
        for (level, l) in want_slide.levels().iter().enumerate() {
            let w = u32::try_from(l.width.min(400)).unwrap();
            let h = u32::try_from(l.height.min(300)).unwrap();
            let r = || ReadRequest::at_level(level, -3, 2, w, h);
            let Ok(want) = want_slide.read(r()) else {
                continue;
            };
            for (e, t) in engines.iter().zip(&tunings) {
                let slide = e.open(&path).unwrap();
                let got = slide.read(r()).unwrap();
                assert!(got == want, "{} level {level} {t:?}", s.name);
                compared += 1;
            }
        }
    }
    assert!(compared > 100, "{compared} reads compared");
}

/// The path a slide of a directory is opened at is normalised: a leading `/` or `./`
/// dropped, `\` read as `/`.
#[test]
fn opened_paths_are_normalised() {
    let s = lamelle_testkit::corpus::synthetic()
        .into_iter()
        .find(|s| s.name == "tiff-aperio")
        .unwrap();
    let bytes = s.files[0].1.clone();
    let mem = Arc::new(
        MemDir::new()
            .with("x.svs", bytes.clone())
            .unwrap()
            .with("a/b.svs", bytes)
            .unwrap(),
    );
    let want = Slide::open(Location::Dir(mem.clone(), "x.svs".into()))
        .unwrap()
        .read(ReadRequest::at_level(0, 0, 0, 32, 32))
        .unwrap();
    for p in ["/x.svs", "./x.svs", "a\\b.svs", "/a/b.svs", "./a\\b.svs"] {
        let slide = Slide::open(Location::Dir(mem.clone(), p.into()))
            .unwrap_or_else(|e| panic!("{p}: {e}"));
        assert_eq!(
            slide.read(ReadRequest::at_level(0, 0, 0, 32, 32)).unwrap(),
            want,
            "{p}"
        );
    }
    assert!(Slide::open(Location::Dir(mem, "a/../x.svs".into())).is_err());
}

/// The JPEG, JPEG 2000 and JPEG XR slides of the synthetic corpus (tiles of 64 x 64, 4:2:0 and
/// 4:4:4 for JPEG; a CZI subblock of 390 x 393 placed off the level's
/// corner) read with every chunk a window paints in
/// part decoded in part give the pixels of the reads that decode chunks whole: windows of 1 to
/// 70 pixels a side on a lattice over each level and past its edges. The parts are decoded:
/// those reads claim fewer chunks.
#[test]
fn part_decodes_change_no_pixel_of_the_corpus() {
    use lamelle_core::tuning::{RegionDecode, Tuning};
    let engine = |region_decode| {
        Engine::builder()
            .threads(2)
            .tuning(Tuning {
                region_decode,
                ..Tuning::default()
            })
            .build()
            .unwrap()
    };
    let (whole, part) = (engine(RegionDecode::Off), engine(RegionDecode::Always));
    let names = [
        "tiff-jpeg420",
        "tiff-jpeg444",
        "tiff-aperio-j2k-ycc",
        "tiff-aperio-j2k-rgb",
        "czi-jxr",
    ];
    let mut compared = 0;
    for name in names {
        let s = lamelle_testkit::corpus::synthetic()
            .into_iter()
            .find(|s| s.name == name)
            .unwrap();
        let dir = TempDir::new(&format!("parts-{}", s.name));
        let path = s.write_to(&dir).unwrap();
        let (a, b) = (whole.open(&path).unwrap(), part.open(&path).unwrap());
        let misses = |e: &Engine| e.stats().tiles.misses;
        let before = (misses(&whole), misses(&part));
        for (level, l) in a.levels().iter().enumerate() {
            let (w, h) = (
                i64::try_from(l.width).unwrap(),
                i64::try_from(l.height).unwrap(),
            );
            for y in (-5..h + 5).step_by(37) {
                for x in (-3..w + 3).step_by(29) {
                    let (ww, wh) = (
                        1 + (x * 7 + y).rem_euclid(70),
                        1 + (x + y * 3).rem_euclid(70),
                    );
                    let r = || {
                        ReadRequest::at_level(
                            level,
                            x,
                            y,
                            u32::try_from(ww).unwrap(),
                            u32::try_from(wh).unwrap(),
                        )
                    };
                    assert_eq!(
                        a.read(r()).unwrap(),
                        b.read(r()).unwrap(),
                        "{} {level} {x},{y}",
                        s.name
                    );
                    compared += 1;
                }
            }
        }
        // parts were decoded: they claim no chunk
        let claimed = (misses(&whole) - before.0, misses(&part) - before.1);
        assert!(claimed.1 < claimed.0, "{}: {claimed:?}", s.name);
    }
    assert!(compared > 50, "{compared}");
}

/// The JPEG (a DICOM series, a BIF), JPEG 2000 and JPEG XR test slides read with chunks decoded in part (`region_decode`
/// `Always`: every chunk a window paints in part; `Large`, the default: the first read of a
/// quarter or less of a chunk of 1 Mpx or more) give the pixels of the reads that decode every
/// chunk whole (`Off`): windows at odd places and of odd sizes inside chunks, across their
/// edges and the level's, on every level, at 1/1 to 1/8 where the level reduces (not
/// JPEG XR).
/// The parts are decoded: the reads that decode them claim fewer chunks (misses) than those
/// that do not.
#[test]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn region_decodes_read_the_whole_decodes_pixels() {
    use lamelle_core::tuning::{RegionDecode, Tuning};
    let engine = |region_decode| {
        Engine::builder()
            .threads(4)
            .tuning(Tuning {
                region_decode,
                ..Tuning::default()
            })
            .build()
            .unwrap()
    };
    for rel in [
        "fmt/dcm0",
        "fmt/bif0.bif",
        "aperio-j2k/JP2K-33003-1.svs",
        "czi/Zeiss-5-JXR.czi",
    ] {
        let path = lamelle_testkit::slides::slide(rel);
        let engines = [
            engine(RegionDecode::Off),
            engine(RegionDecode::Large),
            engine(RegionDecode::Always),
        ];
        let slides: Vec<Slide> = engines.iter().map(|e| e.open(&path).unwrap()).collect();
        let mut compared = 0;
        for (level, l) in slides[0].levels().iter().enumerate() {
            let (w, h) = (
                i64::try_from(l.width).unwrap(),
                i64::try_from(l.height).unwrap(),
            );
            for reduce in 0..=3u8 {
                let (rw, rh) = (w >> reduce, h >> reduce);
                let mut windows = vec![
                    (rw / 2 + 1, rh / 2 + 3, 37, 29),
                    (rw / 3 + 77, rh / 4 + 5, 301, 211),
                    (rw / 5 - 1, rh / 3 - 7, 1, 1),
                    (rw / 2 - 255, rh / 2 - 255, 510, 510),
                    (rw / 4 + 13, rh / 2 + 101, 700, 3),
                    (rw - 50, rh - 40, 100, 100),
                    (-7, -9, 64, 64),
                ];
                // a grid of windows over the level, through the overlaps of the camera tiles
                if reduce == 0 && level < 2 {
                    for i in 1..6 {
                        for j in 1..6 {
                            windows.push((rw * i / 6 - 3, rh * j / 6 + 5, 333, 257));
                        }
                    }
                }
                for (x, y, ww, wh) in windows {
                    let r = || ReadRequest::at_level(level, x, y, ww, wh).with_reduce(reduce);
                    let want = slides[0].read(r());
                    for (s, e) in slides[1..].iter().zip(&engines[1..]) {
                        let got = s.read(r());
                        match (&want, &got) {
                            (Ok(a), Ok(b)) => assert!(
                                a == b,
                                "{rel} level {level} 1/2^{reduce} ({x}, {y}) {ww}x{wh} {:?}",
                                e.stats().tiles
                            ),
                            (Err(_), Err(_)) => {}
                            _ => panic!("{rel} level {level} 1/2^{reduce}: {want:?} {got:?}"),
                        }
                    }
                    compared += usize::from(want.is_ok());
                }
            }
        }
        let misses: Vec<u64> = engines.iter().map(|e| e.stats().tiles.misses).collect();
        eprintln!(
            "{rel}: {compared} windows identical; chunks claimed off/large/always {misses:?}"
        );
        assert!(compared > 20, "{rel}: {compared}");
        assert!(misses[2] < misses[0], "{rel}: no part decoded: {misses:?}");
        if !rel.ends_with(".svs") {
            // tiles of 1 Mpx or more: small windows decode parts
            assert!(misses[1] < misses[0], "{rel}: {misses:?}");
        }
    }
}
