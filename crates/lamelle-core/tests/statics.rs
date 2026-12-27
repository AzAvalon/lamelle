//! Invariant I6 (ARCHITECTURE.md, invariants): all state belongs to a value. `Engine::global()` is the only
//! static that holds state; the other statics are per-thread scratch buffers, constant tables
//! and test switches, listed here by file and name. A new static fails this test.

use std::path::Path;

/// Every static of `src/` allowed, as (path under `src/`, name).
const ALLOWED: &[(&str, &str)] = &[
    // the default engine
    ("api/global/native.rs", "GLOBAL"),
    ("api/global/browser.rs", "GLOBAL"),
    // held while the default engine starts
    ("api/global/native.rs", "STARTING"),
    // per-thread decode scratch
    ("codecs/jpeg/decode.rs", "SCRATCH"),
    // per-thread decoders, which keep their tables and working memory between tiles
    ("codecs/jpeg/rust.rs", "DECODER"),
    ("codecs/j2k/rust.rs", "DECODER"),
    ("codecs/jpegxr.rs", "DECODER"),
    ("codecs/zstandard.rs", "DECODER"),
    ("formats/isyntax/hulsken.rs", "SCRATCH"),
    ("formats/isyntax/pyramid.rs", "SCRATCH"),
    ("formats/isyntax/pyramid.rs", "PLANES"),
    // constant tables
    ("codecs/crc32c.rs", "TABLES"),
    ("formats/isyntax/hulsken.rs", "BYTE"),
    ("formats/registry.rs", "DEFAULT"),
    ("formats/registry.rs", "TWO"),
    ("formats/registry.rs", "TEST_OPTIONS"),
    // per-thread decode memory: the codestreams whose region decode failed (bounded)
    ("codecs/j2k/codestream.rs", "REFUSED"),
    // Thread-to-shard selection and browser clock, never engine totals.
    ("core/telemetry/mod.rs", "SHARD"),
    ("core/telemetry/mod.rs", "NEXT_SHARD"),
    ("core/telemetry/browser.rs", "CLOCK"),
    // per-thread test switches and counters (`#[cfg(test)]`)
    ("codecs/j2k/codestream.rs", "FAIL_NATIVE"),
    ("codecs/j2k/codestream.rs", "NATIVE_TRIES"),
    ("codecs/jpegxr.rs", "FAIL_REGIONS"),
    ("codecs/jpegxr.rs", "FALLBACKS"),
    ("core/exec/canvas.rs", "SWEPT_EDGES"),
    ("core/exec/part.rs", "PART_BOX_RUNS"),
    ("core/exec/produce.rs", "CACHE_HIT_RUNS"),
    ("core/exec/produce.rs", "AWAITED_VISITS"),
];

/// The names of the statics declared in `text`, outside line comments: the word after
/// `static` (after `mut` or `ref`, on the same line or the next), any case. A static a macro
/// declares from its arguments is its `$name`. A text scan, not a parser: a static a macro
/// makes without the word `static` in this crate is not seen.
fn statics(text: &str) -> Vec<String> {
    let code: Vec<&str> = text
        .lines()
        .map(|line| line.split("//").next().unwrap_or(""))
        .collect();
    let mut words = code.iter().flat_map(|line| line.split_whitespace());
    let mut found = Vec::new();
    while let Some(w) = words.next() {
        if w != "static" {
            continue;
        }
        let mut name = words.next().unwrap_or("");
        if name == "mut" || name == "ref" {
            name = words.next().unwrap_or("");
        }
        let ident: String = name
            .chars()
            .enumerate()
            .take_while(|&(i, c)| c.is_alphanumeric() || c == '_' || (i == 0 && c == '$'))
            .map(|(_, c)| c)
            .collect();
        if !ident.is_empty() {
            found.push(ident);
        }
    }
    found
}

fn walk(dir: &Path, root: &Path, out: &mut Vec<(String, String)>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            walk(&path, root, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let text = std::fs::read_to_string(&path).unwrap();
            for name in statics(&text) {
                out.push((rel.clone(), name));
            }
        }
    }
}

#[test]
fn no_static_outside_the_allow_list() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut found = Vec::new();
    walk(&root, &root, &mut found);
    let extra: Vec<_> = found
        .iter()
        .filter(|(file, name)| !ALLOWED.iter().any(|(f, n)| f == file && n == name))
        .collect();
    assert!(
        extra.is_empty(),
        "statics outside the allow-list: {extra:?}"
    );
    let stale: Vec<_> = ALLOWED
        .iter()
        .filter(|(f, n)| !found.iter().any(|(file, name)| f == file && n == name))
        .collect();
    assert!(
        stale.is_empty(),
        "allow-list entries naming no static: {stale:?}"
    );
}

#[test]
fn the_scan_finds_a_static() {
    let text = "fn f() {\n    thread_local! {\n        static SHARD: Cell<usize> = 0;\n    }\n    \
                static NEXT: AtomicUsize = AtomicUsize::new(0); // a static\n}\n\
                fn g(_: &'static str) {}\n";
    assert_eq!(statics(text), ["SHARD", "NEXT"]);
}

#[test]
fn the_scan_finds_statics_of_any_form() {
    let text = "static shard: usize = 0;\n\
                pub(crate) static mut Count: u32 = 0;\n\
                lazy_static! { static ref TABLE: Vec<u8> = vec![]; }\n\
                static\n    SPLIT: u8 = 0;\n\
                macro_rules! m { ($name:ident) => { static $name: u8 = 0; }; }\n\
                fn f<T: 'static>(_: &'static str) {} // static NOT_CODE\n";
    assert_eq!(statics(text), ["shard", "Count", "TABLE", "SPLIT", "$name"]);
}
