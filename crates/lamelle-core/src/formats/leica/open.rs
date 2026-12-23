//! Opening a Leica SCN: the XML collection, its main images placed on shared levels, the macro
//! image, `leica.*` properties and the regions of the main images.

use std::sync::Arc;

use base64::Engine;
use smallvec::SmallVec;

use crate::core::{
    error::{CorruptKind, Error, Feature, Result, corrupt, unsupported},
    geom::{Extent, Region, Size},
    io::{Access, ProfileId},
    source::{AssociatedDesc, Container, IccSource, Layout, LevelSource, Missing, Vendor},
};

use crate::formats::{
    Format, FormatInfo, MAX_LEVEL_SIDE, OpenCtx, Paths, Probe, SlideParts, check_level_count,
    mean_downsample,
    placed::{Items, Regions},
    properties::{Properties, tiff_resolution_mpp},
    tiff::{BytesAt, Tiff, TiffImage, tag},
    xml::{MAX_XML_NESTING, parse_xml},
};

use super::reader::{Area, AreaIndex, TILE_BITS, items};

const XMLNS: [&str; 2] = [
    "http://www.leica-microsystems.com/scn/2010/03/10",
    "http://www.leica-microsystems.com/scn/2010/10/01",
];

const BRIGHTFIELD: &str = "brightfield";

/// Main images of a slide at most: each is a codec of its levels (`Loc::codec`, a `u16`) and
/// names its tile tables by its number (`TableId::image`, where `u16::MAX` is the associated
/// images').
const MAX_AREAS: usize = u16::MAX as usize;

struct Image {
    macro_: bool,
    illumination: Option<String>,
    objective: Option<String>,
    aperture: Option<String>,
    creation_date: Option<String>,
    device_model: Option<String>,
    device_version: Option<String>,
    nm_offset_x: i64,
    nm_offset_y: i64,
    /// (directory, nm per pixel, width in pixels), largest first.
    dimensions: Vec<(usize, f64, i64)>,
}

/// Leica SCN: an XML collection in the first description, the first directory tiled.
pub(crate) struct Leica;

/// What the probe found: the directories and the first description.
pub(crate) struct Found {
    tiff: Arc<Tiff>,
    desc: Arc<str>,
}

impl Format for Leica {
    const INFO: FormatInfo = FormatInfo {
        name: "leica",
        container: Container::Tiff,
        vendor: Some(Vendor::Leica),
        flavor: "leica",
        profile: ProfileId::LEICA,
        paths: Paths::Single(&["scn"]),
        samples: &[("leica", "s.scn", &["s.scn"])],
    };
    type Found = Found;

    async fn probe(p: &Probe<'_>) -> Result<Option<Found>> {
        let Some(tiff) = p.tiff().await? else {
            return Ok(None);
        };
        let Some(first) = tiff.ifds.first().filter(|_| !tiff.is_ndpi()) else {
            return Ok(None);
        };
        let tiff = Arc::clone(tiff);
        let desc = p
            .tiff_string(0, tag::IMAGE_DESCRIPTION)
            .await?
            .unwrap_or_else(|| Arc::from(""));
        if !(detect(&desc) && tiff.has(first, tag::TILE_WIDTH)) {
            return Ok(None);
        }
        Ok(Some(Found { tiff, desc }))
    }

