//! Opening a BIF: levels from the `level=` descriptions, their sizes from the stitching data,
//! `ventana.*` properties from the iScan XMP.

use std::sync::Arc;

use crate::core::{
    error::{CorruptKind, Error, Feature, Result, corrupt, unsupported},
    geom::{Extent, Size},
    io::{BoxFut, ProfileId},
    pixel::SampleLayout,
    source::{AssociatedDesc, Container, IccSource, ImageDesc, Layout, Metadata, Plane, Vendor},
};

use crate::formats::{
    Driver, Hit, MAX_LEVEL_SIDE, OpenCtx, Probe, SlideParts, background, bounds, check_level_count,
    main_file_fails_the_open, mpp,
    placed::{Items, Regions},
    properties::Properties,
    tiff::{BytesAt, Tiff, TiffImage, tag},
    xml::{MAX_XML_NESTING, parse_xml},
};

use super::{
    reader::{BifLevel, items},
    stitching::{stitching, xml_text},
};

/// Ventana BIF: the XMP of the first directory names the iScan.
pub(crate) struct Bif;

impl Driver for Bif {
    fn container(&self) -> Container {
        Container::Tiff
    }

    fn name(&self) -> &'static str {
        "bif"
    }

    fn probe<'a>(&'a self, p: &'a Probe<'a>) -> BoxFut<'a, Result<Option<Hit>>> {
        Box::pin(async move {
            let (Some(tiff), Some(main)) = (p.tiff().await?, p.main()) else {
                return Ok(None);
            };
            let Some(first) = tiff.ifds.first().filter(|_| !tiff.is_ndpi()) else {
                return Ok(None);
            };
            let Some(xmp) = tiff.bytes(main.as_ref(), first, tag::XMP).await? else {
                return Ok(None);
            };
            if memchr::memmem::find(&xmp, b"iScan").is_none() {
                return Ok(None);
            }
            Ok(Some(Hit {
                profile: ProfileId::BIF,
                state: Box::new(Arc::clone(tiff)),
            }))
        })
    }

    fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, hit: Hit) -> BoxFut<'a, Result<SlideParts>> {
        Box::pin(async move {
            let tiff = hit
                .state
                .downcast::<Arc<Tiff>>()
                .map_err(|_| corrupt(CorruptKind::Other, "BIF: a hit of another driver"))?;
            open(cx, &tiff).await
        })
    }
}

/// A damaged file.
fn damaged(detail: impl Into<String>) -> Error {
    corrupt(CorruptKind::Other, detail.into())
}

fn parse_level_desc(d: &str) -> Option<(i64, f64)> {
    let mut level = None;
    let mut mag = None;
    for tok in d.split(' ') {
        match tok.split_once('=') {
            Some(("level", v)) => level = v.parse().ok(),
            Some(("mag", v)) => mag = v.replace(',', ".").parse().ok(),
            _ => {}
        }
    }
    Some((level?, mag?))
}

/// A level side from the stitching arithmetic: at least 1, at most a TIFF image's side.
fn side(v: f64) -> Result<u64> {
    let v = v.ceil();
    if !(v >= 1.0 && v <= MAX_LEVEL_SIDE as f64) {
        return Err(damaged(format!("BIF: a level of {v} pixels")));
    }
    // a whole number within 1..=2^31: exact as a u64
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "checked above"
    )]
    Ok(v as u64)
}

