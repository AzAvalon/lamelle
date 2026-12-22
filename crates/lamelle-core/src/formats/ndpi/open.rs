//! Opening an NDPI: the native levels (strips), the DCT-scaled levels derived from them, the
//! macro image and the `hamamatsu.*` properties.

use std::{collections::BTreeMap, sync::Arc};

use smallvec::SmallVec;

use crate::{
    core::{
        error::{CorruptKind, Feature, Result, bail, corrupt, unsupported},
        geom::{Extent, Grid, Point, Size},
        io::{Access, BoxFut, ProfileId},
        pixel::SampleLayout,
        plan::TableId,
        source::{Container, ImageDesc, Layout, LevelSource, Metadata, Missing, Plane, Vendor},
    },
    formats::{
        Driver, Hit, OpenCtx, Probe, SlideParts, background, bounds, check_level_count,
        mean_downsample, mpp,
        properties::{Properties, fmt_f64, tiff_resolution_mpp},
        restart::{jpeg_image, restart_codec},
        tiff::{Tiff, tag},
    },
};

use super::{
    reader::{NdpiIndex, NdpiLevel},
    strip::{MCU_STARTS, Strip},
};

const SOURCE_LENS: u16 = 65421;
const X_OFFSET: u16 = 65422;
const Y_OFFSET: u16 = 65423;
const FOCAL_PLANE: u16 = 65424;
const REFERENCE: u16 = 65427;
const PROPERTY_MAP: u16 = 65449;
/// Output blocks are about this many pixels on each side.
const BLOCK: u32 = 256;

/// Hamamatsu NDPI: a TIFF in NDPI's 64-bit dialect, before every other TIFF driver.
pub(crate) struct Ndpi;

impl Driver for Ndpi {
    fn container(&self) -> Container {
        Container::Tiff
    }

    fn name(&self) -> &'static str {
        "ndpi"
    }

    fn probe<'a>(&'a self, p: &'a Probe<'a>) -> BoxFut<'a, Result<Option<Hit>>> {
        Box::pin(async move {
            Ok(p.tiff().await?.filter(|t| t.is_ndpi()).map(|t| Hit {
                profile: ProfileId::NDPI,
                state: Box::new(Arc::clone(t)),
            }))
        })
    }

    fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, hit: Hit) -> BoxFut<'a, Result<SlideParts>> {
        Box::pin(async move {
            let tiff = hit
                .state
                .downcast::<Arc<Tiff>>()
                .map_err(|_| corrupt(CorruptKind::Other, "NDPI: a hit of another driver"))?;
            open(cx, &tiff).await
        })
    }
}

