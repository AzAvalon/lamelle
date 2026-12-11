//! The per-format unit cases: every synthetic, hostile or real slide a unit test checks,
//! summarised and stored in `golden/units/<format>.json` of the test kit, so that the test
//! checks this crate against the recorded answers. The answers to the test's own calls are
//! kept beside the summary by [`super::stored`].
//!
//! A summary is one keyed table entry a fact: whether the slide opens, its format, levels,
//! properties (a hash), associated images (names and pixels), ICC profile, data regions, and
//! the pixels of [`reads`] of every level (cut to 512 pixels a side; RGB, and RGBA for the
//! first three), one digest a level. A failure is recorded without its kind or message here;
//! [`super::stored`] keeps both.
//!
//! A test calls `golden_summary!` with the slide's path where it checks the slide. The entries
//! of one call are under `<test>/<slide>/`, `<slide>` naming the slide by its content
//! ([`slide_id`]). The call compares this crate's answers with the stored ones. A fact stored
//! with a leading `~` (a difference the test accepts) is not compared. A table recorded by
//! another build (CPU level, architecture) is skipped with a message.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use lamelle_testkit::golden::{
    Build, LevelGeom, Read, StreamHash, hash, reads,
    table::{Table, error, pixels},
};

use crate::{
    api::{Engine, Slide},
    core::{geom::Region, pixel::PixelFormat},
};

/// Largest slide file (or directory) hashed for a key, in bytes (read in pieces).
const MAX_SLIDE_BYTES: u64 = 1 << 30;

/// The longest side of a summarised read.
const SIDE: u32 = 512;

/// Reads of a level also summarised in RGBA.
const RGBA_READS: usize = 3;

/// The table of `format` of the back-end set of `build`.
pub(crate) fn table_path(build: &Build, format: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../lamelle-testkit/golden/units")
        .join(build.set_name())
        .join(format!("{format}.json"))
}

/// The directories of real slides: `LAMELLE_TEST_DATA` and `tests/data` of the repository,
/// those that exist.
fn data_roots() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    std::env::var_os("LAMELLE_TEST_DATA")
        .map(PathBuf::from)
        .into_iter()
        .chain([root.join("tests/data")])
        .filter_map(|d| d.canonicalize().ok())
        .collect()
}

/// `p` relative to the directory of real slides holding it, `/` between the parts.
fn under_roots(p: &Path, roots: &[PathBuf]) -> Option<String> {
    let p = p.canonicalize().ok()?;
    roots.iter().find_map(|r| {
        let rel = p.strip_prefix(r).ok()?;
        Some(
            rel.components()
                .map(|c| c.as_os_str().to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join("/"),
        )
    })
}

/// Every file of the real slides by device and inode, with its path relative to its data
/// directory: a real slide's file linked into a test's own directory is named by that path.
#[cfg(unix)]
fn real_files(roots: &[PathBuf]) -> std::collections::HashMap<(u64, u64), String> {
    use std::os::unix::fs::MetadataExt;
    fn walk(dir: &Path, rel: &str, out: &mut std::collections::HashMap<(u64, u64), String>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let r = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let Ok(m) = e.metadata() else {
                continue;
            };
            if m.is_dir() {
                walk(&e.path(), &r, out);
            } else {
                out.insert((m.dev(), m.ino()), r);
            }
        }
    }
    let mut out = std::collections::HashMap::new();
    for r in roots {
        walk(r, "", &mut out);
    }
    out
}

/// The real-slide file of `p`, by device and inode.
#[cfg(unix)]
fn real_file(p: &Path, real: &std::collections::HashMap<(u64, u64), String>) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(p).ok()?;
    real.get(&(m.dev(), m.ino())).cloned()
}

/// Elsewhere no file is matched by device and inode.
#[cfg(not(unix))]
fn real_files(_: &[PathBuf]) -> std::collections::HashMap<(u64, u64), String> {
    std::collections::HashMap::new()
}

#[cfg(not(unix))]
fn real_file(_: &Path, _: &std::collections::HashMap<(u64, u64), String>) -> Option<String> {
    None
}

