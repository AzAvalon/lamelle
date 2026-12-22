//! The browser's requests: `fetch` with an abort of its own, a body read up to its length, a
//! slice of the user's `Blob`, and `Content-Range` parsed.

use std::ops::Range;

use bytes::Bytes;
use js_sys::{Function, Promise, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{AbortController, Blob, Response};

use super::errors::js_message;

/// Why a request got no answer, when the browser does not say.
pub(crate) const NO_ANSWER: &str = "no answer: the server is unreachable or too slow, or (on \
     another origin) its CORS headers do not allow this page: Access-Control-Allow-Origin, \
     Range, If-Match and If-None-Match in Access-Control-Allow-Headers, Content-Range and ETag \
     in Access-Control-Expose-Headers";

/// `bytes a-b/total` as `a..b + 1` and the total (`None` for `*`); `None` when malformed.
pub(crate) fn content_range(header: &str) -> Option<(Range<u64>, Option<u64>)> {
    let rest = header.trim().strip_prefix("bytes")?.trim_start();
    let (span, total) = rest.split_once('/')?;
    let (a, b) = span.trim().split_once('-')?;
    let (a, b): (u64, u64) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
    let end = b.checked_add(1).filter(|&e| e > a)?;
    let total = match total.trim() {
        "*" => None,
        t => {
            let t: u64 = t.parse().ok()?;
            // a file smaller than the range: malformed
            if t < end {
                return None;
            }
            Some(t)
        }
    };
    Some((a..end, total))
}

/// Why a fetch failed: whether trying again may help, and the message.
#[derive(Debug)]
pub(crate) struct Failed {
    pub(crate) transient: bool,
    pub(crate) message: String,
}

impl Failed {
    pub(crate) fn new(transient: bool, message: impl Into<String>) -> Failed {
        Failed {
            transient,
            message: message.into(),
        }
    }
}

/// The bytes of `r` of a blob: a slice of the file read, not the file.
pub(crate) async fn blob_slice(blob: &Blob, r: Range<u64>) -> Result<Bytes, Failed> {
    // a size is an exact integer below 2⁵³ in JavaScript
    let part = blob
        .slice_with_f64_and_f64(r.start as f64, r.end as f64)
        .map_err(|e| Failed::new(false, js_message(e)))?;
    let buf = JsFuture::from(part.array_buffer())
        .await
        .map_err(|e| Failed::new(false, js_message(e)))?;
    let a = Uint8Array::new(&buf);
    if u64::from(a.length()) != r.end - r.start {
        return Err(Failed::new(false, "the file is shorter than it was"));
    }
    Ok(Bytes::from(a.to_vec()))
}

/// A function of the global scope (a window or a worker).
pub(crate) fn global_fn(name: &str) -> Result<(JsValue, Function), String> {
    let global = js_sys::global();
    let f = Reflect::get(&global, &name.into())
        .map_err(js_message)?
        .dyn_into::<Function>()
        .map_err(|_| format!("no {name} in this scope"))?;
    Ok((global.into(), f))
}

/// A request's own abort: on timeout, or when the request is dropped unanswered (its read was
/// cancelled, or the hedge's twin won).
pub(crate) struct Request {
    pub(crate) controller: AbortController,
    /// Answered: nothing to abort.
    pub(crate) done: bool,
}

impl Request {
    pub(crate) fn new() -> Result<Request, Failed> {
        let controller = AbortController::new().map_err(|e| Failed::new(false, js_message(e)))?;
        Ok(Request {
            controller,
            done: false,
        })
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        if !self.done {
            self.controller.abort();
        }
    }
}

/// Stops the body of `resp` from being downloaded.
pub(crate) fn cancel(resp: &Response) {
    if let Some(b) = resp.body() {
        let _ = b.cancel();
    }
}

/// Bytes reserved up front for a body: it grows past that as its chunks arrive.
const BODY_RESERVE: u64 = 8 << 20;

/// The body of `resp`, exactly `want` bytes: read chunk by chunk, it fails (and the download
/// stops) as soon as it passes `want`, instead of being buffered whole first.
pub(crate) async fn read_body(resp: &Response, want: u64) -> Result<Vec<u8>, Failed> {
    let longer = || {
        Failed::new(
            false,
            format!("a body longer than its range of {want} bytes"),
        )
    };
    let Some(body) = resp.body() else {
        return Err(Failed::new(false, format!("no body for a range of {want}")));
    };
    let reader = call0(&body, "getReader").map_err(|m| Failed::new(false, m))?;
    let mut out = Vec::with_capacity(usize::try_from(want.min(BODY_RESERVE)).unwrap_or(0));
    loop {
        let next: Promise = call0(&reader, "read")
            .map_err(|m| Failed::new(true, m))?
            .unchecked_into();
        let chunk = JsFuture::from(next)
            .await
            .map_err(|_| Failed::new(true, NO_ANSWER))?;
        if Reflect::get(&chunk, &"done".into()).is_ok_and(|d| d.is_truthy()) {
            break;
        }
        let Ok(value) =
            Reflect::get(&chunk, &"value".into()).and_then(|v| v.dyn_into::<Uint8Array>())
        else {
            return Err(Failed::new(false, "a body chunk that is not bytes"));
        };
        let n = value.length() as usize;
        let total = out.len().checked_add(n).ok_or_else(longer)?;
        if total as u64 > want {
            let _ = call0(&reader, "cancel");
            return Err(longer());
        }
        let at = out.len();
        out.resize(total, 0);
        value.copy_to(&mut out[at..]);
    }
    if out.len() as u64 != want {
        return Err(Failed::new(
            false,
            format!("{} bytes for a range of {want}", out.len()),
        ));
    }
    Ok(out)
}

/// `target.name()`, a method of a JavaScript object.
fn call0(target: &JsValue, name: &str) -> Result<JsValue, String> {
    let f: Function = Reflect::get(target, &name.into())
        .map_err(js_message)?
        .dyn_into()
        .map_err(|_| format!("no {name}"))?;
    f.call0(target).map_err(js_message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_ranges() {
        assert_eq!(content_range("bytes 0-0/12345"), Some((0..1, Some(12345))));
        assert_eq!(content_range(" bytes 10-19/* "), Some((10..20, None)));
        assert_eq!(content_range("bytes 0-0/*"), Some((0..1, None)));
        // hostile or malformed
        assert_eq!(content_range("items 0-0/3"), None);
        assert_eq!(content_range("bytes 5-4/10"), None);
        assert_eq!(content_range("bytes 0-9/5"), None);
        assert_eq!(content_range(&format!("bytes 0-{}/*", u64::MAX)), None);
        assert_eq!(content_range("bytes -5/10"), None);
        assert_eq!(content_range(""), None);
    }
}
