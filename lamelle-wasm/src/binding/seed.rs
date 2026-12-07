//! A seed as the page carries it between workers: `{ metas: [{ path, len, etag }], pieces:
//! [{ path, start, bytes }] }`. A seed comes from another worker of the same page: checked as
//! any reply is, its bytes answer only the ranges they cover.

use bytes::Bytes;
use js_sys::{Array, Object, Reflect, Uint8Array};
use lamelle::{ObjectMeta, Version};
use wasm_bindgen::{JsCast, JsValue};

use super::{
    convert::{num_field, set, string_field},
    errors::invalid,
    rules::version,
    source::{Fetched, Piece},
};

pub(crate) fn to_js(f: &Fetched) -> JsValue {
    let metas = Array::new();
    for (path, m) in &f.metas {
        let o = Object::new();
        set(&o, "path", &path.as_str().into());
        set(&o, "len", &(m.len as f64).into());
        if let Some(Version::Object { etag, .. }) = &m.version {
            set(&o, "etag", &etag.as_ref().into());
        }
        metas.push(&o);
    }
    let pieces = Array::new();
    for p in &f.pieces {
        let o = Object::new();
        set(&o, "path", &p.path.as_str().into());
        set(&o, "start", &(p.start as f64).into());
        set(&o, "bytes", &Uint8Array::from(p.bytes.as_ref()).into());
        pieces.push(&o);
    }
    let o = Object::new();
    set(&o, "metas", &metas);
    set(&o, "pieces", &pieces);
    o.into()
}

pub(crate) fn from_js(v: &JsValue) -> Result<Fetched, JsValue> {
    let mut f = Fetched::default();
    let list = |k: &str| {
        Reflect::get(v, &k.into())
            .ok()
            .filter(JsValue::is_object)
            .map(|a| Array::from(&a))
            .unwrap_or_default()
    };
    for m in list("metas").iter() {
        let path = string_field(&m, "path").ok_or_else(|| invalid("seed: a meta without path"))?;
        let len = num_field(&m, "len")?.ok_or_else(|| invalid("seed: a meta without len"))?;
        let etag = string_field(&m, "etag");
        f.metas.insert(
            path,
            ObjectMeta {
                len,
                version: version(etag.as_deref(), len),
            },
        );
    }
    for p in list("pieces").iter() {
        let path = string_field(&p, "path").ok_or_else(|| invalid("seed: a piece without path"))?;
        let start = num_field(&p, "start")?.ok_or_else(|| invalid("seed: no start"))?;
        let bytes = Reflect::get(&p, &"bytes".into())
            .ok()
            .and_then(|b| b.dyn_into::<Uint8Array>().ok())
            .ok_or_else(|| invalid("seed: a piece without bytes"))?;
        // within the file the metas name, when they name it
        let end = start.checked_add(u64::from(bytes.length()));
        let fits = match (f.metas.get(&path), end) {
            (Some(m), Some(e)) => e <= m.len,
            (None, Some(_)) => true,
            (_, None) => false,
        };
        if !fits {
            return Err(invalid("seed: a piece past the end of its file"));
        }
        f.pieces.push(Piece {
            path,
            start,
            bytes: Bytes::from(bytes.to_vec()),
        });
    }
    Ok(f)
}
