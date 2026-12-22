//! The golden corpus of each format read through the facade: from local files and from a
//! store, each blocking and async. Every recorded request answers as
//! recorded. The Deep Zoom entries are compared when the feature
//! `deepzoom` is on.

use std::path::{Path, PathBuf};

#[cfg(feature = "deepzoom")]
use crate::deepzoom::{DeepZoom, DeepZoomOptions, LevelSelection};
use crate::{
    api::{Engine, Image, Location, Slide},
    core::{error::Error, pixel::PixelFormat, task::block_on},
};
use lamelle_testkit::{
    corpus::synthetic,
    golden::{
        Build, DzSet, DzSource, Failure, Header, LevelGeom, Outcome, Pixels, Read, Source, compare,
        hash,
        json::{self, Value},
        open_failed, read_file, replay,
        table::{self, Table},
    },
};

/// How the slide is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    Blocking,
    Async,
}

struct New {
    slide: Slide,
    how: How,
    dir: String,
}

fn failure(e: &Error, dir: &str) -> Failure {
    let debug = format!("{e:?}");
    let kind = debug
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .next()
        .unwrap_or_default()
        .to_string();
    Failure {
        kind,
        message: e.to_string().replace(dir, "<dir>"),
    }
}

impl Source for New {
    fn format(&self) -> String {
        self.slide.info().flavor.into()
    }

    fn levels(&self) -> Vec<LevelGeom> {
        self.slide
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
        self.slide
            .properties()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    fn associated(&self) -> Vec<String> {
        self.slide
            .associated()
            .iter()
            .map(|a| a.name.clone())
            .collect()
    }

    fn read_associated(&self, name: &str) -> Outcome<Pixels> {
        self.slide
            .read_associated(name)
            .map(|i| Pixels {
                width: i.width(),
                height: i.height(),
                data: i.into_bytes(),
            })
            .map_err(|e| failure(&e, &self.dir))
    }

    fn icc(&self) -> Outcome<Option<Vec<u8>>> {
        self.slide
            .icc_profile()
            .map(|p| p.map(|b| b.to_vec()))
            .map_err(|e| failure(&e, &self.dir))
    }

    fn data_regions(&self, level: usize) -> Outcome<Vec<(i64, i64, u64, u64)>> {
        self.slide
            .data_regions(level)
            .map(|rs| rs.iter().map(|r| (r.x, r.y, r.width, r.height)).collect())
            .map_err(|e| failure(&e, &self.dir))
    }

    fn read(&self, r: &Read, rgba: bool) -> Outcome<Vec<u8>> {
        let format = if rgba {
            PixelFormat::Rgba8
        } else {
            PixelFormat::Rgb8
        };
        let req = crate::ReadRequest::at_level(r.level, r.x, r.y, r.w, r.h).with_format(format);
        let got = match self.how {
            How::Blocking => self.slide.read(req),
            How::Async => block_on(self.slide.read_async(req)),
        };
        got.map(Image::into_bytes)
            .map_err(|e| failure(&e, &self.dir))
    }

    #[cfg(not(feature = "deepzoom"))]
    fn deepzoom(&self, _set: &DzSet) -> Option<Outcome<Box<dyn DzSource + '_>>> {
        None
    }

    #[cfg(feature = "deepzoom")]
    fn deepzoom(&self, set: &DzSet) -> Option<Outcome<Box<dyn DzSource + '_>>> {
        let mut options = DeepZoomOptions::default()
            .with_tile_size(set.tile_size)
            .with_overlap(set.overlap)
            .with_reduced_decode(set.reduced)
            .with_composed_levels(set.composed);
        if set.finer {
            options = options.with_level_selection(LevelSelection::Finer);
        }
        Some(
            DeepZoom::new(&self.slide, options)
                .map(|dz| {
                    Box::new(SlideDz {
                        dz,
                        how: self.how,
                        dir: self.dir.clone(),
                    }) as Box<dyn DzSource>
                })
                .map_err(|e| failure(&e, &self.dir)),
        )
    }
}

/// A Deep Zoom pyramid of a slide, read the way the slide was opened.
#[cfg(feature = "deepzoom")]
struct SlideDz {
    dz: DeepZoom,
    how: How,
    dir: String,
}

#[cfg(feature = "deepzoom")]
impl DzSource for SlideDz {
    fn levels(&self) -> Vec<[u64; 4]> {
        self.dz
            .level_dimensions()
            .iter()
            .zip(self.dz.level_tiles())
            .map(|(&(w, h), &(c, r))| [w, h, c, r])
            .collect()
    }

    fn tile_region(&self, level: usize, col: u64, row: u64) -> Outcome<[i64; 7]> {
        self.dz
            .tile_region(level, col, row)
            .map(|t| {
                [
                    i64::try_from(t.level).unwrap_or(i64::MAX),
                    t.x,
                    t.y,
                    i64::from(t.width),
                    i64::from(t.height),
                    i64::from(t.tile_width),
                    i64::from(t.tile_height),
                ]
            })
            .map_err(|e| failure(&e, &self.dir))
    }

    fn tile(&self, level: usize, col: u64, row: u64) -> Outcome<Vec<u8>> {
        let got = match self.how {
            How::Blocking => self.dz.tile(level, col, row),
            How::Async => block_on(self.dz.tile_async(level, col, row)),
        };
        got.map(Image::into_bytes)
            .map_err(|e| failure(&e, &self.dir))
    }
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join(format!("lamelle-golden-{}", std::process::id()))
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../lamelle-testkit/golden")
}

/// Where the slide is read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(feature = "object-store"),
    allow(dead_code, reason = "the store path needs the feature object-store")
)]
enum Place {
    Local,
    Store,
    /// The local S3 server of `LAMELLE_GOLDEN_S3`.
    #[cfg_attr(
        not(feature = "s3"),
        allow(dead_code, reason = "the S3 path needs the feature s3")
    )]
    S3,
}

/// Every slide of the corpus of `format` (the golden format name), read from `place` both
/// ways; at least `at_least` reads.
fn check(place: Place, format: &str, at_least: usize) {
    check_with(
        place,
        format,
        at_least,
        &crate::store::StoreOptions::default(),
    );
}

