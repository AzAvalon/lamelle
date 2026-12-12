//! The verify reference (`bench/reference/verify.json`): the
//! stored reads of each slide of `slides.toml` and scenario, at their stored regions,
//! read again by lamelle through `lamelle-bench verify --against` and compared by hash.
//! Needs the slides (`LAMELLE_TEST_DATA`), the release build of the bench being the faster to
//! run: `cargo nextest run -p lamelle-bench --cargo-profile ci --run-ignored only --test
//! verify_reference`. A reference of another build (CPU level, architecture) is skipped.
//! `LAMELLE_GOLDEN_UPDATE=1` records the stored reads again with this build (`--record`).

use std::{path::Path, process::Command};

/// The keys stored: every slide of `slides.toml` and these scenarios, 64 reads each.
const SCENARIOS: [&str; 3] = ["viewer", "random", "scan"];

#[test]
#[ignore = "real slides: LAMELLE_TEST_DATA"]
fn lamelle_reads_the_verify_reference() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = root.join("slides.toml");
    let reference = root.join("reference/verify.json");
    let text = std::fs::read_to_string(&manifest).unwrap();
    let slides: Vec<&str> = text
        .lines()
        .filter_map(|l| l.strip_prefix("format = \""))
        .filter_map(|l| l.strip_suffix('"'))
        .collect();
    assert!(
        slides.len() >= 28,
        "{} slides in {}",
        slides.len(),
        manifest.display()
    );
    let record = lamelle_testkit::golden::updating();
    let mut bad = Vec::new();
    let mut checked = 0;
    for slide in &slides {
        for scenario in SCENARIOS {
            let out = Command::new(env!("CARGO_BIN_EXE_lamelle-bench"))
                .env("LAMELLE_BENCH_SLIDES", &manifest)
                .args(["verify", "--lib", "lamelle", "--slide", slide])
                .args(["--scenario", scenario, "--tiles-checked", "64", "--against"])
                .arg(&reference)
                .args(record.then_some("--record"))
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            let last = stdout.lines().last().unwrap_or_default();
            if last.contains("\"status\":\"skipped\"") {
                println!("{slide} {scenario}: {last}");
                continue;
            }
            if !last.contains("\"status\":\"ok\"") {
                bad.push(format!(
                    "{slide} {scenario}: {last} {}",
                    String::from_utf8_lossy(&out.stderr)
                ));
            }
            checked += 1;
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    println!("{checked} samples identical");
}
