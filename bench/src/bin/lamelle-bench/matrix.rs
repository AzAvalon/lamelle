//! `matrix`: every (library, slide, scenario, thread count) measurement in a process of its own
//! (this binary's `run`), repeated, the order of the libraries rotating with every repetition;
//! records appended to `<out>/results.jsonl`, pixel checks to `<out>/verify.jsonl`, then the
//! report.

use std::{
    collections::HashSet,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime},
};

use lamelle_bench::{Library, slides};
use serde_json::{Value, json};

use crate::{
    args::{Args, fail},
    procstat, report,
    spec::scratch,
};

/// Workload sizes: `full` is the design (a tile server's viewer emulation, long scans);
/// `quick` keeps a local run of the whole matrix to a couple of hours. A pass repeats its
/// workload for at least `--min-seconds` and stops starting reads after `--max-seconds`.
fn profile_args(profile: &str, scenario: &str) -> Vec<String> {
    let quick = profile == "quick";
    let v: Vec<&str> = match scenario {
        s if s.starts_with("scan") => {
            let fine = s
                .split_once('@')
                .is_some_and(|(_, m)| m.parse::<f64>().unwrap_or(4.0) < 2.0);
            match (fine, quick) {
                (false, _) => vec!["--window", "16"],
                (true, true) => vec!["--window", "32"],
                (true, false) => vec!["--window", "48"],
            }
        }
        s if s.starts_with("levelscan") => {
            vec!["--scan-tiles", if quick { "1024" } else { "4096" }]
        }
        s if s.starts_with("viewer") => vec!["--points", if quick { "3" } else { "6" }],
        s if s.starts_with("random") => vec!["--tiles", if quick { "1000" } else { "3000" }],
        s if s.starts_with("multi") => vec!["--tiles", if quick { "1200" } else { "3000" }],
        _ => vec![],
    };
    let mut out: Vec<String> = v.into_iter().map(String::from).collect();
    let (min, max) = if quick { ("2", "60") } else { ("5", "600") };
    out.extend([
        "--min-seconds".into(),
        min.into(),
        "--max-seconds".into(),
        max.into(),
    ]);
    out
}

/// The CPUs a run of `threads` threads is pinned to. `auto`: the efficiency cores of a hybrid
/// CPU when there are enough of them (identical cores, away from the desktop's), else the
/// allowed CPUs after the first; `none`; or `T=LIST;T=LIST`.
fn cpus_for(pin: &str, threads: usize) -> String {
    let list = |v: &[usize]| {
        v.iter()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    match pin {
        "none" => String::new(),
        "auto" => {
            let atom = std::fs::read_to_string("/sys/devices/cpu_atom/cpus")
                .map(|s| procstat::parse_cpus(s.trim()))
                .unwrap_or_default();
            let allowed = procstat::allowed_cpus();
            let atom: Vec<usize> = atom.into_iter().filter(|c| allowed.contains(c)).collect();
            if atom.len() >= threads {
                return list(&atom[..threads]);
            }
            let skip = usize::from(allowed.len() > threads);
            list(&allowed[skip..(skip + threads).min(allowed.len())])
        }
        spec => spec
            .split(';')
            .filter_map(|p| p.split_once('='))
            .find(|(t, _)| t.trim().parse() == Ok(threads))
            .map(|(_, c)| c.trim().to_string())
            .unwrap_or_else(|| fail(&format!("--pin {spec}: no CPUs for {threads} threads"))),
    }
}

/// `YYYY-MM-DD` of today (UTC).
fn today() -> String {
    let days = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() / 86_400) as i64;
    // civil from days (H. Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

pub fn host() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .unwrap_or_else(|_| "host".into())
}

