//! SVG charts of the production setups (`charts/` of a report): OpenSlide and lamelle on local
//! files, and lamelle on S3 with its disk cache; their cold and warm passes
//! at 1 and 4 threads. Per scenario: one chart per slide and geometric means over the slides,
//! each as throughput (`-tps.svg`) and as p95 and p99 tile latency (`-latency.svg`), and an
//! `index.md` listing them.

use std::{fmt::Write as _, path::Path};

use serde_json::Value;

use crate::{
    args::fail,
    markdown::{Rows, num},
    report::text,
};

/// A production setup: how it is read and which passes it has.
struct Setup {
    label: &'static str,
    lib: &'static str,
    storage: &'static str,
    variant: &'static str,
    passes: &'static [&'static str],
}

const SETUPS: [Setup; 3] = [
    Setup {
        label: "OpenSlide",
        lib: "openslide",
        storage: "fs",
        variant: "plain",
        passes: &["cold", "warm"],
    },
    Setup {
        label: "lamelle fs",
        lib: "lamelle",
        storage: "fs",
        variant: "plain",
        passes: &["cold", "warm"],
    },
    Setup {
        label: "lamelle S3 + disk",
        lib: "lamelle",
        storage: "bucket",
        variant: "dc",
        passes: &["cold", "warm"],
    },
];

/// The passes in their colour order (categorical slots 1 and 2), with their legend.
const PASSES: [(&str, &str); 2] = [
    ("cold", "cold: empty page cache (and disk cache)"),
    ("warm", "warm: caches filled"),
];

const THREADS: [&str; 2] = ["1", "4"];

/// Scenarios in reading order; others follow alphabetically.
const SCENARIOS: [&str; 7] = [
    "viewer",
    "viewer224",
    "random",
    "random224",
    "scan512@4",
    "scan224@0.5",
    "multi",
];

