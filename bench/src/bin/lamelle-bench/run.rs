//! `run`: one library, one scenario, one thread count, timed and measured.

use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use lamelle_bench::{
    Library,
    backend::{clear_caches, lamelle_slide},
};
use serde_json::{Value, json};

use crate::{
    args::{Args, fail},
    exec,
    lamelle_opts::LamelleSettings,
    pixcheck, procstat,
    record::{base_record, emit, round},
    same,
    spec::{Scenario, Storage, not_applicable, open, specs},
    tissue::{profile, tissue_dir},
    workload::{Profile, plan_digest},
};

/// How the workload calls the library.
#[derive(Clone, Copy)]
enum Api {
    /// The blocking API, one thread per read in flight.
    Blocking,
    /// The async API of lamelle: `conc` reads in flight per session, on
    /// `workers` runtime threads.
    Async { conc: Option<usize>, workers: usize },
}

/// The threads that read, made once per run and used by every pass.
enum Pool {
    /// The blocking API's reader threads.
    Threads(exec::Readers),
    /// The async API's runtime, and its reads in flight per session (`--conc`).
    Async(tokio::runtime::Runtime, Option<usize>),
}

/// `run`: one library, one scenario, one thread count; one record per pass.
pub fn cmd_run(a: &Args) {
    let library = Library::from_name(a.get("lib").unwrap_or("lamelle"))
        .unwrap_or_else(|| fail("--lib: lamelle, openslide or fastslide (feature fastslide)"));
    let threads: usize = a.num("threads", 1);
    // `--pool-threads N`: the libraries' decode pools (default: as many as the readers), for a
    // few readers on a wider pool (e.g. one reader, a pool of 8)
    let pool_threads: usize = a.num("pool-threads", threads);
    let storage = match a.get("storage").unwrap_or("fs") {
        "fs" => Storage::Fs,
        "bucket" => Storage::Bucket,
        s => fail(&format!("--storage {s}: fs or bucket")),
    };
    let cache_bytes: usize = a.num("cache-bytes", lamelle_bench::CACHE_BYTES);
    let disk_cache = a.get("disk-cache").map(PathBuf::from);
    // engine settings for A/B runs: `--os merge_queued=false,max_requests=32` (`lamelle_opts.rs`),
    // `--tuning fan_out=off` (its tuning switches), `--disk-cache DIR`: lamelle only
    let os = a.all("os");
    let tuning = a.all("tuning");
    let lamelle_settings = if library == Library::Lamelle {
        Some(
            LamelleSettings::parse(&os, &tuning, disk_cache.as_deref())
                .unwrap_or_else(|e| fail(&e)),
        )
    } else {
        if !tuning.is_empty() || !os.is_empty() || disk_cache.is_some() {
            fail("--os, --tuning, --disk-cache: lamelle only");
        }
        None
    };
    lamelle_bench::setup_full(pool_threads, cache_bytes, |b| match lamelle_settings {
        Some(s) => s.apply(b),
        None => b,
    });
    let lamelles = library == Library::Lamelle;
    let scenario = Scenario::from_args(a);
    let specs = specs(a, storage);
    if !matches!(scenario, Scenario::Multi { .. }) && specs.len() > 1 {
        fail("several --slide values: --scenario multi");
    }
    let mut base = base_record(a, library, &specs, &scenario, storage, threads);
    base.insert("kind".into(), json!("run"));
    base.insert("pool_threads".into(), json!(pool_threads));
    base.insert("disk_cache".into(), json!(disk_cache.is_some()));
    base.insert("os".into(), json!(os.join(",")));
    base.insert("tuning".into(), json!(tuning.join(",")));
    // `--api async`: the async API of lamelle, `--conc` reads in flight per
    // session (default: as many as the blocking run's threads) on `--async-workers` runtime
    // threads (default 4)
    let api = match a.get("api").unwrap_or("blocking") {
        "blocking" => Api::Blocking,
        "async" if lamelles => Api::Async {
            conc: a.get("conc").map(|_| a.num("conc", 0)),
            workers: a.num("async-workers", 4),
        },
        "async" => fail("--api async: lamelle only"),
        v => fail(&format!("--api {v}: blocking or async")),
    };
    base.insert("api".into(), json!(a.get("api").unwrap_or("blocking")));
    if let Api::Async { conc, workers } = api {
        base.insert("conc".into(), json!(conc));
        base.insert("async_workers".into(), json!(workers));
    }
    if let Some(why) = specs
        .iter()
        .find_map(|s| not_applicable(library, s, storage))
    {
        base.insert("status".into(), json!("n/a"));
        base.insert("reason".into(), json!(why));
        emit(base);
        return;
    }
    let tissue = tissue_dir(a);
    let profiles: Vec<Profile> = match specs.iter().map(|s| profile(s, &tissue)).collect() {
        Ok(p) => p,
        Err(e) => {
            base.insert("status".into(), json!("error"));
            base.insert("reason".into(), json!(format!("profile: {e}")));
            emit(base);
            return;
        }
    };
    let passes = a.list("passes");
    let passes = if passes.is_empty() {
        vec!["cold".to_string(), "warm".to_string()]
    } else {
        passes
    };
    // another library than lamelle must read the same image as lamelle (the same rectangle of
    // the same level, or levels of the same size; pixels close to lamelle's: `same_image.rs`), checked before anything is timed; else the cell is
    // not comparable (or an error, when the check cannot run), and it is not timed
    if library != Library::Lamelle {
        let run_args: Vec<String> = std::env::args().skip(2).collect();
        match same::in_child(&run_args) {
            Ok(v) => {
                base.insert(
                    "same_image".into(),
                    v.get("slides").cloned().unwrap_or(Value::Null),
                );
            }
            Err(not_timed) => {
                for pass in &passes {
                    let mut m = base.clone();
                    m.insert("pass".into(), json!(pass));
                    m.insert("status".into(), json!(not_timed.status));
                    m.insert("reason".into(), json!(not_timed.reason));
                    emit(m);
                }
                return;
            }
        }
    }
    let seed = a.num("seed", 1);
    let wl = scenario.workload(&profiles, specs[0].slide.centre, threads, seed);
    let deadline = Duration::from_secs_f64(a.num("max-seconds", 600.0));
    let files: Vec<PathBuf> = if storage == Storage::Fs {
        specs.iter().flat_map(|s| s.slide.local_files()).collect()
    } else {
        Vec::new()
    };
    // `--dump FILE`: one CSV line per read of the blocking API (pass, iteration, session, view,
    // index in the view, level, x, y, w, h, ms), to look at a read against the other runs of
    // the same request (to measure the p99)
    let mut dump = a.get("dump").map(|p| {
        if matches!(api, Api::Async { .. }) {
            fail("--dump: blocking API only");
        }
        std::io::BufWriter::new(
            std::fs::File::create(p).unwrap_or_else(|e| fail(&format!("--dump {p}: {e}"))),
        )
    });
    // the reader threads (or the async API's runtime) first, once for every pass and every
    // repeat, before the engine and the slides: as a tile server's threads, they keep their
    // allocator arenas from one pass to the next (see `exec`)
    let pool = match api {
        Api::Blocking => Pool::Threads(exec::Readers::new(wl.inflight * wl.sessions.len())),
        Api::Async { conc, workers } => Pool::Async(exec::async_runtime(workers), conc),
    };
    // lamelle's engine is made before anything is timed (`clear_caches` empties
    // its caches before every iteration)
    if library == Library::Lamelle {
        lamelle_bench::lamelle_engine();
    }
    let rss_base = procstat::status_mib("VmRSS");
    // a pass repeats the workload (slides reopened, caches emptied, the page cache dropped again
    // when cold) until it has read for `min-seconds`: short scans of fast libraries take tens of
    // milliseconds. Object stores read once: a second iteration would find lamelle's fetch caches
    // warm.
    let min_s: f64 = if storage == Storage::Bucket {
        0.0
    } else {
        a.num("min-seconds", 2.0)
    };
    let max_iterations: usize = a.num("max-iterations", 50);
    // the records of the passes, written once the pixel check after them has run
    let mut records = Vec::new();
    for (k, pass) in passes.iter().enumerate() {
        let mut m = base.clone();
        m.insert("pass".into(), json!(pass));
        // with a disk cache, the background fill an earlier pass started (a small object
        // fetched whole onto disk, readahead's chunks being written) ends before this pass is
        // timed: else its CPU and requests count against the first reads of the next pass (a
        // one-tile scan paid twice its own CPU)
        if disk_cache.is_some() && k > 0 {
            // what the store sent and wrote while waiting: (requests, bytes requested, bytes on
            // disk, bytes not kept)
            let counts = || {
                let now = StoreTotals::now();
                (now.requests, now.bytes, now.disk_bytes, now.disk_skipped)
            };
            let (before, cpu0) = (counts(), procstat::cpu_s());
            let waited = settle(
                counts,
                Duration::from_millis(10),
                Duration::from_millis(100),
                Duration::from_secs(60),
            );
            let (after, cpu) = (counts(), procstat::cpu_s() - cpu0);
            // the fill is counted here, in no pass: its requests, bytes and CPU
            m.insert(
                "dc_settle_ms".into(),
                json!(round(waited.as_secs_f64() * 1e3, 1)),
            );
            m.insert(
                "dc_settle_requests".into(),
                json!(after.0.saturating_sub(before.0)),
            );
            m.insert(
                "dc_settle_mib".into(),
                json!(round(procstat::mib(after.1.saturating_sub(before.1)), 2)),
            );
            m.insert(
                "dc_settle_disk_mib".into(),
                json!(round(procstat::mib(after.2.saturating_sub(before.2)), 2)),
            );
            m.insert("dc_settle_cpu_ms".into(), json!(round(cpu * 1e3, 2)));
        }
        // what earlier work left on the run's engine: no open before the first pass (tissue
        // profiles and pixel checks use an engine of their own), and its disk cache's bytes
        m.insert("run_opens_before".into(), json!(lamelle_slide::run_opens()));
        m.insert(
            "dc_on_disk_at_start_mib".into(),
            json!(round(procstat::mib(StoreTotals::now().disk_bytes), 1)),
        );
        // CPU (getrusage), the peak (VmHWM, reset here) and the anonymous memory sampled are the
        // whole process's, whichever thread reads: with the readers kept from pass to pass, a
        // pass's peak starts from what the passes before left resident (their freed memory the
        // allocator keeps, the readers' stacks), as it did when their memory sat in the arenas
        // of finished readers
        procstat::reset_peak();
        let sampler = procstat::AnonSampler::start();
        let disk0 = procstat::disk_read_ops();
        let next_pass0 = StoreTotals::now();
        let io0 = procstat::storage_read_bytes();
        let mut out = exec::Outcome::default();
        let (mut cpu, mut opens, mut iterations) = (0.0, Vec::new(), 0);
        let (mut ttft_s, mut anon_open, mut anon_steady) = (0.0, 0.0, 0.0);
        let (mut opened_fetch, mut os_reads) = ((0, 0), 0);
        // second GETs sent for slow ones while the tiles were read, by the library's own count
        let mut hedges = 0;
        // fetches lamelle's store started ahead of the reads
        let mut prefetches = 0;
        // GET requests and the bytes they returned, from lamelle's store's counters
        let mut fetched = (0, 0);
        let mut planned = 0;
        // the kernel ids of the reader threads of the first iteration: the same in every pass
        // (`exec`), which the record shows
        let mut reader_tids = Vec::new();
        let started = Instant::now();
        while iterations == 0
            || (out.wall_s < min_s && iterations < max_iterations && !out.truncated)
        {
            // `reopen`: the slides opened again with the caches the pass before left (an
            // application whose handle cache let them go): what opening them again costs
            if pass != "reopen" {
                clear_caches();
            }
            if pass == "cold" && !files.is_empty() {
                let left = procstat::drop_page_cache(&files);
                m.insert("page_cache_left".into(), json!(round(left, 4)));
            }
            let anon0 = procstat::anon_mib();
            let store0 = StoreTotals::now();
            let t_open = Instant::now();
            let mut backends = Vec::new();
            for s in &specs {
                match open(library, s, storage, specs.len()) {
                    Ok(b) => backends.push(b),
                    Err(e) => {
                        m.insert("status".into(), json!("error"));
                        m.insert("reason".into(), json!(format!("open: {e}")));
                        sampler.stop();
                        records.push(m);
                        records.into_iter().for_each(emit);
                        return;
                    }
                }
            }
            let open_s = t_open.elapsed().as_secs_f64();
            opens.push(open_s);
            let store1 = StoreTotals::now();
            let o = store1.since(store0);
            let opened = (o.requests, o.bytes);
            let levels: Vec<_> = backends.iter().map(|b| b.levels()).collect();
            let reads = Arc::new(wl.regions(&levels));
            if iterations == 0 {
                planned = reads.iter().flatten().map(Vec::len).sum();
                anon_open = procstat::anon_mib() - anon0;
                opened_fetch = opened;
                m.insert("plan".into(), json!(plan_digest(&reads)));
                if let Some(&(_, r)) = reads.iter().flatten().flatten().next() {
                    m.insert(
                        "first_read".into(),
                        json!(format!("L{} {}x{}", r.level, r.w, r.h)),
                    );
                }
            }
            let cpu0 = procstat::cpu_s();
            let left = deadline.saturating_sub(started.elapsed());
            let o = match &pool {
                Pool::Threads(readers) => exec::run(readers, &backends, &reads, wl.inflight, left),
                Pool::Async(rt, conc) => {
                    exec::run_async(rt, &backends, &reads, conc.unwrap_or(wl.inflight), left)
                }
            };
            cpu += procstat::cpu_s() - cpu0;
            let store_reads = StoreTotals::now().since(store1);
            os_reads += store_reads.requests;
            prefetches += store_reads.prefetches;
            hedges += store_reads.hedges;
            anon_steady = procstat::anon_mib();
            if let Some(w) = dump.as_mut() {
                use std::io::Write;
                for &(s, v, i, ms) in &o.reads {
                    let r = reads[s][v][i].1;
                    writeln!(
                        w,
                        "{pass},{iterations},{s},{v},{i},{},{},{},{},{},{ms:.4}",
                        r.level, r.x, r.y, r.w, r.h
                    )
                    .unwrap_or_else(|e| fail(&format!("--dump: {e}")));
                }
            }
            fetched.0 += store_reads.requests;
            fetched.1 += store_reads.bytes;
            drop(backends);
            if iterations == 0 {
                ttft_s = open_s + o.first_read_s;
                reader_tids = o.reader_tids;
            }
            out.latency_ms.extend(o.latency_ms);
            out.view_ms.extend(o.view_ms);
            out.errors += o.errors;
            out.first_error = out.first_error.or(o.first_error);
            out.bytes_out += o.bytes_out;
            out.wall_s += o.wall_s;
            out.truncated |= o.truncated;
            iterations += 1;
        }
        let rss_peak = procstat::peak_rss_mib();
        let anon_peak = sampler.stop();
        // the disk cache, from the store's counters
        let dc = StoreTotals::now().since(next_pass0);
        let open_s = exec::quantile(&mut opens, 0.5);
        m.insert("iterations".into(), json!(iterations));

        let n = out.latency_ms.len().max(1) as f64;
        let mut lat = std::mem::take(&mut out.latency_ms);
        let mut views = std::mem::take(&mut out.view_ms);
        let tiles = lat.len();
        let fields = [
            (
                "status",
                json!(if out.errors == 0 { "ok" } else { "errors" }),
            ),
            ("tiles", json!(tiles)),
            ("planned", json!(planned)),
            ("readers", json!(wl.inflight * wl.sessions.len())),
            ("errors", json!(out.errors)),
            ("first_error", json!(out.first_error)),
            ("truncated", json!(out.truncated)),
            ("wall_s", json!(round(out.wall_s, 4))),
            ("tiles_per_s", json!(round(tiles as f64 / out.wall_s, 2))),
            (
                "lat_p50_ms",
                json!(round(exec::quantile(&mut lat, 0.50), 3)),
            ),
            (
                "lat_p95_ms",
                json!(round(exec::quantile(&mut lat, 0.95), 3)),
            ),
            (
                "lat_p99_ms",
                json!(round(exec::quantile(&mut lat, 0.99), 3)),
            ),
            ("lat_max_ms", json!(round(exec::quantile(&mut lat, 1.0), 3))),
            (
                "view_p50_ms",
                json!(round(exec::quantile(&mut views, 0.50), 2)),
            ),
            (
                "view_p95_ms",
                json!(round(exec::quantile(&mut views, 0.95), 2)),
            ),
            (
                "view_p99_ms",
                json!(round(exec::quantile(&mut views, 0.99), 2)),
            ),
            ("views", json!(views.len())),
            ("cpu_ms_per_tile", json!(round(cpu * 1e3 / n, 4))),
            ("cores_busy", json!(round(cpu / out.wall_s, 3))),
            (
                "open_ms",
                json!(round(open_s * 1e3 / specs.len() as f64, 3)),
            ),
            ("ttft_ms", json!(round(ttft_s * 1e3, 3))),
            ("rss_base_mib", json!(round(rss_base, 1))),
            ("reader_tids", json!(reader_tids)),
            ("rss_peak_mib", json!(round(rss_peak, 1))),
            ("anon_peak_mib", json!(round(anon_peak, 1))),
            (
                "anon_open_mib",
                json!(round(anon_open / specs.len() as f64, 2)),
            ),
            ("anon_steady_mib", json!(round(anon_steady, 1))),
            (
                "storage_read_mib",
                json!(round(
                    procstat::mib(procstat::storage_read_bytes() - io0),
                    1
                )),
            ),
            ("out_mib", json!(round(procstat::mib(out.bytes_out), 1))),
            (
                "disk_read_ops",
                json!(procstat::disk_read_ops().saturating_sub(disk0)),
            ),
        ];
        for (k, v) in fields {
            m.insert(k.into(), v);
        }
        if storage == Storage::Bucket {
            let s3 = [
                ("s3_open_requests", json!(opened_fetch.0)),
                (
                    "s3_open_mib",
                    json!(round(procstat::mib(opened_fetch.1), 2)),
                ),
                ("s3_requests", json!(fetched.0)),
                ("s3_mib", json!(round(procstat::mib(fetched.1), 2))),
                // the store's counters do not tell distinct bytes apart
                ("s3_unique_mib", json!(round(procstat::mib(fetched.1), 2))),
                ("s3_refetched_mib", json!(0.0)),
                (
                    "s3_requests_per_tile",
                    json!(round(fetched.0 as f64 / n, 3)),
                ),
                ("lamelle_requests", json!(os_reads)),
                ("s3_hedges", json!(hedges)),
                ("s3_prefetches", json!(prefetches)),
                ("lamelle_open_requests", json!(opened_fetch.0)),
                ("dc_hits", json!(dc.disk_hits)),
                (
                    "dc_hit_mib",
                    json!(round(procstat::mib(dc.disk_hit_bytes), 2)),
                ),
                (
                    "dc_on_disk_mib",
                    json!(round(procstat::mib(dc.disk_bytes), 1)),
                ),
                (
                    "dc_skipped_mib",
                    json!(round(procstat::mib(dc.disk_skipped), 1)),
                ),
            ];
            for (k, v) in s3 {
                m.insert(k.into(), v);
            }
        }
        records.push(m);
    }
    drop(pool);
    // the pixels of a sample, read as the run reads, against lamelle's own reads: after the
    // timed passes, on an engine of its own; a difference, or a check of nothing, makes every
    // record of the run an error (`--no-pixel-check` to skip)
    if library == Library::Lamelle && !a.flag("no-pixel-check") {
        let pixels = pixcheck::check(&specs, &wl, matches!(api, Api::Async { .. }))
            .unwrap_or_else(|e| json!({ "error": e }));
        let failed = pixcheck::verdict(&pixels);
        for m in &mut records {
            m.insert("pixels".into(), pixels.clone());
            if let Some(why) = &failed {
                m.insert("status".into(), json!("error"));
                m.insert("reason".into(), json!(why));
            }
        }
    }
    records.into_iter().for_each(emit);
}

