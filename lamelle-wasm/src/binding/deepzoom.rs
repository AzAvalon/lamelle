//! `DeepZoom`: the Deep Zoom pyramid of an open slide, for viewers (OpenSeadragon, deck.gl):
//! lamelle's [`DeepZoom`], its tiles read and resized in this worker.

use js_sys::{Array, Object, Promise, Reflect};
use lamelle::deepzoom::{DeepZoom, DeepZoomOptions, LevelSelection, ResizeFilter};
use wasm_bindgen::{JsValue, prelude::wasm_bindgen};
use wasm_bindgen_futures::future_to_promise;
use web_sys::AbortSignal;

use super::{
    api::JsSlide,
    cancel::cancellable,
    convert::{index, level, num_field, pixel_format, pixels, set, size, string_field},
    errors::{err, invalid},
};

/// A Deep Zoom pyramid of a slide: level 0 is 1 x 1 pixel, the last level is the slide's full
/// resolution, as OpenSeadragon numbers them. Tiles are RGBA, or RGB.
#[wasm_bindgen(js_name = DeepZoom)]
pub struct JsDeepZoom {
    dz: DeepZoom,
}

/// A boolean field of `v`: `false` when absent.
fn flag(v: &JsValue, k: &str) -> Result<bool, JsValue> {
    let f = Reflect::get(v, &k.into()).unwrap_or(JsValue::UNDEFINED);
    if f.is_undefined() || f.is_null() {
        return Ok(false);
    }
    f.as_bool()
        .ok_or_else(|| invalid(&format!("{k} must be true or false")))
}

/// A size field of `v` (a tile size, an overlap), `default` when absent.
fn size_field(v: &JsValue, k: &str, default: u32) -> Result<u32, JsValue> {
    match num_field(v, k)? {
        None => Ok(default),
        Some(n) => u32::try_from(n).map_err(|_| invalid(&format!("{k} of {n} is too large"))),
    }
}

/// `levelSelection` (default `"finer_within"`) with its `tolerance` (default 0.01).
fn level_selection(v: &JsValue) -> Result<LevelSelection, JsValue> {
    let tolerance = Reflect::get(v, &"tolerance".into())
        .ok()
        .and_then(|t| t.as_f64())
        .unwrap_or(0.01);
    match string_field(v, "levelSelection").as_deref() {
        None | Some("finer_within") => Ok(LevelSelection::FinerWithin(tolerance)),
        Some("finer") => Ok(LevelSelection::Finer),
        Some("closest") => Ok(LevelSelection::Closest),
        Some(s) => Err(invalid(&format!(
            "levelSelection {s:?}: \"finer\", \"finer_within\" or \"closest\""
        ))),
    }
}

/// `resizeFilter` (default `"lanczos3"`).
fn resize_filter(v: &JsValue) -> Result<ResizeFilter, JsValue> {
    Ok(match string_field(v, "resizeFilter").as_deref() {
        Some("nearest") => ResizeFilter::Nearest,
        Some("box") => ResizeFilter::Box,
        Some("bilinear") => ResizeFilter::Bilinear,
        Some("hamming") => ResizeFilter::Hamming,
        Some("catmull_rom") => ResizeFilter::CatmullRom,
        Some("mitchell") => ResizeFilter::Mitchell,
        Some("gaussian") => ResizeFilter::Gaussian,
        None | Some("lanczos3") => ResizeFilter::Lanczos3,
        Some(s) => {
            return Err(invalid(&format!(
                "resizeFilter {s:?}: nearest, box, bilinear, hamming, catmull_rom, mitchell, \
                 gaussian or lanczos3"
            )));
        }
    })
}

/// `[[a, b], ...]` of pairs of integers.
fn pairs(v: &[(u64, u64)]) -> Array {
    v.iter()
        .map(|&(a, b)| JsValue::from(Array::of2(&(a as f64).into(), &(b as f64).into())))
        .collect()
}

