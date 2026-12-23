//! The store adapter on native targets.

/// Files to keep a disk cache and traces in (none in a browser).
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const FILES: bool = true;

#[cfg(all(feature = "object-store", not(target_arch = "wasm32")))]
pub(crate) use super::remotes::Remotes;

/// Without the clients, a store of the back-ends a binding hands in only.
#[cfg(all(not(feature = "object-store"), not(target_arch = "wasm32")))]
pub(crate) type Remotes = super::noclients::NoClients;
