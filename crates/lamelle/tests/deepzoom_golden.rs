//! Deep Zoom tiles and thumbnails against the recorded answers: the 17 option sets of
//! `lamelle_testkit::deepzoom17`, stored in `golden/deepzoom17/<set>/` (synthetic corpus and
//! rebuilt Aperio slides) and `golden-real/deepzoom17/<set>/` (real slides, ignored:
//! `LAMELLE_TEST_DATA`) of the test kit. Each table holds `DeepZoom::new`'s outcome, the grid,
//! the tiles picked at recording (their coordinates are the keys) and three thumbnails.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use lamelle::{CodecOptions, Engine, J2kChoice, JpegChoice, deepzoom as dz};
use lamelle_testkit::{
    corpus::synthetic,
    deepzoom17::{REAL, Set, THUMBNAILS, rebuilt_aperio, set, sets},
    golden::{
        Build,
        table::{Table, error, pixels},
    },
    slides::TempDir,
};
use rstest::rstest;

fn options(x: Set) -> dz::DeepZoomOptions {
    let mut o = dz::DeepZoomOptions::default()
        .with_tile_size(x.tile)
        .with_overlap(x.overlap)
        .with_limit_bounds(x.bounds)
        .with_reduced_decode(x.reduced)
        .with_composed_levels(x.composed);
    o = match x.selection {
        1 => o.with_level_selection(dz::LevelSelection::Finer),
        2 => o.with_level_selection(dz::LevelSelection::Closest),
        3 => o.with_level_selection(dz::LevelSelection::FinerWithin(0.5)),
        _ => o,
    };
    o = match x.filter {
        1 => o.with_resize_filter(dz::ResizeFilter::Nearest),
        2 => o.with_resize_filter(dz::ResizeFilter::Bilinear),
        3 => o.with_resize_filter(dz::ResizeFilter::Box),
        _ => o,
    };
    if x.rgba {
        o = o.with_pixel_format(lamelle::PixelFormat::Rgba8);
    }
    o
}

/// The back-end sets this build checks, with the engine of each.
fn builds() -> Vec<(Build, Engine)> {
    let mut out = vec![(
        Build::this("rust", "rust"),
        Engine::builder().build().unwrap(),
    )];
    if cfg!(all(feature = "turbojpeg", feature = "openjpeg")) {
        let codecs = CodecOptions::default()
            .jpeg(JpegChoice::Turbo)
            .j2k(J2kChoice::OpenJpeg);
        out.push((
            Build::this("turbojpeg", "openjpeg"),
            Engine::builder().codecs(codecs).build().unwrap(),
        ));
    }
    out
}

fn kit() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../lamelle-testkit")
}

/// The tile keys of set `s` in `t`: level, column and row.
fn tiles_of(t: &Table, s: &str) -> Vec<(usize, u64, u64)> {
    let prefix = format!("{s}/L");
    t.entries
        .keys()
        .filter_map(|k| {
            let rest = k.strip_prefix(&prefix)?;
            let (level, cr) = rest.split_once('/')?;
            let (c, r) = cr.split_once(',')?;
            Some((level.parse().ok()?, c.parse().ok()?, r.parse().ok()?))
        })
        .collect()
}

/// What the new module answers to the requests of `expected` on the slide at `path`.
fn replay(engine: &Engine, path: &Path, expected: &Table) -> BTreeMap<String, String> {
    let slide = engine.open(path).unwrap();
    let mut got = BTreeMap::new();
    for x in sets() {
        let s = x.name;
        let Ok(d) = dz::DeepZoom::new(&slide, options(x)) else {
            got.insert(format!("{s}/new"), error(None));
            continue;
        };
        got.insert(format!("{s}/new"), "ok".into());
        let grid: Vec<String> = d
            .level_dimensions()
            .iter()
            .zip(d.level_tiles())
            .enumerate()
            .map(|(l, (&(w, h), &(c, r)))| format!("{w}x{h} {c}x{r} {}", d.composed(l)))
            .collect();
        got.insert(format!("{s}/grid"), grid.join("; "));
        for (level, c, r) in tiles_of(expected, s) {
            let v = match d.tile(level, c, r) {
                Ok(i) => pixels(u64::from(i.width()), u64::from(i.height()), i.as_bytes()),
                Err(_) => error(None),
            };
            got.insert(lamelle_testkit::deepzoom17::tile_key(s, level, c, r), v);
        }
        for (w, h) in THUMBNAILS {
            let v = match d.thumbnail(w, h) {
                Ok(i) => pixels(u64::from(i.width()), u64::from(i.height()), i.as_bytes()),
                Err(_) => error(None),
            };
            got.insert(format!("{s}/thumb/{w}x{h}"), v);
        }
    }
    got
}

/// Checks the slide at `path` against its table `file` under `golden/deepzoom17/<set>/` (or
/// `golden-real`), for every back-end set of this build.
fn check(dir: &str, file: &str, path: &Path) {
    for (build, engine) in builds() {
        let p = kit()
            .join(dir)
            .join("deepzoom17")
            .join(build.set_name())
            .join(file);
        let t = Table::read(&p).unwrap();
        if let Some(why) = t.other_build(&build) {
            println!("{} skipped: {why}", p.display());
            continue;
        }
        assert!(!t.entries.is_empty(), "{}", p.display());
        let got = replay(&engine, path, &t);
        t.assert_matches(&got, &format!("{} {}", file, build.set_name()));
    }
}

