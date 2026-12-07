//! The all-paths probe: every file under the real test data, and a few slides beside it, opened
//! and described in a few lines: the levels, a hash of the 512 x 512 window at the origin and at
//! the centre of each level (RGB), and each associated image. Recorded once, replayed by
//! `crates/lamelle/tests/all_paths.rs`.
//!
//! The text starts with `# build <jpeg> <j2k> <target cpu> <arch>` (the recording's build),
//! then, per path: `== <path>`, then `open: error` or the level and associated lines. Paths
//! under the data directory are written relative to it; the other slides as `extra/<n>`, their
//! line in a list kept beside the reference and never committed (their paths are local).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::golden::{Build, Read, Source, hash};

/// Side of the windows hashed.
pub const WINDOW: u32 = 512;

/// Most paths listed under a data directory.
pub const MAX_PATHS: usize = 10_000;

/// Every file below `data`, sorted, relative to it.
pub fn files(data: &Path) -> Vec<String> {
    fn walk(dir: &Path, rel: &str, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        let mut names: Vec<String> = rd
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        for n in names {
            let r = if rel.is_empty() {
                n.clone()
            } else {
                format!("{rel}/{n}")
            };
            let p = dir.join(&n);
            if p.is_dir() {
                walk(&p, &r, out);
            } else {
                out.push(r);
            }
            assert!(out.len() <= MAX_PATHS, "more than {MAX_PATHS} files");
        }
    }
    let mut out = Vec::new();
    walk(data, "", &mut out);
    out
}

/// The path of an entry: `extra/<n>` is line `n` (from 1) of `extra`, `None` when the list
/// has no such line; any other entry is relative to `data`.
pub fn resolve(data: &Path, extra: &[String], entry: &str) -> Option<PathBuf> {
    match entry.strip_prefix(EXTRA) {
        Some(n) => {
            let n: usize = n.parse().ok()?;
            extra.get(n.checked_sub(1)?).map(PathBuf::from)
        }
        None => Some(data.join(entry)),
    }
}

/// The prefix of the entries of slides outside the data directory.
pub const EXTRA: &str = "extra/";

/// The first line of a probe: the build it was recorded with.
pub fn header(build: &Build) -> String {
    format!(
        "# build {} {} {} {}\n",
        build.jpeg, build.j2k, build.target_cpu, build.arch
    )
}

/// The lines of one path: `opened` is the slide, or `None` when it did not open.
pub fn describe(entry: &str, opened: Option<&dyn Source>) -> String {
    let mut out = format!("== {entry}\n");
    let Some(s) = opened else {
        out.push_str("open: error\n");
        return out;
    };
    let _ = writeln!(out, "format {}", s.format());
    for (i, l) in s.levels().iter().enumerate() {
        let window = |x: u64, y: u64| {
            let r = Read {
                level: i,
                x: i64::try_from(x).unwrap_or(i64::MAX),
                y: i64::try_from(y).unwrap_or(i64::MAX),
                w: WINDOW,
                h: WINDOW,
            };
            s.read(&r, false)
                .map_or_else(|_| "error".into(), |px| hash(&px))
        };
        let half = u64::from(WINDOW / 2);
        let centre = window(
            (l.width / 2).saturating_sub(half),
            (l.height / 2).saturating_sub(half),
        );
        let _ = writeln!(
            out,
            "level {i} {}x{} ds {:.4} tile {}x{} centre {centre} origin {}",
            l.width,
            l.height,
            l.downsample,
            l.tile_width,
            l.tile_height,
            window(0, 0)
        );
    }
    for a in s.associated() {
        let v = s.read_associated(&a).map_or_else(
            |_| "error".to_string(),
            |p| format!("{}x{} {}", p.width, p.height, hash(&p.data)),
        );
        let _ = writeln!(out, "assoc {a} {v}");
    }
    out
}

/// The entries of a recorded probe, with their text: `(entry, text)` in file order.
pub fn parse(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        if let Some(e) = line.strip_prefix("== ") {
            out.push((e.to_string(), format!("{line}\n")));
        } else if let Some(last) = out.last_mut() {
            last.1.push_str(line);
            last.1.push('\n');
        }
    }
    out
}