/// [`check`], the engines' store set as `store` says.
fn check_with(place: Place, format: &str, at_least: usize, store: &crate::store::StoreOptions) {
    let mut checked = 0;
    let mut bad = Vec::new();
    let build = Build::this();
    let engine = Engine::builder().store(store.clone()).build().unwrap();
    for s in synthetic() {
        let file = corpus().join("pure-rust").join(format!("{}.json", s.name));
        let expected = read_file(&file).unwrap();
        if expected.get("format").and_then(|f| f.as_str()) != Some(format) {
            continue;
        }
        let (loc, shown) = match place {
            Place::Local => {
                let dir = scratch(s.name);
                let path = s.write_to(&dir).unwrap();
                (Location::Path(path), dir.display().to_string())
            }
            Place::Store => (store::put(&engine, &s), String::from("mem://golden")),
            Place::S3 => (s3::put(&s), String::from("s3://golden")),
        };
        for how in [How::Blocking, How::Async] {
            let opened = match how {
                How::Blocking => engine.open(loc.clone()),
                How::Async => block_on(engine.open_async(loc.clone())),
            };
            let slide = match opened {
                Ok(s) => s,
                Err(e) => {
                    bad.push(format!("{} {how:?}: open: {e}", s.name));
                    continue;
                }
            };
            let src = New {
                slide,
                how,
                dir: shown.clone(),
            };
            let actual = replay(&src, &expected, &build).unwrap();
            if lamelle_testkit::golden::updating() {
                if how == How::Blocking {
                    lamelle_testkit::golden::write_file(&file, &actual).unwrap();
                }
                checked += 1;
                continue;
            }
            // the Deep Zoom entries are compared when the feature builds the module
            let m: Vec<_> = compare(&expected, &actual)
                .into_iter()
                .filter(|m| cfg!(feature = "deepzoom") || m.at != "deepzoom")
                .collect();
            if !m.is_empty() {
                let first: Vec<String> = m.iter().take(3).map(ToString::to_string).collect();
                bad.push(format!(
                    "{} {place:?} {how:?} {}: {} mismatches, first {first:#?}",
                    s.name,
                    "pure-rust",
                    m.len()
                ));
            }
            checked += 1;
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    assert!(checked >= at_least, "{checked}");
}

// 14 generic TIFF slides of the corpus, two ways each
#[test]
fn generic_tiff_from_local_files() {
    check(Place::Local, "generic-tiff", 28);
}

#[cfg(feature = "object-store")]
#[test]
fn generic_tiff_from_a_store() {
    check(Place::Store, "generic-tiff", 28);
}

// 6 Aperio slides of the corpus, two ways each
#[test]
fn aperio_from_local_files() {
    check(Place::Local, "aperio", 12);
}

#[cfg(feature = "object-store")]
#[test]
fn aperio_from_a_store() {
    check(Place::Store, "aperio", 12);
}

// the Hamamatsu slides of the corpus (VMU; the VMS bundle records a refusal and no format),
// two ways each
#[test]
fn hamamatsu_from_local_files() {
    check(Place::Local, "hamamatsu", 4);
}

#[cfg(feature = "object-store")]
#[test]
fn hamamatsu_from_a_store() {
    check(Place::Store, "hamamatsu", 4);
}

// 2 Philips TIFF slides of the corpus, two ways each
#[test]
fn philips_from_local_files() {
    check(Place::Local, "philips", 4);
}

#[cfg(feature = "object-store")]
#[test]
fn philips_from_a_store() {
    check(Place::Store, "philips", 4);
}

// 1 Huron slide of the corpus, two ways each
#[test]
fn huron_from_local_files() {
    check(Place::Local, "huron", 2);
}

#[cfg(feature = "object-store")]
#[test]
fn huron_from_a_store() {
    check(Place::Store, "huron", 2);
}

// 1 ARGOS slide of the corpus, two ways each
#[test]
fn argos_from_local_files() {
    check(Place::Local, "argos", 2);
}

#[cfg(feature = "object-store")]
#[test]
fn argos_from_a_store() {
    check(Place::Store, "argos", 2);
}

// the 2 Trestle slides of the corpus (a fuzz seed, overlapping tiles), two ways each
#[test]
fn trestle_from_local_files() {
    check(Place::Local, "trestle", 4);
}

#[cfg(feature = "object-store")]
#[test]
fn trestle_from_a_store() {
    check(Place::Store, "trestle", 4);
}

// the Leica slide of the corpus (a fuzz seed), two ways each
#[test]
fn leica_from_local_files() {
    check(Place::Local, "leica", 2);
}

#[cfg(feature = "object-store")]
#[test]
fn leica_from_a_store() {
    check(Place::Store, "leica", 2);
}

// 1 OME-TIFF slide of the corpus, two ways each
#[test]
fn ome_tiff_from_local_files() {
    check(Place::Local, "ome-tiff", 2);
}

#[cfg(feature = "object-store")]
#[test]
fn ome_tiff_from_a_store() {
    check(Place::Store, "ome-tiff", 2);
}

// the 7 DICOM slides of the corpus (single files, a series, a bundle seed), two ways each
#[test]
fn dicom_from_local_files() {
    check(Place::Local, "dicom", 14);
}

#[cfg(feature = "object-store")]
#[test]
fn dicom_from_a_store() {
    check(Place::Store, "dicom", 14);
}

/// The slides of the corpus that record a refusal (the MIRAX, VMS and VSI bundle seeds, and a
/// TIFF of separate planes) are refused as recorded, from files and from a store: the same
/// error kind and message, by this build. `LAMELLE_GOLDEN_UPDATE=1` records them again.
#[test]
fn refused_slides_are_refused_as_recorded() {
    let build = Build::this();
    let engine = Engine::builder().build().unwrap();
    let mut checked = 0;
    for s in synthetic() {
        let file = corpus().join("pure-rust").join(format!("{}.json", s.name));
        let expected = read_file(&file).unwrap();
        let Some(recorded) = expected.get("open_error") else {
            continue;
        };
        let dir = scratch(s.name);
        let shown = dir.display().to_string();
        #[cfg_attr(not(feature = "object-store"), allow(unused_mut))]
        let mut locs = vec![Location::Path(s.write_to(&dir).unwrap())];
        #[cfg(feature = "object-store")]
        locs.push(store::put(&engine, &s));
        for loc in locs {
            let e = engine.open(loc.clone()).err().unwrap();
            let f = failure(&e, &shown);
            let field = |k: &str| expected.get(k).and_then(Value::as_str).unwrap().to_string();
            let header = Header {
                slide: field("slide"),
                commit: field("commit"),
                build: build.clone(),
                seed: expected.get("seed").and_then(Value::as_u64).unwrap(),
                centre: None,
            };
            let actual = open_failed(&header, &f);
            if lamelle_testkit::golden::updating() {
                lamelle_testkit::golden::write_file(&file, &actual).unwrap();
                break;
            }
            assert_eq!(compare(&expected, &actual), vec![], "{}: {loc:?}", s.name);
            let text = |k: &str| recorded.get(k).and_then(Value::as_str).unwrap().to_string();
            assert_eq!(f.kind, text("error"), "{}: {loc:?}", s.name);
            assert_eq!(f.message, text("message"), "{}: {loc:?}", s.name);
        }
        checked += 1;
    }
    assert!(checked >= 4, "{checked}");
}

// 3 CZI slides of the corpus, two ways each (the MIRAX bundle records a refusal and no format)
#[test]
fn zeiss_from_local_files() {
    check(Place::Local, "zeiss", 6);
}

#[cfg(feature = "object-store")]
#[test]
fn zeiss_from_a_store() {
    check(Place::Store, "zeiss", 6);
}

/// The corpus through a local S3 server (a real S3 protocol): the bucket in
/// `LAMELLE_GOLDEN_S3`, the endpoint and keys in the `AWS_*` variables the client reads
/// (`AWS_ENDPOINT_URL`, `AWS_ALLOW_HTTP`, `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`,
/// `AWS_REGION`). Ignored by default.
#[cfg(feature = "s3")]
#[test]
#[ignore = "a local S3 server: LAMELLE_GOLDEN_S3 and the AWS_* variables"]
fn generic_tiff_through_a_local_s3_server() {
    through_s3("generic-tiff", 28);
}

/// [`generic_tiff_through_a_local_s3_server`] for the 6 Aperio slides of the corpus.
#[cfg(feature = "s3")]
#[test]
#[ignore = "a local S3 server: LAMELLE_GOLDEN_S3 and the AWS_* variables"]
fn aperio_through_a_local_s3_server() {
    through_s3("aperio", 12);
}

/// [`generic_tiff_through_a_local_s3_server`] for the Hamamatsu slides of the corpus (VMU, its
/// companion files beside it).
#[cfg(feature = "s3")]
#[test]
#[ignore = "a local S3 server: LAMELLE_GOLDEN_S3 and the AWS_* variables"]
fn hamamatsu_through_a_local_s3_server() {
    through_s3("hamamatsu", 4);
}

/// [`generic_tiff_through_a_local_s3_server`] for the 2 Philips TIFF slides of the corpus.
#[cfg(feature = "s3")]
#[test]
#[ignore = "a local S3 server: LAMELLE_GOLDEN_S3 and the AWS_* variables"]
fn philips_through_a_local_s3_server() {
    through_s3("philips", 4);
}

/// [`generic_tiff_through_a_local_s3_server`] for the Huron slide of the corpus.
#[cfg(feature = "s3")]
#[test]
#[ignore = "a local S3 server: LAMELLE_GOLDEN_S3 and the AWS_* variables"]
fn huron_through_a_local_s3_server() {
    through_s3("huron", 2);
}

/// [`generic_tiff_through_a_local_s3_server`] for the ARGOS slide of the corpus.
#[cfg(feature = "s3")]
#[test]
#[ignore = "a local S3 server: LAMELLE_GOLDEN_S3 and the AWS_* variables"]
fn argos_through_a_local_s3_server() {
    through_s3("argos", 2);
}

/// [`generic_tiff_through_a_local_s3_server`] for the OME-TIFF slide of the corpus.
#[cfg(feature = "s3")]
#[test]
#[ignore = "a local S3 server: LAMELLE_GOLDEN_S3 and the AWS_* variables"]
fn ome_tiff_through_a_local_s3_server() {
    through_s3("ome-tiff", 2);
}

/// [`generic_tiff_through_a_local_s3_server`] for the DICOM slides of the corpus.
#[cfg(feature = "s3")]
#[test]
#[ignore = "a local S3 server: LAMELLE_GOLDEN_S3 and the AWS_* variables"]
fn dicom_through_a_local_s3_server() {
    through_s3("dicom", 14);
}

/// [`generic_tiff_through_a_local_s3_server`] for the CZI slides of the corpus.
#[cfg(feature = "s3")]
#[test]
#[ignore = "a local S3 server: LAMELLE_GOLDEN_S3 and the AWS_* variables"]
fn zeiss_through_a_local_s3_server() {
    through_s3("zeiss", 6);
}

/// The slides of `format` through the local S3 server, with the default store and with every
/// policy of the adapter on.
#[cfg(feature = "s3")]
fn through_s3(format: &str, at_least: usize) {
    use crate::{
        ByteSize,
        store::{DiskCache, StoreOptions},
    };
    // the default store, cold
    check_with(Place::S3, format, at_least, &StoreOptions::default());
    // its two read modes with every policy of the adapter on: the disk tier, open traces,
    // readahead and hedges (the defaults), each slide opened again in the same engine
    let disk = scratch(&format!("s3-disk-{format}"));
    let traces = scratch(&format!("s3-traces-{format}"));
    let opts = StoreOptions::default()
        .disk_cache(Some(DiskCache::new(&disk)))
        .open_traces(Some(traces.clone()));
    check_with(Place::S3, format, at_least, &opts);
    check_with(
        Place::S3,
        format,
        at_least,
        &opts.clone().block_cache_bytes(ByteSize::ZERO),
    );
    let _ = std::fs::remove_dir_all(disk);
    let _ = std::fs::remove_dir_all(traces);
}

/// The local S3 server of [`generic_tiff_through_a_local_s3_server`].
#[cfg(feature = "s3")]
mod s3 {
    use std::sync::Arc;

    use lamelle_testkit::corpus::Synthetic;
    use object_store::{ObjectStore, ObjectStoreExt, aws::AmazonS3Builder, path::Path as ObjPath};

    use crate::api::Location;

    /// The bucket of the local S3 server.
    pub(super) fn bucket() -> String {
        std::env::var("LAMELLE_GOLDEN_S3").expect("LAMELLE_GOLDEN_S3: the local S3 bucket")
    }

    /// The files of `s` in the bucket, and the URL of the slide there.
    pub(super) fn put(s: &Synthetic) -> Location {
        let bucket = bucket();
        let store: Arc<dyn ObjectStore> = Arc::new(
            AmazonS3Builder::from_env()
                .with_bucket_name(&bucket)
                .build()
                .unwrap(),
        );
        // on a runtime of its own: the client's requests need one
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for (rel, bytes) in &s.files {
            let p = ObjPath::from(format!("golden/{}/{rel}", s.name));
            let (store, b) = (Arc::clone(&store), bytes.clone());
            rt.block_on(async move { store.put(&p, b.into()).await })
                .unwrap();
        }
        Location::Url(format!("s3://{bucket}/golden/{}/{}", s.name, s.open))
    }
}

#[cfg(not(feature = "s3"))]
mod s3 {
    use lamelle_testkit::corpus::Synthetic;

    use crate::api::Location;

    pub(super) fn put(_: &Synthetic) -> Location {
        unreachable!("the S3 path needs the feature s3")
    }
}

/// A store in memory behind the engine's object-store client for `mem://golden`.
#[cfg(feature = "object-store")]
mod store {
    use std::sync::Arc;

    use lamelle_testkit::corpus::Synthetic;
    use object_store::{ObjectStore, ObjectStoreExt, memory::InMemory, path::Path as ObjPath};

    use crate::{
        api::{Engine, Location},
        core::task::block_on,
    };

    /// The files of `s` in a new store in memory, and the URL of the slide in it.
    pub(super) fn put(engine: &Engine, s: &Synthetic) -> Location {
        let mem = Arc::new(InMemory::new());
        for (rel, bytes) in &s.files {
            let p = ObjPath::from(format!("{}/{rel}", s.name));
            block_on(mem.put(&p, bytes.clone().into())).unwrap();
        }
        let store: Arc<dyn ObjectStore> = mem;
        let key = format!("mem://{}", s.name.replace('_', "-"));
        engine.remotes().with_client(&key, store).unwrap();
        Location::Url(format!("{key}/{}/{}", s.name, s.open))
    }
}

#[cfg(not(feature = "object-store"))]
mod store {
    use lamelle_testkit::corpus::Synthetic;

    use crate::api::{Engine, Location};

    pub(super) fn put(_: &Engine, _: &Synthetic) -> Location {
        unreachable!("the store path needs the feature object-store")
    }
}

/// The iSyntax slides of `bench/slides.toml` read through the local S3 server of
/// [`generic_tiff_through_a_local_s3_server`] (`<bucket>/isyntax/<file name>`) against their
/// real-slide golden files: the iSyntax slides read through a store, replayed against the golden
/// tables.
#[cfg(feature = "s3")]
#[rstest::rstest]
#[case::v1("isyntax")]
#[case::v2("isyntax-v2")]
#[ignore = "real slides in a local S3 server: LAMELLE_GOLDEN_S3 and the AWS_* variables"]
fn isyntax_golden_through_a_local_s3_server(#[case] name: &str) {
    let bucket = s3::bucket();
    real_check_at(name, &|path| {
        let file = path.file_name().unwrap().to_string_lossy();
        Location::Url(format!("s3://{bucket}/isyntax/{file}"))
    });
}

/// Where the browser check's site and results go (`lamelle-wasm/tests/browser/run.sh`).
fn browser_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/browser-check")
}

/// The formats whose synthetic corpus the browser reads: every format of the corpus this crate
/// reads.
const BROWSER_FORMATS: &[&str] = &[
    "generic-tiff",
    "aperio",
    "hamamatsu",
    "philips",
    "huron",
    "argos",
    "ome-tiff",
    "dicom",
    "zeiss",
];

/// Synthetic slides whose decoder rounds differently in WebAssembly than in the native build the
/// corpus was recorded with (JPEG 2000 with its irreversible colour transform): the corpus does not
/// apply to the browser's build. Their browser reads are compared with the binding's recorded reads
/// in the same browser, stored in `golden/wasm32/<name>.json` of the test kit.
const BROWSER_BUILD_DIFFERS: &[&str] = &["tiff-aperio-j2k-ycc"];

/// Real slides whose decoder rounds differently in WebAssembly than natively (VSI's JPEG 2000):
/// their stored reads are the binding's in the same browser (RGBA only).
const REAL_BUILD_DIFFERS: &[&str] = &["vsi"];

/// One real slide of each format the browser ships: its name, a directory of the test data,
/// the files under it (a directory stands for every file below it), and the path to open.
const REAL_SLIDES: &[(&str, &str, &[&str], &str)] = &[
    (
        "generic-tiff",
        "tiff-strips-gen",
        &["rgb_pyramid_deflate.tif"],
        "rgb_pyramid_deflate.tif",
    ),
    ("aperio", "aperio", &["CMU-2.svs"], "CMU-2.svs"),
    (
        "philips",
        "philips-tiff",
        &["Philips-2.tiff"],
        "Philips-2.tiff",
    ),
    (
        "ome-tiff",
        "ome-tiff",
        &["Leica-1.ome.tiff"],
        "Leica-1.ome.tiff",
    ),
    ("argos", "argos", &["Argos-1.avs"], "Argos-1.avs"),
    ("huron", "huron", &["Huron-1.tif"], "Huron-1.tif"),
    ("ndpi", "hamamatsu", &["OS-1.ndpi"], "OS-1.ndpi"),
    ("vms", "fmt", &["vms0"], "vms0/CMU.vms"),
    ("vmu", "vmu", &["columns"], "columns/slide.vmu"),
    ("dicom", "fmt", &["dcm0"], "dcm0"),
    ("vsi", "fmt", &["vsi0.vsi", "_vsi0_"], "vsi0.vsi"),
    ("mirax", "fmt", &["mrxs0.mrxs", "mrxs0"], "mrxs0.mrxs"),
    ("czi", "czi", &["Zeiss-5-JXR.czi"], "Zeiss-5-JXR.czi"),
    ("isyntax-v1", "isyntax", &["v1.isyntax"], "v1.isyntax"),
    ("isyntax-v2", "isyntax", &["v2.i2syntax"], "v2.i2syntax"),
];

/// The real slides: `LAMELLE_TEST_DATA` (the Makefile's, `tests/data` of the repository by
/// default), or `tests/data` of the repository. `None` when it holds none.
fn real_data() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::env::var_os("LAMELLE_TEST_DATA")
        .map(PathBuf::from)
        .or_else(|| Some(root.join("tests/data")))
        .filter(|d| d.join("aperio").is_dir())
}