#[wasm_bindgen(js_class = DeepZoom)]
impl JsDeepZoom {
    /// The pyramid of `slide`. `options`: `tileSize` (required: lamelle.js validates it and
    /// always sends it; 254 here only when a caller of the module itself leaves it out),
    /// `overlap` (default 0), `limitBounds` (the slide's non-empty rectangle only, default
    /// false), `composedLevels` (the small levels made from finer ones in blocks, for slides
    /// with one level or few; default false), `levelSelection`, `tolerance`, `resizeFilter`,
    /// `pixelFormat` (`"rgba"`, the default, or `"rgb"`), `reducedDecode` (default false).
    #[wasm_bindgen(constructor)]
    pub fn new(slide: &JsSlide, options: JsValue) -> Result<JsDeepZoom, JsValue> {
        // `"rgba"` when absent, unlike Rust's default: a viewer draws ImageData
        let format = pixel_format(string_field(&options, "pixelFormat"))?;
        let options = DeepZoomOptions::default()
            .with_tile_size(size_field(&options, "tileSize", 254)?)
            .with_overlap(size_field(&options, "overlap", 0)?)
            .with_limit_bounds(flag(&options, "limitBounds")?)
            .with_composed_levels(flag(&options, "composedLevels")?)
            .with_level_selection(level_selection(&options)?)
            .with_resize_filter(resize_filter(&options)?)
            .with_reduced_decode(flag(&options, "reducedDecode")?)
            .with_pixel_format(format);
        let dz = DeepZoom::new(slide.inner(), options).map_err(err)?;
        Ok(JsDeepZoom { dz })
    }

    /// `[width, height]` of each level, 1 x 1 first.
    pub fn levels(&self) -> Array {
        pairs(self.dz.level_dimensions())
    }

    /// `[columns, rows]` of tiles of each level.
    pub fn tiles(&self) -> Array {
        pairs(self.dz.level_tiles())
    }

    /// Where each level's tiles are read, for the pool's routing: `[level, x, y, step]` per
    /// Deep Zoom level, the native level read, the start of tile (0, 0) in it, and the native
    /// pixels per Deep Zoom pixel. Tile (`col`, `row`) starts near `x + col * tileSize * step`.
    pub fn routes(&self) -> Result<Array, JsValue> {
        let levels = self.dz.slide().levels();
        let n = self.dz.level_count();
        let out = Array::new();
        for l in 0..n {
            let r = self.dz.tile_region(l, 0, 0).map_err(err)?;
            let native = levels
                .get(r.level)
                .ok_or_else(|| invalid(&format!("no level {}", r.level)))?;
            // level-0 pixels per Deep Zoom pixel: 2 for each level below the last
            let up = i32::try_from(n - 1 - l).unwrap_or(i32::MAX);
            let step = 2f64.powi(up) / native.downsample;
            let a = Array::new();
            for v in [r.level as f64, r.x as f64, r.y as f64, step] {
                a.push(&v.into());
            }
            out.push(&a);
        }
        Ok(out)
    }

    /// Whether each level is made from the next finer one (`composedLevels`) rather than read.
    pub fn composed(&self) -> Array {
        (0..self.dz.level_count())
            .map(|l| JsValue::from(self.dz.composed(l)))
            .collect()
    }

    /// The native region tile (`col`, `row`) of `level` reads: `{ level, x, y, width, height,
    /// tileWidth, tileHeight }`.
    #[wasm_bindgen(js_name = tileRegion)]
    pub fn tile_region(&self, lvl: f64, col: f64, row: f64) -> Result<Object, JsValue> {
        let (lvl, col, row) = (level(lvl)?, index(col, "col")?, index(row, "row")?);
        let r = self.dz.tile_region(lvl, col, row).map_err(err)?;
        let o = Object::new();
        for (k, v) in [
            ("level", r.level as f64),
            ("x", r.x as f64),
            ("y", r.y as f64),
            ("width", f64::from(r.width)),
            ("height", f64::from(r.height)),
            ("tileWidth", f64::from(r.tile_width)),
            ("tileHeight", f64::from(r.tile_height)),
        ] {
            set(&o, k, &v.into());
        }
        Ok(o)
    }

    /// A promise of the pyramid fitting in `max_width` x `max_height`, aspect ratio kept, in
    /// its pixel format: `{ width, height, data }`. `signal` cancels it.
    pub fn thumbnail(
        &self,
        max_width: f64,
        max_height: f64,
        signal: Option<AbortSignal>,
    ) -> Promise {
        let dz = self.dz.clone();
        future_to_promise(async move {
            let (w, h) = (size(max_width, "maxWidth")?, size(max_height, "maxHeight")?);
            let img = cancellable(signal.as_ref(), async {
                dz.thumbnail_async(w, h).await.map_err(err)
            })
            .await?;
            Ok(pixels(&img).into())
        })
    }

    /// A promise of the tile (`col`, `row`) of `level`, with its overlap: `{ width, height,
    /// data }`. `signal` cancels it (its requests are aborted).
    pub fn tile(&self, lvl: f64, col: f64, row: f64, signal: Option<AbortSignal>) -> Promise {
        let dz = self.dz.clone();
        future_to_promise(async move {
            let (lvl, col, row) = (level(lvl)?, index(col, "col")?, index(row, "row")?);
            let img = cancellable(signal.as_ref(), async {
                dz.tile_async(lvl, col, row).await.map_err(err)
            })
            .await?;
            Ok(pixels(&img).into())
        })
    }
}