async fn open(cx: &OpenCtx<'_>, tiff: &Tiff) -> Result<SlideParts> {
    let main = cx.main();
    let main_blob = cx.blob(main)?;
    let blob = main_blob.as_ref();
    let mut found: Vec<(i64, f64, usize)> = Vec::new();
    let mut associated = Vec::new();
    for i in 0..tiff.ifds.len() {
        let Some(d) = cx.tiff_string(tiff, i, tag::IMAGE_DESCRIPTION).await? else {
            continue;
        };
        if d.contains("level=") {
            let (l, m) = parse_level_desc(&d)
                .ok_or_else(|| damaged(format!("BIF: level description {d:?}")))?;
            found.push((l, m, i));
            check_level_count(found.len())?;
        } else if let Some(name) = match &*d {
            "Label Image" | "Label_Image" => Some("macro"),
            "Thumbnail" => Some("thumbnail"),
            _ => None,
        } {
            // a damaged associated image is left out; a failure of the storage, a limit or a
            // cancel fails the open
            match TiffImage::new(tiff, blob, i).await {
                Ok(img) => associated.push((name.to_string(), img)),
                Err(e) if main_file_fails_the_open(&e) => return Err(e),
                Err(_) => {}
            }
        }
    }
    if found.is_empty() {
        return Err(damaged("BIF: no pyramid level"));
    }
    found.sort_by_key(|f| f.0);
    let mag0 = found[0].1;
    let ifd0 = found[0].2;
    let img0 = TiffImage::new(tiff, blob, ifd0).await?;
    let (tw, th) = (img0.tile.w, img0.tile.h);
    let encode = tiff.bytes(blob, &tiff.ifds[ifd0], tag::XMP).await?;
    let (areas, adv) = match encode {
        Some(x) => stitching(&xml_text(&x), tw, th)?,
        None => (Vec::new(), (f64::from(tw), f64::from(th))),
    };
    // of every area, each walked once for all the levels: its extent, and its tiles counted
    let extents: Vec<(f64, f64)> = areas.iter().map(|a| a.extent(adv, (tw, th))).collect();
    let tiles = areas.iter().fold(0u64, |n, a| {
        n.saturating_add(
            a.across
                .unsigned_abs()
                .saturating_mul(a.down.unsigned_abs()),
        )
    });
    let mut levels = Vec::new();
    for (_, mag, ifd) in found {
        let img = TiffImage::new(tiff, blob, ifd).await?;
        let ds = mag0 / mag;
        if !(1.0..=65536.0).contains(&ds) {
            return Err(damaged(format!(
                "BIF: magnification {mag} for level 0 at {mag0}"
            )));
        }
        let (width, height) = if areas.is_empty() {
            (img.width, img.height)
        } else {
            // right and bottom edge of the last tiles, as OpenSlide computes them
            let (ax, ay) = (adv.0 / ds, adv.1 / ds);
            let (sw, sh) = (f64::from(tw) / ds, f64::from(th) / ds);
            let mut right = 0f64;
            let mut bottom = 0f64;
            for (a, &(w, h)) in areas.iter().zip(&extents) {
                if a.placed.is_some() {
                    right = right.max((a.x + w) / ds);
                    bottom = bottom.max((a.y + h) / ds);
                    continue;
                }
                let off_x = (a.x - a.start_col as f64 * adv.0) / ds;
                let off_y = (a.y - a.start_row as f64 * adv.1) / ds;
                right = right.max((a.start_col + a.across - 1) as f64 * ax + off_x + sw);
                bottom = bottom.max((a.start_row + a.down - 1) as f64 * ay + off_y + sh);
            }
            (side(right)?, side(bottom)?)
        };
        levels.push(BifLevel {
            // within 1..=65536 (checked above): a whole number of level-0 tiles a tile
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "ds is within 1..=65536"
            )]
            spt: (ds as u64).max(1),
            img,
            ds,
            width,
            height,
        });
    }
    levels.sort_by_key(|l| std::cmp::Reverse(l.img.width));

    let mut props = Properties::new();
    props.insert("openslide.vendor".into(), "ventana".into());
    if let Some(x) = tiff.bytes(blob, &tiff.ifds[0], tag::XMP).await? {
        let x = xml_text(&x);
        if let Ok(doc) = parse_xml(&x, "BIF XMP", MAX_XML_NESTING, Default::default()) {
            let r = doc.root_element();
            let iscan = if r.has_tag_name("iScan") {
                Some(r)
            } else {
                r.children().find(|c| c.has_tag_name("iScan"))
            };
            if let Some(n) = iscan {
                for a in n.attributes() {
                    if !a.value().is_empty() {
                        props.insert(format!("ventana.{}", a.name()), a.value().to_string());
                    }
                }
            }
        }
    }
    if let Some(m) = props
        .get("ventana.Magnification")
        .and_then(|m| m.parse::<i64>().ok())
    {
        props.insert("openslide.objective-power".into(), m.to_string());
    }
    if let Some(r) = props
        .get("ventana.ScanRes")
        .and_then(|m| m.parse::<f64>().ok())
        .filter(|r| r.is_finite() && *r > 0.0)
    {
        props.insert("openslide.mpp-x".into(), format!("{r}"));
        props.insert("openslide.mpp-y".into(), format!("{r}"));
    }
    if let Some(d) = cx.tiff_string(tiff, ifd0, tag::IMAGE_DESCRIPTION).await? {
        props.insert("openslide.comment".into(), d.to_string());
        props.insert("tiff.ImageDescription".into(), d.to_string());
    }
    // the scanned areas where level 0 paints them (OpenSlide's `set_region_props` puts them on
    // the tile grid, leaving out the stage positions its own pixels follow)
    for (n, (a, &extent)) in areas.iter().zip(&extents).enumerate() {
        let r = a.rect(extent, 1.0);
        for (k, v) in [
            ("x", r.x),
            ("y", r.y),
            ("width", i64::try_from(r.width).unwrap_or(i64::MAX)),
            ("height", i64::try_from(r.height).unwrap_or(i64::MAX)),
        ] {
            props.insert(format!("openslide.region[{n}].{k}"), v.to_string());
        }
    }

    let mut items_made = Items::default();
    let mut sources = Vec::with_capacity(levels.len());
    for (i, l) in levels.iter().enumerate() {
        let level = u16::try_from(i).map_err(|_| {
            unsupported(
                Container::Tiff,
                Feature::Layout(format!("BIF: {} levels", levels.len()).into()),
            )
        })?;
        let mut src = l.img.level(main, 0, level, l.ds);
        if areas.is_empty() {
            // a plain grid: the TIFF image as stored
            sources.push(src);
            continue;
        }
        // every tile of every area at each level, charged before the list is made; its index
        // by `index`
        items_made.charge(cx.limits(), tiles)?;
        let (placed, spatial) = items_made.index(cx.limits(), items(l, &areas, adv, (tw, th)))?;
        let Layout::Grid { index, .. } = src.layout else {
            return Err(damaged("BIF: a TIFF level without a grid"));
        };
        src.layout = Layout::Placed {
            spatial,
            items: placed,
            index,
        };
        src.extent = Extent {
            w: l.width,
            h: l.height,
        };
        // a level-0 tile at this level's scale, at least a pixel
        let hint = |t: u32| {
            let v = (f64::from(t) / l.ds).round().max(1.0);
            // at most the tile's side: within a u32
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "between 1 and the tile side"
            )]
            let v = v as u32;
            v
        };
        src.tile_hint = Size {
            w: hint(tw),
            h: hint(th),
        };
        src.regions = Some(Arc::new(Regions(
            areas
                .iter()
                .zip(&extents)
                .map(|(a, &extent)| a.rect(extent, l.ds))
                .collect(),
        )));
        sources.push(src);
    }

    let icc = tiff
        .bytes_at(&tiff.ifds[levels[0].img.ifd], tag::ICC_PROFILE)
        .map(|at| match at {
            BytesAt::Inline(b) => IccSource::Bytes(b.into()),
            BytesAt::File(range) => IccSource::Range { blob: main, range },
        });
    let associated = associated
        .into_iter()
        .enumerate()
        .map(|(k, (name, img))| AssociatedDesc {
            name,
            // tables of their own: image `u16::MAX` is no image of the slide's
            source: img.level(main, u16::MAX, u16::try_from(k).unwrap_or(u16::MAX), 1.0),
        })
        .collect();
    let bg = background(&props);
    let meta = Metadata {
        container: Container::Tiff,
        vendor: Some(Vendor::Ventana),
        flavor: "ventana",
        mpp: mpp(&props),
        objective_power: props
            .get("openslide.objective-power")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0),
        bounds: bounds(&props),
        background: bg,
    };
    Ok(SlideParts {
        meta,
        properties: props,
        images: vec![ImageDesc {
            plane: Plane::default(),
            layout: SampleLayout::RGB8,
            background: bg,
            levels: sources,
        }],
        associated,
        icc,
    })
}

