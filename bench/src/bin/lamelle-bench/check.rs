//! `check`: a summary against a baseline summary, failing on regressions past thresholds (CI).

use std::{collections::BTreeMap, path::Path};

use serde_json::Value;

use crate::{
    args::{Args, fail},
    markdown::num,
    report::{key_of, text},
};

/// `check`: 0 when no measurement of the current summary regressed against the baseline.
///
/// A measurement regresses when its throughput drops by more than `--threshold` (default 15 %),
/// its CPU per tile rises by more than that, its p95 latency rises by more than
/// `--latency-threshold` (default 25 %, and 1 ms), its p99 latency by more than
/// `--p99-threshold` (default 25 %, and 2 ms), its object-store GETs per tile by more than
/// `--requests-threshold` (default 5 %, and 8 GETs, with no overlap between the repetitions' GET
/// counts when both summaries have their range), its peak RSS by more than
/// `--memory-threshold` (default 20 %, and 16 MiB), when it fails reads it did not, or when its
/// pixel checks find more differing tiles. Each figure is the median of the repetitions
/// (`report`), so a regression is one most repetitions share. Only the libraries of `--libs`
/// (default lamelle) are checked: the others are references. S3 measurements whose summary lacks
/// request counts on either side (summaries written before they were recorded) are counted and
/// their GETs are not checked.
pub fn cmd_check(a: &Args) -> i32 {
    let load = |k: &str| -> Value {
        let p = a.get(k).unwrap_or_else(|| fail(&format!("--{k} FILE")));
        let p = if Path::new(p).is_dir() {
            Path::new(p).join("summary.json")
        } else {
            p.into()
        };
        serde_json::from_str(
            &std::fs::read_to_string(&p).unwrap_or_else(|e| fail(&format!("{}: {e}", p.display()))),
        )
        .unwrap_or_else(|e| fail(&format!("{}: {e}", p.display())))
    };
    let (base, cur) = (load("baseline"), load("current"));
    let limits = Limits {
        throughput: a.num("threshold", 0.15),
        latency: a.num("latency-threshold", 0.25),
        p99: a.num("p99-threshold", 0.25),
        requests: a.num("requests-threshold", 0.05),
        memory: a.num("memory-threshold", 0.20),
    };
    for (k, v) in [
        ("threshold", limits.throughput),
        ("latency-threshold", limits.latency),
        ("p99-threshold", limits.p99),
        ("requests-threshold", limits.requests),
        ("memory-threshold", limits.memory),
    ] {
        if !(v.is_finite() && v >= 0.0) {
            fail(&format!("--{k}: not a fraction >= 0: {v}"));
        }
    }
    let mut libs = a.list("libs");
    if libs.is_empty() {
        libs = vec!["lamelle".into()];
    }
    let index = |s: &Value| -> BTreeMap<String, Value> {
        s["rows"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|r| libs.contains(&text(r, "lib")))
            .map(|r| (key_of(r), r.clone()))
            .collect()
    };
    let (b, c) = (index(&base), index(&cur));
    let mut regressions = Vec::new();
    let mut improvements = 0;
    let mut missing = 0;
    let mut unchecked_requests = 0;
    for (k, br) in &b {
        let Some(cr) = c.get(k) else {
            missing += 1;
            continue;
        };
        let o = compare(k, br, cr, &limits);
        regressions.extend(o.regressions);
        improvements += o.improvements;
        unchecked_requests += usize::from(o.requests_unchecked);
    }
    let vkey = |v: &Value| {
        ["slide", "scenario", "lib", "ref"]
            .map(|k| text(v, k))
            .join("|")
    };
    let differing = |v: &Value| {
        ["different", "geometry_differs", "errors"]
            .iter()
            .filter_map(|k| v.get(*k)?.as_u64())
            .sum::<u64>()
    };
    let bv: BTreeMap<String, u64> = base["verify"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| libs.contains(&text(v, "lib")))
        .map(|v| (vkey(v), differing(v)))
        .collect();
    for v in cur["verify"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| libs.contains(&text(v, "lib")))
    {
        if let Some(&was) = bv.get(&vkey(v))
            && differing(v) > was
        {
            regressions.push(format!(
                "{}: {} tiles differ from {} (baseline {was})",
                vkey(v),
                differing(v),
                text(v, "ref")
            ));
        }
    }
    println!(
        "{} measurements compared ({} missing from the current run), {} improved past the thresholds, {} regressions",
        b.len() - missing,
        missing,
        improvements,
        regressions.len()
    );
    if unchecked_requests > 0 {
        println!(
            "{unchecked_requests} S3 measurements without request counts on one side: their GETs per tile are not checked"
        );
    }
    for r in &regressions {
        println!("REGRESSION {r}");
    }
    i32::from(!regressions.is_empty())
}