/// The files of `dir` below `rel` (a file, or a directory walked), relative to `dir`, sorted.
fn files_below(dir: &Path, rel: &str) -> Vec<String> {
    let full = dir.join(rel);
    if full.is_file() {
        return vec![rel.to_string()];
    }
    let mut out = Vec::new();
    for e in std::fs::read_dir(&full).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let sub = if rel.is_empty() {
            name
        } else {
            format!("{rel}/{name}")
        };
        out.extend(files_below(dir, &sub));
    }
    out.sort();
    out
}

/// One slide of the browser's plan as JSON.
fn plan_entry(kind: &str, name: &str, base: &str, files: &[String], path: &str) -> String {
    let files: Vec<String> = files.iter().map(|f| json_string(f)).collect();
    format!(
        "{{\"kind\":{},\"name\":{},\"base\":{},\"files\":[{}],\"path\":{}}}",
        json_string(kind),
        json_string(name),
        json_string(base),
        files.join(","),
        json_string(path)
    )
}

/// `s` as a JSON string (paths and names: no control characters).
fn json_string(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The site the browser reads (`plan.json`): every slide of the synthetic corpus of
/// [`BROWSER_FORMATS`] under `data/<name>/` with its golden file under `golden/`, and one real
/// slide of each format of [`REAL_SLIDES`] under `real/` (a link to the test data), when this
/// machine has them. Run by the browser harness.
#[test]
#[ignore = "the browser harness writes its site with it"]
fn write_browser_site() {
    let site = browser_dir().join("site");
    let _ = std::fs::remove_dir_all(site.join("data"));
    let _ = std::fs::remove_dir_all(site.join("golden"));
    let _ = std::fs::remove_file(site.join("real"));
    std::fs::create_dir_all(site.join("golden")).unwrap();
    write_pair(&site.join("pair"));
    let mut plan = Vec::new();
    for s in synthetic() {
        let file = corpus().join("pure-rust").join(format!("{}.json", s.name));
        let expected = read_file(&file).unwrap();
        let format = expected.get("format").and_then(|f| f.as_str());
        if !format.is_some_and(|f| BROWSER_FORMATS.contains(&f)) {
            continue;
        }
        let dir = site.join("data").join(s.name);
        std::fs::create_dir_all(&dir).unwrap();
        s.write_to(&dir).unwrap();
        std::fs::copy(&file, site.join("golden").join(format!("{}.json", s.name))).unwrap();
        let files = files_below(&dir, "");
        let base = format!("data/{}", s.name);
        plan.push(plan_entry("golden", s.name, &base, &files, &s.open));
    }
    if let Some(data) = real_data() {
        #[cfg(unix)]
        std::os::unix::fs::symlink(&data, site.join("real")).unwrap();
        for (name, dir, parts, path) in REAL_SLIDES {
            let base = data.join(dir);
            let files: Vec<String> = parts.iter().flat_map(|p| files_below(&base, p)).collect();
            if files.is_empty() {
                continue;
            }
            plan.push(plan_entry(
                "real",
                name,
                &format!("real/{dir}"),
                &files,
                path,
            ));
        }
    }
    std::fs::write(site.join("plan.json"), format!("[{}]", plan.join(","))).unwrap();
}

/// Tiles a side of the pair of [`write_pair`], and their side in pixels.
const PAIR_TILES: u32 = 8;
const PAIR_TILE: u32 = 256;

/// Two uncompressed tiled TIFFs of one layout, `a/s.tif` and `b/s.tif` under `dir`, for the
/// page's check of two slides read at once (check.html `pair`): tile `t` of `a` is
/// `(t, 0x11, 0xAA)`, of `b` `(t, 0x22, 0xBB)`, so a tile's first pixel tells its file. Same
/// size and modification time: the test server gives them one entity tag (and serves both at one
/// path, told apart by a query: `/pair/q/s.tif?f=a`).
fn write_pair(dir: &Path) {
    let side = PAIR_TILES * PAIR_TILE;
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    for (name, g, b) in [("a", 0x11, 0xAA), ("b", 0x22, 0xBB)] {
        let bytes = lamelle_testkit::slides::tiled_tiff(side, side, PAIR_TILE, &[], |c, r| {
            let t = u8::try_from((r * PAIR_TILES + c) & 0xff).unwrap();
            [t, g, b].repeat((PAIR_TILE * PAIR_TILE) as usize)
        });
        std::fs::create_dir_all(dir.join(name)).unwrap();
        let path = dir.join(name).join("s.tif");
        std::fs::write(&path, bytes).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }
}

/// What the browser read, from the files its page posted.
struct Recorded {
    dir: PathBuf,
}

impl Recorded {
    fn json(&self, name: &str) -> Value {
        let text = std::fs::read_to_string(self.dir.join(name)).unwrap_or_default();
        json::parse(&text).unwrap_or(Value::Null)
    }
}

impl Source for Recorded {
    fn format(&self) -> String {
        let meta = self.json("meta.json");
        meta.get("flavor")
            .and_then(|f| f.as_str())
            .unwrap_or("")
            .into()
    }

    fn levels(&self) -> Vec<LevelGeom> {
        let meta = self.json("meta.json");
        meta.get("levels")
            .and_then(|l| l.as_array())
            .unwrap_or(&[])
            .iter()
            .filter_map(|l| {
                let v = l.as_array()?;
                Some(LevelGeom {
                    width: v.first()?.as_u64()?,
                    height: v.get(1)?.as_u64()?,
                    downsample: v.get(2)?.as_f64()?,
                    tile_width: u32::try_from(v.get(3)?.as_u64()?).ok()?,
                    tile_height: u32::try_from(v.get(4)?.as_u64()?).ok()?,
                })
            })
            .collect()
    }

    fn properties(&self) -> Vec<(String, String)> {
        match self.json("meta.json").get("properties") {
            Some(Value::Object(m)) => {
                let mut p: Vec<(String, String)> = m
                    .iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
                    .collect();
                p.sort();
                p
            }
            _ => Vec::new(),
        }
    }

    fn associated(&self) -> Vec<String> {
        self.json("associated.json")
            .as_array()
            .unwrap_or(&[])
            .iter()
            .filter_map(|n| n.as_str().map(String::from))
            .collect()
    }

    /// The image the page read as RGBA, as RGB.
    fn read_associated(&self, name: &str) -> Outcome<Pixels> {
        let browser = |message: String| Failure {
            kind: "Browser".into(),
            message,
        };
        let i = self
            .associated()
            .iter()
            .position(|n| n == name)
            .ok_or_else(|| browser(format!("no associated image {name}")))?;
        let size = self.json(&format!("assoc-{i}.size"));
        let dims = size.as_array().and_then(|s| {
            Some((
                u32::try_from(s.first()?.as_u64()?).ok()?,
                u32::try_from(s.get(1)?.as_u64()?).ok()?,
            ))
        });
        match (
            std::fs::read(self.dir.join(format!("assoc-{i}.rgba"))),
            dims,
        ) {
            (Ok(rgba), Some((width, height))) => Ok(Pixels {
                width,
                height,
                data: rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .flat_map(|&[r, g, b, _]| [r, g, b])
                    .collect(),
            }),
            _ => Err(browser(
                std::fs::read_to_string(self.dir.join(format!("assoc-{i}.err")))
                    .unwrap_or_else(|_| format!("{name}: no result")),
            )),
        }
    }

    fn icc(&self) -> Outcome<Option<Vec<u8>>> {
        Ok(std::fs::read(self.dir.join("icc.bin")).ok())
    }

    fn data_regions(&self, level: usize) -> Outcome<Vec<(i64, i64, u64, u64)>> {
        let v = self.json(&format!("regions-{level}.json"));
        Ok(v.as_array()
            .unwrap_or(&[])
            .iter()
            .filter_map(|r| {
                let r = r.as_array()?;
                Some((
                    r.first()?.as_i64()?,
                    r.get(1)?.as_i64()?,
                    r.get(2)?.as_u64()?,
                    r.get(3)?.as_u64()?,
                ))
            })
            .collect())
    }

    fn read(&self, r: &Read, rgba: bool) -> Outcome<Vec<u8>> {
        let key = format!(
            "l{}_{}_{}_{}x{}.{}",
            r.level,
            r.x,
            r.y,
            r.w,
            r.h,
            if rgba { "rgba" } else { "rgb" }
        );
        match std::fs::read(self.dir.join(&key)) {
            Ok(b) => Ok(b),
            Err(_) => Err(Failure {
                kind: "Browser".into(),
                message: std::fs::read_to_string(self.dir.join(format!("{key}.err")))
                    .unwrap_or_else(|_| format!("{key}: no result")),
            }),
        }
    }

    fn deepzoom(&self, _set: &DzSet) -> Option<Outcome<Box<dyn DzSource + '_>>> {
        None
    }
}

