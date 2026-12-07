//! The page's connection between its workers' engines (lamelle's `SharedTables`): parsed
//! state that is costly to build (a DICOM frame index) is built by one worker and given to the
//! others through the page (`js/pool.js`), which also gives it to the workers it starts
//! later. A worker keeps what the page gave; lamelle checks it as untrusted input before it
//! uses it.

use std::{
    collections::VecDeque,
    sync::{Mutex, PoisonError},
};

use bytes::Bytes;
use js_sys::{Function, Object, Reflect, Uint8Array};
use lamelle::SharedTables;
use wasm_bindgen::{JsCast, JsValue};

use super::convert::set;

/// Tables kept at most (the page keeps as many): each a few bytes a frame of one file.
const MAX_SHARED: usize = 256;

/// Bytes of those tables at most (the page keeps as many): a table past it is not kept.
const MAX_SHARED_BYTES: usize = 64 << 20;

/// This worker's side: what the page gave, the newest last.
#[derive(Default)]
pub(crate) struct Page {
    given: Mutex<VecDeque<(String, Bytes)>>,
}

impl Page {
    /// Keeps `bytes` of `key`, which another worker built.
    pub(crate) fn put(&self, key: String, bytes: Bytes) {
        let mut g = self.given.lock().unwrap_or_else(PoisonError::into_inner);
        g.retain(|(k, _)| *k != key);
        if bytes.len() > MAX_SHARED_BYTES {
            return;
        }
        g.push_back((key, bytes));
        // the oldest out, within the count and the bytes
        let mut total: usize = g.iter().map(|(_, b)| b.len()).sum();
        while g.len() > MAX_SHARED || total > MAX_SHARED_BYTES {
            let Some((_, b)) = g.pop_front() else { break };
            total -= b.len();
        }
    }
}

impl SharedTables for Page {
    fn get(&self, key: &str) -> Option<Bytes> {
        self.given
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, b)| b.clone())
    }

    /// Kept here too, and posted to the page (`shared-give`), which gives it to the others.
    fn give(&self, key: &str, bytes: Bytes) {
        self.put(key.to_string(), bytes.clone());
        let msg = Object::new();
        set(&msg, "type", &"shared-give".into());
        set(&msg, "key", &key.into());
        set(&msg, "bytes", &Uint8Array::from(bytes.as_ref()).into());
        let global = js_sys::global();
        // a worker's `postMessage`; elsewhere (a page using the module directly) nobody listens
        if let Ok(post) = Reflect::get(&global, &"postMessage".into())
            && let Ok(post) = post.dyn_into::<Function>()
            && Reflect::has(&global, &"WorkerGlobalScope".into()).unwrap_or(false)
        {
            let _ = post.call1(&JsValue::from(global), &msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_kept_stays_within_count_and_bytes() {
        let page = Page::default();
        for i in 0..MAX_SHARED + 10 {
            page.put(format!("k{i}"), Bytes::from_static(b"x"));
        }
        assert!(page.get("k0").is_none(), "the oldest went first");
        assert!(page.get(&format!("k{}", MAX_SHARED + 9)).is_some());
        // a table past the budget is not kept; big ones push the oldest out
        page.put("huge".into(), Bytes::from(vec![0; MAX_SHARED_BYTES + 1]));
        assert!(page.get("huge").is_none());
        page.put("a".into(), Bytes::from(vec![0; MAX_SHARED_BYTES / 2 + 1]));
        page.put("b".into(), Bytes::from(vec![0; MAX_SHARED_BYTES / 2 + 1]));
        assert!(page.get("a").is_none() && page.get("b").is_some());
        let total: usize = page
            .given
            .lock()
            .unwrap()
            .iter()
            .map(|(_, b)| b.len())
            .sum();
        assert!(total <= MAX_SHARED_BYTES);
        // the same key again replaces it
        page.put("b".into(), Bytes::from_static(b"y"));
        assert_eq!(page.get("b").as_deref(), Some(&b"y"[..]));
    }
}
