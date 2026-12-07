//! The same-image check of a run of another library than lamelle ([`lamelle_bench::same_image`]),
//! before anything is timed. It runs in a child process (`lamelle-bench same-image`, the run's
//! own options): lamelle and the other library open the slides there, so that the timed process
//! keeps no memory, cache or thread of the check.

use std::{
    io::Read,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use lamelle_bench::{
    Library,
    same_image::{SAMPLE, check},
};
use serde_json::{Value, json};

use crate::{
    args::{Args, fail},
    record::{emit, round},
    spec::{Scenario, Storage, open, specs},
    tissue::{profile, tissue_dir},
};

/// Why a cell is not timed after its check.
pub struct NotTimed {
    /// `not_comparable` (the library reads another image) or `error` (the check could not
    /// run: the library cannot open the slide, or the child failed).
    pub status: &'static str,
    pub reason: String,
}

/// Longest a check may take: a library that hangs in it fails the cell as an error.
const TIMEOUT: Duration = Duration::from_secs(900);

fn error(reason: String) -> NotTimed {
    NotTimed {
        status: "error",
        reason,
    }
}

/// The check of the run started with `run_args` (the options after `run`), in a child process:
/// `Ok` with what it compared, else why the cell is not timed. Only a child that exits with
/// success and says `same` lets the cell be timed.
pub fn in_child(run_args: &[String]) -> Result<Value, NotTimed> {
    let exe = std::env::current_exe().map_err(|e| error(format!("same-image check: {e}")))?;
    let mut child = Command::new(exe)
        .arg("same-image")
        .args(run_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| error(format!("same-image check: {e}")))?;
    let mut stdout = child.stdout.take().expect("piped stdout");
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if start.elapsed() > TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error(format!(
                    "same-image check: no answer in {} s",
                    TIMEOUT.as_secs()
                )));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(error(format!("same-image check: {e}"))),
        }
    };
    let out = reader.join().unwrap_or_default();
    if !status.success() {
        return Err(error(format!("same-image check: exit {status}")));
    }
    let record = out
        .lines()
        .rev()
        .find_map(|l| serde_json::from_str::<Value>(l).ok())
        .ok_or_else(|| error("same-image check: no record".into()))?;
    match record["same"].as_bool() {
        Some(true) => Ok(record),
        Some(false) => Err(NotTimed {
            status: "not_comparable",
            reason: record["reason"]
                .as_str()
                .unwrap_or("same-image check failed")
                .to_string(),
        }),
        // `skipped`: the library cannot open a slide: not timed either
        None => Err(error(
            record["skipped"]
                .as_str()
                .unwrap_or("same-image check: no verdict")
                .to_string(),
        )),
    }
}

/// `same-image`: the check for the options of a `run` (`--lib`, `--slide`, `--scenario`,
/// `--threads`, `--seed`...); one record, `same` true or false (`reason`).
pub fn cmd(a: &Args) {
    let library = Library::from_name(a.get("lib").unwrap_or("lamelle"))
        .unwrap_or_else(|| fail("--lib: lamelle, openslide or fastslide (feature fastslide)"));
    let threads: usize = a.num("threads", 1);
    lamelle_bench::setup_full(1, 256 << 20, |b| b);
    let scenario = Scenario::from_args(a);
    let specs = specs(a, Storage::Fs);
    let mut m = serde_json::Map::new();
    m.insert("kind".into(), json!("same_image"));
    m.insert("lib".into(), json!(library.name()));
    let ours = match specs
        .iter()
        .map(|s| open(library, s, Storage::Fs, specs.len()))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(o) => o,
        Err(e) => {
            m.insert("same".into(), Value::Null);
            m.insert("skipped".into(), json!(e));
            emit(m);
            return;
        }
    };
    let result = (|| -> Result<Value, String> {
        let profiles = specs
            .iter()
            .map(|s| profile(s, &tissue_dir(a)))
            .collect::<Result<Vec<_>, _>>()?;
        let wl = scenario.workload(&profiles, specs[0].slide.centre, threads, a.num("seed", 1));
        let lamelle = specs
            .iter()
            .map(|s| open(Library::Lamelle, s, Storage::Fs, specs.len()))
            .collect::<Result<Vec<_>, _>>()?;
        let plan = wl.regions(&ours.iter().map(|b| b.levels()).collect::<Vec<_>>());
        let lamelle_plan = wl.regions(&lamelle.iter().map(|b| b.levels()).collect::<Vec<_>>());
        let per_slide = |plan: &[Vec<Vec<(usize, lamelle_bench::Region)>>], k: usize| {
            plan.iter()
                .flatten()
                .flatten()
                .filter(|(s, _)| *s == k)
                .map(|(_, r)| *r)
                .collect::<Vec<_>>()
        };
        let mut checked = Vec::new();
        for (k, s) in specs.iter().enumerate() {
            let same = check(
                ours[k].as_ref(),
                lamelle[k].as_ref(),
                &per_slide(&plan, k),
                &per_slide(&lamelle_plan, k),
                SAMPLE,
            )
            .map_err(|e| format!("{}: {e}", s.name))?;
            checked.push(json!({
                "slide": s.name,
                "geometry_checked": same.geometry_checked,
                "pixels_checked": same.pixels_checked,
                "detailed": same.detailed,
                "most_detail": round(same.most_detail, 2),
                "worst_mean_diff": round(same.worst_mean_diff, 3),
                "worst_max_diff": same.worst_max_diff,
                "worst": same.worst_at,
            }));
        }
        Ok(json!(checked))
    })();
    match result {
        Ok(v) => {
            m.insert("same".into(), json!(true));
            m.insert("slides".into(), v);
        }
        Err(e) => {
            m.insert("same".into(), json!(false));
            m.insert("reason".into(), json!(e));
        }
    }
    emit(m);
}
