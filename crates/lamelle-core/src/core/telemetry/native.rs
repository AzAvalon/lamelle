//! The clock of native targets' durations: the platform's monotonic clock (`Instant`).

#[cfg(not(target_arch = "wasm32"))]
mod clock {
    use std::time::Instant;

    /// A point in time, for durations: the platform's monotonic clock.
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct Stamp(Instant);

    impl Stamp {
        /// Now.
        #[inline]
        pub(crate) fn now() -> Stamp {
            Stamp(Instant::now())
        }

        /// Nanoseconds from this stamp to now.
        #[inline]
        pub(crate) fn elapsed_ns(self) -> u64 {
            Stamp::now().since(self)
        }

        /// Nanoseconds from this stamp to `later` (0 when `later` is earlier).
        #[inline]
        pub(crate) fn until(self, later: Stamp) -> u64 {
            later.since(self)
        }

        /// Nanoseconds since `earlier`: 2^64 ns are 584 years.
        fn since(self, earlier: Stamp) -> u64 {
            u64::try_from(self.0.saturating_duration_since(earlier.0).as_nanos())
                .unwrap_or(u64::MAX)
        }
    }

    /// For browser bindings, which install the clock of their engines' durations: native
    /// targets have their own, and this does nothing.
    pub fn set_clock(_now: fn() -> f64) {}
}

#[cfg(not(target_arch = "wasm32"))]
pub use clock::*;