/// The browser path: what headless Firefox read through the binding, from the files its page
/// posted, replayed against the golden corpus of every format of [`BROWSER_FORMATS`]. Run by
/// the browser harness after the page ran (`lamelle-wasm/tests/browser/run.sh`).
#[test]
#[ignore = "the browser harness runs it after the page ran"]
fn golden_from_a_browser() {
    let results = browser_dir().join("results").join("lamelle").join("golden");
    let build = Build::this();
    let mut bad = Vec::new();
    let mut checked = 0;
    for s in synthetic() {
        let file = corpus().join("pure-rust").join(format!("{}.json", s.name));
        let expected = read_file(&file).unwrap();
        let format = expected.get("format").and_then(|f| f.as_str());
        if !format.is_some_and(|f| BROWSER_FORMATS.contains(&f)) {
            continue;
        }
        let dir = results.join(s.name);
        if let Ok(e) = std::fs::read_to_string(dir.join("open.err")) {
            bad.push(format!("{}: {e}", s.name));
            continue;
        }
        let actual = replay(&Recorded { dir: dir.clone() }, &expected, &build).unwrap();
        let m: Vec<_> = compare(&expected, &actual)
            .into_iter()
            .filter(|m| m.at != "deepzoom")
            // reads of a build that differs: compared with the stored wasm32 reads below
            .filter(|m| !(BROWSER_BUILD_DIFFERS.contains(&s.name) && m.at.starts_with("reads[")))
            .collect();
        if !m.is_empty() {
            let first: Vec<String> = m.iter().take(3).map(ToString::to_string).collect();
            bad.push(format!(
                "{}: {} mismatches, first {first:#?}",
                s.name,
                m.len()
            ));
        }
        if BROWSER_BUILD_DIFFERS.contains(&s.name) {
            let path = wasm32_golden(s.name);
            let stored = Table::read(&path).unwrap();
            let reads = posted_reads(&dir);
            if reads.is_empty() {
                bad.push(format!("{}: no RGBA read", s.name));
            }
            if lamelle_testkit::golden::updating() {
                record_browser_table(&path, stored, reads);
            } else {
                let d = stored.diff(&reads, 5);
                if !d.is_empty() {
                    bad.push(format!("{}: {}", s.name, d.join("\n")));
                }
            }
        }
        checked += 1;
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    assert!(checked >= 30, "{checked}");
}

/// The files of the reads the page posted in `dir` with extension `ext`, sorted.
fn reads_posted(dir: &Path, ext: &str) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with('l') && n.ends_with(&format!(".{ext}")))
        .collect();
    out.sort();
    out
}

