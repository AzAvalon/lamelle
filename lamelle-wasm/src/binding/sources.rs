//! The page's description of a slide's files (`engine.open`'s `source`, checked by lamelle.js,
//! which gives bytes as a `Blob`) as the files of the store, and the slide among them.

use js_sys::{Array, Object, Reflect};
use lamelle::normalize;
use wasm_bindgen::{JsCast, JsValue};

use super::{
    convert::string_field,
    errors::invalid,
    paths::{Folder, file_name},
    source::Origin,
};

/// A slide's files by path.
pub(crate) type Files = Vec<(String, Origin)>;

/// The files of `source` by path, the path of the slide among them when it names one, and the folder
/// of the slide when it is given by one URL.
pub(crate) fn of(source: &JsValue) -> Result<(Files, Option<String>, Option<Folder>), JsValue> {
    let path = string_field(source, "path");
    if let Some(url) = string_field(source, "url") {
        let name = file_name(&url);
        let folder = Folder::of(&url, &name);
        return Ok((vec![(name.clone(), Origin::Url(url))], Some(name), folder));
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
        return Ok((files, path.map(|p| normalize(&p)), None));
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
        return Ok((files, path.map(|p| normalize(&p)), None));
    }
    if let Ok(blob) = Reflect::get(source, &"blob".into())
        && let Ok(blob) = blob.dyn_into::<web_sys::Blob>()
    {
        let name = string_field(source, "name")
            .or_else(|| string_field(&blob, "name"))
            .ok_or_else(|| invalid("{ blob, name }: the slide's file name, for its format"))?;
        let name = normalize(&name);
        return Ok((vec![(name.clone(), Origin::Blob(blob))], Some(name), None));
    }
    Err(invalid(
        "source: { url }, { manifest, path }, { files, path } or { blob, name }",
    ))
}
