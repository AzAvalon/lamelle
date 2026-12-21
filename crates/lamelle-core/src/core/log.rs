//! Events (feature `tracing`): plain sentences, the values formatted into the message, no
//! fields. Without the feature the arguments are still type-checked, and nothing is formatted
//! or sent.

/// An event at `warn` level: something went wrong and lamelle carries on without it.
#[cfg_attr(
    not(feature = "object-store"),
    allow(unused_macros, reason = "the store adapter's files only")
)]
macro_rules! warning {
    ($($arg:tt)+) => {{
        #[cfg(feature = "tracing")]
        ::tracing::warn!($($arg)+);
        #[cfg(not(feature = "tracing"))]
        if false {
            let _ = ::std::format!($($arg)+);
        }
    }};
}

/// An event at `debug` level: what an open, an engine or a store did once.
macro_rules! debug {
    ($($arg:tt)+) => {{
        #[cfg(feature = "tracing")]
        ::tracing::debug!($($arg)+);
        #[cfg(not(feature = "tracing"))]
        if false {
            let _ = ::std::format!($($arg)+);
        }
    }};
}

/// An event at `trace` level: one per request sent to a store (the fetch log of a benchmark).
#[cfg_attr(
    not(feature = "object-store"),
    allow(unused_macros, reason = "the store adapter's requests only")
)]
macro_rules! trace {
    ($($arg:tt)+) => {{
        #[cfg(feature = "tracing")]
        ::tracing::trace!($($arg)+);
        #[cfg(not(feature = "tracing"))]
        if false {
            let _ = ::std::format!($($arg)+);
        }
    }};
}

pub(crate) use debug;

/// Whether `debug` events reach a subscriber: for an event whose values cost an allocation.
pub(crate) fn debug_on() -> bool {
    #[cfg(feature = "tracing")]
    return ::tracing::enabled!(::tracing::Level::DEBUG);
    #[cfg(not(feature = "tracing"))]
    false
}
#[cfg_attr(
    not(feature = "object-store"),
    allow(unused_imports, reason = "the store adapter's requests only")
)]
pub(crate) use trace;
#[cfg_attr(
    not(feature = "object-store"),
    allow(unused_imports, reason = "the store adapter's files only")
)]
pub(crate) use warning;
