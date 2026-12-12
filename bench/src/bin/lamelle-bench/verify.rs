//! `verify`: pixels of one library against a reference library, on the reads of a scenario.

use std::sync::Arc;

use lamelle_bench::{Backend, Library};
use lamelle_testkit::golden::{Build, hash, table::RECORDING_COMMIT};
use serde_json::{Map, Value, json};

use crate::{
    args::{Args, fail},
    record::{base_record, emit, round},
    spec::{Scenario, Storage, not_applicable, open, specs},
    tissue::{profile, tissue_dir},
};

/// `verify`: pixels of `--lib` against `--ref` (default OpenSlide) on a sample of the scenario's
/// reads of local files. Tiles are identical, close (mean difference per byte at most 8: the
/// sub-pixel shift of tiles OpenSlide resamples), or different (a misplaced tile gives 30 and
/// more).
///
/// `--against FILE`: `--lib`'s reads of the regions stored in FILE for the same key, against
/// their hashes: every read identical, or the run fails. FILE holds stored reads
/// (`bench/reference/verify.json`), with their regions. With `--record`, the hashes of this
/// build replace the stored ones for the key, and FILE names this build.
pub fn cmd_verify(a: &Args) {
    let library =
        Library::from_name(a.get("lib").unwrap_or("lamelle")).unwrap_or_else(|| fail("--lib"));
    let reference =
        Library::from_name(a.get("ref").unwrap_or("openslide")).unwrap_or_else(|| fail("--ref"));
    lamelle_bench::setup_full(1, a.num("cache-bytes", 256 << 20), |b| b);
    let scenario = Scenario::from_args(a);
    let storage = match a.get("storage") {
        Some("bucket") => Storage::Bucket,
        _ => Storage::Fs,
    };
    let specs = specs(a, storage);
    let mut m = base_record(a, library, &specs, &scenario, storage, 1);
    m.insert("kind".into(), json!("verify"));
    if a.get("against").is_some() {
        let result = match not_applicable(library, &specs[0], storage) {
            Some(why) => Err(format!("{}: {why}", library.name())),
            None => stored(a, library, &specs, &scenario, storage),
        };
        match result {
            Ok(r) => m.extend(r),
            Err(e) => {
                m.insert("status".into(), json!("error"));
                m.insert("reason".into(), json!(e));
            }
        }
        emit(m);
        return;
    }
    m.insert("ref".into(), json!(reference.name()));
    m.insert("ref_version".into(), json!(reference.version()));
    if let Some(why) = [library, reference]
        .iter()
        .find_map(|&l| not_applicable(l, &specs[0], storage).map(|w| format!("{}: {w}", l.name())))
    {
        m.insert("status".into(), json!("n/a"));
        m.insert("reason".into(), json!(why));
        emit(m);
        return;
    }
    let result = (|| -> Result<Map<String, Value>, String> {
        let profiles = specs
            .iter()
            .map(|s| profile(s, &tissue_dir(a)))
            .collect::<Result<Vec<_>, _>>()?;
        let wl = scenario.workload(&profiles, specs[0].slide.centre, 1, a.num("seed", 1));
        let ours = open(library, &specs[0], storage, 1)?;
        let theirs = open(reference, &specs[0], storage, 1)?;
        let (lo, lt) = (vec![ours.levels()], vec![theirs.levels()]);
        let (ro, rt) = (wl.regions(&lo), wl.regions(&lt));
        let pairs: Vec<_> = ro
            .iter()
            .flatten()
            .flatten()
            .zip(rt.iter().flatten().flatten())
            .collect();
        let want: usize = a.num("tiles-checked", 16);
        let step = (pairs.len() / want.max(1)).max(1);
        let (mut identical, mut close, mut different, mut mismatch, mut errors) = (0, 0, 0, 0, 0);
        let mut worst: f64 = 0.0;
        let mut worst_at = String::new();
        for (o, t) in pairs.iter().step_by(step).take(want) {
            if o.1 != t.1 {
                mismatch += 1;
                continue;
            }
            let read = |b: &Arc<dyn Backend>| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| b.read_rgb(&o.1)))
            };
            let (Ok(x), Ok(y)) = (read(&ours), read(&theirs)) else {
                errors += 1;
                continue;
            };
            if x.len() != y.len() {
                different += 1;
                continue;
            }
            let sum: u64 = x
                .iter()
                .zip(&y)
                .map(|(p, q)| u64::from(p.abs_diff(*q)))
                .sum();
            let mean = sum as f64 / x.len().max(1) as f64;
            if mean > worst {
                worst = mean;
                worst_at = format!("L{} ({}, {}) {}x{}", o.1.level, o.1.x, o.1.y, o.1.w, o.1.h);
            }
            match mean {
                0.0 => identical += 1,
                m if m <= 8.0 => close += 1,
                _ => different += 1,
            }
        }
        let mut r = Map::new();
        r.insert("status".into(), json!("ok"));
        r.insert(
            "checked".into(),
            json!(identical + close + different + mismatch + errors),
        );
        r.insert("identical".into(), json!(identical));
        r.insert("close".into(), json!(close));
        r.insert("different".into(), json!(different));
        r.insert("geometry_differs".into(), json!(mismatch));
        r.insert("errors".into(), json!(errors));
        r.insert("max_mean_diff".into(), json!(round(worst, 3)));
        r.insert("worst".into(), json!(worst_at));
        Ok(r)
    })();
    match result {
        Ok(r) => m.extend(r),
        Err(e) => {
            m.insert("status".into(), json!("error"));
            m.insert("reason".into(), json!(e));
        }
    }
    emit(m);
}