/// The slide at `path`, named by its content wherever it lies: a slide of the real test data
/// by its path in there (`real:aperio:CMU-2.svs`), any other by a short hash of the directory
/// holding it (every file below it, by name; a slide's companion files are beside it) and its
/// name in there. A file of the real test data linked into that directory counts as its path
/// in the test data, not its bytes. Files are read in pieces.
pub(crate) fn slide_id(path: &Path) -> String {
    fn walk(p: &Path, rel: &str, out: &mut Vec<(String, PathBuf)>) {
        if p.is_dir() {
            let mut names: Vec<_> = std::fs::read_dir(p)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
                .collect();
            names.sort();
            for n in names {
                walk(&p.join(&n), &format!("{rel}/{n}"), out);
            }
        } else {
            out.push((rel.to_string(), p.to_path_buf()));
        }
    }
    let roots = data_roots();
    if let Some(rel) = under_roots(path, &roots) {
        return format!("real:{}", rel.replace('/', ":"));
    }
    let (dir, name) = match (path.is_file(), path.parent(), path.file_name()) {
        (true, Some(d), Some(n)) => (d, n.to_string_lossy().to_string()),
        _ => (path, String::new()),
    };
    let mut files = Vec::new();
    walk(dir, "", &mut files);
    let real = real_files(&roots);
    let mut total = 0u64;
    let mut h = StreamHash::default();
    h.update(name.as_bytes());
    h.update(&[0]);
    for (rel, p) in files {
        if p.file_name().is_some_and(|n| n == ".lock") {
            continue;
        }
        h.update(rel.as_bytes());
        h.update(&[0]);
        if let Some(r) = real_file(&p, &real) {
            h.update(format!("real:{r}").as_bytes());
            continue;
        }
        total += std::fs::metadata(&p).unwrap().len();
        assert!(total <= MAX_SLIDE_BYTES, "{}: too large", dir.display());
        h.update_reader(std::fs::File::open(&p).unwrap()).unwrap();
    }
    h.finish()["blake3:".len().."blake3:".len() + 12].to_string()
}

/// The reads summarised on `levels`: [`reads`] cut to [`SIDE`] pixels a side.
fn plan(levels: &[LevelGeom]) -> Vec<Read> {
    reads(levels, None, 7)
        .into_iter()
        .map(|r| Read {
            w: r.w.min(SIDE),
            h: r.h.min(SIDE),
            ..r
        })
        .collect()
}

/// One slide's answers, as a summary keyed by fact.
pub(crate) trait Answers {
    fn format(&self) -> String;
    fn levels(&self) -> Vec<LevelGeom>;
    fn properties(&self) -> Vec<(String, String)>;
    fn associated(&self) -> Vec<String>;
    /// Width, height and pixels of an associated image.
    fn read_associated(&self, name: &str) -> Option<(u32, u32, Vec<u8>)>;
    fn icc(&self) -> Option<Option<Vec<u8>>>;
    fn data_regions(&self, level: usize) -> Option<Vec<(i64, i64, u64, u64)>>;
    fn read(&self, r: &Read, rgba: bool) -> Option<Vec<u8>>;
}

/// Reads of a level a light summary keeps (RGB only), for the tests that cut a file at every
/// length.
const LIGHT_READS: usize = 3;

/// The summary of a slide that opened; `light`: [`LIGHT_READS`] reads a level, RGB only.
pub(crate) fn summary(a: &dyn Answers, light: bool) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    out.insert("open".into(), "ok".into());
    out.insert("format".into(), a.format());
    let levels = a.levels();
    let text: Vec<String> = levels
        .iter()
        .map(|l| {
            format!(
                "{}x{} {:?} {}x{}",
                l.width, l.height, l.downsample, l.tile_width, l.tile_height
            )
        })
        .collect();
    out.insert("levels".into(), text.join("; "));
    let props = a.properties();
    let text: String = props.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
    out.insert(
        "properties".into(),
        format!("{} {}", props.len(), hash(text.as_bytes())),
    );
    let names = a.associated();
    out.insert("associated".into(), names.join(", "));
    for n in &names {
        let v = a
            .read_associated(n)
            .map_or_else(|| error(None), |(w, h, px)| pixels(w.into(), h.into(), &px));
        out.insert(format!("associated/{n}"), v);
    }
    let icc = match a.icc() {
        None => error(None),
        Some(None) => "none".into(),
        Some(Some(b)) => hash(&b),
    };
    out.insert("icc".into(), icc);
    for level in 0..levels.len() {
        let v = a
            .data_regions(level)
            .map_or_else(|| error(None), |rs| format!("{rs:?}"));
        out.insert(format!("regions/L{level:02}"), v);
    }
    // the reads of a level as one digest of their values in order (one entry a level keeps
    // the tables small; a level that differs is found again by the live test or the golden
    // corpus tools)
    let mut per_level = BTreeMap::<usize, (usize, String)>::new();
    for r in plan(&levels) {
        let (n, text) = per_level.entry(r.level).or_default();
        if light && *n >= LIGHT_READS {
            continue;
        }
        let modes: &[bool] = if !light && *n < RGBA_READS {
            &[false, true]
        } else {
            &[false]
        };
        *n += 1;
        for &rgba in modes {
            let v = a
                .read(&r, rgba)
                .map_or_else(|| error(None), |px| pixels(r.w.into(), r.h.into(), &px));
            text.push_str(&format!(
                "{},{},{}x{},{} {v}\n",
                r.x,
                r.y,
                r.w,
                r.h,
                if rgba { "rgba" } else { "rgb" }
            ));
        }
    }
    for (level, (n, text)) in per_level {
        out.insert(
            format!("reads/L{level:02}"),
            format!("{n} {}", hash(text.as_bytes())),
        );
    }
    out
}

