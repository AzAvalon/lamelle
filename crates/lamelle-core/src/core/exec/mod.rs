//! The decode pool, the canvas a read paints into, and the read itself.

mod browser;
mod canvas;
mod lookahead;
mod native;
mod pool;
mod read;
mod runner;

#[cfg(test)]
mod checks;
#[cfg(test)]
mod claims;
#[cfg(test)]
mod contracts;
#[cfg(test)]
mod liveness;
#[cfg(test)]
mod more;
#[cfg(test)]
mod rest;
#[cfg(test)]
mod rules;

#[allow(unused_imports, reason = "not every build uses all of the canvas")]
pub use canvas::{Canvas, OutLayout, Paint, SampleView, Sink, band_rows};
pub(crate) use lookahead::{Lookahead, plan_window};
#[allow(unused_imports, reason = "not every build uses all of the pool")]
pub use pool::{ActiveRead, DecodeJob, DecodePool, PoolStats, Ticket, decode_on_pool, fan_out};
pub(crate) use read::read_owned_cached;
#[allow(unused_imports, reason = "the facade, not every build uses all of it")]
pub use read::{
    ExtraGroup, ExtraLevel, ExtraLevels, Mode, ReadJob, SlideState, chunk, chunk_until,
    data_regions, locate_indices, prefetch_reads, read, read_owned, read_owned_until,
    uncached_window_ranges, whole, window_ranges,
};
