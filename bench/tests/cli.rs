//! `lamelle-bench run` on a small slide, once per way of reading: every mode of lamelle
//! reads every planned tile without errors, and the reader threads are made once for all
//! passes. Needs the slide `huron` of `slides.toml` (`LAMELLE_TEST_DATA`); skipped without it.

use std::process::Command;

use serde_json::Value;

/// The records of `lamelle-bench run ARGS` on `huron`; `None` when the slide is absent.
fn run(args: &[&str]) -> Option<Vec<Value>> {
    let slide = lamelle_bench::slides()
        .into_iter()
        .find(|s| s.format == "huron")?;
    if slide.local().is_none() {
        eprintln!("skipped: huron is not in LAMELLE_TEST_DATA");
        return None;
    }
    let scratch = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("lamelle-bench-cli");
    let out = Command::new(env!("CARGO_BIN_EXE_lamelle-bench"))
        .args([
            "run",
            "--slide",
            "huron",
            "--min-seconds",
            "0",
            "--max-iterations",
            "1",
        ])
        .args(args)
        .env("LAMELLE_BENCH_SCRATCH", &scratch)
        .output()
        .expect("lamelle-bench runs");
    assert!(
        out.status.success(),
        "lamelle-bench run {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Some(
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect(),
    )
}

/// Every record read all it planned, without errors.
fn all_read(records: &[Value], args: &[&str]) {
    assert!(!records.is_empty(), "{args:?}: no record");
    for r in records {
        assert_eq!(r["status"], "ok", "{args:?}: {r}");
        assert_eq!(r["errors"], 0, "{args:?}: {r}");
        assert!(r["tiles"].as_u64().unwrap() > 0, "{args:?}: {r}");
        assert_eq!(r["tiles"], r["planned"], "{args:?}: {r}");
        // lamelle's runs check a sample's pixels against its own blocking reads first
        if r["lib"] == "lamelle" {
            let p = &r["pixels"];
            assert!(p["checked"].as_u64().unwrap() > 0, "{args:?}: {p}");
            assert_eq!(p["identical"], p["checked"], "{args:?}: {p}");
            assert_eq!(p["reference"], "lamelle read", "{args:?}: {p}");
        }
    }
}

#[test]
fn every_setting_reads_every_tile() {
    let cases = [
        "--lib lamelle --scenario random224 --tiles 40",
        "--lib lamelle --scenario levelscan256@2 --scan-tiles 50",
        "--lib lamelle --scenario scan512@4 --window 4",
        "--lib lamelle --scenario random --tiles 40 --api async",
        "--lib lamelle --scenario scan512@4 --window 4 --api async",
        "--lib lamelle --scenario random --tiles 40 --os local_mmap=off --tuning decode_on=pool,fan_out=off",
    ];
    for case in cases {
        let args: Vec<&str> = case.split_whitespace().collect();
        let Some(records) = run(&args) else { return };
        all_read(&records, &args);
    }
}

/// The reader threads are made once, before the passes: every pass reads on the same ones.
#[test]
fn every_pass_reads_on_the_same_threads() {
    let args = [
        "--lib",
        "lamelle",
        "--scenario",
        "random",
        "--tiles",
        "60",
        "--inflight",
        "3",
        "--passes",
        "cold,warm,reopen",
    ];
    let Some(records) = run(&args) else { return };
    all_read(&records, &args);
    assert_eq!(records.len(), 3);
    let tids: Vec<&Value> = records.iter().map(|r| &r["reader_tids"]).collect();
    assert_eq!(tids[0].as_array().unwrap().len(), 3, "{}", tids[0]);
    assert!(tids.iter().all(|t| *t == tids[0]), "{tids:?}");
}

/// Settings a library does not have are refused, not ignored.
#[test]
fn settings_of_another_library_are_refused() {
    for args in [
        &["--lib", "lamelle", "--os", "merge_queued=false"][..],
        &["--lib", "openslide", "--tuning", "fan_out=off"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_lamelle-bench"))
            .args(["run", "--slide", "huron", "--scenario", "random"])
            .args(args)
            .output()
            .expect("lamelle-bench runs");
        assert_eq!(out.status.code(), Some(2), "{args:?}");
    }
}

/// Nothing warms the run's engine before its first timed pass: the tissue profile (measured in
/// the run here, a new tissue directory) and the pixel check use an engine of their own, and the
/// check runs after the passes. The first pass starts with no open on the run's engine and an
/// empty disk cache; the second has the first pass's open.
#[test]
fn nothing_opens_on_the_run_engine_before_the_first_pass() {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("cli-fresh-tissue");
    let _ = std::fs::remove_dir_all(&dir);
    let tissue = dir.display().to_string();
    let args = [
        "--lib",
        "lamelle",
        "--scenario",
        "random",
        "--tiles",
        "20",
        "--passes",
        "cold,warm",
        "--tissue-dir",
        &tissue,
    ];
    let Some(records) = run(&args) else { return };
    all_read(&records, &args);
    assert!(
        dir.read_dir().unwrap().next().is_some(),
        "the profile was measured in the run"
    );
    assert_eq!(records[0]["run_opens_before"], 0, "{}", records[0]);
    assert_eq!(records[0]["dc_on_disk_at_start_mib"], 0.0);
    assert_eq!(records[1]["run_opens_before"], 1, "{}", records[1]);
}
