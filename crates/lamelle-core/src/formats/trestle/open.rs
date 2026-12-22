//! Opening a Trestle TIFF: detection, levels with their tile overlaps, the `trestle.*` properties
//! from the description, the macro image from the `.Full` file beside the slide.

use std::sync::Arc;

use crate::core::{
    error::{CorruptKind, Error, Feature, Result, corrupt, unsupported},
    geom::{Extent, Size},
    io::{Blob, BoxFut, ProfileId, path::strip_extension},
    pixel::SampleLayout,
    source::{AssociatedDesc, Container, IccSource, ImageDesc, Layout, Metadata, Plane, Vendor},
};

use crate::formats::{
    Driver, Hit, OpenCtx, Probe, SlideParts, background, bounds, check_level_count, fails_the_open,
    mean_downsample, mpp,
    placed::Items,
    properties::{Properties, fmt_f64},
    restart::jpeg_image,
    tiff::{BytesAt, Tiff, TiffImage, tag},
};

use super::reader::items;

const DOCUMENT_NAME: u16 = 269;
const X_POSITION: u16 = 286;
const Y_POSITION: u16 = 287;
const ARTIST: u16 = 315;
const HOST_COMPUTER: u16 = 316;
const COPYRIGHT: u16 = 33432;

/// The macro image is a JPEG file of at most this size, and of
/// [`Limits::image_bytes`](crate::core::limits::Limits::image_bytes).
const MAX_MACRO_BYTES: u64 = 64 << 20;

/// Trestle (MedScan): OpenSlide's test, `Software` of the first directory starts with
/// `MedScan`, that directory has a description, and every directory is tiled.
pub(crate) struct Trestle;

/// What the probe found: the directories, the first description, and the name of the macro
/// file beside the slide.
struct Found {
    tiff: Arc<Tiff>,
    desc: Arc<str>,
    full: String,
}

impl Driver for Trestle {
    fn container(&self) -> Container {
        Container::Tiff
    }

    fn name(&self) -> &'static str {
        "trestle"
    }

    fn probe<'a>(&'a self, p: &'a Probe<'a>) -> BoxFut<'a, Result<Option<Hit>>> {
        Box::pin(async move {
            let Some(tiff) = p.tiff().await? else {
                return Ok(None);
            };
            let Some(first) = tiff.ifds.first().filter(|_| !tiff.is_ndpi()) else {
                return Ok(None);
            };
            let tiff = Arc::clone(tiff);
            // the description of every TIFF is read first, then the software
            let desc = p
                .tiff_string(0, tag::IMAGE_DESCRIPTION)
                .await?
                .unwrap_or_else(|| Arc::from(""));
            let medscan = p
                .tiff_string(0, tag::SOFTWARE)
                .await?
                .is_some_and(|s| s.starts_with("MedScan"));
            if !(medscan
                && tiff.has(first, tag::IMAGE_DESCRIPTION)
                && tiff.ifds.iter().all(|d| tiff.has(d, tag::TILE_WIDTH)))
            {
                return Ok(None);
            }
            // `<slide without extension>.Full`, beside the slide
            let name = p.path().rsplit('/').next().unwrap_or_default();
            let full = format!("{}.Full", strip_extension(name));
            Ok(Some(Hit {
                profile: ProfileId::GENERIC_TIFF,
                state: Box::new(Found { tiff, desc, full }),
            }))
        })
    }

    fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, hit: Hit) -> BoxFut<'a, Result<SlideParts>> {
        Box::pin(async move {
            let found = hit
                .state
                .downcast::<Found>()
                .map_err(|_| corrupt(CorruptKind::Other, "Trestle: a hit of another driver"))?;
            open(cx, *found).await
        })
    }
}

/// A damaged file.
fn damaged(detail: String) -> Error {
    corrupt(CorruptKind::Other, detail)
}

