//! The slides of the comparison: `slides.toml`, paths relative to `LAMELLE_TEST_DATA`.

use std::path::PathBuf;

use serde::Deserialize;

/// One slide of the manifest.
#[derive(Clone, Debug, Deserialize)]
pub struct Slide {
    pub format: String,
    /// File, or DICOM series directory, relative to [`data_dir`].
    pub path: String,
    /// For a directory: suffix of the file given to libraries that open one file of a series.
    #[serde(default)]
    pub file: Option<String>,
    /// Level-0 point the benchmark scans around (default: the slide centre).
    #[serde(default)]
    pub centre: Option<(f64, f64)>,
    #[serde(default = "yes")]
    pub openslide: bool,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct Manifest {
    slide: Vec<Slide>,
}

/// `LAMELLE_TEST_DATA`, default the repository's `tests/data` (`make pull-slides`).
pub fn data_dir() -> PathBuf {
    std::env::var_os("LAMELLE_TEST_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tests/data"))
}

/// The manifest (`LAMELLE_BENCH_SLIDES`, default `bench/slides.toml`).
pub fn slides() -> Vec<Slide> {
    let path = std::env::var_os("LAMELLE_BENCH_SLIDES")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("slides.toml"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    toml::from_str::<Manifest>(&text)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .slide
}

impl Slide {
    /// The local path, when present.
    pub fn local(&self) -> Option<PathBuf> {
        let p = data_dir().join(&self.path);
        p.exists().then_some(p)
    }

    /// The local file to give a library that opens one file of a series.
    pub fn local_file(&self) -> Option<PathBuf> {
        let p = self.local()?;
        let Some(suffix) = &self.file else {
            return Some(p);
        };
        let mut names: Vec<PathBuf> = std::fs::read_dir(&p)
            .ok()?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        names.sort();
        names
            .into_iter()
            .find(|n| n.to_string_lossy().ends_with(suffix.as_str()))
    }

    /// A slide given by its location instead of the manifest: a path (relative to [`data_dir`]
    /// or absolute) or an object-store URL, named after its file; every library is tried.
    pub fn at(location: &str) -> Slide {
        let name = location
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or(location);
        let url = location.contains("://");
        Slide {
            format: name.to_string(),
            path: if url {
                String::new()
            } else {
                location.to_string()
            },
            file: None,
            centre: None,
            openslide: true,
        }
    }

    /// Every local file of the slide: the file, or the files under a series directory, and the
    /// files that go with it (the MIRAX data directory, the VSI `_name_` directory, the other
    /// files of a VMS or VMU slide's directory). The benchmarks drop them from the page cache.
    pub fn local_files(&self) -> Vec<PathBuf> {
        let Some(p) = self.local() else {
            return Vec::new();
        };
        let mut roots = vec![p.clone()];
        if p.is_file()
            && let (Some(dir), Some(stem)) = (p.parent(), p.file_stem())
        {
            let stem = stem.to_string_lossy();
            roots.push(dir.join(&*stem));
            roots.push(dir.join(format!("_{stem}_")));
            if p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("vms") || e.eq_ignore_ascii_case("vmu"))
            {
                roots.push(dir.to_path_buf());
            }
        }
        let mut out = Vec::new();
        while let Some(r) = roots.pop() {
            match std::fs::metadata(&r) {
                Ok(m) if m.is_dir() => roots.extend(
                    std::fs::read_dir(&r)
                        .into_iter()
                        .flatten()
                        .flatten()
                        .map(|e| e.path()),
                ),
                Ok(m) if m.is_file() => out.push(r),
                _ => {}
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// The slide's key in the slide bucket: its path (one layout for the local files and the
    /// bucket). `None` for a slide named by a location of its own ([`Slide::at`]).
    pub fn bucket_key(&self) -> Option<&str> {
        Some(self.path.as_str()).filter(|p| !p.is_empty() && !p.starts_with('/'))
    }

    /// `LAMELLE_BENCH_BUCKET/<path>` (for example `s3://bucket/aperio/CMU-2.svs`), when both are set.
    pub fn bucket_url(&self) -> Option<String> {
        let root = std::env::var("LAMELLE_BENCH_BUCKET").ok()?;
        Some(format!(
            "{}/{}",
            root.trim_end_matches('/'),
            self.bucket_key()?
        ))
    }
}
