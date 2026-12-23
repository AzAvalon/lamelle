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
pub fn wait_for(limit: Duration, what: &str, mut done: impl FnMut() -> bool) {
    let t = std::time::Instant::now();
    while !done() {
        assert!(t.elapsed() < limit, "waited {limit:?} for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}
