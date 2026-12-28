//! What a read does, and where the bytes of the chunks it must produce are.
//!
//! [`plan`] names the chunks and where they paint. It does no I/O. `locate` names the bytes
//! of the stored steps this read owns, and may ask for table bytes it does not have yet.
//! [`Tables`] is that read's view of the lazily loaded tables.

#[cfg(test)]
mod fixtures;
mod locate;
mod meta;
mod tables;
mod window;

pub(crate) use locate::check_input_loc;
pub use locate::{Resolved, locate, resolved, sized};
pub use meta::{MetaCache, SharedTables};
pub use tables::{Need, PlanError, TableId, TableWait, Tables};
#[allow(unused_imports, reason = "the facade, not every build asks it")]
pub use window::can_reduce;
#[cfg(feature = "deepzoom")]
pub use window::check_read;
pub(crate) use window::reduced_grid;
pub use window::{Paint, Plan, Step, StepKind, plan, plan_derived};
