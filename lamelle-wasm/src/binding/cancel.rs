//! A call cancelled by an `AbortSignal`: its future dropped as soon as the signal aborts, which
//! aborts the requests only it waited on.

use std::future::Future;

use futures_util::future::{Either, select};
use js_sys::Promise;
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use wasm_bindgen_futures::JsFuture;
use web_sys::AbortSignal;

use super::errors::aborted;

/// `work`, or an `AbortError` as soon as `signal` aborts (`work` is then dropped: its requests
/// are aborted).
pub(crate) async fn cancellable<T>(
    signal: Option<&AbortSignal>,
    work: impl Future<Output = Result<T, JsValue>>,
) -> Result<T, JsValue> {
    let work = Box::pin(work);
    let Some(signal) = signal else {
        return work.await;
    };
    if signal.aborted() {
        return Err(aborted());
    }
    match select(work, Box::pin(on_abort(signal))).await {
        Either::Left((got, _)) => got,
        Either::Right(_) => Err(aborted()),
    }
}

/// Resolves when `signal` aborts. Its listener is removed when it resolves or is dropped (the
/// work ended first): a long-lived signal keeps no listener of a finished call.
fn on_abort(signal: &AbortSignal) -> impl Future<Output = ()> + use<> {
    let signal = signal.clone();
    async move {
        let mut f = None;
        let p = Promise::new(&mut |resolve, _| {
            let cb = Closure::<dyn FnMut()>::new(move || {
                let _ = resolve.call0(&JsValue::NULL);
            });
            let _ = signal.add_event_listener_with_callback("abort", cb.as_ref().unchecked_ref());
            f = Some(cb);
        });
        let _listener = Listener { signal, f };
        let _ = JsFuture::from(p).await;
    }
}

/// An abort listener, removed when dropped.
struct Listener {
    signal: AbortSignal,
    f: Option<Closure<dyn FnMut()>>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Some(f) = &self.f {
            let _ = self
                .signal
                .remove_event_listener_with_callback("abort", f.as_ref().unchecked_ref());
        }
    }
}