/// Relative thresholds of `check`, as fractions.
struct Limits {
    throughput: f64,
    latency: f64,
    p99: f64,
    requests: f64,
    memory: f64,
}

/// What one measurement's comparison found.
#[derive(Default)]
struct Outcome {
    regressions: Vec<String>,
    improvements: usize,
    /// An S3 measurement whose GETs could not be compared (no request counts on one side).
    requests_unchecked: bool,
}

/// A finite, non-negative metric of a summary row.
fn metric(r: &Value, m: &str) -> Option<f64> {
    r.get(m)
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0)
}

/// Fewest added GETs that count as a regression: a few GETs more or less are the order in
/// which concurrent reads met in the queue, not a change.
const GET_FLOOR: f64 = 8.0;

/// Object-store GETs of an S3 row.
struct Gets {
    /// GETs per tile: requests over tiles, which keeps the precision `s3_requests_per_tile`
    /// rounds away (3 decimals) when GETs are rare.
    per_tile: f64,
    /// Median GETs and tiles of the repetitions, when the summary has them.
    count: Option<(f64, f64)>,
    /// GETs per tile of the repetition with the fewest and of the one with the most.
    range: Option<(f64, f64)>,
}

fn gets(r: &Value) -> Option<Gets> {
    if text(r, "storage") != "bucket" {
        return None;
    }
    let count = match (metric(r, "s3_requests"), metric(r, "tiles")) {
        (Some(req), Some(tiles)) if tiles > 0.0 => Some((req, tiles)),
        _ => None,
    };
    let per_tile = match count {
        Some((req, tiles)) => req / tiles,
        None => metric(r, "s3_requests_per_tile")?,
    };
    let range = r
        .get("s3_requests_range")
        .and_then(Value::as_array)
        .filter(|a| a.len() == 2)
        .and_then(|a| Some((a[0].as_f64()?, a[1].as_f64()?)))
        .zip(count)
        .map(|((lo, hi), (_, tiles))| (lo / tiles, hi / tiles))
        .filter(|(lo, hi)| lo.is_finite() && hi.is_finite() && lo <= hi);
    Some(Gets {
        per_tile,
        count,
        range,
    })
}

/// The GETs of the current run against the baseline's: `Some(true)` regressed, `Some(false)`
/// improved, `None` neither.
fn gets_changed(b: &Gets, c: &Gets, t: f64) -> Option<bool> {
    let x = b.per_tile;
    let past = |worse: f64| {
        let added = match (b.count, c.count) {
            (Some(_), Some((_, tiles))) => worse * tiles > GET_FLOOR,
            // no counts: the floor at the summary's precision
            _ => worse > 0.002,
        };
        worse > x * t && added
    };
    // repetitions apart: the highest of the lower side under the lowest of the higher one
    let apart = |lower: Option<(f64, f64)>, higher: Option<(f64, f64)>| {
        lower.zip(higher).is_none_or(|(l, h)| l.1 < h.0)
    };
    if past(c.per_tile - x) && apart(b.range, c.range) {
        Some(true)
    } else if past(x - c.per_tile) && apart(c.range, b.range) {
        Some(false)
    } else {
        None
    }
}

