//! Pixel parity with OpenSlide: on every level of every slide OpenSlide reads, regions read by lamelle
//! must equal OpenSlide's, byte for byte where both place tiles at whole pixels, or within a
//! small tolerance where OpenSlide resamples tiles at fractional positions (MIRAX below level 0,
//! Aperio levels whose downsample is not an integer). Not Ventana BIF: lamelle places each tile
//! where its joints put it, OpenSlide on their mean advance (its issue #132), so level sizes and
//! tile positions differ by design (`crates/lamelle/src/formats/bif/tests.rs` checks the seams instead).
//!
//! Two builds are checked, each named in a failure's message: lamelle asking for libjpeg-turbo
//! and OpenJPEG; and lamelle as an application gets it, the pure-Rust decoders of its default
//! build. zune-jpeg rounds its inverse DCT and colour
//! conversion differently from libjpeg-turbo, so the default build is within
//! [`PURE_RUST_JPEG`] where the others are exact.
//!
//! Needs the slides of `slides.toml` (`LAMELLE_TEST_DATA`) and the OpenSlide C library; a slide that is
//! absent is skipped (and reported). `PARITY_REPORT=1` prints the statistics of every region.

use std::sync::OnceLock;

use lamelle_bench::{Backend, Library, Region, backend::lamelle_slide::LamelleSlide, open, slides};

/// What is compared with OpenSlide.
#[derive(Clone, Copy, Debug)]
enum Build {
    /// lamelle asking for libjpeg-turbo and OpenJPEG.
    LamelleC,
    /// lamelle with the pure-Rust decoders of its default build.
    LamelleDefault,
}

impl Build {
    fn name(self) -> &'static str {
        match self {
            Build::LamelleC => "lamelle (C decoders)",
            Build::LamelleDefault => "lamelle (default build)",
        }
    }

    fn open(self, slide: &lamelle_bench::Slide) -> Option<Box<dyn Backend>> {
        match self {
            // the bench's engine of lamelle: this test never sets it up, so it has the
            // default decoders
            Build::LamelleDefault => open(Library::Lamelle, slide),
            Build::LamelleC => {
                static ENGINE: OnceLock<lamelle::Engine> = OnceLock::new();
                let engine = ENGINE.get_or_init(|| {
                    let codecs = lamelle::CodecOptions::default()
                        .jpeg(lamelle::JpegChoice::Turbo)
                        .j2k(lamelle::J2kChoice::OpenJpeg);
                    lamelle::Engine::builder()
                        .codecs(codecs)
                        .build()
                        .expect("lamelle engine")
                });
                let path = slide.local()?;
                match engine.open(path.as_path()) {
                    Ok(s) => Some(Box::new(LamelleSlide(s))),
                    Err(e) => panic!("lamelle (C decoders) {}: {e}", slide.path),
                }
            }
        }
    }

    /// What this build must satisfy where the C decoders must satisfy `e`.
    fn expect(self, e: Expect) -> Expect {
        let Build::LamelleDefault = self else {
            return e;
        };
        // the looser of the C decoders' expectation and zune-jpeg's rounding
        let Expect::Close { mean, same } = PURE_RUST_JPEG else {
            unreachable!()
        };
        match e {
            Expect::Exact => PURE_RUST_JPEG,
            Expect::Close { mean: m, same: s } => Expect::Close {
                mean: m.max(mean),
                same: s.min(same),
            },
        }
    }
}

/// zune-jpeg against libjpeg-turbo, measured on the test slides: bytes 1 to 5 apart, mean
/// differences 0.36 at most, at least 74 % of the bytes equal.
const PURE_RUST_JPEG: Expect = Expect::Close {
    mean: 0.5,
    same: 0.7,
};

/// What a level must satisfy.
#[derive(Clone, Copy, Debug)]
enum Expect {
    /// Byte-identical.
    Exact,
    /// Mean absolute difference per channel at most `mean`, and at least `same` of the bytes equal.
    Close { mean: f64, same: f64 },
}

/// Differences between two RGB buffers.
#[derive(Debug)]
struct Diff {
    same: f64,
    mean: f64,
    max: u8,
}

