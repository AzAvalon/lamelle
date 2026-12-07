//! A browser has no object-store client: its binding hands in a `fetch` back-end.

#[cfg(target_arch = "wasm32")]
pub(crate) type Remotes = super::noclients::NoClients;

/// No files in a browser: no disk cache, no traces on disk.
#[cfg(target_arch = "wasm32")]
pub(crate) const FILES: bool = false;