/// The summary of a slide that did not open.
pub(crate) fn refused() -> BTreeMap<String, String> {
    BTreeMap::from([("open".to_string(), error(None))])
}

impl Answers for Slide {
    fn format(&self) -> String {
        self.info().flavor.into()
    }

    fn levels(&self) -> Vec<LevelGeom> {
        Slide::levels(self)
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
        Slide::properties(self)
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    fn associated(&self) -> Vec<String> {
        Slide::associated(self)
            .iter()
            .map(|a| a.name.clone())
            .collect()
    }

    fn read_associated(&self, name: &str) -> Option<(u32, u32, Vec<u8>)> {
        Slide::read_associated(self, name)
            .ok()
            .map(|i| (i.width(), i.height(), i.into_bytes()))
    }

    fn icc(&self) -> Option<Option<Vec<u8>>> {
        self.icc_profile().ok().map(|p| p.map(|b| b.to_vec()))
    }

    fn data_regions(&self, level: usize) -> Option<Vec<(i64, i64, u64, u64)>> {
        Slide::data_regions(self, level)
            .ok()
            .map(|rs| rs.iter().map(|r| (r.x, r.y, r.width, r.height)).collect())
    }

    fn read(&self, r: &Read, rgba: bool) -> Option<Vec<u8>> {
        let format = if rgba {
            PixelFormat::Rgba8
        } else {
            PixelFormat::Rgb8
        };
        Slide::read(
            self,
            Region::level(r.level, r.x, r.y, r.w, r.h).format(format),
        )
        .ok()
        .map(crate::api::Image::into_bytes)
    }
}

/// This crate's summary of the slide at `path`, opened by a default engine (the pure-Rust
/// back-ends).
fn now(path: &Path, light: bool) -> BTreeMap<String, String> {
    match Engine::builder().build().unwrap().open(path) {
        Ok(s) => summary(&s, light),
        Err(_) => refused(),
    }
}

/// `test`: the path of a function's item, `crate::formats::<format>::<module>::<test>::f`, as
/// `<module>::<test>`.
pub(crate) fn test_name(item: &str) -> String {
    let s = item.strip_suffix("::f").unwrap_or(item);
    let s = s.strip_prefix("lamelle::formats::").unwrap_or(s);
    s.to_string()
}

/// The build the summaries are recorded and replayed with: the pure-Rust back-ends.
pub(crate) fn this_build() -> Build {
    Build::this("rust", "rust")
}

/// The build of the recorded answers to the tests' calls: the C decoders this build has
/// (taken when built in, as the tests ask for them), the Rust ones otherwise.
pub(crate) fn stored_build() -> Build {
    Build::this(
        if cfg!(feature = "turbojpeg") {
            "turbojpeg"
        } else {
            "rust"
        },
        if cfg!(feature = "openjpeg") {
            "openjpeg"
        } else {
            "rust"
        },
    )
}

/// The back-end sets the unit tables are recorded for: every format has a table in each.
/// A build with one C decoder has none.
const RECORDED_SETS: [&str; 2] = ["pure-rust", "turbojpeg-openjpeg"];

/// The table of `format` of `build` when it applies to this build; `None`, with a message,
/// when it was recorded by another build or the build's back-end set is never recorded. A
/// missing table of a recorded set fails.
pub(crate) fn table(build: &Build, format: &str) -> Option<Table> {
    let path = table_path(build, format);
    let name = format!("golden/units/{}/{format}.json", build.set_name());
    if !RECORDED_SETS.contains(&build.set_name().as_str()) {
        println!("{name} skipped: not recorded for these decoders");
        return None;
    }
    let t = Table::read(&path).unwrap();
    match t.other_build(build) {
        Some(why) => {
            println!("{name} skipped: {why}");
            None
        }
        None => Some(t),
    }
}

/// Records `entries` again in the table of `format` of `build`, in place of those for which
/// `replaced` holds ([`lamelle_testkit::golden::updating`]; the tests run one at a time then:
/// every test rewrites its format's file). Entries skipped (`~`) stay.
pub(crate) fn update(
    build: &Build,
    format: &str,
    entries: impl IntoIterator<Item = (String, String)>,
    replaced: impl Fn(&str) -> bool,
) {
    if !RECORDED_SETS.contains(&build.set_name().as_str()) {
        return;
    }
    let path = table_path(build, format);
    let t = Table::read(&path).unwrap();
    let kept: Vec<String> = t
        .entries
        .iter()
        .filter(|(k, v)| replaced(k) && v.starts_with('~'))
        .map(|(k, _)| k.clone())
        .collect();
    let entries: Vec<(String, String)> = entries
        .into_iter()
        .filter(|(k, _)| !kept.contains(k))
        .collect();
    t.updated(
        build,
        |k| replaced(k) && !kept.iter().any(|x| x == k),
        entries,
    )
    .write(&path)
    .unwrap();
}

/// The check of `golden_summary!`: this crate's summary of the slide at `path` against the one
/// recorded for `test` in the table of `format`.
pub(crate) fn check(format: &str, test: &str, path: &Path) {
    let prefix = format!("{}/{}/", test_name(test), slide_id(path));
    compare(format, &prefix, now(path, false));
}

/// Many slides of one test (a file cut at every length), kept as one digest a fact over all of
/// them: `golden_summary_many!`, then [`Many::add`] for each slide and [`Many::finish`].
pub(crate) struct Many {
    format: &'static str,
    prefix: String,
    now: BTreeMap<String, String>,
}

impl Many {
    /// The slides of `test` under `label` (what tells its calls apart).
    pub(crate) fn new(format: &'static str, test: &str, label: &str) -> Many {
        Many {
            format,
            prefix: format!("{}/{label}/", test_name(test)),
            now: BTreeMap::new(),
        }
    }