/// The keys (the values of `fields`, joined) of the records an interrupted matrix wrote in a
/// JSON-lines file, of those `keep` accepts: `--resume` does not run them again.
fn done_before(text: &str, fields: &[&str], keep: impl Fn(&Value) -> bool) -> HashSet<String> {
    text.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| keep(v))
        .map(|v| {
            fields
                .iter()
                .map(|k| v[*k].to_string())
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

/// The pixel checks `--resume` does not run again.
fn checks_done(text: &str) -> HashSet<String> {
    done_before(text, &["side", "lib", "ref", "slide", "scenario"], |_| true)
}

/// Runs `args` of this binary, up to `timeout`; its JSON lines, or one error record.
fn child(args: &[String], env: &[(String, String)], timeout: Duration) -> Vec<Value> {
    let exe = std::env::current_exe().expect("lamelle-bench binary");
    child_of(&exe, args, env, timeout)
}

/// The binary of each side of `--sides NAME=EXE,...` (one per entry of `--libs`): EXE is a path,
/// or a file name beside this binary. Without `--sides`, every side runs this binary and is
/// named after its library.
fn sides(a: &Args, libs: &[String]) -> Vec<(String, PathBuf)> {
    let me = std::env::current_exe().expect("lamelle-bench binary");
    let spec = a.list("sides");
    if spec.is_empty() {
        return libs.iter().map(|l| (l.clone(), me.clone())).collect();
    }
    if spec.len() != libs.len() {
        fail("--sides needs one NAME=EXE per entry of --libs");
    }
    spec.iter()
        .map(|s| {
            let (name, exe) = s
                .split_once('=')
                .unwrap_or_else(|| fail(&format!("--sides {s}: NAME=EXE")));
            let exe = PathBuf::from(exe);
            let exe = if exe.components().count() == 1 {
                me.parent().expect("binary directory").join(exe)
            } else {
                exe
            };
            if !exe.is_file() {
                fail(&format!("--sides {name}: no binary {}", exe.display()));
            }
            (name.to_string(), exe)
        })
        .collect()
}

/// Runs `args` of the binary `exe`, up to `timeout`; its JSON lines, or one error record.
fn child_of(
    exe: &Path,
    args: &[String],
    env: &[(String, String)],
    timeout: Duration,
) -> Vec<Value> {
    let mut cmd = Command::new(exe);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut p = match cmd.spawn() {
        Ok(p) => p,
        Err(e) => return vec![json!({"status": "error", "reason": format!("spawn: {e}")})],
    };
    let stdout = p.stdout.take().unwrap();
    let stderr = p.stderr.take().unwrap();
    let out = std::thread::spawn(move || {
        BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
            .filter_map(|l| serde_json::from_str::<Value>(&l).ok())
            .filter(Value::is_object)
            .collect::<Vec<_>>()
    });
    let err = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut BufReader::new(stderr), &mut s);
        s
    });
    let start = Instant::now();
    let status = loop {
        match p.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if start.elapsed() > timeout => {
                let _ = p.kill();
                let _ = p.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(_) => break None,
        }
    };
    let mut records = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    let failed = match status {
        None => Some("timeout".to_string()),
        Some(s) if !s.success() => Some(format!("exit {s}: {}", tail(&stderr, 400))),
        _ => None,
    };
    if let Some(reason) = failed {
        records.push(json!({"status": "error", "reason": reason}));
    }
    records
}

fn tail(s: &str, n: usize) -> &str {
    let start = s.len().saturating_sub(n);
    let start = (start..s.len())
        .find(|&i| s.is_char_boundary(i))
        .unwrap_or(s.len());
    s[start..].trim()
}

fn append(path: &Path, v: &Value) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap_or_else(|e| fail(&format!("{}: {e}", path.display())));
    let _ = writeln!(f, "{v}");
}

fn progress(v: &Value) {
    let s = |k: &str| {
        v.get(k).map_or(String::new(), |x| {
            x.as_str().map_or(x.to_string(), String::from)
        })
    };
    let status = s("status");
    if status == "ok" || status == "errors" {
        eprintln!(
            "  {:9} {:8} {:12} {:5} {:2}t {:4} {:>8} tiles/s p95 {:>8} ms, {:>6} ms CPU/tile, peak {:>6} MiB{}",
            s("lib"),
            s("slide"),
            s("scenario"),
            s("storage") + &s("variant").replace("plain", ""),
            s("threads"),
            s("pass"),
            s("tiles_per_s"),
            s("lat_p95_ms"),
            s("cpu_ms_per_tile"),
            s("rss_peak_mib"),
            if status == "errors" {
                format!(" ({} errors)", s("errors"))
            } else {
                String::new()
            }
        );
    } else {
        eprintln!(
            "  {:9} {:8} {:12} {:2}t {status}: {}",
            s("lib"),
            s("slide"),
            s("scenario"),
            s("threads"),
            s("reason")
        );
    }
}