    async fn open(cx: &OpenCtx<'_>, Found { tiff, desc }: Found) -> Result<SlideParts> {
        let tiff = tiff.as_ref();
        let main = cx.main();
        let main_blob = cx.blob(main)?;
        let blob = main_blob.as_ref();
        let doc = parse_xml(&desc, "SCN XML", MAX_XML_NESTING, Default::default())?;
        let collection =
            child(doc.root_element(), "collection").ok_or_else(|| damaged("SCN: no collection"))?;
        let (nm_across, nm_down) = (attr(collection, "sizeX")?, attr(collection, "sizeY")?);
        let barcode = match text(collection, &["barcode"]) {
            // base64 in the files OpenSlide knows; the text itself when it is not
            Some(b) => Some(
                base64::engine::general_purpose::STANDARD
                    .decode(b.trim())
                    .map_or_else(
                        |_| b.trim().to_string(),
                        |v| String::from_utf8_lossy(&v).into_owned(),
                    ),
            ),
            None => collection.attribute("barcode").map(str::to_string),
        };

        let mut images = Vec::new();
        for node in collection
            .children()
            .filter(|c| c.is_element() && c.tag_name().name() == "image")
        {
            let view = child(node, "view").ok_or_else(|| damaged("SCN: image without view"))?;
            let (across, down) = (attr(view, "sizeX")?, attr(view, "sizeY")?);
            let (ox, oy) = (attr(view, "offsetX")?, attr(view, "offsetY")?);
            let mut dimensions = Vec::new();
            for d in child(node, "pixels")
                .into_iter()
                .flat_map(|p| p.children())
                .filter(|c| c.is_element() && c.tag_name().name() == "dimension")
            {
                // z-plane 0 only
                if d.attribute("z").is_some_and(|z| z != "0") {
                    continue;
                }
                let ifd = attr(d, "ifd")?;
                let ifd = usize::try_from(ifd)
                    .map_err(|_| damaged(format!("SCN: dimension of ifd {ifd}")))?;
                let width = attr(d, "sizeX")?;
                attr(d, "sizeY")?;
                if width <= 0 {
                    return Err(damaged(format!("SCN: dimension of width {width}")));
                }
                dimensions.push((ifd, width, across as f64 / width as f64));
            }
            if dimensions.is_empty() {
                return Err(damaged("SCN: image without dimensions"));
            }
            dimensions.sort_by_key(|d| std::cmp::Reverse(d.1));
            images.push(Image {
                macro_: ox == 0 && oy == 0 && across == nm_across && down == nm_down,
                illumination: text(
                    node,
                    &["scanSettings", "illuminationSettings", "illuminationSource"],
                ),
                objective: text(node, &["scanSettings", "objectiveSettings", "objective"]),
                aperture: text(
                    node,
                    &["scanSettings", "illuminationSettings", "numericalAperture"],
                ),
                creation_date: text(node, &["creationDate"]),
                device_model: child(node, "device")
                    .and_then(|d| d.attribute("model"))
                    .map(str::to_string),
                device_version: child(node, "device")
                    .and_then(|d| d.attribute("version"))
                    .map(str::to_string),
                nm_offset_x: ox,
                nm_offset_y: oy,
                dimensions: dimensions
                    .into_iter()
                    .map(|(i, width, nm)| (i, nm, width))
                    .collect(),
            });
        }
        let brightfield = |i: &&Image| i.illumination.as_deref() == Some(BRIGHTFIELD);
        let mains: Vec<&Image> = images
            .iter()
            .filter(|i| !i.macro_)
            .filter(brightfield)
            .collect();
        let first = *mains.first().ok_or_else(|| damaged("SCN: no main image"))?;
        if mains.len() > MAX_AREAS {
            return Err(unsupported(
                Container::Tiff,
                Feature::Layout(format!("SCN: {} main images", mains.len()).into()),
            ));
        }
        for m in &mains {
            if m.objective != first.objective || m.dimensions.len() != first.dimensions.len() {
                return Err(unsupported(
                    Container::Tiff,
                    Feature::Layout("SCN: dissimilar main images".into()),
                ));
            }
        }

        check_level_count(first.dimensions.len())?;

        // nm per pixel of each level: the densest of the main images
        let mut nm_per_px: Vec<f64> = first.dimensions.iter().map(|d| d.1).collect();
        for m in &mains[1..] {
            for (l, d) in m.dimensions.iter().enumerate() {
                let f = first.dimensions[l];
                if !same_resolution((d.1, d.2), (f.1, f.2)) {
                    return Err(damaged("SCN: inconsistent main image resolutions"));
                }
                nm_per_px[l] = nm_per_px[l].min(d.1);
            }
        }
        let mut levels: Vec<Vec<Area>> = Vec::new();
        for (l, &nm) in nm_per_px.iter().enumerate() {
            let mut areas = Vec::new();
            for m in &mains {
                let image = TiffImage::new(tiff, blob, m.dimensions[l].0).await?;
                // the area's far corner within `i64`: its tiles' places, the bounds below
                let x = (m.nm_offset_x as f64 / nm) as i64;
                let y = (m.nm_offset_y as f64 / nm) as i64;
                if x.checked_add_unsigned(image.width).is_none()
                    || y.checked_add_unsigned(image.height).is_none()
                {
                    return Err(damaged(format!("SCN: an image at {x},{y}")));
                }
                areas.push(Area { image, x, y });
            }
            levels.push(areas);
        }
        let mut sizes = Vec::with_capacity(nm_per_px.len());
        for &nm in &nm_per_px {
            sizes.push((level_side(nm_across, nm)?, level_side(nm_down, nm)?));
        }

        let mut macros = images.iter().filter(|i| i.macro_).filter(brightfield);
        let macro_image = match (macros.next(), macros.next()) {
            (_, Some(_)) => return Err(damaged("SCN: several macro images")),
            (Some(m), None) => Some(TiffImage::new(tiff, blob, m.dimensions[0].0).await?),
            (None, None) => None,
        };

        let mut props = Properties::new();
        props.insert("openslide.vendor".into(), "leica".into());
        if let Some(b) = barcode {
            props.insert("leica.barcode".into(), b.clone());
            props.insert("openslide.barcode".into(), b);
        }
        for (k, v) in [
            ("leica.aperture", &first.aperture),
            ("leica.creation-date", &first.creation_date),
            ("leica.device-model", &first.device_model),
            ("leica.device-version", &first.device_version),
            ("leica.illumination-source", &first.illumination),
            ("leica.objective", &first.objective),
        ] {
            if let Some(v) = v {
                props.insert(k.into(), v.clone());
            }
        }
        // OpenSlide copies the objective only when it is an integer
        if let Some(o) = first
            .objective
            .as_deref()
            .and_then(|o| o.parse::<i64>().ok())
        {
            props.insert("openslide.objective-power".into(), o.to_string());
        }
        let ifd0_index = levels[0][0].image.ifd;
        let ifd0 = &tiff.ifds[ifd0_index];
        for (t, k) in [
            (tag::MAKE, "tiff.Make"),
            (tag::MODEL, "tiff.Model"),
            (tag::SOFTWARE, "tiff.Software"),
            (tag::DATE_TIME, "tiff.DateTime"),
        ] {
            if let Some(v) = cx.tiff_string(tiff, ifd0_index, t).await? {
                props.insert(k.into(), v.to_string());
            }
        }
        tiff_resolution_mpp(tiff, blob, ifd0, &mut props).await?;
        let (mut x0, mut y0, mut x1, mut y1) = (i64::MAX, i64::MAX, i64::MIN, i64::MIN);
        for (n, a) in levels[0].iter().enumerate() {
            // at most 2^31 (`MAX_LEVEL_SIDE`), and the far corner checked above
            let (w, h) = (
                i64::try_from(a.image.width).unwrap_or(i64::MAX),
                i64::try_from(a.image.height).unwrap_or(i64::MAX),
            );
            props.insert(format!("openslide.region[{n}].x"), a.x.to_string());
            props.insert(format!("openslide.region[{n}].y"), a.y.to_string());
            props.insert(format!("openslide.region[{n}].width"), w.to_string());
            props.insert(format!("openslide.region[{n}].height"), h.to_string());
            (x0, y0) = (x0.min(a.x), y0.min(a.y));
            (x1, y1) = (x1.max(a.x.saturating_add(w)), y1.max(a.y.saturating_add(h)));
        }
        props.insert("openslide.bounds-x".into(), x0.to_string());
        props.insert("openslide.bounds-y".into(), y0.to_string());
        props.insert(
            "openslide.bounds-width".into(),
            x1.saturating_sub(x0).to_string(),
        );
        props.insert(
            "openslide.bounds-height".into(),
            y1.saturating_sub(y0).to_string(),
        );

        let base = sizes[0];
        let mut items_made = Items::default();
        let mut sources = Vec::with_capacity(levels.len());
        for (l, (&(w, h), areas)) in sizes.iter().zip(&levels).enumerate() {
            let level = u16::try_from(l).map_err(|_| {
                unsupported(
                    Container::Tiff,
                    Feature::Layout(format!("SCN: {} levels", levels.len()).into()),
                )
            })?;
            // one item a tile of each area, charged before the list is made; its index by `index`.
            // An area's tile is numbered in `TILE_BITS` bits of its chunk number.
            let mut tiles = 0u64;
            for a in areas {
                let g = a.image.grid();
                let n = g.cols().saturating_mul(g.rows());
                if n >= 1 << TILE_BITS {
                    return Err(damaged(format!("SCN: a main image of {n} tiles")));
                }
                tiles = tiles.saturating_add(n);
            }
            items_made.charge(cx.limits(), tiles)?;
            let (placed, spatial) = items_made.index(cx.limits(), items(areas))?;
            let mut codecs = SmallVec::new();
            let mut indices = Vec::with_capacity(areas.len());
            let tiles: Vec<Size> = areas.iter().map(|a| a.image.tile).collect();
            for (n, a) in areas.iter().enumerate() {
                // below `MAX_AREAS`: each area's tables named by its number
                let k = u16::try_from(n).unwrap_or(u16::MAX);
                let src = a.image.level(main, k, level, 1.0);
                let Layout::Grid { index, .. } = src.layout else {
                    return Err(damaged("SCN: a TIFF image without a grid"));
                };
                codecs.extend(src.codecs);
                indices.push(index);
            }
            let regions = areas
                .iter()
                .map(|a| Region {
                    x: a.x,
                    y: a.y,
                    width: a.image.width,
                    height: a.image.height,
                })
                .collect();
            let tile_hint = areas[0].image.tile;
            sources.push(LevelSource {
                extent: Extent { w, h },
                downsample: mean_downsample(base, (w, h)),
                tile_hint,
                layout: Layout::Placed {
                    spatial,
                    items: placed,
                    index: Arc::new(AreaIndex::new(indices, &tiles)),
                },
                codecs,
                missing: Missing::Background,
                access: Access::Tiles,
                regions: Some(Arc::new(Regions(regions))),
            });
        }

        let icc = tiff.bytes_at(ifd0, tag::ICC_PROFILE).map(|at| match at {
            BytesAt::Inline(b) => IccSource::Bytes(b.into()),
            BytesAt::File(range) => IccSource::Range { blob: main, range },
        });
        let associated = macro_image
            .into_iter()
            .map(|img| AssociatedDesc {
                name: "macro".into(),
                // tables of their own: image `u16::MAX` is no image of the slide's
                source: img.level(main, u16::MAX, 0, 1.0),
            })
            .collect();
        Ok(SlideParts {
            properties: props,
            levels: sources,
            associated,
            icc,
        })
    }
}

