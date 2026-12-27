//! The image a group describes: the `ome` attribute of OME-Zarr 0.5 (OME-NGFF).

use serde_json::Value;

use crate::core::{
    error::{Feature, Result, bail, unsupported},
    source::Container,
};

use super::{
    codecs::Dims,
    json::{list, shown},
};

/// Most dimensions of an image: time, channel and three of space.
const MAX_AXES: usize = 5;

/// An image: its axes, its levels and the size of a pixel.
pub(super) struct Image {
    pub name: Option<String>,
    pub version: Option<String>,
    pub at: Dims,
    pub dims: usize,
    /// The paths of the arrays of its levels, largest first.
    pub levels: Vec<String>,
    /// Micrometres a pixel, across and down, when the units say so.
    pub mpp: Option<(f64, f64)>,
}

/// What a group's attributes describe.
pub(super) enum Described {
    Image(Box<Image>),
    /// Images in groups of their own, `0` the first (the layout of bioformats2raw).
    Series,
}

/// The image of the attributes of a group.
///
/// # Errors
///
/// They describe none, or one that is not read.
pub(super) fn described(attributes: &Value) -> Result<Described> {
    let ome = attributes.get("ome").unwrap_or(&Value::Null);
    let layout = |what: &'static str| unsupported(Container::Zarr, Feature::Layout(what.into()));
    let version = ome.get("version").and_then(Value::as_str);
    if let Some(v) = version
        && !(v == "0.5" || v.starts_with("0.5."))
    {
        return Err(unsupported(
            Container::Zarr,
            Feature::Other(format!("version {} of OME-Zarr: 0.5 is read", shown(v)).into()),
        ));
    }
    if let Some(multiscales) = ome.get("multiscales") {
        let Some(first) = list(multiscales, "multiscales")?.first() else {
            bail!(Inconsistent, "Zarr: multiscales without an image");
        };
        return image(first, version).map(|i| Described::Image(Box::new(i)));
    }
    let has = |key: &str| ome.get(key).is_some() || attributes.get(key).is_some();
    if has("bioformats2raw.layout") {
        return Ok(Described::Series);
    }
    if has("plate") || has("well") {
        return Err(layout("a plate: open one of its images"));
    }
    if has("multiscales") {
        return Err(unsupported(
            Container::Zarr,
            Feature::Other("a version of OME-Zarr before 0.5".into()),
        ));
    }
    Err(layout("a group without an image (`ome.multiscales`)"))
}

fn image(multiscale: &Value, version: Option<&str>) -> Result<Image> {
    let null = &Value::Null;
    let axes = list(multiscale.get("axes").unwrap_or(null), "axes")?;
    if axes.len() > MAX_AXES {
        bail!(OutOfRange, "Zarr: an image of {} axes", axes.len());
    }
    let mut found = [None; 3];
    for (d, axis) in axes.iter().enumerate() {
        let name = axis.get("name").and_then(Value::as_str).unwrap_or_default();
        let kind = axis.get("type").and_then(Value::as_str);
        let slot = match (kind, name) {
            (Some("channel"), _) | (None, "c") => 2,
            (Some("space") | None, "y") => 0,
            (Some("space") | None, "x") => 1,
            // of one step only: their arrays are checked
            (Some("time") | None, _) | (Some("space"), "z") => continue,
            _ => {
                return Err(unsupported(
                    Container::Zarr,
                    Feature::Layout(format!("the axis {}", shown(name)).into()),
                ));
            }
        };
        if found[slot].replace(d).is_some() {
            bail!(Inconsistent, "Zarr: two axes {}", shown(name));
        }
    }
    let [Some(y), Some(x), Some(c)] = found else {
        return Err(unsupported(
            Container::Zarr,
            Feature::Layout("an image without the axes y, x and c".into()),
        ));
    };

    let datasets = list(multiscale.get("datasets").unwrap_or(null), "datasets")?;
    crate::formats::check_level_count(datasets.len())?;
    let mut levels = Vec::with_capacity(datasets.len());
    for dataset in datasets {
        match dataset.get("path").and_then(Value::as_str) {
            Some(path) => {
                let path = path.trim_end_matches('/');
                // each path is a document to read
                if levels.iter().any(|before| before == path) {
                    bail!(Inconsistent, "Zarr: two levels at {}", shown(path));
                }
                levels.push(path.to_string());
            }
            None => bail!(Inconsistent, "Zarr: a dataset without a path"),
        }
    }
    let side = |d: usize| {
        let unit = axes.get(d)?.get("unit")?.as_str()?;
        let of_first = datasets.first().and_then(|d| scale(d, axes.len()))?;
        let of_all = scale(multiscale, axes.len());
        let all = of_all.map_or(Some(1.0), |s| s.get(d).copied())?;
        let mpp = of_first.get(d)? * all * micrometres(unit)?;
        (mpp.is_finite() && mpp > 0.0).then_some(mpp)
    };
    Ok(Image {
        name: multiscale
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string),
        version: version.map(str::to_string),
        at: Dims { y, x, c },
        dims: axes.len(),
        mpp: side(x).zip(side(y)),
        levels,
    })
}

/// The scale of the coordinate transformations of `of`, one number an axis.
fn scale(of: &Value, dims: usize) -> Option<Vec<f64>> {
    of.get("coordinateTransformations")?
        .as_array()?
        .iter()
        .find_map(|t| t.get("scale")?.as_array())
        .filter(|s| s.len() == dims)?
        .iter()
        .map(Value::as_f64)
        .collect()
}

/// The micrometres of one `unit` of length.
fn micrometres(unit: &str) -> Option<f64> {
    Some(match unit {
        "angstrom" => 1e-4,
        "nanometer" => 1e-3,
        "micrometer" => 1.0,
        "millimeter" => 1e3,
        "centimeter" => 1e4,
        "meter" => 1e6,
        _ => return None,
    })
}