#[cfg(test)]
mod tests {
    use super::parse_level_desc;
    use rstest::rstest;

    /// `level=N mag=M` among other space-separated words, in any order; the last of a word
    /// repeated is kept, and a word that does not parse is no value.
    #[rstest]
    #[case::plain("level=0 mag=20", Some((0, 20.0)))]
    #[case::reversed("mag=40 level=2", Some((2, 40.0)))]
    #[case::comma_decimal("level=1 mag=2,5", Some((1, 2.5)))]
    #[case::other_words("level=0 mag=20 quality=95", Some((0, 20.0)))]
    #[case::exponent("mag=1e3 level=0", Some((0, 1000.0)))]
    #[case::negative_level("level=-1 mag=1", Some((-1, 1.0)))]
    #[case::double_space("level=0  mag=20", Some((0, 20.0)))]
    #[case::repeated("level=1 level=2 mag=3", Some((2, 3.0)))]
    #[case::repeated_bad_last("level=1 mag=3 level=x", None)]
    #[case::no_mag("level=0", None)]
    #[case::no_level("mag=20", None)]
    #[case::bad_level("level=x mag=1", None)]
    #[case::fractional_level("level=1.0 mag=1", None)]
    #[case::level_past_i64("level=9223372036854775808 mag=1", None)]
    #[case::space_after_equals("level= 0 mag=1", None)]
    #[case::tab("level=0\tmag=20", None)]
    #[case::empty("", None)]
    #[case::uppercase("LEVEL=0 MAG=20", None)]
    fn level_descriptions(#[case] d: &str, #[case] want: Option<(i64, f64)>) {
        assert_eq!(parse_level_desc(d), want);
    }

    /// Non-finite magnifications parse; the level loop refuses them by their downsample.
    #[rstest]
    #[case("level=0 mag=NaN")]
    #[case("level=0 mag=inf")]
    #[case("level=0 mag=-0")]
    fn odd_magnifications_parse(#[case] d: &str) {
        let (l, m) = parse_level_desc(d).unwrap();
        assert_eq!(l, 0);
        assert!(!(1.0..=65536.0).contains(&(20.0 / m)), "{m}");
    }
}