async fn open(cx: &OpenCtx<'_>, tiff: &Tiff) -> Result<SlideParts> {
    let main = cx.main();
    let main_blob = cx.blob(main)?;
    let file = main_blob.as_ref();
    let mut strips = Vec::new();
    let mut macro_ifd = None;
    for (i, d) in tiff.ifds.iter().enumerate() {
        let lens = tiff.f64_any(file, d, SOURCE_LENS).await?.unwrap_or(0.0);
        if lens > 0.0 {
            if tiff.i64(d, FOCAL_PLANE).unwrap_or(0) != 0 {
                continue;
            }
            strips.push(Strip::new(tiff, file, i, cx.limits()).await?);
            check_level_count(strips.len())?;
        } else if lens == -1.0 {
            macro_ifd = Some(i);
        }
    }
    if strips.is_empty() {
        bail!(Other, "NDPI: no pyramid level");
    }
    strips.sort_by_key(|s| std::cmp::Reverse(s.width));
    // levels by width: native levels and their 1/2, 1/4, 1/8 decodes; a later (smaller) source
    // of the same width wins, it decodes less
    let mut by_width: BTreeMap<u32, (usize, u32)> = BTreeMap::new();
    for (si, s) in strips.iter().enumerate() {
        for denom in [1u32, 2, 4, 8] {
            if s.seg_w.is_multiple_of(denom) && s.seg_h.is_multiple_of(denom) {
                by_width.insert(s.width / denom, (si, denom));
            }
        }
    }
    let mut levels = Vec::new();
    for (&width, &(si, denom)) in by_width.iter().rev() {
        let s = &strips[si];
        // blocks: whole segments, about BLOCK² output pixels, at least BLOCK/2 wide; the
        // products are of a segment size (a u32) and at most 8, in f64 and u64
        let block = u64::from(BLOCK);
        let d = u64::from(denom);
        let kx = (block / 2 * d)
            .div_ceil(u64::from(s.seg_w))
            .clamp(1, u64::from(s.segs_x));
        let ky = ((block * block * d * d) as f64
            / (kx as f64 * f64::from(s.seg_w) * f64::from(s.seg_h)))
        .round()
        .clamp(1.0, f64::from(s.segs_y)) as u32;
        // at most segs_x, a u32
        let kx = u32::try_from(kx).unwrap_or(s.segs_x);
        let (Some(tw), Some(th)) = (
            kx.checked_mul(s.seg_w).map(|w| w / denom),
            ky.checked_mul(s.seg_h).map(|h| h / denom),
        ) else {
            bail!(
                OutOfRange,
                "NDPI directory {}: blocks of {kx}x{ky} segments",
                s.ifd
            );
        };
        levels.push(NdpiLevel {
            strip: si,
            denom,
            kx,
            ky,
            width: u64::from(width),
            height: u64::from(s.height / denom),
            tile_w: tw,
            tile_h: th,
        });
    }

    let mut props = Properties::new();
    props.insert("openslide.vendor".into(), "hamamatsu".into());
    let d0 = &tiff.ifds[0];
    for (t, k) in [
        (tag::IMAGE_DESCRIPTION, "tiff.ImageDescription"),
        (tag::MAKE, "tiff.Make"),
        (tag::MODEL, "tiff.Model"),
        (tag::SOFTWARE, "tiff.Software"),
        (tag::DATE_TIME, "tiff.DateTime"),
    ] {
        if let Some(v) = cx.tiff_string(tiff, 0, t).await? {
            props.insert(k.into(), v.to_string());
        }
    }
    if let Some(d) = props.get("tiff.ImageDescription").cloned() {
        props.insert("openslide.comment".into(), d);
    }
    tiff_resolution_mpp(tiff, file, d0, &mut props).await?;
    if let Some(l) = tiff.f64_any(file, d0, SOURCE_LENS).await? {
        props.insert("hamamatsu.SourceLens".into(), fmt_f64(l));
        props.insert("openslide.objective-power".into(), fmt_f64(l));
    }
    // stage position of the image centre, nm from the slide centre
    for (t, k) in [
        (X_OFFSET, "hamamatsu.XOffsetFromSlideCentre"),
        (Y_OFFSET, "hamamatsu.YOffsetFromSlideCentre"),
    ] {
        if let Some(v) = tiff.i64(d0, t) {
            props.insert(k.into(), v.to_string());
        }
    }
    if let Some(r) = cx.tiff_string(tiff, 0, REFERENCE).await? {
        props.insert("hamamatsu.Reference".into(), r.to_string());
    }
    if let Some(m) = cx.tiff_string(tiff, 0, PROPERTY_MAP).await? {
        for line in m.split("\r\n") {
            if let Some((k, v)) = line.split_once('=')
                && !k.is_empty()
                && !v.is_empty()
            {
                props.insert(format!("hamamatsu.{k}"), v.to_string());
            }
        }
    }

    let strips: Vec<Arc<Strip>> = strips.into_iter().map(Arc::new).collect();
    let base = (levels[0].width, levels[0].height);
    let mut sources = Vec::with_capacity(levels.len());
    for l in &levels {
        let s = &strips[l.strip];
        let strip = u16::try_from(l.strip).map_err(|_| too_many(strips.len()))?;
        let extent = Extent {
            w: l.width,
            h: l.height,
        };
        let tile = Size {
            w: l.tile_w,
            h: l.tile_h,
        };
        // the decode of a level at 1/denom; denom is 1, 2, 4 or 8
        let shift = u8::try_from(l.denom.trailing_zeros()).unwrap_or(0);
        sources.push(LevelSource {
            extent,
            downsample: mean_downsample(base, (l.width, l.height)),
            tile_hint: tile,
            layout: Layout::Grid {
                grid: Grid {
                    extent,
                    tile,
                    origin: Point::default(),
                    // a block decodes to its whole segments, past the level's right edge
                    clipped_edge: false,
                },
                index: Arc::new(NdpiIndex {
                    blob: main,
                    strip: Arc::clone(s),
                    table: TableId {
                        image: 0,
                        level: strip,
                        tag: u32::from(MCU_STARTS),
                    },
                    kx: l.kx,
                    ky: l.ky,
                    cols: l.cols(),
                }),
            },
            codecs: SmallVec::from_buf([restart_codec(
                s.header.clone(),
                &s.h,
                Size {
                    w: s.seg_w,
                    h: s.seg_h,
                },
                false,
                shift,
            )]),
            missing: Missing::Background,
            access: Access::Tiles,
            regions: None,
        });
    }

    let mut associated = Vec::new();
    if let Some(ifd) = macro_ifd {
        let d = &tiff.ifds[ifd];
        let first = |v: Option<Vec<u64>>| v.and_then(|v| v.first().copied());
        let off = first(tiff.u64s(file, d, tag::STRIP_OFFSETS).await?);
        let len = first(tiff.u64s(file, d, tag::STRIP_BYTE_COUNTS).await?);
        let image = match (off, len) {
            (Some(_), Some(len)) if len > MACRO_BYTES => Err(corrupt(
                CorruptKind::Other,
                format!("NDPI macro of {len} bytes"),
            )),
            (Some(off), Some(len)) => match off.checked_add(len) {
                Some(end) => Ok(off..end),
                None => Err(corrupt(
                    CorruptKind::OutOfRange,
                    format!("NDPI macro of {len} bytes at {off}"),
                )),
            },
            _ => Err(corrupt(CorruptKind::Other, "NDPI macro: no strip")),
        };
        associated.push(match image {
            Ok(range) => jpeg_image(cx, "macro", main, range).await?,
            Err(e) => crate::formats::restart::broken("macro", &e),
        });
    }

    let bg = background(&props);
    let meta = Metadata {
        container: Container::Tiff,
        vendor: Some(Vendor::Hamamatsu),
        flavor: "hamamatsu",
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
        icc: None,
    })
}

/// Largest macro strip read.
const MACRO_BYTES: u64 = 256 << 20;

#[cold]
fn too_many(n: usize) -> crate::core::error::Error {
    unsupported(
        Container::Tiff,
        Feature::Layout(format!("{n} NDPI strips").into()),
    )
}