/// Writes `entries`, what the browser gave, in place of the stored browser table `stored` at
/// `path`, as the browser's build (`LAMELLE_GOLDEN_UPDATE=1`).
fn record_browser_table(
    path: &Path,
    stored: Table,
    entries: std::collections::BTreeMap<String, String>,
) {
    let build = Build {
        target_cpu: "wasm32".into(),
        arch: "wasm32".into(),
        ..Build::this()
    };
    stored
        .updated(&build, |_| true, entries)
        .write(path)
        .unwrap();
}

/// The stored browser reads of the synthetic slide `name` of [`BROWSER_BUILD_DIFFERS`].
fn wasm32_golden(name: &str) -> PathBuf {
    corpus().join("wasm32").join(format!("{name}.json"))
}

/// The stored browser answers for every slide of [`REAL_SLIDES`].
fn wasm32_real() -> PathBuf {
    golden_real().join("wasm32").join("browser.json")
}

/// The RGBA reads the page posted in `dir`, keyed by file name: the hash of each.
fn posted_reads(dir: &Path) -> std::collections::BTreeMap<String, String> {
    reads_posted(dir, "rgba")
        .into_iter()
        .map(|r| {
            let bytes = std::fs::read(dir.join(&r)).unwrap_or_default();
            (r, hash(&bytes))
        })
        .collect()
}

