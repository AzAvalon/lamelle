//! The disk cache in a browser (the origin private file system, `js/opfs.js`): ranges of
//! files on HTTP servers, kept across visits. Below the store, like the network: a range found
//! here is not fetched, and a range fetched is written here in the background.
//!
//! Only files with a strong entity tag are kept: the key holds it with the file's place (its
//! URL without its fragment, a hash in place of its query) and size, so a changed file, or another file at the
//! same path, is never read from here. Every failure is a miss: the range is fetched.

use std::{cell::Cell, ops::Range, rc::Rc};

use bytes::Bytes;
use js_sys::{Promise, Uint8Array};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use super::disk_key::{key, name, parse_record, record, record_key};

#[wasm_bindgen(module = "/js/opfs.js")]
extern "C" {
    #[wasm_bindgen(js_name = diskRead)]
    fn disk_read(name: &str, key: &str, len: f64) -> Promise;
    #[wasm_bindgen(js_name = diskWrite)]
    fn disk_write(name: &str, key: &str, bytes: &Uint8Array, budget: f64) -> Promise;
}

/// The disk cache of one engine: its budget, and what it served.
pub(crate) struct Disk {
    /// Bytes the cache keeps at most, every worker's ranges together: each worker has the whole
    /// budget, and its sweep lists the one directory every worker writes (`js/opfs.js`).
    budget: u64,
    hits: Cell<u64>,
    hit_bytes: Cell<u64>,
    /// Ranges kept: counted when their write ends (a write that fails is not one).
    writes: Rc<Cell<u64>>,
}

/// One file at a URL with a strong entity tag: what its ranges are kept under.
pub(crate) struct Kept<'a> {
    pub(crate) place: &'a str,
    pub(crate) len: u64,
    pub(crate) etag: &'a str,
}

impl Disk {
    /// A cache of `budget` bytes; `None` for 0 (off).
    pub(crate) fn new(budget: u64) -> Option<Disk> {
        (budget > 0).then(|| Disk {
            budget,
            hits: Cell::new(0),
            hit_bytes: Cell::new(0),
            writes: Rc::new(Cell::new(0)),
        })
    }

    /// The bytes of `r` of `file`, when kept whole.
    pub(crate) async fn get(&self, file: &Kept<'_>, r: &Range<u64>) -> Option<Bytes> {
        let want = r.end.checked_sub(r.start)?;
        // a range past the file is never kept
        if r.end > file.len {
            return None;
        }
        let k = key(file.place, file.len, file.etag, r);
        #[allow(clippy::cast_precision_loss, reason = "a range length below 2^53")]
        let got = JsFuture::from(disk_read(&name(&k), &k, want as f64))
            .await
            .ok()?;
        if got.is_null() || got.is_undefined() {
            return None;
        }
        let a = got.dyn_into::<Uint8Array>().ok()?;
        // what the file held, checked again here: exactly the range's length
        if u64::from(a.length()) != want {
            return None;
        }
        self.hits.set(self.hits.get() + 1);
        self.hit_bytes
            .set(self.hit_bytes.get().saturating_add(want));
        Some(Bytes::from(a.to_vec()))
    }

    /// Keeps `bytes`, the range `r` of `file`, in the background.
    pub(crate) fn put(&self, file: &Kept<'_>, r: &Range<u64>, bytes: &Bytes) {
        if r.end.checked_sub(r.start) != Some(bytes.len() as u64) || r.end > file.len {
            return;
        }
        let k = key(file.place, file.len, file.etag, r);
        let a = Uint8Array::from(&bytes[..]);
        #[allow(clippy::cast_precision_loss, reason = "a budget in MiB from the page")]
        let budget = self.budget as f64;
        let writes = Rc::clone(&self.writes);
        wasm_bindgen_futures::spawn_local(async move {
            let kept = JsFuture::from(disk_write(&name(&k), &k, &a, budget)).await;
            if kept.is_ok_and(|v| v.as_bool() == Some(true)) {
                writes.set(writes.get() + 1);
            }
        });
    }

    /// The size and entity tag the file at `place` had when last opened here.
    pub(crate) async fn version(&self, place: &str) -> Option<(u64, String)> {
        let k = record_key(place);
        let got = JsFuture::from(disk_read(&name(&k), &k, -1.0)).await.ok()?;
        let a = got.dyn_into::<Uint8Array>().ok()?;
        let text = String::from_utf8(a.to_vec()).ok()?;
        let (len, etag) = parse_record(&text)?;
        Some((len, etag.to_string()))
    }

    /// Keeps the size and entity tag of the file at `place`, in the background.
    pub(crate) fn remember(&self, place: &str, len: u64, etag: &str) {
        let k = record_key(place);
        let a = Uint8Array::from(record(len, etag).as_bytes());
        #[allow(clippy::cast_precision_loss, reason = "a budget in MiB from the page")]
        let budget = self.budget as f64;
        wasm_bindgen_futures::spawn_local(async move {
            let _ = JsFuture::from(disk_write(&name(&k), &k, &a, budget)).await;
        });
    }

    /// `(hits, bytes of the hits, ranges kept)`.
    pub(crate) fn counts(&self) -> (u64, u64, u64) {
        (self.hits.get(), self.hit_bytes.get(), self.writes.get())
    }
}
