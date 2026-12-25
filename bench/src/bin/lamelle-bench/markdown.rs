//! The Markdown tables of a summary (`README.md` of a results directory).

use std::{collections::BTreeMap, fmt::Write as _};

use serde_json::{Value, json};

use crate::report::{KEY, key_of, text};

/// A number for a table: 3 significant digits at most, no more than 2 decimals.
pub fn num(v: f64) -> String {
    match v.abs() {
        a if a >= 100.0 => format!("{v:.0}"),
        a if a >= 10.0 => format!("{v:.1}"),
        _ => format!("{v:.2}"),
    }
}

fn table(out: &mut String, headers: &[String], rows: &[Vec<String>]) {
    // text columns left, numbers right
    let text_columns = [
        "slide",
        "lib",
        "scan",
        "scenario",
        "reference",
        "variant",
        "pass",
        "worst tile",
    ];
    let _ = writeln!(out, "| {} |", headers.join(" | "));
    let _ = writeln!(
        out,
        "|{}",
        headers
            .iter()
            .map(|h| if text_columns.contains(&h.as_str()) {
                "---|"
            } else {
                "---:|"
            })
            .collect::<String>()
    );
    for r in rows {
        let _ = writeln!(out, "| {} |", r.join(" | "));
    }
    out.push('\n');
}

/// Rows of the summary, indexed by key.
pub struct Rows<'a>(BTreeMap<String, &'a Value>);

impl<'a> Rows<'a> {
    pub fn new(rows: &'a [Value]) -> Rows<'a> {
        Rows(rows.iter().map(|r| (key_of(r), r)).collect())
    }

    pub fn get(&self, key: [&str; 7]) -> Option<&'a Value> {
        self.0.get(&key.join("|")).copied()
    }

    /// A metric, or why there is none (`n/a`, `err`, `–`).
    fn cell(&self, key: [&str; 7], metric: &str) -> String {
        match self.get(key) {
            None => "–".into(),
            Some(r) => match text(r, "status").as_str() {
                "n/a" => "n/a".into(),
                "not_comparable" => "n/c".into(),
                "ok" => r
                    .get(metric)
                    .and_then(Value::as_f64)
                    .map_or("–".into(), num),
                _ => "err".into(),
            },
        }
    }

    pub fn value(&self, key: [&str; 7], metric: &str) -> Option<f64> {
        self.get(key)
            .filter(|r| text(r, "status") == "ok")?
            .get(metric)?
            .as_f64()
    }
}