/// What lamelle's store has done so far (zeros before its store is made): GET
/// requests, bytes asked for, hedges, prefetches started, disk-cache hits and their bytes,
/// bytes not kept on disk.
/// The counters only grow (emptying the caches keeps them): take differences.
#[derive(Clone, Copy, Debug, Default)]
struct StoreTotals {
    requests: u64,
    bytes: u64,
    hedges: u64,
    prefetches: u64,
    disk_hits: u64,
    disk_hit_bytes: u64,
    disk_bytes: u64,
    disk_skipped: u64,
}

impl StoreTotals {
    fn now() -> StoreTotals {
        lamelle_bench::current_lamelle_engine()
            .and_then(|e| e.stats().store)
            .map_or_else(StoreTotals::default, |s| StoreTotals {
                requests: s.requests,
                bytes: s.bytes_requested,
                hedges: s.hedges,
                prefetches: s.prefetches,
                disk_hits: s.disk_hits,
                disk_hit_bytes: s.disk_hit_bytes,
                disk_bytes: s.disk_bytes,
                disk_skipped: s.disk_skipped_bytes,
            })
    }

    /// What was done between `before` and `self` (the disk cache's size: `self`'s).
    fn since(self, before: StoreTotals) -> StoreTotals {
        StoreTotals {
            requests: self.requests - before.requests,
            bytes: self.bytes - before.bytes,
            hedges: self.hedges - before.hedges,
            prefetches: self.prefetches - before.prefetches,
            disk_hits: self.disk_hits - before.disk_hits,
            disk_hit_bytes: self.disk_hit_bytes - before.disk_hit_bytes,
            disk_bytes: self.disk_bytes,
            disk_skipped: self.disk_skipped - before.disk_skipped,
        }
    }
}