/// Whether two main images have the same resolution at a level, each given as (nm per pixel,
/// width): within 2 % (OpenSlide's test), or the same once each width is allowed its rounding
/// (±1 pixel). Small regions at low levels are only a few pixels wide, so that rounding alone
/// can exceed 2 %: OpenSlide rejects such slides (its issue #207).
fn same_resolution(a: (f64, i64), b: (f64, i64)) -> bool {
    if 1.0 - (a.0 - b.0).abs() / b.0 >= 0.98 {
        return true;
    }
    // nm per pixel with the width one pixel more or one less: the image size in nm divided
    let range = |(nm, w): (f64, i64)| {
        // in f64: a width from the XML may be i64::MAX
        let (w, across) = (w as f64, nm * w as f64);
        (across / (w + 1.0), across / (w - 1.0).max(1.0))
    };
    let (a, b) = (range(a), range(b));
    a.0 <= b.1 && b.0 <= a.1
}

/// A Leica XML description in the first directory.
fn detect(desc: &str) -> bool {
    XMLNS.iter().any(|ns| desc.contains(ns))
        && parse_xml(desc, "SCN XML", MAX_XML_NESTING, Default::default())
            .is_ok_and(|d| XMLNS.contains(&d.root_element().tag_name().namespace().unwrap_or("")))
}

