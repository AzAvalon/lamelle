//! The JSON records of runs and checks: one object per line on stdout.

use std::{
    fs::File,
    sync::{Mutex, OnceLock},
};

use lamelle_bench::Library;
use serde_json::{Map, Value, json};

use crate::{
    args::Args,
    spec::{Scenario, Spec, Storage},
};

/// Version of the JSON records.
const SCHEMA: u32 = 1;

/// Fields every record of a run has.
pub fn base_record(
    a: &Args,
    library: Library,
    specs: &[Spec],
    scenario: &Scenario,
    storage: Storage,
    threads: usize,
) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("schema".into(), json!(SCHEMA));
    m.insert("lib".into(), json!(library.name()));
    m.insert("lib_version".into(), json!(library.version()));
    m.insert("scenario".into(), json!(scenario.label()));
    let names: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
    m.insert("slide".into(), json!(names.join("+")));
    m.insert(
        "storage".into(),
        json!(if storage == Storage::Bucket {
            "bucket"
        } else {
            "fs"
        }),
    );
    m.insert("variant".into(), json!(a.get("variant").unwrap_or("")));
    m.insert("threads".into(), json!(threads));
    m.insert(
        "cache_mib".into(),
        json!(lamelle_bench::cache_bytes() >> 20),
    );
    m.insert("cpus".into(), json!(a.get("cpus").unwrap_or("")));
    m.insert(
        "git".into(),
        json!(option_env!("LAMELLE_BENCH_GIT").unwrap_or("")),
    );
    m.insert("rep".into(), json!(a.num("rep", 0)));
    m
}

/// Where records go: the process's stdout, kept for them alone ([`records_only_on_stdout`]).
static RECORDS: OnceLock<Mutex<File>> = OnceLock::new();

/// The C libraries print to stdout (OpenSlide's warnings, among others): their output is
/// sent to stderr, and records go to a duplicate of the original stdout, so that every line of
/// stdout is a record.
pub fn records_only_on_stdout() {
    use std::os::fd::FromRawFd;
    // SAFETY: dup returns a new descriptor, or -1
    let fd = unsafe { libc::dup(1) };
    // SAFETY: makes fd 1 a copy of fd 2 (no Rust object owns fd 1)
    if fd < 0 || unsafe { libc::dup2(2, 1) } < 0 {
        return;
    }
    // SAFETY: `fd` is the new descriptor from dup, owned by nothing else
    let _ = RECORDS.set(Mutex::new(unsafe { File::from_raw_fd(fd) }));
}

pub fn emit(m: Map<String, Value>) {
    use std::io::Write;
    let line = format!("{}\n", Value::Object(m));
    match RECORDS.get() {
        Some(f) => {
            let _ = f.lock().unwrap().write_all(line.as_bytes());
        }
        None => {
            let mut out = std::io::stdout().lock();
            let _ = out.write_all(line.as_bytes());
            let _ = out.flush();
        }
    }
}

pub fn round(v: f64, digits: i32) -> f64 {
    let f = 10f64.powi(digits);
    (v * f).round() / f
}
