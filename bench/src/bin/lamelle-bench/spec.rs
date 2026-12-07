//! What a run reads: the scenario, the slides and where they are stored, and opening them with
//! a library.

use std::{path::PathBuf, sync::Arc};

use lamelle_bench::{
    Backend, Library, Scan, Slide, backend::lamelle_slide::LamelleSlide, open_among, slides,
};

use crate::{
    args::{Args, fail},
    workload::{Profile, Workload},
};

/// What a run reads.
#[derive(Clone, Debug)]
pub enum Scenario {
    /// A product-like scan: `window` x `window` Deep Zoom tiles of `tile` px at about `mpp`.
    Scan(Scan),
    /// Viewer sessions of `users` users, `inflight` reads in flight each, `points` tissue points.
    Viewer {
        tile: u32,
        users: usize,
        inflight: usize,
        points: usize,
    },
    /// `tiles` random tiles on tissue, `inflight` in flight.
    Random {
        tile: u32,
        tiles: usize,
        inflight: usize,
    },
    /// Random tiles over several slides open at once.
    Multi {
        tile: u32,
        tiles: usize,
        inflight: usize,
    },
    /// The first `tiles` windows of a row-major scan of the level read for `tile` px Deep Zoom
    /// tiles at about `mpp`, read region by region.
    LevelScan { tile: u32, mpp: f64, tiles: usize },
}

impl Scenario {
    /// From `--scenario scan|viewer|random|multi` (or `scan512@4`, `random224`, `viewer224`: the
    /// tile size after the name) and its options; the defaults are the full workloads (the
    /// `quick` profile of `matrix` gives smaller ones).
    pub fn from_args(a: &Args) -> Scenario {
        let name = a.get("scenario").unwrap_or("scan");
        // `levelscan224@0.5`: tile size and resolution as for a scan
        if let Some(rest) = name.strip_prefix("levelscan") {
            let (t, m) = rest.split_once('@').unwrap_or((rest, ""));
            return Scenario::LevelScan {
                tile: t.parse().unwrap_or_else(|_| a.num("tile", 512)),
                mpp: m.parse().unwrap_or_else(|_| a.num("mpp", 4.0)),
                tiles: a.num("scan-tiles", 1024),
            };
        }
        // `random224`: the name, and the tile size it carries
        let split = name
            .find(|c: char| c.is_ascii_digit())
            .filter(|_| !name.starts_with("scan"));
        let (name, named_tile) = match split {
            Some(i) => (
                &name[..i],
                Some(
                    name[i..]
                        .parse()
                        .unwrap_or_else(|_| fail(&format!("--scenario {name}"))),
                ),
            ),
            None => (name, None),
        };
        let tile = |d: u32| named_tile.unwrap_or_else(|| a.num("tile", d));
        if let Some(rest) = name.strip_prefix("scan") {
            let (t, m) = rest.split_once('@').unwrap_or(("", ""));
            let tile = t.parse().unwrap_or_else(|_| tile(512));
            let mpp = m.parse().unwrap_or_else(|_| a.num("mpp", 4.0));
            let window = a.num("window", if mpp >= 2.0 { 16 } else { 48 });
            return Scenario::Scan(Scan { tile, mpp, window });
        }
        match name {
            "viewer" => Scenario::Viewer {
                tile: tile(512),
                users: a.num("users", 8),
                inflight: a.num("inflight", 6),
                points: a.num("points", 6),
            },
            "random" => Scenario::Random {
                tile: tile(512),
                tiles: a.num("tiles", 3000),
                inflight: a.num("inflight", 16),
            },
            "multi" => Scenario::Multi {
                tile: tile(512),
                tiles: a.num("tiles", 3000),
                inflight: a.num("inflight", 16),
            },
            s => fail(&format!(
                "--scenario {s}: scan, scanT@MPP, levelscanT@MPP, viewer, random or multi"
            )),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Scenario::Scan(s) => format!("scan{}@{}", s.tile, s.mpp),
            // 512 px tiles keep the plain name (the records before tile sizes were named)
            Scenario::Viewer { tile: 512, .. } => "viewer".into(),
            Scenario::Viewer { tile, .. } => format!("viewer{tile}"),
            Scenario::Random { tile: 512, .. } => "random".into(),
            Scenario::Random { tile, .. } => format!("random{tile}"),
            Scenario::Multi { tile: 512, .. } => "multi".into(),
            Scenario::Multi { tile, .. } => format!("multi{tile}"),
            Scenario::LevelScan { tile, mpp, .. } => format!("levelscan{tile}@{mpp}"),
        }
    }

