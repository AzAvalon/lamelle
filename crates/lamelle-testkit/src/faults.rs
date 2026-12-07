//! Faults a test injects into reads of a slide's bytes, waiting for a condition, and the real
//! slides also kept in the slide bucket.

use std::time::Duration;

/// What a faulty ranged read does instead of answering its range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// An error (a 500 after the retries).
    Fail,
    /// The range announced, `n` bytes fewer in the body (a connection cut mid-body).
    Short(usize),
    /// The range announced, `n` bytes more in the body.
    Long(usize),
    /// The bytes `n` further in the object, and the range they are from (a server or proxy
    /// answering another range than the one asked, and saying so).
    Shift(u64),
    /// No answer until the test releases it.
    Hang,
    /// The answer after this long.
    Slow(Duration),
}

/// Waits up to `limit` for `done`.
pub fn wait_for(limit: Duration, what: &str, done: impl Fn() -> bool) {
    let t = std::time::Instant::now();
    while !done() {
        assert!(t.elapsed() < limit, "waited {limit:?} for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The real slides also read in place from `LAMELLE_TEST_BUCKET` (the slide bucket): paths under
/// `LAMELLE_TEST_DATA`, the same keys under `LAMELLE_TEST_BUCKET`, as in bench/slides.toml.
pub const BUCKET_SLIDES: &[&str] = &[
    "aperio/CMU-2.svs",
    "hamamatsu/OS-1.ndpi",
    "philips-tiff/Philips-2.tiff",
    "fmt/bif0.bif",
    "fmt/mrxs0.mrxs",
    "fmt/dcm0",
    "isyntax/v1.isyntax",
    "isyntax/v2.i2syntax",
    "fmt/scn0.scn",
    "fmt/vms0/CMU.vms",
    "fmt/vsi0.vsi",
    "trestle/CMU-1/CMU-1.tif",
    "czi/Zeiss-5-Uncompressed.czi",
];

/// The URL of `key` under `LAMELLE_TEST_BUCKET` ([`crate::slides::bucket_root`]).
pub fn bucket_url(key: &str) -> String {
    format!(
        "{}/{key}",
        crate::slides::bucket_root().trim_end_matches('/')
    )
}