/// One measurement of the current run against the same one of the baseline.
fn compare(k: &str, br: &Value, cr: &Value, l: &Limits) -> Outcome {
    let mut o = Outcome::default();
    if text(br, "status") != "ok" {
        return o;
    }
    if text(cr, "status") != "ok" {
        o.regressions.push(format!(
            "{k}: {} ({})",
            text(cr, "status"),
            text(cr, "reason")
        ));
        return o;
    }
    match (gets(br), gets(cr)) {
        (Some(bg), Some(cg)) => match gets_changed(&bg, &cg, l.requests) {
            Some(true) => o.regressions.push(format!(
                "{k}: GETs per tile {:.4} -> {:.4} ({})",
                bg.per_tile,
                cg.per_tile,
                if bg.per_tile > 0.0 {
                    format!("{:+.0} %", (cg.per_tile / bg.per_tile - 1.0) * 100.0)
                } else {
                    "from 0".into()
                }
            )),
            Some(false) => o.improvements += 1,
            None => {}
        },
        _ => o.requests_unchecked = text(br, "storage") == "bucket",
    }
    // (label, baseline, current, higher is better, relative threshold, absolute floor)
    let pair = |m: &str| Some((metric(br, m)?, metric(cr, m)?));
    let checks = [
        ("tiles_per_s", pair("tiles_per_s"), true, l.throughput, 0.0),
        (
            "cpu_ms_per_tile",
            pair("cpu_ms_per_tile"),
            false,
            l.throughput,
            0.0,
        ),
        ("lat_p95_ms", pair("lat_p95_ms"), false, l.latency, 1.0),
        ("lat_p99_ms", pair("lat_p99_ms"), false, l.p99, 2.0),
        ("rss_peak_mib", pair("rss_peak_mib"), false, l.memory, 16.0),
    ];
    for (m, values, higher, t, floor) in checks {
        let Some((x, y)) = values else {
            continue;
        };
        let worse = if higher { x - y } else { y - x };
        if worse > x * t && worse > floor {
            let change = if x > 0.0 {
                format!("{:+.0} %", (y / x - 1.0) * 100.0)
            } else {
                "from 0".into()
            };
            let (x, y) = (num(x), num(y));
            o.regressions
                .push(format!("{k}: {m} {x} -> {y} ({change})"));
        } else if -worse > x * t && -worse > floor {
            o.improvements += 1;
        }
    }
    if metric(cr, "errors").unwrap_or(0.0) > metric(br, "errors").unwrap_or(0.0) {
        o.regressions.push(format!(
            "{k}: {} failed reads (baseline {})",
            text(cr, "errors"),
            text(br, "errors")
        ));
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LIMITS: Limits = Limits {
        throughput: 0.15,
        latency: 0.25,
        p99: 0.25,
        requests: 0.05,
        memory: 0.20,
    };

    fn row(extra: Value) -> Value {
        let mut r = json!({
            "status": "ok", "storage": "bucket", "tiles_per_s": 1000.0, "cpu_ms_per_tile": 1.0,
            "lat_p95_ms": 10.0, "lat_p99_ms": 20.0, "rss_peak_mib": 500.0, "errors": 0,
            "s3_requests": 300.0, "tiles": 3000.0, "s3_requests_per_tile": 0.1,
        });
        for (k, v) in extra.as_object().unwrap() {
            r[k] = v.clone();
        }
        r
    }

    #[test]
    fn same_rows_pass() {
        let o = compare("k", &row(json!({})), &row(json!({})), &LIMITS);
        assert!(o.regressions.is_empty() && o.improvements == 0 && !o.requests_unchecked);
    }

    #[test]
    fn p99_regresses_past_threshold_and_floor() {
        let o = compare(
            "k",
            &row(json!({})),
            &row(json!({"lat_p99_ms": 26.0})),
            &LIMITS,
        );
        assert_eq!(o.regressions.len(), 1, "{:?}", o.regressions);
        assert!(o.regressions[0].contains("lat_p99_ms"));
        // +30 % but under the 2 ms floor
        let small = |v: f64| row(json!({"lat_p99_ms": v}));
        assert!(
            compare("k", &small(1.0), &small(1.3), &LIMITS)
                .regressions
                .is_empty()
        );
        // within 25 %
        assert!(
            compare("k", &row(json!({})), &small(24.0), &LIMITS)
                .regressions
                .is_empty()
        );
    }

    #[test]
    fn gets_per_tile_from_counts() {
        // 300 -> 330 GETs over 3000 tiles: +10 %
        let o = compare(
            "k",
            &row(json!({})),
            &row(json!({"s3_requests": 330.0})),
            &LIMITS,
        );
        assert_eq!(o.regressions.len(), 1, "{:?}", o.regressions);
        assert!(o.regressions[0].contains("GETs per tile 0.1000 -> 0.1100 (+10 %)"));
        // +3 %: within 5 %
        let o = compare(
            "k",
            &row(json!({})),
            &row(json!({"s3_requests": 309.0})),
            &LIMITS,
        );
        assert!(o.regressions.is_empty());
        // fewer GETs: an improvement
        let o = compare(
            "k",
            &row(json!({})),
            &row(json!({"s3_requests": 200.0})),
            &LIMITS,
        );
        assert_eq!(o.improvements, 1);
    }

    #[test]
    fn rare_gets_use_the_floor() {
        // 1 -> 3 GETs: +200 %, but 2 GETs more, under the floor
        let a = row(json!({"s3_requests": 1.0}));
        let b = row(json!({"s3_requests": 3.0}));
        assert!(compare("k", &a, &b, &LIMITS).regressions.is_empty());
        // 0 -> 30 GETs: from 0, past the floor
        let a = row(json!({"s3_requests": 0.0}));
        let b = row(json!({"s3_requests": 30.0}));
        let o = compare("k", &a, &b, &LIMITS);
        assert_eq!(o.regressions.len(), 1);
        assert!(o.regressions[0].contains("from 0"), "{:?}", o.regressions);
    }

    #[test]
    fn overlapping_repetitions_are_noise() {
        // median +40 %, but the repetitions overlap
        let a = row(json!({"s3_requests": 800.0, "s3_requests_range": [700.0, 1300.0]}));
        let b = row(json!({"s3_requests": 1120.0, "s3_requests_range": [1000.0, 1500.0]}));
        let o = compare("k", &a, &b, &LIMITS);
        assert!(
            o.regressions.is_empty() && o.improvements == 0,
            "{:?}",
            o.regressions
        );
        // apart: a regression
        let b = row(json!({"s3_requests": 1500.0, "s3_requests_range": [1400.0, 1600.0]}));
        assert_eq!(compare("k", &a, &b, &LIMITS).regressions.len(), 1);
        // a malformed range is ignored: the medians decide
        let b = row(json!({"s3_requests": 1500.0, "s3_requests_range": [1600.0, "x"]}));
        assert_eq!(compare("k", &a, &b, &LIMITS).regressions.len(), 1);
    }

    #[test]
    fn missing_counts_are_reported_not_checked() {
        let old = json!({"status": "ok", "storage": "bucket", "tiles_per_s": 1000.0});
        let o = compare("k", &old, &row(json!({})), &LIMITS);
        assert!(o.requests_unchecked && o.regressions.is_empty());
        // local files have no GETs: nothing to report
        let fs = row(json!({"storage": "fs"}));
        let fs_more = row(json!({"storage": "fs", "s3_requests": 900.0}));
        let o = compare("k", &fs, &fs_more, &LIMITS);
        assert!(!o.requests_unchecked && o.regressions.is_empty());
    }

    #[test]
    fn malformed_values_are_ignored() {
        let bad = row(
            json!({"lat_p99_ms": "fast", "tiles": 0.0, "s3_requests": -5.0,
                             "s3_requests_per_tile": null, "tiles_per_s": -1.0}),
        );
        let o = compare("k", &row(json!({})), &bad, &LIMITS);
        assert!(o.regressions.is_empty(), "{:?}", o.regressions);
        assert!(o.requests_unchecked);
    }
}