    /// The slide at `path`, named `name` among the others (a light summary: open, metadata,
    /// associated images and a few reads).
    pub(crate) fn add(&mut self, name: &str, path: &Path) {
        fn fold(into: &mut BTreeMap<String, String>, name: &str, s: BTreeMap<String, String>) {
            for (k, v) in s {
                let text = into.entry(k).or_default();
                text.push_str(name);
                text.push(' ');
                text.push_str(&v);
                text.push('\n');
            }
        }
        fold(&mut self.now, name, now(path, true));
    }

    /// Checks the digests of every fact.
    pub(crate) fn finish(self) {
        let digest = |m: BTreeMap<String, String>| -> BTreeMap<String, String> {
            m.into_iter()
                .map(|(k, text)| {
                    (
                        k,
                        format!("{} {}", text.lines().count(), hash(text.as_bytes())),
                    )
                })
                .collect()
        };
        compare(self.format, &self.prefix, digest(self.now));
    }
}

/// `now` against the facts recorded under `prefix` in the table of `format`.
fn compare(format: &str, prefix: &str, now: BTreeMap<String, String>) {
    if lamelle_testkit::golden::updating() {
        update(
            &this_build(),
            format,
            now.into_iter().map(|(k, v)| (format!("{prefix}{k}"), v)),
            |k| {
                k.strip_prefix(prefix)
                    .is_some_and(|fact| !fact.starts_with(super::stored::PREFIX))
            },
        );
        return;
    }
    let Some(t) = table(&this_build(), format) else {
        return;
    };
    let mut want = Table::default();
    let mut skipped = BTreeMap::new();
    for (k, v) in t.entries.range(prefix.to_string()..) {
        let Some(fact) = k.strip_prefix(prefix) else {
            break;
        };
        // the recorded answers to the test's own calls: `calls/`
        if fact.starts_with(super::stored::PREFIX) {
            continue;
        }
        if v.starts_with('~') {
            skipped.insert(fact.to_string(), ());
        } else {
            want.entries.insert(fact.to_string(), v.clone());
        }
    }
    assert!(
        !want.entries.is_empty() || !skipped.is_empty(),
        "{format}: {prefix} was not recorded (a new case, or the slide's bytes changed)"
    );
    let got: BTreeMap<String, String> = now
        .into_iter()
        .filter(|(k, _)| !skipped.contains_key(k))
        .collect();
    want.assert_matches(&got, &format!("{format} {prefix}"));
}

/// Every format with a unit table has one in each recorded back-end set, whether or not this
/// build replays it.
#[test]
fn every_format_has_its_tables_in_every_set() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../lamelle-testkit/golden/units");
    let names = |set: &str| -> std::collections::BTreeSet<String> {
        std::fs::read_dir(dir.join(set))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.ends_with(".json"))
            .collect()
    };
    let all = names(RECORDED_SETS[0]);
    assert!(all.len() >= 15, "{all:?}");
    for set in RECORDED_SETS {
        assert_eq!(
            names(set),
            all,
            "units/{set}: the formats differ from {}",
            RECORDED_SETS[0]
        );
        for n in &all {
            let t = Table::read(&dir.join(set).join(n)).unwrap();
            assert!(!t.entries.is_empty(), "units/{set}/{n}");
        }
    }
}
