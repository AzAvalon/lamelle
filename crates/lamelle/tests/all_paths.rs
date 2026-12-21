//! The all-paths probe (`lamelle_testkit::probe`): every file under the real test data, and a few
//! slides beside it, opened by this crate and described as recorded in
//! `tests/reference/all_paths.txt`. Paths missing on this machine are skipped. The slides outside
//! the test data are `extra/<n>`, line `n` of `tests/reference/all_paths.extra` (local paths, never
//! committed; missing: skipped). A build other than the recording's skips the test with a message.
//! `LAMELLE_GOLDEN_UPDATE=1` records the paths found again; a missing path keeps its lines.
//! Ignored by default (real slides): `cargo nextest run -p lamelle --cargo-profile ci --run-ignored
//! only --test all_paths`.

use std::path::{Path, PathBuf};

use lamelle::{Engine, PixelFormat, ReadRequest, blocking::Slide};
use lamelle_testkit::{
    golden::{Build, DzSet, DzSource, Failure, LevelGeom, Outcome, Pixels, Read, Source},
    probe::{describe, header, parse, resolve},
};

struct New(Slide);

fn failure(e: &lamelle::Error) -> Failure {
    Failure {
        kind: String::new(),
        message: e.to_string(),
    }
}

impl Source for New {
    fn format(&self) -> String {
        self.0.info().flavor.into()
    }

    fn levels(&self) -> Vec<LevelGeom> {
        self.0
            .levels()
            .iter()
            .map(|l| LevelGeom {
                width: l.width,
                height: l.height,
                downsample: l.downsample,
                tile_width: l.tile_width,
                tile_height: l.tile_height,
            })
            .collect()
    }

    fn properties(&self) -> Vec<(String, String)> {
        self.0
            .properties()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    fn associated(&self) -> Vec<String> {
        self.0.associated().iter().map(|a| a.name.clone()).collect()
    }

    fn read_associated(&self, name: &str) -> Outcome<Pixels> {
        self.0
            .read_associated(name)
            .map(|i| Pixels {
                width: i.width(),
                height: i.height(),
                data: i.into_bytes(),
            })
            .map_err(|e| failure(&e))
    }

    fn icc(&self) -> Outcome<Option<Vec<u8>>> {
        self.0
            .icc_profile()
            .map(|p| p.map(|b| b.to_vec()))
            .map_err(|e| failure(&e))
    }

    fn data_regions(&self, level: usize) -> Outcome<Vec<(i64, i64, u64, u64)>> {
        self.0
            .data_regions(level)
            .map(|rs| rs.iter().map(|r| (r.x, r.y, r.width, r.height)).collect())
            .map_err(|e| failure(&e))
    }

    fn read(&self, r: &Read, rgba: bool) -> Outcome<Vec<u8>> {
        let format = if rgba {
            PixelFormat::Rgba8
        } else {
            PixelFormat::Rgb8
        };
        self.0
            .read(
                ReadRequest::builder()
                    .location(r.x, r.y)
                    .level(r.level)
                    .size(r.w, r.h)
                    .pixel_format(format)
                    .build(),
            )
            .map(lamelle::Image::into_bytes)
            .map_err(|e| failure(&e))
    }

    fn deepzoom(&self, _: &DzSet) -> Option<Outcome<Box<dyn DzSource + '_>>> {
        None
    }
}

/// The real slides: `LAMELLE_TEST_DATA`, or `tests/data` of the repository.
fn data() -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::env::var_os("LAMELLE_TEST_DATA")
        .map(PathBuf::from)
        .into_iter()
        .chain([root.join("tests/data")])
        .find(|d| d.join("aperio").is_dir())
        .expect("no real slides: LAMELLE_TEST_DATA (or tests/data) with `make pull-slides`")
}

#[test]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn every_path_reads_as_the_probe_recorded() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference");
    let text = std::fs::read_to_string(dir.join("all_paths.txt")).unwrap();
    let this = header(&Build::this());
    let updating = lamelle_testkit::golden::updating();
    if !updating && !text.starts_with(&this) {
        let recorded = text.lines().next().unwrap_or_default();
        println!("skipped: the probe was recorded by another build ({recorded}), this is {this}");
        return;
    }
    let extra: Vec<String> = std::fs::read_to_string(dir.join("all_paths.extra"))
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().to_string())
        .collect();
    let data = data();
    let engine = Engine::builder().build().unwrap();
    let (mut checked, mut bad) = (0, Vec::new());
    let mut recorded = this.clone();
    for (entry, want) in parse(&text) {
        let path = resolve(&data, &extra, &entry);
        let Some(path) = path.filter(|p| p.exists()) else {
            println!("{entry}: missing, skipped");
            recorded.push_str(&want);
            continue;
        };
        let opened = engine.open_blocking(path.as_path()).ok().map(New);
        let got = describe(&entry, opened.as_ref().map(|s| s as &dyn Source));
        if got != want {
            bad.push(format!("recorded:\n{want}now:\n{got}"));
        }
        recorded.push_str(&got);
        checked += 1;
    }
    if updating {
        std::fs::write(dir.join("all_paths.txt"), recorded).unwrap();
        return;
    }
    assert!(
        bad.is_empty(),
        "{} paths differ:\n{}",
        bad.len(),
        bad.join("\n")
    );
    assert!(checked >= 100, "{checked} paths checked");
}