/// A damaged file.
fn damaged(detail: impl Into<String>) -> Error {
    corrupt(CorruptKind::Other, detail.into())
}

fn attr(n: roxmltree::Node, name: &str) -> Result<i64> {
    n.attribute(name)
        .and_then(|v| v.trim().parse().ok())
        .ok_or_else(|| {
            damaged(format!(
                "SCN: {} without integer {name}",
                n.tag_name().name()
            ))
        })
}

fn child<'a, 'i>(n: roxmltree::Node<'a, 'i>, name: &str) -> Option<roxmltree::Node<'a, 'i>> {
    n.children()
        .find(|c| c.is_element() && c.tag_name().name() == name)
}

/// Text of the element at `path` below `n`.
fn text(n: roxmltree::Node, path: &[&str]) -> Option<String> {
    let mut n = n;
    for p in path {
        n = child(n, p)?;
    }
    n.text().map(str::to_string)
}

/// Pixels of a level spanning `nm` nanometres at `per_px` nanometres a pixel: at least 1, at
/// most a TIFF image's side.
fn level_side(nm: i64, per_px: f64) -> Result<u64> {
    let v = (nm as f64 / per_px).ceil();
    if !(v >= 1.0 && v <= MAX_LEVEL_SIDE as f64) {
        return Err(damaged(format!(
            "SCN: a level of {v} pixels across {nm} nm"
        )));
    }
    // a whole number within 1..=2^31: exact as a u64
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "checked above"
    )]
    Ok(v as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    /// Main images of the same resolution at a level: within 2 %, or within each width's
    /// rounding.
    #[rstest]
    #[case::within_2_percent((4000.0, 1000), (4050.0, 990), true)]
    // 1500 nm per pixel over 50 pixels: further than one pixel of rounding
    #[case::past_rounding((1500.0, 50), (1000.0, 100), false)]
    // 32 pixels of 1000 nm stored as 31: 3.2 % off, OpenSlide rejects it, the rounding
    // accounts for it
    #[case::rounding_of_a_small_region((32000.0 / 31.0, 31), (1000.0, 500), true)]
    // a different objective is still refused
    #[case::other_objective((500.0, 400), (1000.0, 200), false)]
    #[case::identical((250.0, 4000), (250.0, 4000), true)]
    #[case::within_2_percent_below((985.0, 1000), (1000.0, 1000), true)]
    // one pixel wide: its rounding allows half to twice the size
    #[case::one_pixel((1000.0, 1), (1900.0, 1), true)]
    #[case::zero_nm((5.0, 10), (0.0, 10), false)]
    #[case::nan((f64::NAN, 10), (1.0, 10), false)]
    #[case::infinite((f64::INFINITY, 10), (1.0, 10), false)]
    fn resolutions(#[case] a: (f64, i64), #[case] b: (f64, i64), #[case] same: bool) {
        assert_eq!(same_resolution(a, b), same);
    }

    /// Widths come from the XML (`sizeX`, any positive i64).
    #[rstest]
    #[case::max_width_first((1.0, i64::MAX), (1000.0, 5))]
    #[case::max_width_second((1000.0, 5), (1.0, i64::MAX))]
    fn resolutions_of_huge_widths(#[case] a: (f64, i64), #[case] b: (f64, i64)) {
        // a width of i64::MAX does not overflow
        let r = std::panic::catch_unwind(|| same_resolution(a, b));
        assert_eq!(r.ok(), Some(false));
    }

    const NS: &str = "http://www.leica-microsystems.com/scn/2010/10/01";

    #[rstest]
    #[case::second_namespace(format!("<scn xmlns=\"{NS}\"/>"), true)]
    #[case::first_namespace("<scn xmlns=\"http://www.leica-microsystems.com/scn/2010/03/10\"><collection/></scn>".to_string(), true)]
    #[case::namespace_in_a_child(format!("<other><scn xmlns=\"{NS}\"/></other>"), false)]
    #[case::namespace_in_text(format!("<other>{NS}</other>"), false)]
    #[case::other_namespace(format!("<scn xmlns=\"{NS}/x\"/>"), false)]
    #[case::broken(format!("<scn xmlns=\"{NS}\">"), false)]
    #[case::prefixed(format!("<l:scn xmlns:l=\"{NS}\"/>"), true)]
    #[case::plain_text("Aperio Image Library".to_string(), false)]
    fn detection(#[case] desc: String, #[case] leica: bool) {
        assert_eq!(detect(&desc), leica);
    }

    #[test]
    fn integer_attributes_and_text_paths() {
        let doc = roxmltree::Document::parse(
            "<image><view sizeX=\" 12 \" sizeY=\"1.5\" offsetX=\"-3\" big=\"9223372036854775808\"/>\
             <scanSettings><objectiveSettings><objective>20</objective></objectiveSettings>\
             </scanSettings><creationDate/></image>",
        )
        .unwrap();
        let image = doc.root_element();
        let view = child(image, "view").unwrap();
        assert_eq!(attr(view, "sizeX").unwrap(), 12);
        assert_eq!(attr(view, "offsetX").unwrap(), -3);
        for (name, msg) in [
            ("sizeY", "SCN: view without integer sizeY"),
            ("big", "SCN: view without integer big"),
            ("absent", "SCN: view without integer absent"),
        ] {
            assert_eq!(
                attr(view, name).unwrap_err().to_string(),
                damaged(msg).to_string()
            );
        }
        assert_eq!(
            text(image, &["scanSettings", "objectiveSettings", "objective"]).as_deref(),
            Some("20")
        );
        assert_eq!(text(image, &["scanSettings", "illuminationSettings"]), None);
        assert_eq!(text(image, &["creationDate"]), None, "no text");
        assert_eq!(text(image, &[]), None, "the element's own text");
        assert!(child(image, "pixels").is_none());
    }

    /// Level sides from the collection: at least a pixel, at most a TIFF image's side.
    #[rstest]
    #[case(64000, 250.0, Some(256))]
    #[case(64001, 250.0, Some(257))]
    #[case(1, 250.0, Some(1))]
    #[case(0, 250.0, None)]
    #[case(-5, 250.0, None)]
    #[case(64000, 0.0, None)]
    #[case(64000, f64::NAN, None)]
    #[case(i64::MAX, 1.0, None)]
    #[case(1 << 31, 1.0, Some(1 << 31))]
    #[case((1 << 31) + 1, 1.0, None)]
    fn level_sides(#[case] nm: i64, #[case] per_px: f64, #[case] want: Option<u64>) {
        assert_eq!(level_side(nm, per_px).ok(), want);
    }
}
