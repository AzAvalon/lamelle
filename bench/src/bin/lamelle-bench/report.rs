//! `report`: the records of a results directory reduced to medians over the repetitions
//! (`summary.json`), Markdown tables (`README.md`) and SVG charts (`charts/`).

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use serde_json::{Map, Value, json};

use crate::{
    args::{Args, fail},
    markdown::markdown,
    svg,
};

/// What identifies a measurement across repetitions.
pub const KEY: [&str; 7] = [
    "lib", "slide", "scenario", "storage", "variant", "threads", "pass",
];

/// Metrics reduced to their median.
const METRICS: [&str; 27] = [
    "tiles_per_s",
    "lat_p50_ms",
    "lat_p95_ms",
    "lat_p99_ms",
    "lat_max_ms",
    "view_p50_ms",
    "view_p95_ms",
    "view_p99_ms",
    "cpu_ms_per_tile",
    "cores_busy",
    "open_ms",
    "ttft_ms",
    "rss_peak_mib",
    "anon_peak_mib",
    "anon_open_mib",
    "anon_steady_mib",
    "storage_read_mib",
    "page_cache_left",
    "tiles",
    "s3_requests",
    "s3_requests_per_tile",
    "s3_mib",
    "s3_unique_mib",
    "s3_refetched_mib",
    "s3_open_requests",
    "dc_hits",
    "dc_hit_mib",
];

fn read_jsonl(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

pub fn text(v: &Value, k: &str) -> String {
    match v.get(k) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(x) => x.to_string(),
    }
}

pub fn key_of(v: &Value) -> String {
    KEY.map(|k| text(v, k)).join("|")
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

/// Medians of the runs of `dir` (`results.jsonl`), and the pixel checks (`verify.jsonl`).
pub fn summarize(dir: &Path) -> Value {
    let runs: Vec<Value> = read_jsonl(&dir.join("results.jsonl"))
        .into_iter()
        .filter(|v| text(v, "kind") == "run")
        .collect();
    let mut groups: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for r in &runs {
        groups.entry(key_of(r)).or_default().push(r);
    }
    let mut rows = Vec::new();
    for g in groups.values() {
        let mut row = Map::new();
        for k in KEY {
            row.insert(k.into(), g[0].get(k).cloned().unwrap_or(Value::Null));
        }
        let measured: Vec<&&Value> = g
            .iter()
            .filter(|v| matches!(text(v, "status").as_str(), "ok" | "errors"))
            .collect();
        if measured.is_empty() {
            row.insert("status".into(), json!(text(g[0], "status")));
            row.insert("reason".into(), json!(text(g[0], "reason")));
            rows.push(Value::Object(row));
            continue;
        }
        row.insert("status".into(), json!("ok"));
        row.insert("reps".into(), json!(measured.len()));
        for k in ["lib_version", "first_read", "plan"] {
            row.insert(k.into(), json!(text(measured[0], k)));
        }
        for m in METRICS {
            let vals: Vec<f64> = measured.iter().filter_map(|v| v.get(m)?.as_f64()).collect();
            if !vals.is_empty() {
                let med = median(vals);
                row.insert(m.into(), json!((med * 1000.0).round() / 1000.0));
            }
        }
        let tps: Vec<f64> = measured
            .iter()
            .filter_map(|v| v.get("tiles_per_s")?.as_f64())
            .collect();
        if let (Some(lo), Some(hi)) = (
            tps.iter().copied().reduce(f64::min),
            tps.iter().copied().reduce(f64::max),
        ) {
            row.insert("tiles_per_s_range".into(), json!([lo, hi]));
        }
        let requests: Vec<f64> = measured
            .iter()
            .filter_map(|v| v.get("s3_requests")?.as_f64())
            .collect();
        if let (Some(lo), Some(hi)) = (
            requests.iter().copied().reduce(f64::min),
            requests.iter().copied().reduce(f64::max),
        ) {
            row.insert("s3_requests_range".into(), json!([lo, hi]));
        }
        let errors: u64 = measured
            .iter()
            .filter_map(|v| v.get("errors")?.as_u64())
            .max()
            .unwrap_or(0);
        row.insert("errors".into(), json!(errors));
        if let Some(e) = measured
            .iter()
            .find_map(|v| v.get("first_error").and_then(Value::as_str))
        {
            row.insert("first_error".into(), json!(e));
        }
        let plans: BTreeSet<String> = measured.iter().map(|v| text(v, "plan")).collect();
        row.insert("plan_stable".into(), json!(plans.len() == 1));
        row.insert(
            "truncated".into(),
            json!(
                measured
                    .iter()
                    .any(|v| v.get("truncated") == Some(&json!(true)))
            ),
        );
        rows.push(Value::Object(row));
    }
    let mut metas = Map::new();
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(storage) = name
            .strip_prefix("meta-")
            .and_then(|n| n.strip_suffix(".json"))
            && let Ok(v) = serde_json::from_str::<Value>(
                &std::fs::read_to_string(e.path()).unwrap_or_default(),
            )
        {
            metas.insert(storage.into(), v);
        }
    }
    let mut summary =
        json!({ "meta": metas, "rows": rows, "verify": read_jsonl(&dir.join("verify.jsonl")) });
    if let Some(total) = s3_requests_total(&runs) {
        summary["s3_requests_total"] = total;
    }
    summary
}