/// Largest reference file read, in bytes.
const MAX_REFERENCE_BYTES: u64 = 64 << 20;

/// The build of a verify reference: lamelle's decoders, its CPU level and architecture.
fn this_build() -> Value {
    let b = Build::this();
    json!({"jpeg": b.jpeg, "j2k": b.j2k, "target_cpu": b.target_cpu, "arch": b.arch})
}

/// Why the reference `file` (at `path`) cannot be replayed by this build, or `None`: it must
/// hold the reference reads (`lib` lamelle, the reference commit) of this build. A recording
/// may replace the reads of another build.
fn not_replayable(file: &Value, path: &str, recording: bool) -> Option<String> {
    if file["lib"] != "lamelle" || file["commit"] != RECORDING_COMMIT {
        return Some(format!(
            "{path}: not the reference reads (lib {}, commit {})",
            file["lib"], file["commit"]
        ));
    }
    (!recording && file["build"] != this_build()).then(|| {
        format!(
            "{path}: recorded by build {}, this is {}",
            file["build"],
            this_build()
        )
    })
}

/// The reference file at `path`.
fn read_reference(path: &str) -> Result<Value, String> {
    let p = std::path::Path::new(path);
    let len = std::fs::metadata(p)
        .map_err(|e| format!("{path}: {e}"))?
        .len();
    if len > MAX_REFERENCE_BYTES {
        return Err(format!(
            "{path}: {len} bytes, more than {MAX_REFERENCE_BYTES}"
        ));
    }
    let text = std::fs::read_to_string(p).map_err(|e| format!("{path}: {e}"))?;
    serde_json::from_str(&text).map_err(|e| format!("{path}: {e}"))
}

/// What `verify --against FILE --record` writes in the header of FILE.
const RECORDER: &str = "lamelle-bench verify --lib lamelle --against FILE --record";

/// Writes the reference `file` to `path`, recorded by this build, as it is stored: the header on
/// the first line, then one line a key and one line a read.
fn write_reference(path: &str, file: &Value) -> Result<(), String> {
    let text = |v: &Value| serde_json::to_string(v).map_err(|e| format!("{path}: {e}"));
    // the members of the build in the order of the golden files, not sorted
    let b = Build::this();
    let build = format!(
        "{{\"jpeg\":{},\"j2k\":{},\"target_cpu\":{},\"arch\":{}}}",
        text(&json!(b.jpeg))?,
        text(&json!(b.j2k))?,
        text(&json!(b.target_cpu))?,
        text(&json!(b.arch))?
    );
    let mut out = format!(
        "{{\"kind\": {}, \"lib\": {}, \"build\": {build}, \"recorded_at\": {}, \"commit\": {}, \"recorder\": {}, \"entries\": [\n",
        text(&file["kind"])?,
        text(&file["lib"])?,
        text(&file["recorded_at"])?,
        text(&file["commit"])?,
        text(&json!(RECORDER))?,
    );
    let entries = file["entries"].as_array().map_or(&[][..], Vec::as_slice);
    for (i, e) in entries.iter().enumerate() {
        out.push_str(&format!("{{\"key\": {}, \"reads\": [\n", text(&e["key"])?));
        let reads = e["reads"].as_array().map_or(&[][..], Vec::as_slice);
        let lines: Vec<String> = reads.iter().map(text).collect::<Result<_, _>>()?;
        out.push_str(&lines.join(",\n"));
        out.push_str(if i + 1 < entries.len() {
            "\n]},\n"
        } else {
            "\n]}\n"
        });
    }
    out.push_str("]}\n");
    std::fs::write(path, out).map_err(|e| format!("{path}: {e}"))
}

