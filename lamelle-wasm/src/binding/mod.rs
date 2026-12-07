//! The binding: an engine per worker held by the page as a JavaScript
//! object (`Engine`), slides opened through lamelle's store over the page's sources
//! (`fetch`, the user's files), read with `read_async` on the worker's event loop.

#[cfg(target_arch = "wasm32")]
mod api;
#[cfg(target_arch = "wasm32")]
mod cancel;
#[cfg(any(target_arch = "wasm32", test))]
#[cfg_attr(test, allow(dead_code, reason = "only part is tested natively"))]
mod convert;
#[cfg(target_arch = "wasm32")]
mod deepzoom;
#[cfg(target_arch = "wasm32")]
mod disk;
#[cfg(any(target_arch = "wasm32", test))]
mod disk_key;
#[cfg(any(target_arch = "wasm32", test))]
#[cfg_attr(test, allow(dead_code, reason = "only part is tested natively"))]
mod errors;
#[cfg(target_arch = "wasm32")]
mod fetch;
#[cfg(any(target_arch = "wasm32", test))]
mod hedge;
#[cfg(target_arch = "wasm32")]
mod http;
#[cfg(target_arch = "wasm32")]
mod module;
#[cfg(target_arch = "wasm32")]
mod page_bytes;
#[cfg(any(target_arch = "wasm32", test))]
#[cfg_attr(test, allow(dead_code, reason = "only part is tested natively"))]
mod paths;
#[cfg(any(target_arch = "wasm32", test))]
#[cfg_attr(test, allow(dead_code, reason = "only part is tested natively"))]
mod redact;
#[cfg(any(target_arch = "wasm32", test))]
mod rules;
#[cfg(target_arch = "wasm32")]
mod seed;
#[cfg(any(target_arch = "wasm32", test))]
#[cfg_attr(test, allow(dead_code, reason = "only part is tested natively"))]
mod shared;
#[cfg(target_arch = "wasm32")]
mod source;
#[cfg(target_arch = "wasm32")]
mod sources;

#[cfg(target_arch = "wasm32")]
pub use api::{JsEngine, JsSlide};
#[cfg(target_arch = "wasm32")]
pub use deepzoom::JsDeepZoom;
#[cfg(target_arch = "wasm32")]
pub use module::start;
