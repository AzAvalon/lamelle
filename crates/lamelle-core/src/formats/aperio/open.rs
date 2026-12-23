//! Opening an Aperio SVS: levels, associated images and the `aperio.*` properties.

use std::sync::Arc;

use crate::core::{
    error::Result,
    io::ProfileId,
    source::{Codec, Container, Layout, Missing, Vendor},
};

use crate::formats::{
    Format, FormatInfo, OpenCtx, Paths, Probe, SlideParts, check_level_count,
    properties::Properties,
    tiff::{Tiff, TiffImage, name_by_subfile, tag, tiff_image, tiff_levels},
};

use super::reader::{AperioIndex, Chain, Rebuild};

/// Aperio SVS: a TIFF whose first directory's description starts with `Aperio`.
pub(crate) struct Aperio;

/// What the probe found: the directories and the first one's description.
pub(crate) struct Found {
    tiff: Arc<Tiff>,
    desc: String,
}

impl Format for Aperio {
    const INFO: FormatInfo = FormatInfo {
        name: "aperio",
        container: Container::Tiff,
        vendor: Some(Vendor::Aperio),
        flavor: "aperio",
        profile: ProfileId::APERIO,
        paths: Paths::Single(&["svs"]),
        samples: &[("aperio", "s.svs", &["s.svs"])],
    };
    type Found = Found;

    async fn probe(p: &Probe<'_>) -> Result<Option<Found>> {
        let Some((tiff, _)) = p.plain_tiff().await? else {
            return Ok(None);
        };
        let tiff = Arc::clone(tiff);
        let desc = p
            .tiff_string(0, tag::IMAGE_DESCRIPTION)
            .await?
            .unwrap_or_default();
        if !desc.starts_with("Aperio") {
            return Ok(None);
        }
        let desc = desc.to_string();
        Ok(Some(Found { tiff, desc }))
    }

    async fn open(cx: &OpenCtx<'_>, Found { tiff, desc }: Found) -> Result<SlideParts> {
        let tiff = tiff.as_ref();
        let main = cx.main();
        let main_blob = cx.blob(main)?;
        let blob = main_blob.as_ref();
        let mut levels = Vec::new();
        let mut associated = Vec::new();
        for (i, ifd) in tiff.ifds.iter().enumerate() {
            if tiff.has(ifd, tag::TILE_WIDTH) {
                levels.push(TiffImage::new(tiff, blob, i).await?);
                check_level_count(levels.len())?;
                continue;
            }
            let Some(name) = name_by_subfile(tiff, i) else {
                continue;
            };
            associated.extend(tiff_image(name, main, blob, tiff, i).await?);
        }
        let mut props = Properties::new();
        props.insert("openslide.vendor".into(), "aperio".into());
        props.insert("openslide.comment".into(), desc.clone());
        // "Aperio Image Library v10.0.50\r\n<size> [...] JPEG/RGB Q=70|AppMag = 20|MPP = 0.499"
        for item in desc.split('|').skip(1) {
            if let Some((k, v)) = item.split_once('=') {
                props.insert(format!("aperio.{}", k.trim()), v.trim().to_string());
            }
        }
        props.insert("tiff.ImageDescription".into(), desc);
        if let Some(mpp) = props.get("aperio.MPP").cloned() {
            props.insert("openslide.mpp-x".into(), mpp.clone());
            props.insert("openslide.mpp-y".into(), mpp);
        }
        if let Some(mag) = props.get("aperio.AppMag").cloned() {
            props.insert("openslide.objective-power".into(), mag);
        }
        let chain = Arc::new(Chain::new(main, levels.clone()));
        let decode_pixels = cx.limits().decode_pixels;
        let mut sources = tiff_levels(cx, &levels)?;
        for (level, (l, img)) in (0u16..).zip(sources.iter_mut().zip(&levels)) {
            // the finer level fills them, so every tile of a level holds data
            l.regions = None;
            // tiles stored empty and the coarser tiles built from them are not read, and tiles
            // whose JPEG marker the scanner overwrote decode as absent: all are drawn from the
            // next finer level
            if let Layout::Grid { index, .. } = &mut l.layout {
                *index = Arc::new(AperioIndex::new(
                    Arc::clone(index),
                    Arc::clone(&chain),
                    level,
                ));
            }
            for codec in &mut l.codecs {
                if let Codec::Jpeg {
                    overwritten_absent, ..
                } = codec
                {
                    *overwritten_absent = true;
                }
            }
            if let Some(finer) = level.checked_sub(1) {
                l.missing = Missing::Derive(Arc::new(Rebuild::new(
                    levels[usize::from(finer)].grid(),
                    img.grid(),
                    finer,
                    decode_pixels,
                )));
            } else {
                // nothing finer to draw from: background, and a reduced read over such a tile
                // is refused (read whole), as a reduced plan refuses any missing tile
                l.missing = Missing::BackgroundNoReduce;
            }
        }
        Ok(SlideParts {
            properties: props,
            levels: sources,
            associated,
            icc: tiff.icc(main, levels[0].ifd),
        })
    }
}
