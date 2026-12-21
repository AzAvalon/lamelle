//! A browser engine has no threads of its own: the binding gives it a spawner over the event
//! loop.

#[cfg(target_arch = "wasm32")]
mod lanes {
    use std::sync::Arc;

    use crate::core::{
        error::{InvalidRequest, Result},
        task::Spawn,
    };

    /// No default lanes in a browser.
    ///
    /// # Errors
    ///
    /// Always: [`InvalidRequest::Settings`], the binding must give its spawner.
    pub(crate) fn default_lanes(_local_threads: usize) -> Result<Arc<dyn Spawn>> {
        Err(
            InvalidRequest::Settings("a browser engine needs the spawner of its binding".into())
                .into(),
        )
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) use lanes::*;
