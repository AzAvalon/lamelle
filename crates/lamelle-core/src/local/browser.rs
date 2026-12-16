//! A browser has no local files: slides come from a store or from the caller's own blobs.

#[cfg(target_arch = "wasm32")]
mod files {
    use std::{path::Path, sync::Arc};

    use super::super::options::LocalOptions;
    use crate::core::{
        error::{InvalidRequest, Result},
        io::Dir,
    };

    /// No local slide in a browser.
    ///
    /// # Errors
    ///
    /// Always: [`InvalidRequest::Location`].
    pub(crate) fn slide_dir(path: &Path, _opts: LocalOptions) -> Result<(Arc<dyn Dir>, String)> {
        Err(
            InvalidRequest::location(&path.display().to_string(), "a browser has no local files")
                .into(),
        )
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) use files::*;
