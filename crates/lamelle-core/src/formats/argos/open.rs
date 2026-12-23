//! Opening an ARGOS AVS: the XML metadata, the tiled directories of the middle Z plane as
//! levels, the last two stripped directories as thumbnail and macro.

use std::sync::Arc;

use super::xml::{parse_int, properties};
use crate::{
    core::{
        error::{CorruptKind, Result, corrupt},
        io::ProfileId,
        source::{Container, Vendor},
    },
    formats::{
        Format, FormatInfo, OpenCtx, Paths, Probe, SlideParts, check_level_count,
        properties::{Properties, set_bounds, tiff_description, tiff_resolution_mpp, tiff_scanner},
        regions::union,
        tiff::{Tiff, TiffImage, tag, tiff_image, tiff_levels},
    },
};

/// The tag holding the `Argos.Scan.Metadata` XML, in the first directory.
const METADATA: u16 = 65000;

/// ARGOS AVS: the first directory is tiled and holds ARGOS metadata.
pub(crate) struct Argos;

/// What the probe found: the directories and the `argos.*` properties of the metadata.
pub(crate) struct Found {
    tiff: Arc<Tiff>,
    props: Properties,
}

impl Format for Argos {
    const INFO: FormatInfo = FormatInfo {
        name: "argos",
        container: Container::Tiff,
        vendor: Some(Vendor::Argos),
        flavor: "argos",
        profile: ProfileId::GENERIC_TIFF,
        paths: Paths::Single(&["avs"]),
        samples: &[("argos", "s.avs", &["s.avs"])],
    };
    type Found = Found;

    async fn probe(p: &Probe<'_>) -> Result<Option<Found>> {
        let Some((tiff, first)) = p.plain_tiff().await? else {
            return Ok(None);
        };
        if !tiff.has(first, tag::TILE_WIDTH) || !tiff.has(first, METADATA) {
            return Ok(None);
        }
        let tiff = Arc::clone(tiff);
        let xml = p.tiff_string(0, METADATA).await?.unwrap_or_default();
        Ok(properties(&xml, p.limits())?.map(|props| Found { tiff, props }))
    }

    async fn open(cx: &OpenCtx<'_>, Found { tiff, mut props }: Found) -> Result<SlideParts> {
        let main = cx.main();
        let main_blob = cx.blob(main)?;
        let blob = main_blob.as_ref();
        // the planes run MinZ..=MaxZ; OpenSlide shows the one at (MaxZ - MinZ) / 2
        let z = |k: &str| props.get(k).and_then(|v| parse_int(v));
        let (Some(min_z), Some(max_z)) = (z("argos.MinZ"), z("argos.MaxZ")) else {
            return Err(corrupt(
                CorruptKind::Other,
                "ARGOS: no focal plane indices (MinZ, MaxZ)",
            ));
        };
        let plane = max_z
            .checked_sub(min_z)
            .filter(|d| *d >= 0)
            .ok_or_else(|| {
                corrupt(
                    CorruptKind::Other,
                    format!("ARGOS: focal planes {min_z} to {max_z}"),
                )
            })?
            / 2;

        // each plane is a pyramid, largest first: a directory no smaller than the one before
        // starts the next plane
        let count = tiff.ifds.len();
        let (mut levels, mut associated) = (Vec::new(), Vec::new());
        let (mut current, mut prev_width) = (0i64, u64::MAX);
        for (i, ifd) in tiff.ifds.iter().enumerate() {
            if tiff.has(ifd, tag::TILE_WIDTH) {
                let width = tiff.u64(ifd, tag::IMAGE_WIDTH).unwrap_or(0);
                if width >= prev_width {
                    current += 1;
                }
                prev_width = width;
                if current == plane {
                    levels.push(TiffImage::new(&tiff, blob, i).await?);
                    check_level_count(levels.len())?;
                }
            } else {
                let name = match count - i {
                    2 => "thumbnail",
                    1 => "macro",
                    _ => continue,
                };
                associated.extend(tiff_image(name, main, blob, &tiff, i).await?);
            }
        }
        if levels.is_empty() {
            return Err(corrupt(
                CorruptKind::Other,
                format!("ARGOS: no level in focal plane {plane}"),
            ));
        }

        if let Some(p) = props
            .get("argos.ObjectiveMagnification")
            .and_then(|v| parse_int(v))
        {
            props.insert("openslide.objective-power".into(), p.to_string());
        }
        if let Some(b) = props.get("argos.Barcode").cloned() {
            props.insert("openslide.barcode".into(), b);
        }
        let i0 = levels[0].ifd;
        let ifd0 = &tiff.ifds[i0];
        tiff_scanner(cx, &tiff, i0, &mut props).await?;
        tiff_description(cx, &tiff, i0, &mut props).await?;
        tiff_resolution_mpp(&tiff, blob, ifd0, &mut props).await?;
        // scans are sparse: the rectangle of the level-0 tiles present (reads that tile table)
        if let Some(regions) = levels[0].regions_now(&tiff, blob, cx.limits()).await?
            && let Some(b) = regions.into_iter().reduce(union)
        {
            set_bounds(&mut props, b);
        }

        Ok(SlideParts {
            properties: props,
            levels: tiff_levels(cx, &levels)?,
            associated,
            icc: tiff.icc(main, levels[0].ifd),
        })
    }
}