const STYLE: &str = r#"<style>
text{font-family:system-ui,-apple-system,"Segoe UI",sans-serif;font-size:12px}
.bg{fill:#fcfcfb}.t{fill:#0b0b0b}.s{fill:#52514e}.m{fill:#898781}.g{stroke:#e1e0d9}.b{stroke:#c3c2b7}
.p0{fill:#2a78d6}.p1{fill:#eb6834}.p2{fill:#1baf7a}
.h{font-size:16px;font-weight:600}.k{font-weight:600}.n{font-size:11px;font-variant-numeric:tabular-nums}
@media (prefers-color-scheme:dark){.bg{fill:#1a1a19}.t{fill:#f0efec}.s{fill:#c3c2b7}.g{stroke:#2c2c2a}.b{stroke:#383835}
.p0{fill:#3987e5}.p1{fill:#d95926}.p2{fill:#199e70}}
</style>"#;

const WIDTH: f64 = 1000.0;
const LABELS: f64 = 210.0;
const PANEL_GAP: f64 = 28.0;
const BAR: f64 = 14.0;
const STEP: f64 = 16.0;
const GROUP_GAP: f64 = 10.0;
/// Room right of the longest bar for its value.
const VALUE_ROOM: f64 = 52.0;

/// A measurement, or why there is none.
enum Cell {
    Value(f64, String),
    Missing(&'static str),
}

/// What is measured in a chart: the panels' metrics, per thread count.
struct Kind {
    file: &'static str,
    title: &'static str,
    metrics: &'static [(&'static str, &'static str)],
}

const KINDS: [Kind; 2] = [
    Kind {
        file: "tps",
        title: "throughput",
        metrics: &[("tiles_per_s", "tiles/s, higher is better")],
    },
    Kind {
        file: "latency",
        title: "tile latency",
        metrics: &[
            ("lat_p95_ms", "p95 latency, ms, lower is better"),
            ("lat_p99_ms", "p99 latency, ms, lower is better"),
        ],
    },
];

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The medians of one slide, or their geometric mean over `slides` (the slides it was measured
/// on).
fn cell(
    rows: &Rows,
    slides: &[String],
    sc: &str,
    s: &Setup,
    t: &str,
    pass: &str,
    metric: &str,
) -> Cell {
    if let [slide] = slides {
        let key = [s.lib, slide, sc, s.storage, s.variant, t, pass];
        return match rows.get(key) {
            None => Cell::Missing("not run"),
            Some(r) => match text(r, "status").as_str() {
                "n/a" => Cell::Missing("n/a"),
                "not_comparable" => Cell::Missing("n/c"),
                "ok" => match rows.value(key, metric) {
                    Some(v) => Cell::Value(v, num(v)),
                    None => Cell::Missing("–"),
                },
                _ => Cell::Missing("err"),
            },
        };
    }
    let vals: Vec<f64> = slides
        .iter()
        .filter_map(|slide| rows.value([s.lib, slide, sc, s.storage, s.variant, t, pass], metric))
        .filter(|v| *v > 0.0)
        .collect();
    if vals.is_empty() {
        return Cell::Missing("n/a");
    }
    let g = (vals.iter().map(|v| v.ln()).sum::<f64>() / vals.len() as f64).exp();
    Cell::Value(g, num(g))
}

/// Gridline step and axis end for values up to `max`: 1, 2 or 5 times a power of ten, about 4
/// steps.
fn axis(max: f64) -> (f64, f64) {
    if max <= 0.0 {
        return (1.0, 1.0);
    }
    let raw = max / 4.0;
    let p = 10f64.powf(raw.log10().floor());
    let step = [1.0, 2.0, 5.0, 10.0]
        .into_iter()
        .map(|m| m * p)
        .find(|s| *s >= raw)
        .unwrap_or(10.0 * p);
    (step, (max / step).ceil() * step)
}

/// A gridline value, with as many decimals as its step needs.
fn tick(v: f64, step: f64) -> String {
    let decimals = (-step.log10().floor()).max(0.0) as usize;
    format!("{v:.decimals$}")
}

/// A horizontal bar, square at the baseline, 4 px rounded at its end.
fn bar(out: &mut String, x: f64, y: f64, w: f64, class: &str, tip: &str) {
    let r = 4f64.min(w / 2.0);
    let _ = writeln!(
        out,
        r#"<path class="{class}" d="M{x:.1},{y:.1}h{:.1}a{r:.1},{r:.1} 0 0 1 {r:.1},{r:.1}v{:.1}a{r:.1},{r:.1} 0 0 1 -{r:.1},{r:.1}h-{:.1}z"><title>{}</title></path>"#,
        w - r,
        BAR - 2.0 * r,
        w - r,
        esc(tip),
    );
}

/// One chart: a panel per metric and thread count, a group of bars per setup, a bar per pass.
fn chart(
    rows: &Rows,
    slides: &[String],
    sc: &str,
    kind: &Kind,
    title: &str,
    subtitle: &str,
    labels: &[String],
) -> Option<String> {
    let cells: Vec<Vec<Vec<Vec<Cell>>>> = kind
        .metrics
        .iter()
        .map(|(m, _)| {
            THREADS
                .iter()
                .map(|t| {
                    SETUPS
                        .iter()
                        .map(|s| {
                            s.passes
                                .iter()
                                .map(|p| cell(rows, slides, sc, s, t, p, m))
                                .collect()
                        })
                        .collect()
                })
                .collect()
        })
        .collect();
    if !cells
        .iter()
        .flatten()
        .flatten()
        .flatten()
        .any(|c| matches!(c, Cell::Value(..)))
    {
        return None;
    }
    let bars_h: f64 = SETUPS
        .iter()
        .map(|s| s.passes.len() as f64 * STEP + GROUP_GAP)
        .sum::<f64>()
        - GROUP_GAP;
    let panel_w = (WIDTH - LABELS - 16.0 - PANEL_GAP) / 2.0;
    let top = 112.0;
    let block = 24.0 + bars_h + 34.0;
    let height = top + block * kind.metrics.len() as f64;

    let mut out = String::new();
    let _ = writeln!(
        out,
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{WIDTH}" height="{height}" viewBox="0 0 {WIDTH} {height}" role="img" aria-label="{}">"#,
        esc(title)
    );
    let _ = writeln!(out, "<title>{}</title>\n{STYLE}", esc(title));
    let _ = writeln!(
        out,
        r#"<rect class="bg" width="{WIDTH}" height="{height}"/>"#
    );
    let _ = writeln!(
        out,
        r#"<text class="t h" x="16" y="30">{}</text><text class="s" x="16" y="52">{}</text>"#,
        esc(title),
        esc(subtitle)
    );
    // legend: one row, swatch and text per pass
    let mut x = 16.0;
    for (i, (_, label)) in PASSES.iter().enumerate() {
        let bold = if i == 2 { " k" } else { "" };
        let _ = writeln!(
            out,
            r#"<rect class="p{i}" x="{x}" y="70" width="12" height="12" rx="2"/><text class="t{bold}" x="{}" y="80">{label}</text>"#,
            x + 18.0
        );
        x += 18.0 + label.len() as f64 * 6.4 + 22.0;
    }

    for (mi, (_, metric_label)) in kind.metrics.iter().enumerate() {
        let y0 = top + block * mi as f64;
        for (ti, t) in THREADS.iter().enumerate() {
            let x0 = LABELS + ti as f64 * (panel_w + PANEL_GAP);
            let panel = &cells[mi][ti];
            let max = panel
                .iter()
                .flatten()
                .filter_map(|c| match c {
                    Cell::Value(v, _) => Some(*v),
                    Cell::Missing(_) => None,
                })
                .fold(0.0, f64::max);
            let (step, end) = axis(max);
            let scale = (panel_w - VALUE_ROOM) / end;
            let threads = if *t == "1" {
                "1 thread".to_owned()
            } else {
                format!("{t} threads")
            };
            let _ = writeln!(
                out,
                r#"<text class="t k" x="{x0}" y="{}">{threads}</text><text class="s" x="{}" y="{}">{metric_label}</text>"#,
                y0 + 12.0,
                x0 + threads.len() as f64 * 7.0 + 10.0,
                y0 + 12.0
            );
            let by = y0 + 24.0;
            // gridlines and their values, under the bars
            let mut g = 0.0;
            while g <= end + step / 2.0 {
                let gx = x0 + g * scale;
                let class = if g == 0.0 { "b" } else { "g" };
                let _ = writeln!(
                    out,
                    r#"<line class="{class}" x1="{gx:.1}" x2="{gx:.1}" y1="{by}" y2="{}" stroke-width="1"/><text class="m n" x="{gx:.1}" y="{}" text-anchor="middle">{}</text>"#,
                    by + bars_h + 4.0,
                    by + bars_h + 18.0,
                    tick(g, step)
                );
                g += step;
            }
            let mut y = by;
            for (si, s) in SETUPS.iter().enumerate() {
                if ti == 0 {
                    let mid = y + s.passes.len() as f64 * STEP / 2.0 + 4.0;
                    let _ = writeln!(
                        out,
                        r#"<text class="t k" x="16" y="{mid:.1}">{}</text>"#,
                        esc(&labels[si])
                    );
                }
                for (pi, pass) in s.passes.iter().enumerate() {
                    let ci = PASSES.iter().position(|(p, _)| p == pass).unwrap_or(0);
                    if ti == 0 {
                        let _ = writeln!(
                            out,
                            r#"<text class="s n" x="{}" y="{:.1}" text-anchor="end">{pass}</text>"#,
                            x0 - 8.0,
                            y + BAR - 3.0
                        );
                    }
                    match &panel[si][pi] {
                        Cell::Value(v, shown) => {
                            let w = (v * scale).max(1.0);
                            let tip =
                                format!("{}, {pass}, {threads}: {shown} ({metric_label})", s.label);
                            bar(&mut out, x0, y, w, &format!("p{ci}"), &tip);
                            let _ = writeln!(
                                out,
                                r#"<text class="t n" x="{:.1}" y="{:.1}">{shown}</text>"#,
                                x0 + w + 4.0,
                                y + BAR - 3.0
                            );
                        }
                        Cell::Missing(why) => {
                            let _ = writeln!(
                                out,
                                r#"<text class="m n" x="{:.1}" y="{:.1}">{why}</text>"#,
                                x0 + 4.0,
                                y + BAR - 3.0
                            );
                        }
                    }
                    y += STEP;
                }
                y += GROUP_GAP;
            }
        }
    }
    out.push_str("</svg>\n");
    Some(out)
}

/// Writes the charts of `summaries` (one per results directory, merged) under `out`; returns
/// how many.
pub fn write(summaries: &[Value], out: &Path) -> usize {
    let rows_v: Vec<Value> = summaries
        .iter()
        .flat_map(|s| s["rows"].as_array().cloned().unwrap_or_default())
        .collect();
    let rows = Rows::new(&rows_v);
    let uniq = |k: &str, filter: &dyn Fn(&Value) -> bool| -> Vec<String> {
        let mut v: Vec<String> = rows_v
            .iter()
            .filter(|r| filter(r))
            .map(|r| text(r, k))
            .collect();
        v.sort();
        v.dedup();
        v
    };
    let mut scenarios = uniq("scenario", &|_| true);
    scenarios.sort_by_key(|s| {
        SCENARIOS
            .iter()
            .position(|o| o == s)
            .unwrap_or(SCENARIOS.len())
    });

    let meta = summaries
        .iter()
        .find_map(|s| {
            let m = &s["meta"];
            m.get("fs").or_else(|| m.get("bucket")).cloned()
        })
        .unwrap_or(Value::Null);
    let version = |lib: &str| {
        rows_v
            .iter()
            .find(|r| text(r, "lib") == lib && !text(r, "lib_version").is_empty())
            .map(|r| text(r, "lib_version"))
            .unwrap_or_else(|| "–".into())
    };
    let subtitle = format!(
        "{} · {} · lamelle {}, OpenSlide {} · medians of {} repetitions",
        text(&meta, "cpu"),
        text(&meta, "date"),
        version("lamelle"),
        version("openslide"),
        text(&meta, "reps"),
    );

    let mut index = format!(
        "# lamelle-bench charts ({})\n\n{subtitle}\n\nPer scenario: the geometric mean over the slides every setup reads (like for like), the one over the slides each setup reads (not like for like: the slide count beside each setup), then one chart per slide. Bars: medians; `n/a`: the library does not read the format; `err`: the run failed; `not run`: no measurement. Tables: `README.md` of the results directories.\n\n",
        text(&meta, "date")
    );
    let mut written = 0;
    for sc in &scenarios {
        let slides = uniq("slide", &|r| text(r, "scenario") == *sc);
        let dir = out.join(sc);
        std::fs::create_dir_all(&dir).unwrap_or_else(|e| fail(&format!("{}: {e}", dir.display())));
        let _ = writeln!(index, "## {sc}\n");
        // the slides every setup reads: the only like-for-like mean
        let common: Vec<String> = slides
            .iter()
            .filter(|slide| {
                SETUPS.iter().all(|s| {
                    rows.value(
                        [s.lib, slide, sc, s.storage, s.variant, "1", "warm"],
                        "tiles_per_s",
                    )
                    .is_some()
                })
            })
            .cloned()
            .collect();
        let mut targets: Vec<(String, Vec<String>, String)> = Vec::new();
        if common.len() > 1 {
            targets.push((
                "common".into(),
                common.clone(),
                format!(
                    "geometric mean over the {} slides all setups read",
                    common.len()
                ),
            ));
        }
        if slides.len() > 1 {
            targets.push((
                "all".into(),
                slides.clone(),
                "geometric mean over the slides each setup reads (count)".into(),
            ));
        }
        targets.extend(
            slides
                .iter()
                .map(|s| (s.clone(), vec![s.clone()], s.clone())),
        );
        for (name, of, what) in &targets {
            let labels: Vec<String> = SETUPS
                .iter()
                .map(|s| {
                    if of.len() == 1 {
                        return s.label.to_string();
                    }
                    let n = of
                        .iter()
                        .filter(|slide| {
                            rows.value(
                                [s.lib, slide, sc, s.storage, s.variant, "1", "warm"],
                                "tiles_per_s",
                            )
                            .is_some()
                        })
                        .count();
                    format!("{} ({n})", s.label)
                })
                .collect();
            let mut line = Vec::new();
            for kind in &KINDS {
                let title = format!("{sc}, {what}: {}", kind.title);
                let Some(svg) = chart(&rows, of, sc, kind, &title, &subtitle, &labels) else {
                    continue;
                };
                let file = format!("{name}-{}.svg", kind.file);
                let p = dir.join(&file);
                std::fs::write(&p, svg).unwrap_or_else(|e| fail(&format!("{}: {e}", p.display())));
                line.push(format!("![{title}](<{sc}/{file}>)"));
                written += 1;
            }
            if !line.is_empty() {
                let _ = writeln!(index, "### {what}\n\n{}\n", line.join("\n"));
            }
        }
    }
    let p = out.join("index.md");
    std::fs::write(&p, index).unwrap_or_else(|e| fail(&format!("{}: {e}", p.display())));
    written
}