fn diff(a: &[u8], b: &[u8]) -> Diff {
    assert_eq!(a.len(), b.len(), "buffer sizes");
    let (mut same, mut sum, mut max) = (0usize, 0u64, 0u8);
    for (x, y) in a.iter().zip(b) {
        let d = x.abs_diff(*y);
        same += usize::from(d == 0);
        sum += u64::from(d);
        max = max.max(d);
    }
    Diff {
        same: same as f64 / a.len() as f64,
        mean: sum as f64 / a.len() as f64,
        max,
    }
}

/// Regions of a level: around the centre of the scan point, and two odd-sized, odd-placed ones.
fn regions(
    levels: &[lamelle_bench::LevelInfo],
    level: usize,
    centre: Option<(f64, f64)>,
    truncating: bool,
) -> Vec<Region> {
    let l = levels[level];
    let (cx0, cy0) =
        centre.unwrap_or((levels[0].width as f64 / 2.0, levels[0].height as f64 / 2.0));
    let (cx, cy) = ((cx0 / l.downsample) as i64, (cy0 / l.downsample) as i64);
    let mut out = Vec::new();
    for (dx, dy, w, h) in [
        (-256, -256, 512, 512),
        (37, 101, 301, 203),
        (-613, 257, 256, 256),
    ] {
        let w = (w as u64).min(l.width) as u32;
        let h = (h as u64).min(l.height) as u32;
        let x = (cx + dx).clamp(0, (l.width - u64::from(w)) as i64);
        let y = (cy + dy).clamp(0, (l.height - u64::from(h)) as i64);
        // OpenSlide's Leica reader truncates level-0 / downsample: round up so it lands on the
        // same level pixel (other readers resample fractional positions: round to nearest)
        let to0 = |v: i64| {
            let f = v as f64 * l.downsample;
            (if truncating { f.ceil() } else { f.round() }) as i64
        };
        let (x0, y0) = (to0(x), to0(y));
        out.push(Region {
            level: level as u32,
            x0,
            y0,
            x,
            y,
            w,
            h,
            dz: None,
        });
    }
    out
}

fn check(format: &str, expect: impl Fn(usize, f64) -> Expect) {
    check_regions(format, &[], |level, ds, _| expect(level, ds));
}

/// [`check`], with `extra` regions (level, x, y, width, height in the level's pixels) and an
/// expectation per region.
fn check_regions(
    format: &str,
    extra: &[(u32, i64, i64, u32, u32)],
    expect: impl Fn(usize, f64, &Region) -> Expect,
) {
    let Some(slide) = slides().into_iter().find(|s| s.format == format) else {
        panic!("{format}: not in slides.toml")
    };
    for build in [Build::LamelleC, Build::LamelleDefault] {
        check_build(build, &slide, format, extra, &expect);
    }
}