/// What the browser answered for the real slide `name`, read from the files its page posted
/// in `got`, as table entries `<name>/<item>`: format, levels, properties, associated images,
/// ICC profile, data regions and every read. `pixels` holds the RGBA reads and associated
/// images when they come from another directory (the browser binding's run); RGB reads are kept
/// only when `rgb`.
fn real_entries(
    name: &str,
    got: &Path,
    pixels: &Path,
    rgb: bool,
) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    let rec = Recorded {
        dir: got.to_path_buf(),
    };
    if let Ok(e) = std::fs::read_to_string(got.join("open.err")) {
        out.insert(format!("{name}/open"), format!("error {e}"));
        return out;
    }
    let info = rec.json("info.json");
    let flavor = info.get("flavor").and_then(Value::as_str).unwrap_or("");
    out.insert(format!("{name}/flavor"), flavor.to_string());
    let levels: Vec<String> = info
        .get("levels")
        .and_then(|l| l.as_array())
        .unwrap_or(&[])
        .iter()
        .map(|l| {
            let f = |k: &str| l.get(k).map(|v| json::write(v).trim_end().to_string());
            ["width", "height", "downsample", "tileWidth", "tileHeight"]
                .map(|k| f(k).unwrap_or_default())
                .join(" ")
        })
        .collect();
    out.insert(format!("{name}/levels"), levels.join("; "));
    let props: Vec<String> = match info.get("properties") {
        Some(Value::Object(m)) => {
            let mut p: Vec<String> = m
                .iter()
                .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or("")))
                .collect();
            p.sort();
            p
        }
        _ => Vec::new(),
    };
    out.insert(
        format!("{name}/properties"),
        format!("{} {}", props.len(), hash(props.join("\n").as_bytes())),
    );
    let assoc: Vec<&str> = info
        .get("associated")
        .and_then(|a| a.as_array())
        .unwrap_or(&[])
        .iter()
        .filter_map(|a| a.as_str().or_else(|| a.get("name").and_then(Value::as_str)))
        .collect();
    out.insert(format!("{name}/associated"), assoc.join(", "));
    for i in 0..assoc.len() {
        let v = std::fs::read(pixels.join(format!("assoc-{i}.rgba")))
            .map_or_else(|_| table::error(None), |b| hash(&b));
        out.insert(format!("{name}/assoc-{i}"), v);
    }
    let icc = std::fs::read(got.join("icc.bin")).map_or_else(|_| "none".into(), |b| hash(&b));
    out.insert(format!("{name}/icc"), icc);
    for level in 0..levels.len() {
        let r = rec.json(&format!("regions-{level}.json"));
        out.insert(
            format!("{name}/regions-{level}"),
            hash(json::write(&r).as_bytes()),
        );
    }
    let reads = rec.json("reads.json");
    for (i, r) in reads.as_array().unwrap_or(&[]).iter().enumerate() {
        let at = json::write(r).trim_end().to_string();
        let mut exts = vec!["rgba"];
        if rgb {
            exts.push("rgb");
        }
        for ext in exts {
            let dir = if ext == "rgba" { pixels } else { got };
            let v = std::fs::read(dir.join(format!("r{i}.{ext}")))
                .map_or_else(|_| table::error(None), |b| hash(&b));
            out.insert(format!("{name}/r{i} {at} {ext}"), v);
        }
    }
    out
}

