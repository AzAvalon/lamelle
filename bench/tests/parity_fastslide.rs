//! Pixel parity of iSyntax with fastslide 0.8.3 or later, whose iSyntax decoding was made to
//! match the Philips SDK (NKI-AI/fastslide#82). OpenSlide does not read iSyntax, and the SDK is
//! not free to run, so fastslide is what lamelle's iSyntax pixels are checked against
//! (`specs/isyntax.md`, Compatibility).
//!
//! lamelle's levels are the SDK's valid ranges: its level pixel 0 is pixel `start(s)` (0, 1, 2,
//! 2, ...) of fastslide's level. Inside the valid-data envelopes (each level's data regions),
//! regions are byte-identical on every level. Outside them only the background differs.
//!
//! Needs the bench feature `fastslide` (`make parity-fastslide`) and the slides of `slides.toml`
//! (`LAMELLE_TEST_DATA`); a slide that is absent is skipped (and reported).
#![cfg(feature = "fastslide")]

use lamelle_bench::{Library, Region, open, slides};

/// fastslide's iSyntax pixels match the SDK from 0.8.3 on (NKI-AI/fastslide#82).
fn require_fastslide_0_8_3() {
    let v = lamelle_bench::backend::fastslide::version();
    let parts: Vec<u32> = v.split('.').filter_map(|p| p.parse().ok()).collect();
    assert!(
        parts >= vec![0, 8, 3],
        "iSyntax parity is defined against fastslide 0.8.3 or later, found {v:?} (FASTSLIDE_PREFIX)"
    );
}

/// The first pixel of level `s` in the SDK's valid range: `start = ceil(start / 2) + 1` per level.
fn start(level: usize) -> i64 {
    (0..level).fold(0, |s, _| (s + 1) / 2 + 1)
}

/// Regions of 256 x 256 (smaller in small envelopes) at three points of each data region.
fn regions(slide: &lamelle::Slide, level: usize) -> Vec<(i64, i64, u32, u32)> {
    let mut out = Vec::new();
    for d in slide.data_regions(level).unwrap() {
        let w = d.width.min(256);
        let h = d.height.min(256);
        for (fx, fy) in [(0.5, 0.5), (0.25, 0.75), (0.8, 0.2)] {
            let x = d.x + ((d.width - w) as f64 * fx) as i64;
            let y = d.y + ((d.height - h) as f64 * fy) as i64;
            out.push((x, y, w as u32, h as u32));
        }
    }
    out
}

fn check(format: &str) {
    require_fastslide_0_8_3();
    let Some(slide) = slides().into_iter().find(|s| s.format == format) else {
        panic!("{format}: not in slides.toml")
    };
    let Some(path) = slide.local() else {
        eprintln!("skip {format}: {} not found", slide.path);
        return;
    };
    let ours = open(Library::Lamelle, &slide).expect("lamelle opens");
    let theirs = open(Library::FastSlide, &slide).expect("fastslide opens");
    let lamelle = lamelle::Slide::open(&path).unwrap();
    let (lw, lo) = (ours.levels(), theirs.levels());
    assert_eq!(lw.len(), lo.len(), "{format}: level count");
    let mut failures = Vec::new();
    let mut compared = 0;
    for (level, l) in lw.iter().enumerate() {
        let s = start(level);
        // fastslide's level is the grid's, the valid range inside it
        assert!(
            lo[level].width >= l.width + s as u64 && lo[level].height >= l.height + s as u64,
            "{format}: level {level} {lw:?} inside {lo:?}"
        );
        for (x, y, w, h) in regions(&lamelle, level) {
            let at = |x: i64, y: i64| Region {
                level: level as u32,
                x0: (x as f64 * l.downsample) as i64,
                y0: (y as f64 * l.downsample) as i64,
                x,
                y,
                w,
                h,
                dz: None,
            };
            let a = ours.read_rgb(&at(x, y));
            let b = theirs.read_rgb(&at(x + s, y + s));
            compared += 1;
            if a != b {
                let max = a.iter().zip(&b).map(|(p, q)| p.abs_diff(*q)).max();
                failures.push(format!("level {level} {w}x{h} at ({x}, {y}): max {max:?}"));
            }
        }
    }
    assert!(compared > 0, "{format}: no data region");
    assert!(
        failures.is_empty(),
        "{format}: {} of {compared} regions differ from fastslide:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn philips_isyntax_v1() {
    check("isyntax");
}

#[test]
fn philips_isyntax_v2() {
    check("isyntax-v2");
}
