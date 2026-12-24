//! The decode pool, the canvas a read paints into, and the read itself.

mod band;
mod browser;
mod canvas;
mod chan;
mod extra;
mod fetch;
mod level;
mod lookup;
mod meter;
mod native;
mod need;
mod paint;
mod part;
mod pool;
mod prepare;
mod produce;
mod read;
mod runner;
mod sched;
mod shrink;
mod unit;
mod whole;
mod window;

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
pub(crate) use chan::StopOnDrop;
#[allow(unused_imports, reason = "the facade, not every build uses all of it")]
pub use extra::{ExtraGroup, ExtraLevel, ExtraLevels, SlideState};
#[allow(unused_imports, reason = "the facade, not every build uses all of it")]
pub use lookup::{
    data_regions, locate_indices, prefetch_reads, uncached_window_ranges, window_ranges,
};
#[allow(unused_imports, reason = "not every build uses all of the pool")]
pub use pool::{ActiveRead, DecodeJob, DecodePool, PoolStats, Ticket, decode_on_pool, fan_out};
pub use prepare::{Ahead, AheadBudget};
pub(crate) use read::read_owned_cached;
#[allow(unused_imports, reason = "the facade, not every build uses all of it")]
pub use read::{ReadJob, chunk, chunk_until, read, read_owned, read_owned_until};
pub use sched::Mode;
pub use whole::whole;