/// The key of a stored sample.
fn key(slide: &str, scenario: &str, seed: u64, checked: usize) -> Value {
    json!({"slide": slide, "scenario": scenario, "seed": seed, "tiles_checked": checked})
}

/// `--against` (see [`cmd_verify`]).
fn stored(
    a: &Args,
    library: Library,
    specs: &[crate::spec::Spec],
    scenario: &Scenario,
    storage: Storage,
) -> Result<Map<String, Value>, String> {
    let seed: u64 = a.num("seed", 1);
    let want: usize = a.num("tiles-checked", 16);
    let k = key(&specs[0].name, &scenario.label(), seed, want);
    let ours = open(library, &specs[0], storage, 1)?;
    let read = |r: &lamelle_bench::Region| {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ours.read_rgb(r)))
            .map_or_else(|_| "error".to_string(), |px| hash(&px))
    };
    let mut r = Map::new();
    r.insert("status".into(), json!("ok"));
    let path = a.get("against").unwrap_or_default();
    let recording = a.flag("record");
    let mut file = read_reference(path)?;
    if let Some(why) = not_replayable(&file, path, recording) {
        r.insert("status".into(), json!("skipped"));
        r.insert("reason".into(), json!(why));
        return Ok(r);
    }
    let reads = file["entries"]
        .as_array_mut()
        .and_then(|es| es.iter_mut().find(|e| e["key"] == k))
        .and_then(|e| e["reads"].as_array_mut())
        .ok_or_else(|| format!("{path}: nothing stored for {k}"))?;
    let (mut identical, mut different) = (0, 0);
    let mut first = String::new();
    for s in reads.iter_mut() {
        let num = |f: &str| s[f].as_i64().ok_or_else(|| format!("{path}: {f}"));
        let side = |f: &str| -> Result<u32, String> {
            u32::try_from(num(f)?).map_err(|_| format!("{path}: {f}"))
        };
        let g = lamelle_bench::Region {
            level: side("level")?,
            x0: num("x0")?,
            y0: num("y0")?,
            x: num("x")?,
            y: num("y")?,
            w: side("w")?,
            h: side("h")?,
            dz: match &s["dz"] {
                Value::Null => None,
                d => {
                    let at = |i: usize| d[i].as_i64().ok_or_else(|| format!("{path}: dz"));
                    let small = |i: usize| u32::try_from(at(i)?).map_err(|_| format!("{path}: dz"));
                    Some(lamelle_bench::DzTile {
                        tile: small(0)?,
                        shift: small(1)?,
                        col: at(2)?,
                        row: at(3)?,
                    })
                }
            },
        };
        let got = read(&g);
        if recording {
            s["rgb"] = json!(got);
            identical += 1;
        } else if s["rgb"].as_str() == Some(got.as_str()) {
            identical += 1;
        } else {
            different += 1;
            if first.is_empty() {
                first = format!(
                    "L{} ({}, {}) {}x{}: stored {}, read {got}",
                    g.level, g.x, g.y, g.w, g.h, s["rgb"]
                );
            }
        }
    }
    if recording {
        write_reference(path, &file)?;
        r.insert("recorded".into(), json!(identical));
        return Ok(r);
    }
    r.insert("checked".into(), json!(identical + different));
    r.insert("identical".into(), json!(identical));
    r.insert("different".into(), json!(different));
    if different > 0 || identical == 0 {
        r.insert("status".into(), json!("error"));
        r.insert(
            "reason".into(),
            json!(format!(
                "{different} reads differ from {path}; first {first}"
            )),
        );
    }
    Ok(r)
}