/// Markdown tables of a summary.
pub fn markdown(summary: &Value) -> String {
    let rows_v = summary["rows"].as_array().cloned().unwrap_or_default();
    let rows = Rows::new(&rows_v);
    let uniq = |k: &str, filter: &dyn Fn(&Value) -> bool| -> Vec<String> {
        let mut seen = Vec::new();
        for r in rows_v.iter().filter(|r| filter(r)) {
            let v = text(r, k);
            if !seen.contains(&v) {
                seen.push(v);
            }
        }
        seen
    };
    let all = |_: &Value| true;
    let libs: Vec<String> = ["lamelle", "openslide"]
        .into_iter()
        .map(String::from)
        .filter(|l| uniq("lib", &all).contains(l))
        .collect();
    let fs = |r: &Value| text(r, "storage") == "fs";
    let slides = uniq("slide", &|r| fs(r) && !text(r, "slide").contains('+'));
    let mut threads: Vec<usize> = uniq("threads", &all)
        .iter()
        .filter_map(|t| t.parse().ok())
        .collect();
    threads.sort_unstable();
    let meta = &summary["meta"];
    let m = meta
        .get("fs")
        .or_else(|| meta.get("bucket"))
        .cloned()
        .unwrap_or(Value::Null);

    let mut out = String::new();
    let _ = writeln!(
        out,
        "# lamelle-bench: {} ({})\n",
        text(&m, "host"),
        text(&m, "date")
    );
    let versions: Vec<String> = libs
        .iter()
        .map(|l| {
            let v = rows_v
                .iter()
                .find(|r| &text(r, "lib") == l && !text(r, "lib_version").is_empty())
                .map(|r| text(r, "lib_version"))
                .unwrap_or_default();
            format!("{l} {v}")
        })
        .collect();
    let _ = writeln!(
        out,
        "- CPU: {}, Linux {}; build `{}`\n- libraries: {} ({})\n- profile `{}`, {} repetitions (medians), CPU pinning `{}`, tile cache 1 GiB per process for every library, jemalloc `{}`\n- tiles/s: higher is better; latencies, CPU per tile and memory: lower is better. `n/a`: the library does not read the format (or storage); `n/c`: not comparable, the library reads another image than lamelle (another level, or pixels too far from lamelle's), not timed and left out of every ratio; `err`: the run failed.\n",
        text(&m, "cpu"),
        text(&m, "kernel"),
        text(&m, "git"),
        versions.join(", "),
        text(&m, "libs_note"),
        text(&m, "profile"),
        text(&m, "reps"),
        text(&m, "pin"),
        text(&m, "malloc_conf"),
    );

    let bucket = meta.get("bucket").unwrap_or(&Value::Null);
    let opts: Vec<String> = bucket["scenario_opts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|o| o.as_str().and_then(|o| o.split_once('=')))
        .filter(|(scenario, _)| rows_v.iter().any(|r| text(r, "scenario") == *scenario))
        .map(|(scenario, args)| format!("{scenario} `{}`", args.replace(';', " ")))
        .collect();
    if !opts.is_empty() {
        let _ = writeln!(
            out,
            "- slide bucket: the setup of each scenario (bench/README.md): {}; the defaults otherwise\n",
            opts.join(", ")
        );
    }

    // scans: one wide table per scenario, thread count and pass
    let scans = uniq("scenario", &|r| {
        fs(r) && text(r, "scenario").starts_with("scan")
    });
    for sc in &scans {
        for t in &threads {
            for pass in ["warm", "cold"] {
                let t = t.to_string();
                if !slides.iter().any(|s| {
                    libs.iter().any(|l| {
                        rows.value([l, s, sc, "fs", "plain", &t, pass], "tiles_per_s")
                            .is_some()
                    })
                }) {
                    continue;
                }
                let _ = writeln!(
                    out,
                    "## Local files: {sc}, {t} thread(s), {pass} page cache\n"
                );
                let mut headers = vec!["slide".to_string()];
                for l in &libs {
                    headers.extend([
                        format!("{l} tiles/s"),
                        "p95 ms".into(),
                        "CPU ms/tile".into(),
                        "peak RSS MiB".into(),
                    ]);
                }
                let mut body = Vec::new();
                for s in &slides {
                    let best = libs
                        .iter()
                        .filter_map(|l| {
                            rows.value([l, s, sc, "fs", "plain", &t, pass], "tiles_per_s")
                        })
                        .reduce(f64::max);
                    let mut row = vec![s.clone()];
                    for l in &libs {
                        let k = [l.as_str(), s, sc, "fs", "plain", &t, pass];
                        let mut tps = rows.cell(k, "tiles_per_s");
                        if rows.value(k, "tiles_per_s") == best && best.is_some() && libs.len() > 1
                        {
                            tps = format!("**{tps}**");
                        }
                        row.extend([
                            tps,
                            rows.cell(k, "lat_p95_ms"),
                            rows.cell(k, "cpu_ms_per_tile"),
                            rows.cell(k, "rss_peak_mib"),
                        ]);
                    }
                    body.push(row);
                }
                table(&mut out, &headers, &body);
            }
        }
    }

    // thread scaling of the scans, warm
    if threads.len() > 1 {
        let (lo, hi) = (
            threads[0].to_string(),
            threads[threads.len() - 1].to_string(),
        );
        let _ = writeln!(
            out,
            "## Thread scaling: tiles/s at {hi} threads ÷ {lo} thread(s), warm page cache\n"
        );
        let mut headers = vec!["slide".to_string(), "scan".into()];
        headers.extend(libs.iter().cloned());
        let mut body = Vec::new();
        for s in &slides {
            for sc in &scans {
                let mut row = vec![s.clone(), sc.clone()];
                for l in &libs {
                    let a = rows.value([l, s, sc, "fs", "plain", &hi, "warm"], "tiles_per_s");
                    let b = rows.value([l, s, sc, "fs", "plain", &lo, "warm"], "tiles_per_s");
                    row.push(match (a, b) {
                        (Some(a), Some(b)) if b > 0.0 => format!("×{:.1}", a / b),
                        _ => "–".into(),
                    });
                }
                body.push(row);
            }
        }
        table(&mut out, &headers, &body);
    }

    // viewer, random, several slides: one row per slide and library
    for sc in uniq("scenario", &|r| {
        fs(r) && !text(r, "scenario").starts_with("scan")
    }) {
        for pass in ["warm", "cold"] {
            let mut body = Vec::new();
            let t_of = |s: &str, l: &str| -> Option<String> {
                threads
                    .iter()
                    .rev()
                    .map(|t| t.to_string())
                    .find(|t| rows.get([l, s, &sc, "fs", "plain", t, pass]).is_some())
            };
            let sl = uniq("slide", &|r| fs(r) && text(r, "scenario") == sc);
            let mut tt = String::new();
            for s in &sl {
                for l in &libs {
                    let Some(t) = t_of(s, l) else { continue };
                    tt = t.clone();
                    let k = [l.as_str(), s, &sc, "fs", "plain", &t, pass];
                    let mut row = vec![s.clone(), l.clone()];
                    for metric in [
                        "tiles_per_s",
                        "lat_p50_ms",
                        "lat_p95_ms",
                        "lat_p99_ms",
                        "view_p95_ms",
                        "cpu_ms_per_tile",
                        "rss_peak_mib",
                        "anon_steady_mib",
                    ] {
                        if metric != "view_p95_ms" || sc.starts_with("viewer") {
                            row.push(rows.cell(k, metric));
                        }
                    }
                    body.push(row);
                }
            }
            if body.is_empty() {
                continue;
            }
            let _ = writeln!(
                out,
                "## Local files: {sc}, {tt} threads, {pass} page cache\n"
            );
            let headers: Vec<String> = [
                "slide",
                "lib",
                "tiles/s",
                "p50 ms",
                "p95 ms",
                "p99 ms",
                "view p95 ms",
                "CPU ms/tile",
                "peak RSS MiB",
                "anon steady MiB",
            ]
            .into_iter()
            .filter(|h| *h != "view p95 ms" || sc.starts_with("viewer"))
            .map(String::from)
            .collect();
            table(&mut out, &headers, &body);
        }
    }

    // open, first tile, memory per open slide: the first fine scan, one thread, cold
    if let Some(sc) = scans.iter().find(|s| s.contains("@0.")).or(scans.first()) {
        let t = threads.first().map_or("1".into(), |t| t.to_string());
        let _ = writeln!(
            out,
            "## Opening and memory ({sc}, {t} thread(s), cold page cache)\n"
        );
        let headers: Vec<String> = [
            "slide",
            "lib",
            "open ms",
            "first tile ms",
            "anon after open MiB",
            "anon steady MiB",
            "peak anon MiB",
            "peak RSS MiB",
        ]
        .map(String::from)
        .to_vec();
        let mut body = Vec::new();
        for s in &slides {
            for l in &libs {
                let k = [l.as_str(), s, sc, "fs", "plain", &t, "cold"];
                if rows.get(k).is_none() {
                    continue;
                }
                let mut row = vec![s.clone(), l.clone()];
                for metric in [
                    "open_ms",
                    "ttft_ms",
                    "anon_open_mib",
                    "anon_steady_mib",
                    "anon_peak_mib",
                    "rss_peak_mib",
                ] {
                    row.push(rows.cell(k, metric));
                }
                body.push(row);
            }
        }
        table(&mut out, &headers, &body);
    }

    // object storage
    let s3_rows: Vec<&Value> = rows_v
        .iter()
        .filter(|r| text(r, "storage") == "bucket")
        .collect();
    if !s3_rows.is_empty() {
        let _ = writeln!(out, "## Object storage (lamelle), against local files\n");
        let _ = writeln!(
            out,
            "`plain`: no disk cache; `dc`: lamelle's disk cache (empty at the start of the process: the cold pass fills it, the warm pass reads it). Fetch columns: GET requests per tile, MiB fetched, MiB fetched more than once. Local-file columns: lamelle on the same scenario.\n"
        );
        if let Some(t) = summary.get("s3_requests_total") {
            let n = |k: &str| t.get(k).and_then(Value::as_u64).unwrap_or(0);
            let _ = writeln!(
                out,
                "S3 requests of this pass, every repetition: **{}** ({} for the reads, {} for the opens), by lamelle's store; pixel checks and repeated opens not counted.\n",
                n("reads") + n("opens"),
                n("reads"),
                n("opens")
            );
        }
        let headers: Vec<String> = [
            "slide",
            "scenario",
            "variant",
            "pass",
            "threads",
            "tiles/s",
            "p95 ms",
            "GET/tile",
            "MiB fetched",
            "MiB re-fetched",
            "disk cache hits",
            "fs tiles/s",
            "fs p95 ms",
        ]
        .map(String::from)
        .to_vec();
        let mut body = Vec::new();
        for r in s3_rows {
            let k = KEY.map(|k| text(r, k));
            let kk: [&str; 7] = std::array::from_fn(|i| k[i].as_str());
            let fsk = [kk[0], kk[1], kk[2], "fs", "plain", kk[5], kk[6]];
            let mut row: Vec<String> = [kk[1], kk[2], kk[4], kk[6], kk[5]]
                .map(String::from)
                .to_vec();
            for metric in [
                "tiles_per_s",
                "lat_p95_ms",
                "s3_requests_per_tile",
                "s3_mib",
                "s3_refetched_mib",
                "dc_hits",
            ] {
                row.push(rows.cell(kk, metric));
            }
            row.push(rows.cell(fsk, "tiles_per_s"));
            row.push(rows.cell(fsk, "lat_p95_ms"));
            body.push(row);
        }
        table(&mut out, &headers, &body);
    }

    // correctness
    let verify = summary["verify"].as_array().cloned().unwrap_or_default();
    if !verify.is_empty() {
        let _ = writeln!(out, "## Pixel checks\n");
        let _ = writeln!(
            out,
            "A sample of each scenario's reads, read as RGB by the library and by the reference: identical, close (mean difference per byte ≤ 8: tiles the reference resamples at sub-pixel positions), different, or read from different regions (the libraries disagree on the level geometry).\n"
        );
        let headers: Vec<String> = [
            "slide",
            "scenario",
            "lib",
            "reference",
            "checked",
            "identical",
            "close",
            "different",
            "other geometry",
            "errors",
            "max mean diff",
            "worst tile",
        ]
        .map(String::from)
        .to_vec();
        let body: Vec<Vec<String>> = verify
            .iter()
            .map(|v| {
                let mut row: Vec<String> = ["slide", "scenario", "lib", "ref"]
                    .map(|k| text(v, k))
                    .to_vec();
                if text(v, "status") == "ok" {
                    row.extend(
                        [
                            "checked",
                            "identical",
                            "close",
                            "different",
                            "geometry_differs",
                            "errors",
                            "max_mean_diff",
                            "worst",
                        ]
                        .map(|k| text(v, k)),
                    );
                } else {
                    let reason = text(v, "reason");
                    let reason = reason.lines().next().unwrap_or("").replace('|', "/");
                    row.push(format!("{}: {reason}", text(v, "status")));
                    row.extend(std::iter::repeat_n(String::new(), 7));
                }
                row
            })
            .collect();
        table(&mut out, &headers, &body);
    }
    let apart: Vec<&Value> = rows_v
        .iter()
        .filter(|r| text(r, "status") == "not_comparable")
        .collect();
    if !apart.is_empty() {
        let _ = writeln!(
            out,
            "## Not comparable\n\nThe library reads another image than lamelle: not timed, left out of every ratio.\n"
        );
        let headers: Vec<String> = ["lib", "slide", "scenario", "threads", "pass", "why"]
            .map(String::from)
            .to_vec();
        let body: Vec<Vec<String>> = apart
            .iter()
            .map(|r| {
                let mut row: Vec<String> = ["lib", "slide", "scenario", "threads", "pass"]
                    .map(|k| text(r, k))
                    .to_vec();
                let why = text(r, "reason");
                row.push(why.lines().next().unwrap_or("").replace('|', "/"));
                row
            })
            .collect();
        table(&mut out, &headers, &body);
    }
    let failed: Vec<&Value> = rows_v
        .iter()
        .filter(|r| {
            text(r, "status") == "error"
                || r.get("errors").and_then(Value::as_u64).unwrap_or(0) > 0
                || r.get("truncated") == Some(&json!(true))
        })
        .collect();
    if !failed.is_empty() {
        let _ = writeln!(out, "## Failed reads, failed or truncated runs\n");
        let headers: Vec<String> = KEY
            .iter()
            .map(|k| k.to_string())
            .chain([
                "status".into(),
                "errors".into(),
                "truncated".into(),
                "first error / reason".into(),
            ])
            .collect();
        let body: Vec<Vec<String>> = failed
            .iter()
            .map(|r| {
                let mut row: Vec<String> = KEY.iter().map(|k| text(r, k)).collect();
                row.extend([text(r, "status"), text(r, "errors"), text(r, "truncated")]);
                // one line, no pipes: a table cell
                let why = text(r, "first_error") + &text(r, "reason");
                let why = why.lines().next().unwrap_or("").replace('|', "/");
                row.push(why.chars().take(120).collect());
                row
            })
            .collect();
        table(&mut out, &headers, &body);
    }
    out
}