    /// The workload on these slides (`threads`: reads in flight of a scan).
    pub fn workload(
        &self,
        profiles: &[Profile],
        centre: Option<(f64, f64)>,
        threads: usize,
        seed: u64,
    ) -> Workload {
        match *self {
            Scenario::Scan(s) => Workload::scan(&profiles[0], s, centre, threads),
            Scenario::Viewer {
                tile,
                users,
                inflight,
                points,
            } => Workload::viewer(&profiles[0], tile, users, inflight, points, seed),
            Scenario::Random {
                tile,
                tiles,
                inflight,
            } => Workload::random(&profiles[..1], tile, tiles, inflight, seed),
            Scenario::Multi {
                tile,
                tiles,
                inflight,
            } => Workload::random(profiles, tile, tiles, inflight, seed),
            Scenario::LevelScan { tile, mpp, tiles } => {
                Workload::level_scan(&profiles[0], tile, mpp, tiles, threads)
            }
        }
    }
}

/// Where the slides are read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Storage {
    Fs,
    Bucket,
}

/// A slide of the manifest (by name) or given by location, and where to read it.
pub struct Spec {
    pub name: String,
    pub slide: Slide,
    /// Path or URL the slide is read from.
    pub location: String,
}

/// `--slide` values: names of `slides.toml` (`LAMELLE_BENCH_SLIDES`), paths, or `s3://` URLs.
pub fn specs(a: &Args, storage: Storage) -> Vec<Spec> {
    let names = a.all("slide");
    if names.is_empty() {
        fail("--slide is required");
    }
    let manifest = slides();
    let bucket_root = a
        .get("bucket")
        .map(String::from)
        .or_else(|| std::env::var("LAMELLE_BENCH_BUCKET").ok());
    names
        .into_iter()
        .map(|n| {
            let slide = manifest
                .iter()
                .find(|s| s.format == n)
                .cloned()
                .unwrap_or_else(|| Slide::at(&n));
            let location = if n.contains("://") {
                n.clone()
            } else if storage == Storage::Bucket {
                let (Some(root), Some(key)) = (&bucket_root, slide.bucket_key()) else {
                    fail(&format!(
                        "{n}: S3 needs --bucket (or LAMELLE_BENCH_BUCKET) and a slide of slides.toml"
                    ));
                };
                format!("{}/{key}", root.trim_end_matches('/'))
            } else {
                match slide.local() {
                    Some(p) => p.display().to_string(),
                    None => String::new(),
                }
            };
            Spec {
                name: n,
                slide,
                location,
            }
        })
        .collect()
}

/// Scratch directory (tissue profiles, disk caches): `LAMELLE_BENCH_SCRATCH`, default
/// `~/.cache/lamelle-bench`.
pub fn scratch() -> PathBuf {
    std::env::var_os("LAMELLE_BENCH_SCRATCH")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".cache/lamelle-bench")
        })
}

/// Opens one slide with `library`.
pub fn open(
    library: Library,
    spec: &Spec,
    storage: Storage,
    open_slides: usize,
) -> Result<Arc<dyn Backend>, String> {
    if storage == Storage::Bucket && library == Library::Lamelle {
        // lamelle opens the URL with its own store; its requests are counted by its store's
        // counters (`StoreTotals`)
        return LamelleSlide::open(spec.location.as_str())
            .map(|n| Arc::new(n) as Arc<dyn Backend>)
            .ok_or_else(|| format!("lamelle cannot open {}", spec.location));
    }
    if storage == Storage::Bucket {
        return Err(format!("{} reads local files only", library.name()));
    }
    open_among(library, &spec.slide, open_slides)
        .map(Arc::from)
        .ok_or_else(|| format!("{} cannot open {}", library.name(), spec.location))
}

/// Why `library` does not run on this slide and storage, if it does not.
pub fn not_applicable(library: Library, spec: &Spec, storage: Storage) -> Option<String> {
    if storage == Storage::Bucket && library != Library::Lamelle {
        return Some("reads local files only".into());
    }
    match library {
        Library::OpenSlide if !spec.slide.openslide => Some("format not read".into()),
        _ if storage == Storage::Fs && spec.location.is_empty() => Some("slide not found".into()),
        _ => None,
    }
}
