//! Opening an Aperio SVS: levels, associated images and the `aperio.*` properties.

use std::sync::Arc;

use crate::core::{
    error::{CorruptKind, Feature, Result, corrupt, unsupported},
    io::ProfileId,
    source::{AssociatedDesc, Codec, Container, IccSource, Layout, Missing, Vendor},
};

use crate::formats::{
    Format, FormatInfo, OpenCtx, Paths, Probe, SlideParts, check_level_count,
    main_file_fails_the_open, mean_downsample,
    properties::Properties,
    tiff::{BytesAt, Tiff, TiffImage, tag},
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
        let Some(tiff) = p.tiff().await? else {
            return Ok(None);
        };
        // NDPI has a driver of its own, before every other TIFF
        if tiff.is_ndpi() {
            return Ok(None);
        }
        let tiff = Arc::clone(tiff);
        if tiff.ifds.is_empty() {
            return Err(corrupt(CorruptKind::Other, "TIFF without images"));
        }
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
            // OpenSlide: second directory = thumbnail, then NewSubfileType 1 = label, 9 = macro
            let name = match (i, tiff.u64(ifd, tag::NEW_SUBFILE_TYPE)) {
                (1, _) => "thumbnail",
                (_, Some(1)) => "label",
                (_, Some(9)) => "macro",
                _ => continue,
            };
            // a damaged associated image is left out; a failure of the storage, a limit or a
            // cancel fails the open
            match TiffImage::new(tiff, blob, i).await {
                Ok(img) => associated.push((name.to_string(), img)),
                Err(e) if main_file_fails_the_open(&e) => return Err(e),
                Err(_) => {}
            }
        }
        if levels.is_empty() {
            return Err(corrupt(CorruptKind::Other, "Aperio: no tiled level"));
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
        let base = (levels[0].width, levels[0].height);
        let icc = tiff
            .bytes_at(&tiff.ifds[levels[0].ifd], tag::ICC_PROFILE)
            .map(|at| match at {
                BytesAt::Inline(b) => IccSource::Bytes(b.into()),
                BytesAt::File(range) => IccSource::Range { blob: main, range },
            });
        let chain = Arc::new(Chain::new(main, levels.clone()));
        let decode_pixels = cx.limits().decode_pixels;
        let mut sources = Vec::with_capacity(levels.len());
        for (i, img) in levels.iter().enumerate() {
            let level = u16::try_from(i).map_err(|_| {
                unsupported(
                    Container::Tiff,
                    Feature::Layout(format!("{} levels", levels.len()).into()),
                )
            })?;
            let mut l = img.level(
                main,
                0,
                level,
                mean_downsample(base, (img.width, img.height)),
            );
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
            if let Some(finer) = i.checked_sub(1).and_then(|f| levels.get(f)) {
                l.missing = Missing::Derive(Arc::new(Rebuild::new(
                    finer.grid(),
                    img.grid(),
                    level - 1,
                    decode_pixels,
                )));
            } else {
                // nothing finer to draw from: background, and a reduced read over such a tile
                // is refused (read whole), as a reduced plan refuses any missing tile
                l.missing = Missing::BackgroundNoReduce;
            }
            sources.push(l);
        }
        let associated = associated
            .into_iter()
            .enumerate()
            .map(|(k, (name, img))| AssociatedDesc {
                name,
                // tables of their own: image `u16::MAX` is no image of the slide's
                source: img.level(main, u16::MAX, u16::try_from(k).unwrap_or(u16::MAX), 1.0),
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
