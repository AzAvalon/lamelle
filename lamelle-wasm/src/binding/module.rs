//! The module's set-up: a panic's message kept where the worker finds it, and the clock of the
//! engines' durations.

use wasm_bindgen::prelude::*;

use super::redact::redact_urls;

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
extern "C" {
    /// The worker's monotonic clock, in milliseconds.
    #[wasm_bindgen(js_namespace = performance, js_name = now)]
    fn performance_now() -> f64;
}

/// Run once when the module is instantiated: a panic is reported on the console with its
/// message, which a trap alone loses, and the message is kept in the worker's global
/// `lamellePanic`: the module cannot run after a panic (a WebAssembly trap), so the worker
/// reports it and the page starts another.
#[wasm_bindgen(start)]
pub fn start() {
    // the clock of the engines' durations (reads, decodes, requests)
    #[cfg(target_arch = "wasm32")]
    lamelle::set_clock(performance_now);
    std::panic::set_hook(Box::new(|info| {
        let msg = redact_urls(&info.to_string());
        web_sys::console::error_1(&format!("lamelle panicked: {msg}").into());
        // a global scope: setting a property cannot fail
        let _ = js_sys::Reflect::set(&js_sys::global(), &"lamellePanic".into(), &msg.into());
    }));
}