async fn open(cx: &OpenCtx<'_>, found: Found) -> Result<SlideParts> {
    let Found { tiff, desc, full } = found;
    let main = cx.main();
    let main_blob = cx.blob(main)?;
    let blob = main_blob.as_ref();
    let mut props = Properties::new();
    props.insert("openslide.vendor".into(), "trestle".into());
    // "Background Color=FFFFFF;White Balance=...;Objective Power=10;...;OverlapsXY=64 64 32 32 ..."
    for item in desc.split(';') {
        if let Some((k, v)) = item.split_once('=') {
            let trim = |s: &str| {
                s.trim_matches(|c: char| c.is_ascii_whitespace())
                    .to_string()
            };
            props.insert(format!("trestle.{}", trim(k)), trim(v));
        }
    }
    // (x, y) per directory; directories past the list have none. OpenSlide leaves a value that
    // does not parse undefined: 0 here. Values are separated by runs of whitespace: OpenSlide
    // splits on each single space, so two spaces in a row shift the later pairs there
    let overlaps: Vec<u64> = props
        .get("trestle.OverlapsXY")
        .map(|s| {
            s.split_ascii_whitespace()
                .map(|v| v.parse().unwrap_or(0))
                .collect()
        })
        .unwrap_or_default();

    // each directory is a level
    check_level_count(tiff.ifds.len())?;
    let mut items_made = Items::default();
    let mut levels = Vec::new();
    let mut first_ifd = None;
    let mut base = None;
    let mut last_ds = None;
    for i in 0..tiff.ifds.len() {
        let img = TiffImage::new(&tiff, blob, i).await?;
        let g = img.grid();
        let (tw, th) = (img.tile.w, img.tile.h);
        let ox = overlaps.get(2 * i).copied().unwrap_or(0);
        let oy = overlaps.get(2 * i + 1).copied().unwrap_or(0);
        if ox >= u64::from(tw) || oy >= u64::from(th) {
            return Err(damaged(format!(
                "Trestle: directory {i}: overlaps {ox}x{oy} of {tw}x{th} tiles"
            )));
        }
        // below the tile sides, u32
        let (ox, oy) = (
            u32::try_from(ox).unwrap_or(u32::MAX),
            u32::try_from(oy).unwrap_or(u32::MAX),
        );
        // tiles - 1 overlaps across each axis: each overlap is less than a tile, so the
        // subtraction stays within the TIFF's size
        let (cols, rows) = (g.cols(), g.rows());
        let shrink = |n: u64, o: u32, len: u64| {
            n.saturating_sub(1)
                .checked_mul(u64::from(o))
                .and_then(|o| len.checked_sub(o))
                .unwrap_or(0)
        };
        let width = shrink(cols, ox, img.width);
        let height = shrink(rows, oy, img.height);
        if width == 0 || height == 0 {
            return Err(damaged(format!("Trestle: directory {i}: empty image")));
        }
        let base = *base.get_or_insert((width, height));
        let ds = mean_downsample(base, (width, height));
        if last_ds.is_some_and(|p| ds < p) {
            return Err(damaged("Trestle: level downsamples out of order".into()));
        }
        last_ds = Some(ds);
        let level = u16::try_from(i).map_err(|_| {
            unsupported(
                Container::Tiff,
                Feature::Layout(format!("{} levels", tiff.ifds.len()).into()),
            )
        })?;
        // one item a tile, charged before the list is made; its index charged by `index`
        items_made.charge(cx.limits(), cols.saturating_mul(rows))?;
        let (placed, spatial) = items_made.index(
            cx.limits(),
            items(img.tile, (ox, oy), cols, rows, (width, height)),
        )?;
        let mut l = img.level(main, 0, level, ds);
        let Layout::Grid { index, .. } = l.layout else {
            return Err(damaged("Trestle: a TIFF level without a grid".into()));
        };
        l.layout = Layout::Placed {
            spatial,
            items: placed,
            index,
        };
        l.extent = Extent {
            w: width,
            h: height,
        };
        // reads aligned on the advance decode each tile once
        l.tile_hint = Size {
            w: tw - ox,
            h: th - oy,
        };
        first_ifd.get_or_insert(img.ifd);
        levels.push(l);
    }
    let Some(ifd0) = first_ifd else {
        return Err(damaged("Trestle: no level".into()));
    };

    if let Some(p) = props.get("trestle.Objective Power")
        && let Ok(v) = p.parse::<i64>()
    {
        props.insert("openslide.objective-power".into(), v.to_string());
    }
    if let Some(c) = props.get("trestle.Background Color") {
        let hex = c.strip_prefix("0x").or(c.strip_prefix("0X")).unwrap_or(c);
        if let Ok(v) = u64::from_str_radix(hex, 16) {
            props.insert(
                "openslide.background-color".into(),
                format!("{:06X}", v & 0xff_ffff),
            );
        }
    }
    tiff_properties(cx, &tiff, blob, &mut props).await?;
    // the resolution tags hold micrometres per pixel, not pixels per unit
    for (from, to) in [
        ("tiff.XResolution", "openslide.mpp-x"),
        ("tiff.YResolution", "openslide.mpp-y"),
    ] {
        if let Some(v) = props.get(from).cloned() {
            props.insert(to.into(), v);
        }
    }

    let associated = macro_image(cx, &full).await?.into_iter().collect();
    let icc = tiff
        .bytes_at(&tiff.ifds[ifd0], tag::ICC_PROFILE)
        .map(|at| match at {
            BytesAt::Inline(b) => IccSource::Bytes(b.into()),
            BytesAt::File(range) => IccSource::Range { blob: main, range },
        });
    let bg = background(&props);
    let meta = Metadata {
        container: Container::Tiff,
        vendor: Some(Vendor::Trestle),
        flavor: "trestle",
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
            levels,
        }],
        associated,
        icc,
    })
}

