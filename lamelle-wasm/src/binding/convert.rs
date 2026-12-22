//! JavaScript values to Rust and back: fields of plain objects, numbers as exact integers,
//! images as `{ width, height, data }`.

use js_sys::{Object, Reflect, Uint8ClampedArray, Uint16Array};
use lamelle::{Image, PixelFormat};
use wasm_bindgen::{JsCast, JsValue};
use web_sys::AbortSignal;

use super::errors::invalid;

/// A non-negative integer field of `v`, if present.
pub(crate) fn num_field(v: &JsValue, k: &str) -> Result<Option<u64>, JsValue> {
    Reflect::get(v, &k.into())
        .ok()
        .and_then(|s| s.as_f64())
        .map(|s| index(s, k))
        .transpose()
}

pub(crate) fn string_field(v: &JsValue, k: &str) -> Option<String> {
    Reflect::get(v, &k.into()).ok().and_then(|v| v.as_string())
}

pub(crate) fn signal_of(options: &JsValue) -> Option<AbortSignal> {
    Reflect::get(options, &"signal".into())
        .ok()
        .and_then(|s| s.dyn_into::<AbortSignal>().ok())
}

/// `v` as an integer coordinate: JavaScript numbers are exact integers up to 2⁵³.
pub(crate) fn int(v: f64, name: &str) -> Result<i64, JsValue> {
    const EXACT: f64 = (1u64 << 53) as f64;
    if v.fract() != 0.0 || !(-EXACT..=EXACT).contains(&v) {
        return Err(invalid(&format!("{name} must be an integer, not {v}")));
    }
    Ok(v as i64)
}

/// `v` as a non-negative integer index.
pub(crate) fn index(v: f64, name: &str) -> Result<u64, JsValue> {
    u64::try_from(int(v, name)?).map_err(|_| invalid(&format!("{name} must be >= 0")))
}

/// `v` as a size in pixels (a width, a tile size): a non-negative integer of 32 bits. JavaScript
/// would wrap a negative one into a huge size.
pub(crate) fn size(v: f64, name: &str) -> Result<u32, JsValue> {
    u32::try_from(index(v, name)?).map_err(|_| invalid(&format!("{name} of {v} is too large")))
}

/// `v` as a level number. One past what memory can count is past the last level too.
pub(crate) fn level(v: f64) -> Result<usize, JsValue> {
    Ok(usize::try_from(index(v, "level")?).unwrap_or(usize::MAX))
}

pub(crate) fn set(o: &JsValue, k: &str, v: &JsValue) {
    // a plain object: setting a property cannot fail
    let _ = Reflect::set(o, &k.into(), v);
}

/// The pixel format of a format name, as Rust's [`PixelFormat`] and Python's `format`: `"rgb"`,
/// `"rgba"`, `"bgra"`, `"gray"`, and the native 16-bit ones `"gray16"` and `"rgb16"`.
pub(crate) fn format_of(name: &str) -> Option<PixelFormat> {
    Some(match name {
        "rgb" => PixelFormat::Rgb8,
        "rgba" => PixelFormat::Rgba8,
        "bgra" => PixelFormat::Bgra8,
        "gray" => PixelFormat::Gray8,
        "gray16" => PixelFormat::Gray16,
        "rgb16" => PixelFormat::Rgb16,
        _ => return None,
    })
}

/// `format` as a pixel format: `"rgba"` when absent, else one of [`format_of`].
pub(crate) fn pixel_format(format: Option<String>) -> Result<PixelFormat, JsValue> {
    let Some(f) = format else {
        return Ok(PixelFormat::Rgba8);
    };
    format_of(&f).ok_or_else(|| {
        invalid(&format!(
            "format {f:?}: \"rgba\", \"rgb\", \"bgra\", \"gray\", \"gray16\" or \"rgb16\""
        ))
    })
}

/// `{ width, height, data }`: `data` the image's samples, a `Uint8ClampedArray` of bytes
/// (`ImageData`'s for an RGBA image), or a `Uint16Array` for a 16-bit image (`"gray16"`,
/// `"rgb16"`).
pub(crate) fn pixels(img: &Image) -> Object {
    let o = Object::new();
    set(&o, "width", &img.width().into());
    set(&o, "height", &img.height().into());
    let data: JsValue = match img.as_u16() {
        Some(samples) => Uint16Array::from(&samples[..]).into(),
        None => Uint8ClampedArray::from(img.as_bytes()).into(),
    };
    set(&o, "data", &data);
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_names_are_the_rust_formats() {
        for (name, f) in [
            ("rgb", PixelFormat::Rgb8),
            ("rgba", PixelFormat::Rgba8),
            ("bgra", PixelFormat::Bgra8),
            ("gray", PixelFormat::Gray8),
            ("gray16", PixelFormat::Gray16),
            ("rgb16", PixelFormat::Rgb16),
        ] {
            assert_eq!(format_of(name), Some(f), "{name}");
        }
        assert_eq!(format_of("bitmap"), None);
        assert_eq!(format_of("RGB"), None);
    }

    #[test]
    fn coordinates_are_exact_integers() {
        assert_eq!(int(-5.0, "x").ok(), Some(-5));
        assert_eq!(index(7.0, "col").ok(), Some(7));
    }
}
