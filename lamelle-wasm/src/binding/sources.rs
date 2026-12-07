//! The page's description of a slide's files (`engine.open`'s `source`) as the files of the
//! store, and the slide among them.

use bytes::Bytes;
use js_sys::{Array, Object, Reflect, Uint8Array};
use wasm_bindgen::{JsCast, JsValue};

use super::{
    convert::string_field,
    errors::invalid,
    paths::{file_name, normalize},
    source::Origin,
};

/// The files of `source` by path, and the path of the slide among them when it names one.
/// A slide's files by path.
pub(crate) type Files = Vec<(String, Origin)>;

pub(crate) fn of(source: &JsValue) -> Result<(Files, Option<String>), JsValue> {
    let path = string_field(source, "path");
    if let Some(url) = string_field(source, "url") {
        let name = file_name(&url);
        return Ok((vec![(name.clone(), Origin::Url(url))], Some(name)));
    }
    if let Ok(manifest) = Reflect::get(source, &"manifest".into())
        && manifest.is_object()
    {
        let mut files = Vec::new();
        for key in Object::keys(manifest.unchecked_ref::<Object>()).iter() {
            let Some(p) = key.as_string() else { continue };
            let e = Reflect::get(&manifest, &key).unwrap_or(JsValue::UNDEFINED);
            let url = e
                .as_string()
                .or_else(|| string_field(&e, "url"))
                .ok_or_else(|| invalid(&format!("manifest: {p}: not a URL nor {{ url }}")))?;
            files.push((normalize(&p), Origin::Url(url)));
        }
        return Ok((files, path.map(|p| normalize(&p))));
    }
    if let Ok(list) = Reflect::get(source, &"files".into())
        && list.is_object()
    {
        let mut files = Vec::new();
        for item in Array::from(&list).iter() {
            let (blob, name) = match item.dyn_into::<web_sys::File>() {
                Ok(f) => {
                    // `webkitRelativePath`: standard, but outside web-sys's stable bindings
                    let rel = string_field(&f, "webkitRelativePath").unwrap_or_default();
                    let name = if rel.is_empty() { f.name() } else { rel };
                    (web_sys::Blob::from(f), name)
                }
                Err(item) => {
                    let f: web_sys::Blob = Reflect::get(&item, &"file".into())
                        .ok()
                        .and_then(|f| f.dyn_into().ok())
                        .ok_or_else(|| invalid("files: not a File nor { file, path }"))?;
                    let name = string_field(&item, "path")
                        .or_else(|| string_field(&f, "name"))
                        .ok_or_else(|| invalid("files: { file, path } without a path"))?;
                    (f, name)
                }
            };
            files.push((normalize(&name), Origin::Blob(blob)));
        }
        return Ok((files, path.map(|p| normalize(&p))));
    }
    if let Ok(blob) = Reflect::get(source, &"blob".into())
        && let Ok(blob) = blob.dyn_into::<web_sys::Blob>()
    {
        let name = string_field(source, "name")
            .or_else(|| string_field(&blob, "name"))
            .ok_or_else(|| invalid("{ blob, name }: the slide's file name, for its format"))?;
        let name = normalize(&name);
        return Ok((vec![(name.clone(), Origin::Blob(blob))], Some(name)));
    }
    if let Some(name) = string_field(source, "name")
        && let Ok(bytes) = Reflect::get(source, &"bytes".into())
        && let Ok(bytes) = bytes.dyn_into::<Uint8Array>()
    {
        let name = normalize(&name);
        let o = Origin::Bytes(Bytes::from(bytes.to_vec()));
        return Ok((vec![(name.clone(), o)], Some(name)));
    }
    Err(invalid(
        "source: { url }, { manifest, path }, { files, path }, { blob, name } or { name, bytes }",
    ))
}