/// The real slides of [`REAL_SLIDES`] the browser read (`results/lamelle/real/<name>/`) against the
/// stored browser answers (`golden-real/wasm32/browser.json`): format, levels, properties,
/// associated images, ICC profile, data regions, and every read, RGB and RGBA (RGBA only for
/// [`REAL_BUILD_DIFFERS`], whose stored reads are the browser binding's). Needs no recorder.
/// Run by the browser harness after the page ran.
#[test]
#[ignore = "the browser harness runs it after the page ran"]
fn real_slides_from_a_browser_stored() {
    let path = wasm32_real();
    let stored = Table::read(&path).unwrap();
    let results = browser_dir().join("results").join("lamelle").join("real");
    let mut actual = std::collections::BTreeMap::new();
    for (name, ..) in REAL_SLIDES {
        let got = results.join(name);
        assert!(
            got.is_dir(),
            "{name}: the browser read nothing (no results/lamelle/real/{name})"
        );
        actual.extend(real_entries(
            name,
            &got,
            &got,
            !REAL_BUILD_DIFFERS.contains(name),
        ));
    }
    if lamelle_testkit::golden::updating() {
        record_browser_table(&path, stored, actual);
        return;
    }
    stored.assert_matches(&actual, "real slides read by the browser");
}

/// The stored Deep Zoom tiles the browser binding made in a browser: `wasm32/deepzoom.json` of the
/// synthetic corpus (`real` false) or of the real-slide corpus.
fn wasm32_deepzoom(real: bool) -> PathBuf {
    let dir = if real { golden_real() } else { corpus() };
    dir.join("wasm32").join("deepzoom.json")
}

/// The slides whose Deep Zoom tiles the browser check reads: every synthetic slide of
/// [`BROWSER_FORMATS`], or every slide of [`REAL_SLIDES`].
fn deepzoom_slides(real: bool) -> Vec<String> {
    if real {
        return REAL_SLIDES.iter().map(|(n, ..)| (*n).to_string()).collect();
    }
    synthetic()
        .into_iter()
        .filter(|s| {
            let file = corpus().join("pure-rust").join(format!("{}.json", s.name));
            let expected = read_file(&file).unwrap();
            let format = expected.get("format").and_then(|f| f.as_str());
            format.is_some_and(|f| BROWSER_FORMATS.contains(&f))
        })
        .map(|s| s.name.to_string())
        .collect()
}

/// What a library's page posted for the Deep Zoom check (`results/<lib>/deepzoom/<kind>/`), as
/// table entries `<slide>/<item>`: each option set's levels and tiles, the hash of each tile it
/// read (`WxH sha256:<hex>`, hashed by the page) or its error kind, and a thumbnail.
fn deepzoom_posted(lib: &str, real: bool) -> std::collections::BTreeMap<String, String> {
    let kind = if real { "real" } else { "golden" };
    let dir = browser_dir()
        .join("results")
        .join(lib)
        .join("deepzoom")
        .join(kind);
    let mut out = std::collections::BTreeMap::new();
    for name in deepzoom_slides(real) {
        let path = dir.join(format!("{name}.json"));
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("{name}: no Deep Zoom answers at {}: {e}", path.display()));
        let Value::Object(m) = json::parse(&text).unwrap() else {
            panic!("{name}: not an object");
        };
        for (k, v) in m {
            out.insert(format!("{name}/{k}"), v.as_str().unwrap_or("").to_string());
        }
    }
    out
}

/// The Deep Zoom tiles, geometry and thumbnails the browser made of the synthetic slides
/// against those the browser binding made (`golden/wasm32/deepzoom.json`). Run by the browser
/// harness after the page ran.
#[test]
#[ignore = "the browser harness runs it after the page ran"]
fn deepzoom_from_a_browser() {
    let path = wasm32_deepzoom(false);
    let stored = Table::read(&path).unwrap();
    let posted = deepzoom_posted("lamelle", false);
    if lamelle_testkit::golden::updating() {
        record_browser_table(&path, stored, posted);
        return;
    }
    stored.assert_matches(&posted, "Deep Zoom tiles read by the browser");
}

