//! Ranges of files at URLs shared between the workers of a page (`js/bytes.js`, the pool's
//! side in `js/pool.js`): each worker's engine has its own caches, so without this two
//! workers reading two tiles of one stored chunk (an NDPI or VMS restart block, a JPEG without
//! restart markers) each fetch the same bytes. A range is asked of the page first; the page
//! answers with the bytes another worker fetched, or makes this worker the one to fetch them
//! (the others asking for an overlapping range meanwhile wait for it, within a timeout); the
//! page answers from the pieces that cover a range, whatever ranges they were fetched as. Only
//! files of a strong entity tag share: the key names the URL and the tag.

use std::ops::Range;

use bytes::Bytes;
use js_sys::{Promise, Uint8Array};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

#[wasm_bindgen(module = "/js/bytes.js")]
extern "C" {
    #[wasm_bindgen(js_name = bytesNext)]
    fn bytes_next() -> f64;
    #[wasm_bindgen(js_name = bytesAsk)]
    fn bytes_ask(req: f64, file: &str, start: f64, end: f64) -> Promise;
    #[wasm_bindgen(js_name = bytesCancel)]
    fn bytes_cancel(req: f64, file: &str);
    #[wasm_bindgen(js_name = bytesGive)]
    fn bytes_give(file: &str, start: f64, end: f64, bytes: Uint8Array);
    #[wasm_bindgen(js_name = bytesRelease)]
    fn bytes_release(file: &str, start: f64, end: f64);
}

/// The key of the file at `place` of entity tag `etag`.
pub(crate) fn file_key(place: &str, etag: &str) -> String {
    format!("{place}\n{etag}")
}

/// An offset as a JavaScript number: exact below 2^53, which a file's offsets are.
#[allow(clippy::cast_precision_loss, reason = "offsets of files, below 2^53")]
fn num(v: u64) -> f64 {
    v as f64
}

/// An ask in flight (its number, its file): dropped before its answer (its read was
/// cancelled), the page forgets it.
struct Asked<'a>(f64, &'a str);

impl Drop for Asked<'_> {
    fn drop(&mut self) {
        bytes_cancel(self.0, self.1);
    }
}

/// What the page answered for one key.
pub(crate) enum Answer {
    /// Another worker fetched them: exactly the range's length.
    Bytes(Bytes),
    /// This worker fetches them: give them, or they are released when this is dropped.
    Fetch(Owned),
}

/// This worker fetches `key` for the page's other workers: [`Owned::give`] hands the bytes
/// over; dropped without, the key is released and another worker may fetch it.
pub(crate) struct Owned {
    file: String,
    range: Range<u64>,
    given: bool,
}

impl Owned {
    pub(crate) fn give(mut self, bytes: &Bytes) {
        let (a, b) = (num(self.range.start), num(self.range.end));
        bytes_give(&self.file, a, b, Uint8Array::from(bytes.as_ref()));
        self.given = true;
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.given {
            bytes_release(&self.file, num(self.range.start), num(self.range.end));
        }
    }
}

/// Asks the page for `range` of `file`, under a number of this worker's asks (bytes.js: not of
/// this slide's, or two slides open in the worker would take each other's answers).
pub(crate) async fn ask(file: String, range: Range<u64>) -> Answer {
    let req = bytes_next();
    let asked = Asked(req, &file);
    let got = JsFuture::from(bytes_ask(req, &file, num(range.start), num(range.end)))
        .await
        .ok();
    let len = range.end - range.start;
    std::mem::forget(asked);
    match got.filter(|v| !v.is_null() && !v.is_undefined()) {
        Some(v) => {
            let a = Uint8Array::new(&v);
            // the page's copy of another worker's reply: the range's length, else fetched here
            if u64::from(a.length()) == len {
                Answer::Bytes(Bytes::from(a.to_vec()))
            } else {
                // given: the page answered with bytes, so it holds no fetch of this worker's
                // for the range, and there is nothing to release
                Answer::Fetch(Owned {
                    file,
                    range,
                    given: true,
                })
            }
        }
        None => Answer::Fetch(Owned {
            file,
            range,
            given: false,
        }),
    }
}