/// Waits until `sample` stays the same for `quiet` (looked at every `step`), `limit` at most;
/// how long it waited.
fn settle<T: PartialEq>(
    mut sample: impl FnMut() -> T,
    step: Duration,
    quiet: Duration,
    limit: Duration,
) -> Duration {
    let start = Instant::now();
    let (mut last, mut since) = (sample(), Instant::now());
    while since.elapsed() < quiet && start.elapsed() < limit {
        std::thread::sleep(step);
        let now = sample();
        if now != last {
            (last, since) = (now, Instant::now());
        }
    }
    start.elapsed()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn settle_waits_for_a_quiet_counter() {
        // the counter moves for its first 5 looks, then stays
        let looks = Cell::new(0u32);
        let waited = settle(
            || {
                looks.set(looks.get() + 1);
                looks.get().min(5)
            },
            Duration::from_millis(1),
            Duration::from_millis(20),
            Duration::from_secs(10),
        );
        assert!(looks.get() > 5, "looked {} times", looks.get());
        assert!(waited >= Duration::from_millis(20), "{waited:?}");
    }

    #[test]
    fn settle_gives_up_at_its_limit() {
        let looks = Cell::new(0u64);
        let waited = settle(
            || {
                looks.set(looks.get() + 1);
                looks.get()
            },
            Duration::from_millis(1),
            Duration::from_millis(50),
            Duration::from_millis(30),
        );
        assert!(waited < Duration::from_secs(5), "{waited:?}");
    }
}