/// The S3 requests of every run of the bucket (each repetition, side and pass), by lamelle's
/// store: `reads` (the timed reads) and `opens` (the first open of each pass). A lower bound of
/// what the run cost in requests (the pixel checks and the later opens of a pass are not
/// counted); None without a run of the bucket.
fn s3_requests_total(runs: &[Value]) -> Option<Value> {
    let bucket: Vec<&Value> = runs
        .iter()
        .filter(|r| text(r, "storage") == "bucket")
        .collect();
    let sum = |k: &str| -> u64 { bucket.iter().filter_map(|r| r.get(k)?.as_u64()).sum() };
    (!bucket.is_empty())
        .then(|| json!({ "reads": sum("s3_requests"), "opens": sum("s3_open_requests") }))
}

/// Writes `summary.json`, `README.md` and `charts/` of `dir`.
pub fn write(dir: &Path) {
    let summary = summarize(dir);
    let p = dir.join("summary.json");
    std::fs::write(&p, serde_json::to_string_pretty(&summary).unwrap())
        .unwrap_or_else(|e| fail(&format!("{}: {e}", p.display())));
    let p = dir.join("README.md");
    std::fs::write(&p, markdown(&summary))
        .unwrap_or_else(|e| fail(&format!("{}: {e}", p.display())));
    svg::write(&[summary], &dir.join("charts"));
}

/// `report DIR...`: each directory's report; `--charts OUT`: the charts of the directories
/// merged (one per shard of slides), their own files left as they are.
pub fn cmd_report(a: &Args) {
    if a.positional.is_empty() {
        fail("report DIR [DIR ...] [--charts OUT]");
    }
    if let Some(out) = a.get("charts") {
        let summaries: Vec<Value> = a
            .positional
            .iter()
            .map(|d| summarize(Path::new(d)))
            .collect();
        let n = svg::write(&summaries, Path::new(out));
        println!("{out}/index.md, {n} charts");
        return;
    }
    for dir in &a.positional {
        write(Path::new(dir));
        println!("{dir}/summary.json, {dir}/README.md, {dir}/charts/index.md");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s3_requests_total_sums_the_bucket_runs_only() {
        let runs = [
            json!({"storage": "bucket", "s3_requests": 300, "s3_open_requests": 4}),
            json!({"storage": "bucket", "s3_requests": 200, "s3_open_requests": 3}),
            json!({"storage": "bucket", "status": "error"}),
            json!({"storage": "fs", "s3_requests": 999}),
        ];
        assert_eq!(
            s3_requests_total(&runs),
            Some(json!({"reads": 500, "opens": 7}))
        );
        assert_eq!(s3_requests_total(&runs[3..]), None);
    }
}
