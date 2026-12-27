//! Reading `zarr.json`: the values it must hold, each checked where it is read.

use serde_json::Value;

use crate::core::{
    cursor::wide,
    error::{CorruptKind, Limit, Result, bail, corrupt, exceeded},
};

/// Longest `zarr.json` read. Parsed, one takes up to 16 times its length.
pub(super) const MAX_JSON: u64 = 4 << 20;

/// The most dimensions of an array: OME-Zarr has five.
const MAX_DIMS: usize = 8;

/// The JSON document `text`, of the file `path`.
pub(super) fn parse(text: &[u8], path: &str) -> Result<Value> {
    serde_json::from_slice(text).map_err(|e| {
        corrupt(
            CorruptKind::Unrecognised,
            format!("Zarr: {path} is not a JSON document: {e}"),
        )
    })
}

/// Fails for a document of `len` bytes that is too long.
pub(super) fn check_len(len: u64, tag_bytes: u64) -> Result<()> {
    let max = MAX_JSON.min(tag_bytes);
    if len > max {
        return Err(exceeded(Limit::TagBytes, len, max));
    }
    Ok(())
}

/// A name of the file as an error shows it: quoted, its first 64 characters.
pub(super) fn shown(name: &str) -> String {
    match name.char_indices().nth(64) {
        Some((end, _)) => format!("{:?}...", name.get(..end).unwrap_or_default()),
        None => format!("{name:?}"),
    }
}

pub(super) fn list<'v>(v: &'v Value, what: &str) -> Result<&'v [Value]> {
    match v {
        Value::Array(all) => Ok(all),
        _ => bail!(Inconsistent, "Zarr: {what}: not a list"),
    }
}

/// The name of an extension point: an object with a `name`, or the name alone.
pub(super) fn name_of<'v>(v: &'v Value, what: &str) -> Result<&'v str> {
    v.as_str()
        .or_else(|| v.get("name")?.as_str())
        .ok_or_else(|| corrupt(CorruptKind::Inconsistent, format!("Zarr: {what}: no name")))
}

/// A list of one whole number for each of `dims` dimensions.
pub(super) fn sizes(v: Option<&Value>, dims: usize, what: &str) -> Result<Vec<u64>> {
    let all: Option<Vec<u64>> = v
        .and_then(Value::as_array)
        .filter(|all| all.len() == dims)
        .and_then(|all| all.iter().map(Value::as_u64).collect());
    all.ok_or_else(|| {
        corrupt(
            CorruptKind::Inconsistent,
            format!("Zarr: {what}: not {dims} whole numbers"),
        )
    })
}

/// [`sizes`], as indexes.
pub(super) fn usizes(v: Option<&Value>, dims: usize, what: &str) -> Result<Vec<usize>> {
    let sizes = sizes(v, dims, what)?;
    Ok(sizes
        .into_iter()
        .map(|n| usize::try_from(n).unwrap_or(usize::MAX))
        .collect())
}

/// The shape of an array: its dimensions, [`MAX_DIMS`] at most.
pub(super) fn shape(v: &Value) -> Result<Vec<u64>> {
    let dims = v.get("shape").and_then(Value::as_array).map_or(0, Vec::len);
    if dims > MAX_DIMS {
        bail!(OutOfRange, "Zarr: an array of {} dimensions", wide(dims));
    }
    sizes(v.get("shape"), dims, "the shape of an array")
}