/// [`check_regions`] for one build.
fn check_build(
    build: Build,
    slide: &lamelle_bench::Slide,
    format: &str,
    extra: &[(u32, i64, i64, u32, u32)],
    expect: &impl Fn(usize, f64, &Region) -> Expect,
) {
    // an absent slide is skipped; a slide present that a build of lamelle cannot open fails
    if slide.local().is_none() {
        eprintln!("skip {format}: {} not found", slide.path);
        return;
    }
    let Some(ours) = build.open(slide) else {
        panic!("{} {format}: {} does not open", build.name(), slide.path);
    };
    let Some(theirs) = open(Library::OpenSlide, slide) else {
        panic!("OpenSlide {format}: {} does not open", slide.path);
    };
    let lib = build.name();
    let (lw, lo) = (ours.levels(), theirs.levels());
    assert_eq!(lw.len(), lo.len(), "{lib} {format}: level count");
    for (i, (a, b)) in lw.iter().zip(&lo).enumerate() {
        assert_eq!(
            (a.width, a.height),
            (b.width, b.height),
            "{lib} {format}: size of level {i}"
        );
        assert!(
            (a.downsample - b.downsample).abs() < 1e-6 * b.downsample,
            "{lib} {format}: downsample of level {i}"
        );
    }
    let report = std::env::var_os("PARITY_REPORT").is_some();
    let mut failures = Vec::new();
    for level in 0..lw.len() {
        let ds = lw[level].downsample;
        let mut todo = regions(&lw, level, slide.centre, format == "scn");
        todo.extend(
            extra
                .iter()
                .filter(|r| r.0 as usize == level)
                .map(|&(_, x, y, w, h)| Region {
                    level: level as u32,
                    x0: (x as f64 * ds).round() as i64,
                    y0: (y as f64 * ds).round() as i64,
                    x,
                    y,
                    w,
                    h,
                    dz: None,
                }),
        );
        for r in todo {
            let e = build.expect(expect(level, ds, &r));
            let d = diff(&ours.read_rgb(&r), &theirs.read_rgb(&r));
            if report {
                println!(
                    "{lib} {format} level {level} ds {:.4} {}x{} at ({}, {}): same {:.4} mean {:.4} max {} -> {e:?}",
                    lw[level].downsample, r.w, r.h, r.x, r.y, d.same, d.mean, d.max
                );
            }
            let ok = match e {
                Expect::Exact => d.max == 0,
                Expect::Close { mean, same } => d.mean <= mean && d.same >= same,
            };
            if !ok {
                failures.push(format!(
                    "level {level} {}x{} at ({}, {}): {d:?}, expected {e:?}",
                    r.w, r.h, r.x, r.y
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{lib} {format}: {} regions differ from OpenSlide:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// OpenSlide's level geometry changed in 4.0.1 (NDPI reduced levels): older versions differ.
fn require_openslide_4_0_1() {
    let v = openslide_rs::OpenSlide::version().expect("OpenSlide version");
    let parts: Vec<u32> = v.split('.').filter_map(|p| p.parse().ok()).collect();
    assert!(
        parts >= vec![4, 0, 1],
        "pixel parity is defined against OpenSlide 4.0.1 or later, found {v} (point LD_LIBRARY_PATH at a newer libopenslide)"
    );
}

/// Downsamples that are not integers (4.0001): OpenSlide maps level-0 coordinates back to the
/// level and resamples; differences stay below a hundredth of a level per byte.
const RESAMPLED_BY_OPENSLIDE: Expect = Expect::Close {
    mean: 0.1,
    same: 0.95,
};
/// Tiles at fractional positions: OpenSlide resamples them (bilinear), lamelle places them at the
/// nearest whole pixel. The images are the same up to a sub-pixel shift; a tile out of place would
/// give means of 30 and more.
const SUBPIXEL_SHIFT: Expect = Expect::Close {
    mean: 8.0,
    same: 0.05,
};

#[test]
fn aperio_svs() {
    require_openslide_4_0_1();
    check("svs", |level, ds| {
        if level == 0 || ds.fract() == 0.0 {
            Expect::Exact
        } else {
            RESAMPLED_BY_OPENSLIDE
        }
    });
}

#[test]
fn philips_tiff() {
    require_openslide_4_0_1();
    check("philips", |_, _| Expect::Exact);
}

/// Overlapping tiles on the first levels (the tile below or to the right shows): exact. The
/// levels after them have downsamples just above a power of two (8.0157 on CMU-1), resampled by
/// OpenSlide by up to a pixel; on textured tissue that changes a quarter of the bytes by 1 to 6
/// (the same levels read from (0, 0), where OpenSlide does not resample, are identical).
#[test]
fn trestle() {
    require_openslide_4_0_1();
    for slide in ["trestle", "trestle-cmu3"] {
        check(slide, |_, ds| {
            if ds.fract() == 0.0 {
                Expect::Exact
            } else {
                // a region of trestle-cmu3's level 3: 68 % of its bytes equal with the C
                // decoders, 61 % (mean 0.49) with the default build's
                Expect::Close {
                    mean: 0.6,
                    same: 0.6,
                }
            }
        });
    }
}

#[test]
fn hamamatsu_ndpi() {
    require_openslide_4_0_1();
    check("ndpi", |_, _| Expect::Exact);
}

#[test]
fn dicom() {
    require_openslide_4_0_1();
    check("dicom", |_, _| Expect::Exact);
}

#[test]
fn mirax() {
    require_openslide_4_0_1();
    check("mrxs", |level, _| {
        if level == 0 {
            Expect::Exact
        } else {
            SUBPIXEL_SHIFT
        }
    });
}

#[test]
fn leica_scn() {
    require_openslide_4_0_1();
    check("scn", |level, ds| {
        if level == 0 || ds.fract() == 0.0 {
            Expect::Exact
        } else {
            RESAMPLED_BY_OPENSLIDE
        }
    });
}

/// CMU-1 (`specs/vms.md`, Compatibility): every level as OpenSlide reads it; again without its
/// `.opt` (the key file's `OptimisationFile` line removed, the other files linked or copied beside it),
/// where both find the restart markers themselves; and from an object store, which reads the
/// local files' pixels.
#[test]
fn hamamatsu_vms() {
    require_openslide_4_0_1();
    check("vms", |_, _| Expect::Exact);
    let Some(slide) = slides().into_iter().find(|s| s.format == "vms") else {
        panic!("vms: not in slides.toml")
    };
    let Some(key) = slide.local() else {
        eprintln!(
            "skip vms without .opt and from a store: {} not found",
            slide.path
        );
        return;
    };
    let src = key.parent().expect("the key file's directory");
    let files: Vec<_> = std::fs::read_dir(src)
        .unwrap()
        .map(|f| f.unwrap().path())
        .collect();

    let dir = std::env::temp_dir().join(format!("parity-vms-no-opt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let text = std::fs::read_to_string(&key).unwrap();
    let no_opt: String = text
        .split_inclusive('\n')
        .filter(|l| !l.starts_with("OptimisationFile"))
        .collect();
    assert!(no_opt.len() < text.len(), "CMU.vms names no .opt");
    std::fs::write(dir.join(key.file_name().unwrap()), no_opt).unwrap();
    for f in &files {
        let name = f.file_name().unwrap();
        let skip = f == &key || f.extension().is_some_and(|e| e == "opt");
        // lamelle opens no symbolic link: a hard link, or a copy on another file system
        if !skip && std::fs::hard_link(f, dir.join(name)).is_err() {
            std::fs::copy(f, dir.join(name)).unwrap();
        }
    }
    {
        let without = lamelle_bench::Slide {
            format: "vms".into(),
            path: dir.join(key.file_name().unwrap()).display().to_string(),
            file: None,
            centre: slide.centre,
            openslide: true,
        };
        for build in [Build::LamelleC, Build::LamelleDefault] {
            check_build(build, &without, "vms (no .opt)", &[], &|_, _, _| {
                Expect::Exact
            });
        }
    }
    let _ = std::fs::remove_dir_all(&dir);

    // the same files in an object store (in memory), read on the default engine: the local
    // files' pixels on every level
    let store = std::sync::Arc::new(object_store::memory::InMemory::new());
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    for f in &files {
        let name = f.file_name().unwrap().to_str().unwrap();
        let at = object_store::path::Path::from(format!("slides/vms0/{name}"));
        let bytes = std::fs::read(f).unwrap();
        rt.block_on(object_store::ObjectStoreExt::put(
            store.as_ref(),
            &at,
            bytes.into(),
        ))
        .unwrap();
    }
    let name = key.file_name().unwrap().to_str().unwrap();
    let remote = lamelle::Slide::open_store(store, &format!("/slides/vms0/{name}")).unwrap();
    let local = lamelle::Engine::builder()
        .build()
        .unwrap()
        .open(&key)
        .unwrap();
    assert_eq!(remote.levels(), local.levels(), "vms from a store: levels");
    let levels = LamelleSlide(local.clone()).levels();
    for level in 0..levels.len() {
        for r in regions(&levels, level, slide.centre, false) {
            let w = || lamelle::Region::level(level, r.x, r.y, r.w, r.h);
            let (a, b) = (remote.read(w()).unwrap(), local.read(w()).unwrap());
            assert!(
                a == b,
                "vms from a store: level {level} {}x{} at ({}, {})",
                r.w,
                r.h,
                r.x,
                r.y
            );
        }
    }
}

/// ARGOS downsamples (4.00003, 8.00006...) map level-0 coordinates up to 0.12 pixel off the
/// level's grid, and OpenSlide resamples there: more bytes change than for SVS (down to 86 %
/// equal on level 2), by 1 to 5. lamelle returns the stored tiles (checked against a direct
/// decode of the file); a tile out of place would give means of 30 and more.
const RESAMPLED_ARGOS: Expect = Expect::Close {
    mean: 0.2,
    same: 0.8,
};

#[test]
fn argos_avs() {
    require_openslide_4_0_1();
    for format in ["avs", "avs-stack"] {
        check(format, |level, ds| {
            if level == 0 || ds.fract() == 0.0 {
                Expect::Exact
            } else {
                RESAMPLED_ARGOS
            }
        });
    }
}

/// Levels 1 and 2 have downsamples of 3.9991 and 15.98: OpenSlide maps the level-0 origin back
/// to fractions of up to half a pixel and resamples (whole levels read from (0, 0) are
/// identical).
#[test]
fn huron() {
    require_openslide_4_0_1();
    for format in ["huron", "huron-raw"] {
        check(format, |level, _| {
            if level == 0 {
                Expect::Exact
            } else {
                SUBPIXEL_SHIFT
            }
        });
    }
}

/// Synthetic VMU slides (`vmu/` of the test data; no sample is public): NGR samples with junk in
/// the bits OpenSlide drops, several columns, tile rows cut short, a map at 1/4, 1/7 and 1/3.0002.
/// Exact but on the fractional map, where OpenSlide maps level-0 coordinates back to fractions
/// of a pixel and resamples (the map is a smooth gradient there). Properties and the macro too.
#[test]
fn hamamatsu_vmu() {
    require_openslide_4_0_1();
    for slide in ["vmu", "vmu-odd"] {
        check(slide, |_, _| Expect::Exact);
    }
    check("vmu-fract", |level, _| {
        if level == 0 {
            Expect::Exact
        } else {
            RESAMPLED_BY_OPENSLIDE
        }
    });
    // read from the origin, OpenSlide does not resample the fractional map: identical
    if let Some(slide) = slides().into_iter().find(|s| s.format == "vmu-fract")
        && let (Some(ours), Some(theirs)) = (
            open(Library::Lamelle, &slide),
            open(Library::OpenSlide, &slide),
        )
    {
        let l = ours.levels()[1];
        let r = Region {
            level: 1,
            x0: 0,
            y0: 0,
            x: 0,
            y: 0,
            w: l.width as u32,
            h: l.height as u32,
            dz: None,
        };
        assert_eq!(diff(&ours.read_rgb(&r), &theirs.read_rgb(&r)).max, 0);
    }
    for slide in slides().into_iter().filter(|s| s.format.starts_with("vmu")) {
        let Some(p) = slide.local() else {
            eprintln!("skip {} properties: {} not found", slide.format, slide.path);
            continue;
        };
        let (ours, theirs) = (
            lamelle::Slide::open(&p).unwrap(),
            openslide_rs::OpenSlide::new(&p).unwrap(),
        );
        let names = theirs.property_names().unwrap();
        // the level and associated-image properties and the quickhash: lamelle sets them for no
        // format
        let skip = |n: &str| {
            n.starts_with("openslide.level")
                || n.starts_with("openslide.associated.")
                || n == "openslide.quickhash-1"
        };
        for n in names.iter().filter(|n| !skip(n)) {
            let v = theirs.property_value(n).unwrap();
            let o = ours.properties().get(n).map(String::as_str);
            let same = match (o.and_then(|o| o.parse::<f64>().ok()), v.parse::<f64>().ok()) {
                // floats: the same double (OpenSlide writes 17 digits)
                (Some(a), Some(b)) if n.starts_with("openslide.") => a == b,
                _ => o == Some(v.as_str()),
            };
            assert!(same, "{}: {n} = {v:?}, lamelle {o:?}", slide.format);
        }
        for n in ours.properties().keys() {
            assert!(names.contains(n), "{}: {n} not in OpenSlide", slide.format);
        }
        let assoc = theirs.associated_image_names().unwrap();
        let names: Vec<&str> = ours.associated().iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, assoc, "{}", slide.format);
        for n in assoc {
            let a = ours
                .read_associated(&n)
                .and_then(|i| i.into_format(lamelle::PixelFormat::Rgb8))
                .unwrap();
            let b = theirs.read_associated_image_rgb(&n).unwrap();
            assert_eq!((a.width(), a.height()), b.dimensions());
            let b = b.into_raw();
            // the VMU macros decode 2 % of their bytes 1 or 2 levels apart from OpenSlide's
            // (OpenSlide 4.0.1 of the CI image): close, the others byte-identical
            if slide.format.starts_with("vmu") && n == "macro" {
                let d = diff(a.as_bytes(), &b);
                assert!(d.max <= 2 && d.same >= 0.95, "{}: {n}: {d:?}", slide.format);
            } else {
                assert_eq!(a.as_bytes(), b.as_slice(), "{}: {n}", slide.format);
            }
        }
    }
    // a width that is not a multiple of the column width: both refuse it
    let partial = lamelle_bench::manifest::data_dir().join("vmu/partial/slide.vmu");
    if partial.exists() {
        assert!(lamelle::Slide::open(&partial).is_err());
        assert!(openslide_rs::OpenSlide::new(&partial).is_err());
    } else {
        eprintln!("skip vmu-partial: {} not found", partial.display());
    }
}

/// Regions of Zeiss-5-Uncompressed.czi: on level 0, inside one camera tile, across overlapping
/// ones, the edges of both scenes (background beside them), the gap between the scenes and the
/// corners of the level; on levels 1 and 2, the second scene.
const CZI_REGIONS: [(u32, i64, i64, u32, u32); 11] = [
    (0, 300, 300, 512, 512),
    (0, 1800, 900, 400, 300),
    (0, 0, 600, 256, 256),
    (0, 400, 0, 300, 64),
    (0, 11200, 5000, 300, 300),
    (0, 38800, 1000, 300, 300),
    (0, 50171 - 256, 11340 - 256, 256, 256),
    (0, 0, 0, 256, 256),
    (1, 9600, 2800, 512, 512),
    (1, 19500, 1000, 512, 512),
    (2, 9800, 500, 512, 512),
];

/// Level-0 regions crossing the overlap of two camera tiles: lamelle shows the higher mosaic
/// index there, as ZEISS draws them and computed the pyramid from (`specs/czi.md`), OpenSlide the
/// lower one. Painted in OpenSlide's order instead, every level-0 region is byte-identical.
const CZI_OVERLAPS: [(i64, i64); 3] = [(5744, 5744), (5387, 6257), (1800, 900)];

/// CZI: level 0 identical but where camera tiles overlap. Pyramid subblocks start at level-0
/// pixels that are not multiples of the downsample: the first scene's are on whole pixels of
/// levels 1 and 2 (identical); elsewhere OpenSlide resamples them at half or quarter pixels and
/// lamelle places them at the nearest pixel (a sub-pixel shift, up to a mean of 9 on level 3's
/// dense texture). The slide previews (48-bit, zstd v0 and v1 with HiLo packing) are identical.
#[test]
fn zeiss_czi() {
    require_openslide_4_0_1();
    check_regions("czi", &CZI_REGIONS, |level, _, r| {
        let first_scene = r.x0 < 30_000;
        match level {
            0 if CZI_OVERLAPS.contains(&(r.x, r.y)) => Expect::Close {
                mean: 3.0,
                same: 0.5,
            },
            0 => Expect::Exact,
            1 | 2 if first_scene => Expect::Exact,
            _ => Expect::Close {
                mean: 10.0,
                same: 0.05,
            },
        }
    });
    for format in ["czi-zstd0", "czi-zstd1"] {
        check(format, |_, _| Expect::Exact);
    }
}