/// The macro image: `full` beside the slide, a JPEG. A file that is absent, larger than
/// [`MAX_MACRO_BYTES`] or the image limit, or that does not start as a JPEG is no macro image; a
/// failure of the storage or a limit fails the open.
async fn macro_image(cx: &OpenCtx<'_>, full: &str) -> Result<Option<AssociatedDesc>> {
    let (file, head) = match cx.sniff(full, 2).await {
        Ok(f) => f,
        Err(e) if fails_the_open(&e) => return Err(e),
        Err(_) => return Ok(None),
    };
    let len = file.view().len();
    if len > MAX_MACRO_BYTES.min(cx.limits().image_bytes.as_bytes())
        || head.as_ref() != [0xff, 0xd8]
    {
        return Ok(None);
    }
    let id = cx.keep(file);
    jpeg_image(cx, "macro", id, 0..len).await.map(Some)
}

/// The `tiff.*` properties OpenSlide gives every TIFF-based slide, from the first directory;
/// `openslide.comment` is the description.
async fn tiff_properties(
    cx: &OpenCtx<'_>,
    tiff: &Tiff,
    blob: &dyn Blob,
    props: &mut Properties,
) -> Result<()> {
    let d0 = &tiff.ifds[0];
    for (t, k) in [
        (tag::IMAGE_DESCRIPTION, "tiff.ImageDescription"),
        (tag::MAKE, "tiff.Make"),
        (tag::MODEL, "tiff.Model"),
        (tag::SOFTWARE, "tiff.Software"),
        (tag::DATE_TIME, "tiff.DateTime"),
        (ARTIST, "tiff.Artist"),
        (HOST_COMPUTER, "tiff.HostComputer"),
        (COPYRIGHT, "tiff.Copyright"),
        (DOCUMENT_NAME, "tiff.DocumentName"),
    ] {
        if let Some(v) = cx.tiff_string(tiff, 0, t).await? {
            props.insert(k.into(), v.to_string());
        }
    }
    if let Some(d) = props.get("tiff.ImageDescription").cloned() {
        props.insert("openslide.comment".into(), d);
    }
    for (t, k) in [
        (tag::X_RESOLUTION, "tiff.XResolution"),
        (tag::Y_RESOLUTION, "tiff.YResolution"),
        (X_POSITION, "tiff.XPosition"),
        (Y_POSITION, "tiff.YPosition"),
    ] {
        if let Some(v) = tiff.f64_any(blob, d0, t).await? {
            props.insert(k.into(), fmt_f64(v));
        }
    }
    let unit = match tiff.u64(d0, tag::RESOLUTION_UNIT).unwrap_or(2) {
        1 => "none",
        2 => "inch",
        3 => "centimeter",
        _ => "unknown",
    };
    props.insert("tiff.ResolutionUnit".into(), unit.into());
    Ok(())
}
