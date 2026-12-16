//! The clock of a browser engine's durations: the one its binding installs (`performance.now()`),
//! as WebAssembly has none of its own.

#[cfg(target_arch = "wasm32")]
mod clock {
    use std::sync::OnceLock;

    /// The binding's clock, in milliseconds.
    static CLOCK: OnceLock<fn() -> f64> = OnceLock::new();

    /// A point in time, for durations: milliseconds of the binding's clock; 0 without one.
    #[derive(Clone, Copy, Debug)]
    pub(crate) struct Stamp(f64);

    impl Stamp {
        /// Now.
        #[inline]
        pub(crate) fn now() -> Stamp {
            Stamp(CLOCK.get().map_or(0.0, |now| now()))
        }

        /// Nanoseconds from this stamp to now (0 without a clock).
        #[inline]
        pub(crate) fn elapsed_ns(self) -> u64 {
            self.until(Stamp::now())
        }

        /// Nanoseconds from this stamp to `later` (0 when `later` is earlier).
        #[inline]
        pub(crate) fn until(self, later: Stamp) -> u64 {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "milliseconds of a page's life, as nanoseconds"
            )]
            let ns = ((later.0 - self.0).max(0.0) * 1e6) as u64;
            ns
        }
    }

    /// Installs the clock of the engines' durations: `now` gives milliseconds of a monotonic
    /// clock (`performance.now()`). The first call wins; until one, every duration is 0. For the
    /// browser binding.
    pub fn set_clock(now: fn() -> f64) {
        let _ = CLOCK.set(now);
    }
}

#[cfg(target_arch = "wasm32")]
pub use clock::*;
