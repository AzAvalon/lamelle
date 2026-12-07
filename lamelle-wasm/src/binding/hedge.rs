//! Hedged requests: a GET still unanswered after the 95th percentile of the latencies of
//! requests of its size gets a twin, and the first answer wins (the browser's counterpart of
//! the store adapter's hedging). Within a budget, so a slow server is not sent twice as much.

use std::{cell::RefCell, collections::VecDeque};

/// Latencies a size class needs before its requests are hedged: early in a viewer session (a
/// worker's first few dozen block GETs). The p95 is the nearest rank, `ceil(0.95 n)`: from 20
/// latencies on it is not the slowest one, so one stalled answer does not set the delay; 24
/// leaves one more answer of margin (the second slowest of 24 at the warm-up, the 3rd of 41).
const SAMPLES: usize = 24;
const _: () = assert!(
    SAMPLES >= 20,
    "under 20 latencies the nearest-rank p95 is the slowest"
);
/// Latencies kept per class, the newest.
const WINDOW: usize = 256;
/// No hedge sooner than this, whatever the p95, in milliseconds.
const MIN_MS: f64 = 10.0;
/// At most one hedge per this many requests.
const BUDGET: u64 = 20;
/// Requests from this many bytes to [`LARGE_END`] share one size class: the store's 1-2 MiB
/// block GETs warm up together.
const LARGE: u64 = 1 << 20;
/// The end (excluded) of the shared class: larger GETs (a whole small file, merged reads) are
/// rare and slower than a block, so they keep a class per power of two, as under [`LARGE`],
/// and are hedged only once one of those classes has its own [`SAMPLES`].
const LARGE_END: u64 = 1 << 22;
/// Size classes: one per power of two of a request's length, up to 2^39 bytes, those from
/// [`LARGE`] to [`LARGE_END`] in one ([`LARGE`]'s).
const CLASSES: usize = 40;

/// The latency model of one engine.
pub(crate) struct Hedge {
    inner: RefCell<Model>,
}

struct Model {
    classes: Vec<VecDeque<f64>>,
    sent: u64,
    hedged: u64,
}

fn class(len: u64) -> usize {
    let len = if (LARGE..LARGE_END).contains(&len) {
        LARGE
    } else {
        len
    };
    let bits = 64 - len.max(1).leading_zeros() as usize;
    bits.min(CLASSES - 1)
}

impl Hedge {
    pub(crate) fn new() -> Hedge {
        Hedge {
            inner: RefCell::new(Model {
                classes: vec![VecDeque::new(); CLASSES],
                sent: 0,
                hedged: 0,
            }),
        }
    }

    /// Counts a request sent.
    pub(crate) fn sent(&self) {
        self.inner.borrow_mut().sent += 1;
    }

    /// How long a request of `len` bytes waits for its answer before its twin is sent, in
    /// milliseconds; `None` before its class has [`SAMPLES`] latencies.
    pub(crate) fn delay(&self, len: u64) -> Option<f64> {
        let m = self.inner.borrow();
        let c = &m.classes[class(len)];
        if c.len() < SAMPLES {
            return None;
        }
        let mut v: Vec<f64> = c.iter().copied().collect();
        v.sort_by(f64::total_cmp);
        let at = (v.len() * 95).div_ceil(100).saturating_sub(1);
        Some(v[at].max(MIN_MS))
    }

    /// Whether one more hedge stays within the budget; counts it if so.
    pub(crate) fn take(&self) -> bool {
        let mut m = self.inner.borrow_mut();
        if (m.hedged + 1) * BUDGET > m.sent + BUDGET {
            return false;
        }
        m.hedged += 1;
        true
    }

    /// The latency of an answered request of `len` bytes, in milliseconds.
    pub(crate) fn record(&self, len: u64, ms: f64) {
        if !ms.is_finite() || ms < 0.0 {
            return;
        }
        let mut m = self.inner.borrow_mut();
        let c = &mut m.classes[class(len)];
        if c.len() == WINDOW {
            c.pop_front();
        }
        c.push_back(ms);
    }

    /// Hedges sent.
    pub(crate) fn hedged(&self) -> u64 {
        self.inner.borrow().hedged
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1 MiB and 2 MiB block GETs warm one class up: hedged after [`SAMPLES`] of them, the
    /// one slowest answer of the warm-up not taken as the delay.
    #[test]
    fn large_ranges_warm_up_together() {
        let h = Hedge::new();
        for k in 0..SAMPLES - 1 {
            let len = if k % 2 == 0 { LARGE } else { 2 * LARGE };
            h.record(len, if k == 5 { 1500.0 } else { 30.0 + k as f64 });
        }
        assert_eq!(h.delay(LARGE), None);
        assert_eq!(h.delay(3 * LARGE), None);
        h.record(3 * LARGE, 31.0);
        let d = h.delay(LARGE).unwrap();
        assert_eq!(h.delay(2 * LARGE), Some(d));
        assert!((30.0..1500.0).contains(&d), "{d}");
        // smaller and much larger ranges: their own classes, not warmed up
        assert_eq!(h.delay(LARGE - 1), None);
        assert_eq!(h.delay(LARGE_END), None);
    }

    #[test]
    fn hedges_at_the_p95_of_its_class_within_the_budget() {
        let h = Hedge::new();
        for k in 0..SAMPLES - 1 {
            h.record(65536, 20.0 + (k % 10) as f64);
        }
        assert_eq!(h.delay(65536), None);
        h.record(65536, 400.0);
        let d = h.delay(65536).unwrap();
        assert!((20.0..400.0).contains(&d), "{d}");
        // another class: nothing known yet
        assert_eq!(h.delay(1 << 24), None);
        // fast answers: never sooner than MIN_MS
        let fast = Hedge::new();
        for _ in 0..SAMPLES {
            fast.record(100, 0.5);
        }
        assert_eq!(fast.delay(100), Some(MIN_MS));
        // one in twenty, the first at once
        let b = Hedge::new();
        assert!(b.take());
        assert!(!b.take());
        for _ in 0..BUDGET {
            b.sent();
        }
        assert!(b.take());
        assert!(!b.take());
        assert_eq!(b.hedged(), 2);
    }

    #[test]
    fn sizes_have_classes_and_odd_latencies_are_not_kept() {
        assert_eq!(class(0), class(1));
        assert_ne!(class(1000), class(100_000));
        // a power of two each under 1 MiB, one class from 1 MiB to 4 MiB (excluded), then a
        // power of two each again
        assert_ne!(class(LARGE / 2), class(LARGE / 2 - 1));
        assert_ne!(class(LARGE - 1), class(LARGE));
        assert_eq!(class(LARGE), class(2 * LARGE - 1));
        assert_eq!(class(LARGE), class(2 * LARGE));
        assert_eq!(class(LARGE), class(LARGE_END - 1));
        assert_ne!(class(LARGE_END - 1), class(LARGE_END));
        assert_eq!(class(LARGE_END), class(2 * LARGE_END - 1));
        assert_ne!(class(LARGE_END), class(2 * LARGE_END));
        let powers = 0..CLASSES - 2;
        let n = powers.len();
        let classes: std::collections::HashSet<usize> = powers.map(|b| class(1 << b)).collect();
        assert_eq!(
            classes.len(),
            n - 1,
            "2 MiB shares 1 MiB's class, no other two do"
        );
        assert_eq!(class(u64::MAX), CLASSES - 1);
        let h = Hedge::new();
        for _ in 0..SAMPLES {
            h.record(10, f64::NAN);
            h.record(10, -1.0);
        }
        assert_eq!(h.delay(10), None);
    }
}