/// [`deepzoom_from_a_browser`] for the real slides of [`REAL_SLIDES`]
/// (`golden-real/wasm32/deepzoom.json`).
#[test]
#[ignore = "the browser harness runs it after the page ran"]
fn real_deepzoom_from_a_browser() {
    let path = wasm32_deepzoom(true);
    let stored = Table::read(&path).unwrap();
    let posted = deepzoom_posted("lamelle", true);
    if lamelle_testkit::golden::updating() {
        record_browser_table(&path, stored, posted);
        return;
    }
    stored.assert_matches(
        &posted,
        "Deep Zoom tiles of real slides read by the browser",
    );
}

/// The real-slide golden corpus: `golden-real/<set>/<name>.json` of the test kit, recorded with
/// `lamelle-golden record --manifest bench/slides.toml`. Its slides are the manifest's, under
/// `LAMELLE_TEST_DATA` or `tests/data`.
fn golden_real() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../lamelle-testkit/golden-real")
}

/// The directory of the real slides: `LAMELLE_TEST_DATA`, or `tests/data` of the repository.
fn real_slides_dir() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::env::var_os("LAMELLE_TEST_DATA")
        .map(PathBuf::from)
        .into_iter()
        .chain([root.join("tests/data")])
        .find(|d| d.join("aperio").is_dir())
        .expect("no real slides: LAMELLE_TEST_DATA (or tests/data) with `make pull-slides`")
}

/// The slide `name` of `bench/slides.toml` read through the facade, blocking and async, against
/// its real-slide golden file: levels, properties,
/// associated images, ICC profile, data regions, every recorded read in RGB and RGBA, and the
/// Deep Zoom entries when the feature `deepzoom` is on.
fn real_check(name: &str) {
    real_check_at(name, &|path| Location::Path(path.to_path_buf()));
}

/// [`real_check`], the slide opened at `at(path)`, `path` the slide's file in the test data.
fn real_check_at(name: &str, at: &dyn Fn(&Path) -> Location) {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench/slides.toml");
    let entry = lamelle_testkit::manifest::read(&manifest)
        .unwrap()
        .into_iter()
        .find(|e| e.name == name)
        .unwrap_or_else(|| panic!("{name} is not in bench/slides.toml"));
    let path = real_slides_dir().join(&entry.path);
    assert!(path.exists(), "{} is missing", path.display());
    let mut bad = Vec::new();
    let mut checked = 0;
    let build = Build::this();
    let file = golden_real().join("pure-rust").join(format!("{name}.json"));
    let expected = read_file(&file).unwrap();
    let engine = Engine::builder().build().unwrap();
    for how in [How::Blocking, How::Async] {
        let opened = match how {
            How::Blocking => engine.open(at(&path)),
            How::Async => block_on(engine.open_async(at(&path))),
        };
        let slide = match opened {
            Ok(s) => s,
            Err(e) => {
                bad.push(format!("{name} {how:?}: open: {e}"));
                continue;
            }
        };
        let src = New {
            slide,
            how,
            dir: String::new(),
        };
        let actual = replay(&src, &expected, &build).unwrap();
        if lamelle_testkit::golden::updating() {
            if how == How::Blocking {
                lamelle_testkit::golden::write_file(&file, &actual).unwrap();
            }
            checked += 1;
            continue;
        }
        let m: Vec<_> = compare(&expected, &actual)
            .into_iter()
            .filter(|m| cfg!(feature = "deepzoom") || m.at != "deepzoom")
            .collect();
        if !m.is_empty() {
            let first: Vec<String> = m.iter().take(5).map(ToString::to_string).collect();
            bad.push(format!(
                "{name} {how:?} {}: {} mismatches, first {first:#?}",
                "pure-rust",
                m.len()
            ));
        }
        checked += 1;
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    assert!(checked >= 2, "{checked}");
}

/// One case a slide of `bench/slides.toml` (the formats' real-slide differentials, recorded).
/// Ignored by default (real slides, minutes in a debug build): `cargo nextest run -p
/// lamelle --cargo-profile ci --run-ignored only -E 'test(real_slide_golden)'`.
#[rstest::rstest]
#[case::svs("svs")]
#[case::ndpi("ndpi")]
#[case::philips("philips")]
#[case::bif("bif")]
#[case::mrxs("mrxs")]
#[case::dicom("dicom")]
#[case::scn("scn")]
#[case::vms("vms")]
#[case::isyntax("isyntax")]
#[case::isyntax_v2("isyntax-v2")]
#[case::vsi("vsi")]
#[case::avs("avs")]
#[case::avs_stack("avs-stack")]
#[case::huron("huron")]
#[case::huron_raw("huron-raw")]
#[case::trestle("trestle")]
#[case::trestle_cmu3("trestle-cmu3")]
#[case::vmu("vmu")]
#[case::vmu_odd("vmu-odd")]
#[case::vmu_fract("vmu-fract")]
#[case::czi("czi")]
#[case::czi_zstd0("czi-zstd0")]
#[case::czi_zstd1("czi-zstd1")]
#[case::czi_jxr("czi-jxr")]
#[case::ome("ome")]
#[case::tiff_strips("tiff-strips")]
#[case::tiff_strip_deflate("tiff-strip-deflate")]
#[case::tiff_strip_lzw("tiff-strip-lzw")]
#[ignore = "real slides: LAMELLE_TEST_DATA; run in an optimised build"]
fn real_slide_golden(#[case] name: &str) {
    real_check(name);
}

/// Every slide of `bench/slides.toml` has a golden file and a case of [`real_slide_golden`]
/// (counted from its source).
#[test]
fn every_manifest_slide_has_a_golden_file() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../bench/slides.toml");
    let entries = lamelle_testkit::manifest::read(&manifest).unwrap();
    let src = include_str!("golden.rs");
    for e in &entries {
        let f = golden_real()
            .join("pure-rust")
            .join(format!("{}.json", e.name));
        let v = read_file(&f).unwrap();
        assert_eq!(v.get("slide").and_then(|s| s.as_str()), Some(&*e.name));
        assert!(v.get("open_error").is_none(), "{}", f.display());
        assert!(
            src.contains(&format!("(\"{}\")]", e.name)),
            "{}: no case of real_slide_golden",
            e.name
        );
    }
}
