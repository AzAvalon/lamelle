//! Where an engine runs the futures nobody awaits: one helper thread for those that
//! only await, and a few local-I/O threads for those that may block their thread (producers
//! and opens of local slides). A browser has no threads: its binding supplies the spawner.

mod browser;
mod native;

#[allow(
    unused_imports,
    reason = "native or browser exports the lanes; the other file is empty on this target"
)]
pub(crate) use self::{browser::*, native::*};