pub fn cmd(a: &Args) {
    let storage = a.get("storage").unwrap_or("fs").to_string();
    let bucket = storage == "bucket";
    let manifest = slides();
    let mut libs: Vec<String> = a.list("libs");
    if libs.is_empty() {
        libs = Library::ALL
            .iter()
            .filter(|l| !bucket || **l != Library::OpenSlide)
            .map(|l| l.name().to_string())
            .collect();
    }
    // first: a wrong `--sides` fails before any work
    let side_exes = sides(a, &libs);
    // and so does a missing library: else each of its runs records an error and the matrix succeeds
    for lib in libs.iter().filter_map(|l| Library::from_name(l)) {
        lib.load().unwrap_or_else(|e| fail(&e));
    }
    let mut names = a.list("slides");
    if names.is_empty() {
        names = manifest
            .iter()
            .filter(|s| {
                if bucket {
                    s.bucket_key().is_some()
                } else {
                    s.local().is_some()
                }
            })
            .map(|s| s.format.clone())
            .collect();
    }
    let mut scenarios = a.list("scenarios");
    if scenarios.is_empty() {
        scenarios = ["scan512@4", "scan224@0.5", "viewer", "random", "multi"]
            .map(String::from)
            .to_vec();
    }
    let threads: Vec<usize> = {
        let t = a.list("threads");
        if t.is_empty() {
            vec![1, 8]
        } else {
            t.iter()
                .map(|v| v.parse().unwrap_or_else(|_| fail("--threads")))
                .collect()
        }
    };
    let busy_threads: usize = a.num("viewer-threads", *threads.iter().max().unwrap());
    let mut variants = a.list("variants");
    if variants.is_empty() {
        variants = if bucket {
            vec!["plain".into(), "dc".into()]
        } else {
            vec!["plain".into()]
        };
    }
    let reps: usize = a.num("reps", 3);
    // `--rotate-stride S`: repetition `rep` starts at side `(S x rep) mod k` (default 1). With
    // the sides of four builds as base, candidate, base, candidate, then candidate, base,
    // candidate, base (eight sides), a stride of 4 swaps every build's base and candidate from
    // one repetition to the next (AB, BA, AB), which a stride of 1 cannot
    let stride: usize = a.num("rotate-stride", 1);
    // `--perf DIR`: every run under `perf record -e cpu-clock` (perf on the PATH), its profile
    // in DIR, named as the dumps; for the CPU split of 12.1, never for the timed runs of a gate
    let perf_dir = a.get("perf").map(PathBuf::from);
    // `--perf-events LIST`: what `perf record` samples instead (comma-separated `-e` events,
    // e.g. `cpu-clock/freq=999/,context-switches/period=1/,major-faults/period=1/` for an
    // off-CPU split); `--perf-call-graph`: with call stacks (`-g`)
    let perf_events: Vec<String> = a
        .get("perf-events")
        .map(|l| l.split(',').map(String::from).collect())
        .unwrap_or_default();
    let perf_graph = a.flag("perf-call-graph");
    if let Some(d) = &perf_dir {
        std::fs::create_dir_all(d)
            .unwrap_or_else(|e| fail(&format!("--perf {}: {e}", d.display())));
    }
    // `--dump DIR`: every run writes the time of each read to DIR (`run --dump`)
    let dump_dir = a.get("dump").map(PathBuf::from);
    if let Some(d) = &dump_dir {
        std::fs::create_dir_all(d)
            .unwrap_or_else(|e| fail(&format!("--dump {}: {e}", d.display())));
    }
    let profile = a.get("profile").unwrap_or("quick").to_string();
    let pin = a.get("pin").unwrap_or("auto").to_string();
    let timeout = Duration::from_secs(a.num("timeout", 900));
    let mut multi: Vec<String> = a.list("multi-slides");
    if multi.is_empty() {
        multi = ["svs", "ndpi", "philips", "dicom", "mrxs"]
            .into_iter()
            .filter(|n| names.iter().any(|x| x == n))
            .map(String::from)
            .collect();
    }
    let out = a
        .get("out")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("bench/runs").join(format!("{}-{}", today(), host())));
    std::fs::create_dir_all(&out).unwrap_or_else(|e| fail(&format!("{}: {e}", out.display())));
    let results = out.join("results.jsonl");
    let verify = out.join("verify.jsonl");
    let tissue = a
        .get("tissue-dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| scratch().join("tissue"));
    // options every child gets
    let mut common: Vec<String> = vec!["--tissue-dir".into(), tissue.display().to_string()];
    for k in [
        "bucket",
        "cache-bytes",
        "passes",
        "seed",
        "api",
        "conc",
        "async-workers",
        "pool-threads",
    ] {
        if let Some(v) = a.get(k) {
            common.extend([format!("--{k}"), v.to_string()]);
        }
    }
    // settings lists, every value of every `--os` (`--tuning`) given
    for k in ["os", "tuning"] {
        let v = a.all(k);
        if !v.is_empty() {
            common.extend([format!("--{k}"), v.join(",")]);
        }
    }
    // `--side-opts SIDE=ARGS` (repeatable): more `run` options for one side, after the common
    // ones: SIDE is a side's name (`--sides`) or a library, for every side of it. ARGS are
    // separated by `;` (or spaces, where no shell splits them): `--side-opts
    // 'lamelle=--api;async'`, a lamelle side reading with the async API
    let side_opts: Vec<(String, Vec<String>)> = a
        .raw("side-opts")
        .iter()
        .map(|s| {
            let (side, args) = s
                .split_once('=')
                .unwrap_or_else(|| fail(&format!("--side-opts {s}: SIDE=ARGS")));
            if !side_exes.iter().any(|(name, _)| name == side) && !libs.iter().any(|l| l == side) {
                fail(&format!("--side-opts {s}: no side {side}"));
            }
            (side.to_string(), split_args(args))
        })
        .collect();
    // `--scenario-opts SCENARIO=ARGS` (repeatable): more `run` options for one scenario, ARGS as in
    // `--side-opts`: `--scenario-opts 'random=--conc;32'`, 32 random reads in flight
    let scenario_opts: Vec<(String, Vec<String>)> = a
        .raw("scenario-opts")
        .iter()
        .map(|s| {
            let (scenario, args) = s
                .split_once('=')
                .unwrap_or_else(|| fail(&format!("--scenario-opts {s}: SCENARIO=ARGS")));
            if !scenarios.iter().any(|run| run == scenario) {
                eprintln!("--scenario-opts {s}: this run does not read {scenario}");
            }
            (scenario.to_string(), split_args(args))
        })
        .collect();
    let mut meta = json!({
        "date": today(), "host": host(), "storage": storage, "profile": profile, "reps": reps,
        "libs": libs, "sides": a.list("sides"), "slides": names, "scenarios": scenarios, "threads": threads,
        "busy_threads": busy_threads, "variants": variants, "pin": pin, "multi": multi,
        "rotate_stride": stride, "pool_threads": a.get("pool-threads"), "perf": a.get("perf"),
        "side_opts": a.raw("side-opts"),
        "scenario_opts": a.raw("scenario-opts"),
        "perf_events": a.get("perf-events"), "perf_call_graph": perf_graph,
        "cpu": std::fs::read_to_string("/proc/cpuinfo").ok().and_then(|c| c.lines().find_map(|l| l.strip_prefix("model name").map(|m| m.trim_start_matches([' ', '\t', ':']).to_string()))),
        "kernel": std::fs::read_to_string("/proc/sys/kernel/osrelease").map(|s| s.trim().to_string()).ok(),
        "git": option_env!("LAMELLE_BENCH_GIT").unwrap_or(""),
        "malloc_conf": malloc_conf(),
        // which builds of the libraries are loaded (their version strings do not tell)
        "libs_note": std::env::var("LAMELLE_BENCH_LIBS_NOTE").unwrap_or_default(),
    });
    let meta_path = out.join(format!("meta-{storage}.json"));
    std::fs::write(&meta_path, serde_json::to_string_pretty(&meta).unwrap())
        .unwrap_or_else(|e| fail(&format!("{}: {e}", meta_path.display())));

    // tissue profiles first, in their own process (lamelle measures them)
    let mut prof = vec!["tissue".to_string(), "--storage".into(), storage.clone()];
    for n in names.iter().chain(&multi) {
        prof.extend(["--slide".into(), n.clone()]);
    }
    prof.extend(common.iter().cloned());
    eprintln!("tissue profiles -> {}", tissue.display());
    let _ = child(&prof, &[], timeout);

    // pixel checks, once (local files only)
    // --resume: what an interrupted matrix already did is not run again
    let resume = a.flag("resume");
    let written = |path: &Path| {
        if resume {
            std::fs::read_to_string(path).unwrap_or_default()
        } else {
            String::new()
        }
    };
    let verified = checks_done(&written(&verify));
    let measured = done_before(
        &written(&results),
        &[
            "rep", "side", "lib", "slide", "scenario", "threads", "storage", "variant",
        ],
        |_| true,
    );
    // pixels against OpenSlide, on the formats it reads (local files; in the bucket, each run
    // checks its own pixels, `run`'s pixel check)
    if !a.flag("no-verify") && !bucket {
        for name in &names {
            let Some(slide) = manifest.iter().find(|s| &s.format == name) else {
                continue;
            };
            if !slide.openslide {
                continue;
            }
            let reference = "openslide";
            for sc in scenarios.iter().filter(|s| *s != "multi") {
                // each build of a side is checked (two builds of lamelle: both), once
                let mut checked: Vec<(&String, &PathBuf)> = Vec::new();
                for ((side, exe), lib) in side_exes.iter().zip(&libs) {
                    if lib == reference || checked.contains(&(lib, exe)) {
                        continue;
                    }
                    checked.push((lib, exe));
                    let key = [side, lib, reference, name, sc]
                        .map(|v| json!(v).to_string())
                        .join("|");
                    if verified.contains(&key) {
                        continue;
                    }
                    let mut args = vec![
                        "verify",
                        "--lib",
                        lib,
                        "--ref",
                        reference,
                        "--slide",
                        name,
                        "--scenario",
                        sc,
                    ]
                    .into_iter()
                    .map(String::from)
                    .collect::<Vec<_>>();
                    args.extend(profile_args(&profile, sc));
                    args.extend(common.iter().cloned());
                    for mut v in child_of(exe, &args, &[], timeout) {
                        v["host"] = json!(host());
                        v["kind"] = json!("verify");
                        v["side"] = json!(side);
                        for (k, val) in [
                            ("lib", lib),
                            ("ref", &reference.to_string()),
                            ("slide", name),
                            ("scenario", sc),
                        ] {
                            if v.get(k).is_none() {
                                v[k] = json!(val);
                            }
                        }
                        eprintln!(
                            "  verify {side} {lib} vs {reference} {name} {sc}: {}",
                            [
                                "status",
                                "identical",
                                "close",
                                "different",
                                "geometry_differs",
                                "errors",
                                "max_mean_diff",
                                "reason"
                            ]
                            .iter()
                            .filter_map(|k| v.get(*k).map(|x| format!("{k}={x}")))
                            .collect::<Vec<_>>()
                            .join(" ")
                        );
                        append(&verify, &v);
                    }
                }
            }
        }
    }

    // the measurements
    let mut jobs: Vec<(String, Vec<String>, usize)> = Vec::new(); // (scenario, slides, threads)
    for name in &names {
        for sc in scenarios.iter().filter(|s| *s != "multi") {
            // `--all-threads`: viewer and random reads at every thread count too
            let ts: Vec<usize> =
                if sc.starts_with("scan") || sc.starts_with("levelscan") || a.flag("all-threads") {
                    threads.clone()
                } else {
                    vec![busy_threads]
                };
            for t in ts {
                jobs.push((sc.clone(), vec![name.clone()], t));
            }
        }
    }
    if scenarios.iter().any(|s| s == "multi") && multi.len() > 1 {
        jobs.push(("multi".into(), multi, busy_threads));
    }
    let total = reps * jobs.len() * libs.len() * variants.len();
    let mut done = 0;
    let started = Instant::now();
    for rep in 0..reps {
        for (sc, slides_of, t) in &jobs {
            let k = libs.len();
            let order_idx: Vec<usize> = (0..k).map(|i| (i + stride * rep) % k).collect();
            let order: Vec<&String> = order_idx.iter().map(|&i| &libs[i]).collect();
            for variant in &variants {
                for (pos, &side_idx) in order_idx.iter().enumerate() {
                    let lib = &&libs[side_idx];
                    let (side, exe) = &side_exes[side_idx];
                    done += 1;
                    let key = [
                        json!(rep),
                        json!(side),
                        json!(lib),
                        json!(slides_of.join("+")),
                        json!(sc),
                        json!(t),
                        json!(storage),
                        json!(variant),
                    ]
                    .map(|v| v.to_string())
                    .join("|");
                    if measured.contains(&key) {
                        continue;
                    }
                    // as many CPUs as the run's threads, or its decode pool when that is wider
                    // (`--pool-threads`: one reader scanning on a pool of 8 gets 8 CPUs)
                    let cpus = cpus_for(&pin, (*t).max(a.num("pool-threads", 0)));
                    let mut args = vec![
                        "run".to_string(),
                        "--lib".into(),
                        lib.to_string(),
                        "--scenario".into(),
                        sc.clone(),
                    ];
                    for s in slides_of {
                        args.extend(["--slide".into(), s.clone()]);
                    }
                    args.extend([
                        "--threads".into(),
                        t.to_string(),
                        "--rep".into(),
                        rep.to_string(),
                    ]);
                    args.extend([
                        "--storage".into(),
                        storage.clone(),
                        "--variant".into(),
                        variant.clone(),
                    ]);
                    if !cpus.is_empty() {
                        args.extend(["--cpus".into(), cpus.clone()]);
                    }
                    if variant == "dc" {
                        let dir = scratch().join(format!("dc-{}", std::process::id()));
                        let _ = std::fs::remove_dir_all(&dir);
                        args.extend(["--disk-cache".into(), dir.display().to_string()]);
                    }
                    args.extend(profile_args(&profile, sc));
                    args.extend(common.iter().cloned());
                    for (_, extra) in scenario_opts.iter().filter(|(name, _)| name == sc) {
                        args.extend(extra.iter().cloned());
                    }
                    for (_, extra) in side_opts
                        .iter()
                        .filter(|(name, _)| name == side || name == *lib)
                    {
                        args.extend(extra.iter().cloned());
                    }
                    if let Some(d) = &dump_dir {
                        let file = format!(
                            "{side}-{}-{sc}-{t}t-r{rep}-{variant}.csv",
                            slides_of.join("+")
                        );
                        args.extend(["--dump".into(), d.join(file).display().to_string()]);
                    }
                    let env = vec![
                        ("NUM_THREADS".to_string(), t.to_string()),
                        ("MALLOC_CONF".to_string(), malloc_conf()),
                        ("_RJEM_MALLOC_CONF".to_string(), malloc_conf()),
                    ];
                    eprintln!(
                        "[{done}/{total} {:.0} min] rep {rep} {lib} {side} {} {sc} {t}t {storage} {variant}",
                        started.elapsed().as_secs_f64() / 60.0,
                        slides_of.join("+")
                    );
                    let (exe, args) = match &perf_dir {
                        None => (exe.clone(), args),
                        Some(d) => {
                            let file = format!(
                                "{side}-{}-{sc}-{t}t-r{rep}-{variant}.data",
                                slides_of.join("+")
                            );
                            let mut wrapped: Vec<String> = vec!["record".into(), "-q".into()];
                            if perf_events.is_empty() {
                                wrapped.extend(["-e", "cpu-clock", "-F", "999"].map(String::from));
                            } else {
                                for e in &perf_events {
                                    wrapped.extend(["-e".to_string(), e.clone()]);
                                }
                            }
                            if perf_graph {
                                wrapped.push("-g".into());
                            }
                            wrapped.push("-o".into());
                            wrapped.push(d.join(file).display().to_string());
                            wrapped.push("--".into());
                            wrapped.push(exe.display().to_string());
                            wrapped.extend(args);
                            (PathBuf::from("perf"), wrapped)
                        }
                    };
                    for mut v in child_of(&exe, &args, &env, timeout) {
                        v["host"] = json!(host());
                        v["order"] = json!(order.iter().position(|l| l == lib));
                        v["side"] = json!(side);
                        v["slot"] = json!(pos);
                        for (key, val) in [
                            ("lib", json!(lib)),
                            ("slide", json!(slides_of.join("+"))),
                            ("scenario", json!(sc)),
                            ("threads", json!(t)),
                            ("rep", json!(rep)),
                            ("storage", json!(storage)),
                            ("variant", json!(variant)),
                            ("kind", json!("run")),
                        ] {
                            if v.get(key).is_none() {
                                v[key] = val;
                            }
                        }
                        progress(&v);
                        append(&results, &v);
                    }
                }
            }
        }
    }
    meta["elapsed_min"] = json!((started.elapsed().as_secs_f64() / 60.0).round());
    let _ = std::fs::write(&meta_path, serde_json::to_string_pretty(&meta).unwrap());
    report::write(&out);
    eprintln!("results: {}", out.display());
}

/// The allocator settings of every run (jemalloc, as a tile server): freed memory goes back
/// to the system within a second, so steady-state memory is the library's, not the allocator's.
fn malloc_conf() -> String {
    std::env::var("LAMELLE_BENCH_MALLOC_CONF")
        .unwrap_or_else(|_| "background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:1000".into())
}

/// The options of a `--side-opts` or `--scenario-opts`: separated by `;`, or by spaces where no shell
/// splits them.
fn split_args(args: &str) -> Vec<String> {
    args.split(|c: char| c == ';' || c.is_whitespace())
        .filter(|a| !a.is_empty())
        .map(String::from)
        .collect()
}
