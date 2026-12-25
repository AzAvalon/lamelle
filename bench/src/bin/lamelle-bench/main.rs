//! `lamelle-bench`: the benchmark suite of lamelle against OpenSlide, in one binary that
//! runs one measurement (`run`), a whole matrix of them in child processes (`matrix`), checks
//! pixels against a reference library (`verify`), and turns results into tables and charts (`report`) and a
//! pass/fail regression check against a baseline (`check`). CI: `.github/workflows/bench.yml`
//! (BENCH.md, "How we benchmark").
//!
//! ```text
//! lamelle-bench run --lib lamelle --slide svs --scenario scan --tile 512 --mpp 4 --threads 8
//! lamelle-bench run --lib openslide --slide ndpi --scenario viewer --threads 8 --cpus 12-19
//! lamelle-bench run --lib lamelle --slide svs --storage bucket --bucket s3://slides --scenario random
//! lamelle-bench matrix --out bench/runs/2026-10-18-host --reps 3 --threads 1,8
//! lamelle-bench report bench/runs/2026-10-18-host
//! lamelle-bench check --baseline bench/baseline.json --current bench/runs/x/summary.json
//! ```
//!
//! Every measurement is one process: memory numbers belong to one library, and each library's
//! pools are sized once, when they start. Output: one JSON object per line on stdout.

#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

mod args;
mod check;
mod exec;
mod lamelle_opts;
mod markdown;
mod matrix;
mod pixcheck;
mod procstat;
mod record;
mod report;
mod run;
mod same;
mod spec;
mod svg;
mod tissue;
mod verify;
mod workload;

use args::{Args, fail};
use record::records_only_on_stdout;

const USAGE: &str = "usage: lamelle-bench <run|matrix|verify|tissue|report|check> [options]
  run     --lib lamelle|openslide|fastslide --slide NAME|PATH|URL [--slide ...] --scenario scan|scanT@MPP|viewer|random|multi
          [--tile T --mpp M --window W] [--users 8 --inflight 6 --points 6] [--tiles 3000]
          [--threads N] [--pool-threads N] [--dump FILE] [--storage fs|bucket] [--bucket s3://bucket] [--disk-cache DIR] [--cache-bytes B]
          [--passes cold,warm,reopen] [--max-seconds S] [--cpus 12-19] [--seed 1] [--tissue-dir DIR]
          [--os key=value,...]   (lamelle object-store settings: merge_queued, max_requests, block_bytes, max_ahead_bytes, open_traces, ...)
          [--api blocking|async [--conc N] [--async-workers 4]]   (lamelle: its async API, N reads in flight)
  matrix  [--libs ...] [--slides ...] [--scenarios ...] [--threads 1,8] [--storage fs|bucket] [--variants plain,dc]
          [--reps 3] [--profile quick|full] [--pin auto|none|LIST] [--out DIR] [--no-verify] [--resume]
          [--scenario-opts SCENARIO=ARGS]   (more `run` options for one scenario, separated by `;`: random=--conc;32; repeatable)
          [--all-threads]   (viewer and random reads at every --threads count, not only the largest)
          [--sides NAME=EXE,...] [--rotate-stride S] [--pool-threads N] [--dump DIR] [--perf DIR [--perf-events LIST] [--perf-call-graph]]
          scenarios: scan512@4, scan224@0.5, viewer, random, multi; random224, viewer224: other tile sizes
  verify  --lib lamelle --ref openslide --slide NAME --scenario ... [--tiles-checked 16] [--seed 1]
          [--against FILE]   (the sample checked against the stored hashes of a reference file)
  tissue  --slide NAME [--slide ...] [--storage bucket]
  report  DIR [DIR ...]            -> DIR/summary.json, DIR/README.md, DIR/charts/ (SVG)
          [--charts OUT]           (the directories merged, e.g. one per shard: OUT/ charts only)
  check   --baseline FILE --current FILE [--threshold 0.15] [--latency-threshold 0.25] [--p99-threshold 0.25]
          [--requests-threshold 0.05] [--memory-threshold 0.20] [--libs lamelle]
A run of openslide or fastslide first checks, in a child process, that it reads the same image as lamelle
(the same rectangle of the same level, or levels of the same size; pixels close): else its records are `not_comparable`, nothing timed.
Environment: LAMELLE_TEST_DATA (slides), LAMELLE_BENCH_SLIDES (manifest), LAMELLE_BENCH_BUCKET and AWS_* (S3),
LAMELLE_BENCH_SCRATCH (tissue profiles, disk caches).";

fn main() {
    let mut argv = std::env::args().skip(1);
    let cmd = argv.next().unwrap_or_default();
    let a = Args::parse(argv);
    // first: every thread started later (the libraries' pools) inherits the CPU set
    if let Some(cpus) = a.get("cpus").filter(|c| !c.is_empty())
        && let Err(e) = procstat::pin(&procstat::parse_cpus(cpus))
    {
        fail(&format!("--cpus {cpus}: {e}"));
    }
    if cmd == "run" || cmd == "verify" || cmd == "same-image" {
        records_only_on_stdout();
    }
    match cmd.as_str() {
        "run" => run::cmd_run(&a),
        "verify" => verify::cmd_verify(&a),
        // the same-image check of a run (`same.rs`), started by `run` itself
        "same-image" => same::cmd(&a),
        "tissue" => tissue::cmd_tissue(&a),
        "matrix" => matrix::cmd(&a),
        "report" => report::cmd_report(&a),
        "check" => std::process::exit(check::cmd_check(&a)),
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}
