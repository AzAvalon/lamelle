//! The object-store back-end of the store (feature `object-store`, native targets): the clients
//! of the object stores and the private I/O runtime their requests run on. Without it, a URL is
//! refused with the feature it needs.

mod browser;
#[cfg(all(test, feature = "object-store"))]
pub(crate) mod faulty;
mod lazy;
mod native;
mod noclients;
#[cfg(all(test, feature = "object-store"))]
mod tests;
mod url;

#[allow(
    unused_imports,
    reason = "native or browser exports the remotes; the other file is empty on this target"
)]
pub(crate) use self::{browser::*, native::*};
