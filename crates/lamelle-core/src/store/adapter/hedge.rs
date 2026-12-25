//! Hedged requests (`StoreOptions::hedge`): a GET still unanswered after the 95th percentile of
//! the recent GETs of its size sends a second, identical one, and the first answer wins. S3's
//! slowest requests (a slow server, a connection's queue) make the tail of a viewer's reads;
//! the second request rarely meets the same delay.
//!
//! Bounded: no second request without a free request slot (it never queues), at most one in
//! twenty requests, and none before a size class has seen enough requests to know its p95. The
//! latencies are the store's own: two engines learn apart.

use std::{
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use futures_util::future::{Either, select};

use super::parts::FreeSlots;
use crate::{
    core::{error::Result, sync::lock},
    store::flights::Lands,
};

/// Requests by size: below 64 KiB, then one class per doubling up to 8 MiB and more.
const CLASSES: usize = 9;
/// The latencies a class keeps (the last ones).
const KEPT: usize = 256;
/// Latencies a class needs before it hedges.
const MIN_SAMPLES: usize = 64;
/// No hedge sooner than this, whatever the p95.
const FLOOR: Duration = Duration::from_millis(10);
/// At most one hedge per this many requests.
const BUDGET: u64 = 20;

/// The latencies of the requests of one size class.
#[derive(Default)]
struct Class {
    /// The last latencies (µs), as a ring.
    ring: Mutex<(Vec<u32>, usize)>,
    /// Their p95 (µs), refreshed every 16 latencies; 0 until `MIN_SAMPLES`.
    p95_us: AtomicU32,
}

/// The latency model of one store: what makes a request slow, and how many hedges it sent.
#[derive(Default)]
pub(super) struct Latencies {
    class: [Class; CLASSES],
    sent: AtomicU64,
    hedged: AtomicU64,
}

fn class(len: u64) -> usize {
    usize::try_from((64 - len.max(1).leading_zeros()).saturating_sub(16))
        .unwrap_or(CLASSES - 1)
        .min(CLASSES - 1)
}

impl Latencies {
    /// The latency of a GET of `len` bytes that succeeded.
    pub(super) fn record(&self, len: u64, took: Duration) {
        self.sent.fetch_add(1, Ordering::Relaxed);
        let c = &self.class[class(len)];
        let us = u32::try_from(took.as_micros()).unwrap_or(u32::MAX);
        let mut g = lock(&c.ring);
        let (ring, next) = &mut *g;
        if ring.len() < KEPT {
            ring.push(us);
        } else {
            ring[*next] = us;
        }
        *next = (*next + 1) % KEPT;
        if ring.len() >= MIN_SAMPLES && (*next).is_multiple_of(16) {
            let mut v = ring.clone();
            drop(g);
            let k = v.len() * 95 / 100;
            let (_, p95, _) = v.select_nth_unstable(k);
            c.p95_us.store(*p95, Ordering::Relaxed);
        }
    }

    /// How long a GET of `len` bytes waits before its hedge (`None`: no hedge for this class
    /// yet).
    pub(super) fn delay(&self, len: u64) -> Option<Duration> {
        match self.class[class(len)].p95_us.load(Ordering::Relaxed) {
            0 => None,
            us => Some(Duration::from_micros(u64::from(us)).max(FLOOR)),
        }
    }

    /// Whether one more hedge stays within the budget; counts it if so.
    pub(super) fn take(&self) -> bool {
        let (sent, hedged) = (
            self.sent.load(Ordering::Relaxed),
            self.hedged.load(Ordering::Relaxed),
        );
        if (hedged + 1) * BUDGET > sent + BUDGET {
            return false;
        }
        self.hedged.fetch_add(1, Ordering::Relaxed);
        true
    }
}

/// The hedging of one client's requests: the store's latency model, and its request slots (the
/// store's, and the client's own when clients have a cap).
pub(super) struct Hedger {
    latencies: Arc<Latencies>,
    slots: Arc<FreeSlots>,
}

impl Hedger {
    pub(super) fn new(latencies: Arc<Latencies>, slots: Arc<FreeSlots>) -> Hedger {
        Hedger { latencies, slots }
    }

    /// `get()`, a GET of `len` bytes; when it is slower than the recent GETs of its size and a
    /// request slot is free, a second `get()` too: the first answer wins, the other is dropped
    /// (its request cancelled with it). A failure is no answer: the other request is waited for,
    /// and when both fail the error is the first request's. No second one once `lands` says that the
    /// readers are gone. Runs on the I/O runtime (its timer).
    pub(super) async fn run<T, F: Future<Output = Result<T>>>(
        &self,
        len: u64,
        lands: Option<&Lands>,
        get: impl Fn() -> F,
    ) -> Result<T> {
        let start = Instant::now();
        let first = pin!(get());
        let got = match self.latencies.delay(len) {
            None => first.await,
            Some(wait) => match select(first, pin!(tokio::time::sleep(wait))).await {
                Either::Left((got, _)) => got,
                Either::Right(((), first)) if lands.is_some_and(Lands::given_up) => first.await,
                Either::Right(((), first)) => {
                    match self.slots.take() {
                        Some((store, _slot)) if self.latencies.take() => {
                            store.limiter.count_hedge(len);
                            let meter = Arc::clone(store.limiter.meter());
                            drop(store);
                            match select(first, pin!(get())).await {
                                Either::Left((Ok(got), _)) => Ok(got),
                                Either::Left((Err(e), second)) => match second.await {
                                    Ok(got) => {
                                        meter.hedge_won();
                                        Ok(got)
                                    }
                                    Err(_) => Err(e),
                                },
                                Either::Right((Ok(got), _)) => {
                                    meter.hedge_won();
                                    Ok(got)
                                }
                                Either::Right((Err(_), first)) => first.await,
                            }
                        }
                        refused => {
                            // the place of the second request is another one's meanwhile
                            drop(refused);
                            first.await
                        }
                    }
                }
            },
        };
        if got.is_ok() {
            self.latencies.record(len, start.elapsed());
        }
        got
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use rstest::rstest;

    use super::*;
    use crate::{
        core::{error::Error, io::BoxFut, limits::Limits, task::Spawn},
        store::{Store, StoreOptions},
    };

    /// Size classes: under 64 KiB, then one per doubling, 8 MiB and more together.
    #[rstest]
    #[case::empty(0, 0)]
    #[case::one_byte(1, 0)]
    #[case::forty_kib(40 << 10, 0)]
    #[case::just_under_64_kib((64 << 10) - 1, 0)]
    #[case::sixty_four_kib(64 << 10, 1)]
    #[case::just_under_128_kib((128 << 10) - 1, 1)]
    #[case::one_hundred_twenty_eight_kib(128 << 10, 2)]
    #[case::one_mib(1 << 20, 5)]
    #[case::just_under_8_mib((8 << 20) - 1, 7)]
    #[case::eight_mib(8 << 20, CLASSES - 1)]
    #[case::sixty_four_mib(64 << 20, CLASSES - 1)]
    #[case::largest(u64::MAX, CLASSES - 1)]
    fn classes_by_size(#[case] len: u64, #[case] c: usize) {
        assert_eq!(class(len), c);
    }

    /// No hedge before a class has 64 latencies; then at its p95, 10 ms at least; the budget
    /// allows one hedge in twenty requests.
    #[test]
    fn the_model_hedges_at_the_p95_within_its_budget() {
        let l = Latencies::default();
        for i in 0..63 {
            l.record(1000, Duration::from_millis(i));
        }
        assert_eq!(l.delay(1000), None);
        l.record(1000, Duration::from_millis(63));
        assert_eq!(l.delay(1000), Some(Duration::from_millis(60)));
        assert_eq!(l.delay(1 << 20), None, "another class");
        let fast = Latencies::default();
        for _ in 0..64 {
            fast.record(10, Duration::from_micros(5));
        }
        assert_eq!(fast.delay(10), Some(FLOOR));
        // 64 sent: (h + 1) * 20 <= 64 + 20 for h < 4
        let hedged = (0..10).filter(|_| l.take()).count();
        assert_eq!(hedged, 4);
    }

    /// The engine's lanes, for a store that starts no task of its own.
    struct Never;

    impl Spawn for Never {
        fn spawn(&self, _: BoxFut<'static, ()>) {}
        fn spawn_blocking(&self, _: BoxFut<'static, ()>) {}
    }

    /// How a request of [`a_failure_waits_for_the_other_request`] ends: after how many
    /// milliseconds, and whether it answers.
    type End = (u64, bool);

    /// A request that fails does not win against one still running: the read gets the other's
    /// answer. When both fail, the error is the first request's, whichever ended first.
    #[rstest]
    #[case::the_hedge_fails_at_once((60, true), (0, false), Ok(0), 0)]
    #[case::the_first_fails_after_its_hedge_is_sent((40, false), (80, true), Ok(1), 1)]
    #[case::both_fail_the_hedge_first((60, false), (0, false), Err(0), 0)]
    #[case::both_fail_the_first_first((40, false), (80, false), Err(0), 0)]
    #[case::the_hedge_answers_first((5_000, true), (0, true), Ok(1), 1)]
    fn a_failure_waits_for_the_other_request(
        #[case] first: End,
        #[case] second: End,
        #[case] want: std::result::Result<usize, usize>,
        #[case] won: u64,
    ) {
        let store =
            Store::new(StoreOptions::default(), Limits::default(), Arc::new(Never)).unwrap();
        let latencies = Arc::new(Latencies::default());
        for _ in 0..MIN_SAMPLES {
            latencies.record(1000, Duration::from_micros(5));
        }
        let hedger = Hedger::new(latencies, Arc::new(FreeSlots::new(store.downgrade())));
        let sent = Cell::new(0);
        let get = || {
            let n = sent.replace(sent.get() + 1);
            let (ms, answers) = [first, second][n];
            async move {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                if answers {
                    Ok(n)
                } else {
                    Err(Error::not_found(&format!("request {n}")))
                }
            }
        };
        let got = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(hedger.run(1000, None, get));
        assert_eq!(sent.get(), 2, "hedged");
        match (got, want) {
            (Ok(got), Ok(want)) => assert_eq!(got, want),
            (Err(Error::NotFound { path }), Err(want)) => {
                assert_eq!(path, format!("request {want}"));
            }
            (got, want) => panic!("{got:?}, not {want:?}"),
        }
        assert_eq!(store.stats().hedges_won, won);
    }

    /// A slow request whose readers are gone is not sent a second time.
    #[test]
    fn a_request_nobody_waits_for_is_not_hedged() {
        let store =
            Store::new(StoreOptions::default(), Limits::default(), Arc::new(Never)).unwrap();
        let latencies = Arc::new(Latencies::default());
        for _ in 0..MIN_SAMPLES {
            latencies.record(1000, Duration::from_micros(5));
        }
        let hedger = Hedger::new(latencies, Arc::new(FreeSlots::new(store.downgrade())));
        let sent = Cell::new(0);
        let get = || {
            sent.set(sent.get() + 1);
            async {
                tokio::time::sleep(Duration::from_millis(60)).await;
                Ok(())
            }
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let alone = Lands::alone();
        assert!(
            runtime
                .block_on(hedger.run(1000, Some(&alone), get))
                .is_ok()
        );
        assert_eq!(sent.get(), 1);
    }

    /// Two stores learn apart (a latency model per store).
    #[test]
    fn two_models_share_nothing() {
        let (a, b) = (Latencies::default(), Latencies::default());
        for _ in 0..64 {
            a.record(1000, Duration::from_millis(50));
        }
        assert!(a.delay(1000).is_some());
        assert_eq!(b.delay(1000), None);
    }
}