/// The synthetic slides the recorder skipped, as the live differential does: one of the two
/// crates does not open them, or they disagree on the levels.
const NOT_RECORDED: &[&str] = &[
    "seed-bundle-mrxs",
    "seed-bundle-vms",
    "seed-bundle-vsi",
    "tiff-planar",
];

/// Every synthetic slide the differential compared, every set: each has its table, and only
/// the slides of [`NOT_RECORDED`] have none.
#[test]
fn synthetic_slides_match_the_recording() {
    let dir = TempDir::new("dz-golden");
    let mut checked = 0;
    for s in synthetic() {
        let file = format!("{}.json", s.name);
        let recorded = !NOT_RECORDED.contains(&s.name);
        // every back-end set, also those this build does not check
        for set in ["pure-rust", "turbojpeg-openjpeg"] {
            let f = kit().join("golden/deepzoom17").join(set).join(&file);
            assert_eq!(
                f.is_file(),
                recorded,
                "{}: a table where none was recorded, or none where one was",
                f.display()
            );
        }
        if !recorded {
            continue;
        }
        let sub = dir.0.join(s.name);
        std::fs::create_dir_all(&sub).unwrap();
        let path = s.write_to(&sub).unwrap();
        check("golden", &file, &path);
        checked += 1;
    }
    assert_eq!(checked + NOT_RECORDED.len(), synthetic().len());
}

#[rstest]
#[case::missing_far("missing-far")]
#[case::missing_near("missing-near")]
#[case::l0_missing("l0-missing")]
#[case::l0_missing_far("l0-missing-far")]
#[case::l0_overwritten("l0-overwritten")]
fn rebuilt_aperio_matches_the_recording(#[case] name: &str) {
    let (_, bytes, _) = rebuilt_aperio()
        .into_iter()
        .find(|(n, _, _)| *n == name)
        .unwrap();
    let dir = TempDir::new("dz-golden-aperio");
    let path = dir.0.join(format!("{name}.svs"));
    std::fs::write(&path, bytes).unwrap();
    check("golden", &format!("rebuilt-{name}.json"), &path);
    if name.starts_with("missing") {
        // the reduced reads were taken where the window allows (pixels other than the full
        // decode's), and refused over the empty tile (the full decode's pixels)
        let s = Engine::builder()
            .build()
            .unwrap()
            .open(path.as_path())
            .unwrap();
        let full = dz::DeepZoom::new(&s, options(set("default"))).unwrap();
        let reduced = dz::DeepZoom::new(
            &s,
            options(Set {
                reduced: true,
                ..set("reduced")
            }),
        )
        .unwrap();
        let z = full.level_count() - 3;
        let (cols, rows) = full.level_tiles()[z];
        let (mut taken, mut refused) = (0, 0);
        for row in 0..rows {
            for col in 0..cols {
                if full.tile(z, col, row).unwrap() == reduced.tile(z, col, row).unwrap() {
                    refused += 1;
                } else {
                    taken += 1;
                }
            }
        }
        assert!(taken > 0 && refused > 0, "taken {taken} refused {refused}");
    }
}

/// The real slide `rel` under `LAMELLE_TEST_DATA`, or the repository's `tests/data`.
fn slide_path(rel: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::env::var_os("LAMELLE_TEST_DATA")
        .map(PathBuf::from)
        .into_iter()
        .chain([root.join("tests/data")])
        .map(|b| b.join(rel))
        .find(|p| p.exists())
        .unwrap_or_else(|| panic!("{rel} not found under LAMELLE_TEST_DATA or tests/data"))
}

/// Every real slide of the differential has its table of each back-end set (the slides need
/// not be here).
#[test]
fn every_real_slide_has_its_tables() {
    for (name, _) in REAL {
        for set in ["pure-rust", "turbojpeg-openjpeg"] {
            let p = kit()
                .join("golden-real/deepzoom17")
                .join(set)
                .join(format!("{name}.json"));
            let t = Table::read(&p).unwrap();
            assert!(!t.entries.is_empty(), "{}", p.display());
        }
    }
}

/// One case a real slide of the differential.
#[rstest]
#[case::aperio("aperio")]
#[case::mirax("mirax")]
#[case::isyntax("isyntax")]
#[case::dicom("dicom")]
#[case::ndpi("ndpi")]
#[case::philips("philips")]
#[case::vms("vms")]
#[case::czi_zstd("czi-zstd")]
#[case::czi_jxr("czi-jxr")]
#[case::strips("strips")]
#[case::huron("huron")]
#[case::argos("argos")]
#[case::aperio_j2k("aperio-j2k")]
#[case::leica("leica")]
#[case::bif("bif")]
#[case::trestle("trestle")]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn real_slides_match_the_recording(#[case] name: &str) {
    let (_, rel) = REAL.iter().find(|(n, _)| *n == name).unwrap();
    check("golden-real", &format!("{name}.json"), &slide_path(rel));
}
