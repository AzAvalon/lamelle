//! Opening an ARGOS AVS: the XML metadata, the tiled directories of the middle Z plane as
//! levels, the last two stripped directories as thumbnail and macro.

use std::sync::Arc;

use crate::core::{
    error::{CorruptKind, Feature, Result, corrupt, unsupported},
    geom::Region,
    io::{BoxFut, ProfileId},
    pixel::SampleLayout,
    source::{AssociatedDesc, Container, IccSource, ImageDesc, Metadata, Plane, Vendor},
};

use crate::formats::{
    Driver, Hit, OpenCtx, Probe, SlideParts, background, bounds, check_level_count,
    main_file_fails_the_open, mean_downsample, mpp,
    properties::{Properties, tiff_resolution_mpp},
    tiff::{BytesAt, Tiff, TiffImage, tag},
};

use super::xml::{parse_int, properties};

/// The tag holding the `Argos.Scan.Metadata` XML, in the first directory.
const METADATA: u16 = 65000;

/// ARGOS AVS: the first directory is tiled and holds ARGOS metadata.
pub(crate) struct Argos;

/// What the probe found: the directories and the `argos.*` properties of the metadata.
struct Found {
    tiff: Arc<Tiff>,
    props: Properties,
}

impl Driver for Argos {
    fn container(&self) -> Container {
        Container::Tiff
    }

    fn name(&self) -> &'static str {
        "argos"
    }

    fn probe<'a>(&'a self, p: &'a Probe<'a>) -> BoxFut<'a, Result<Option<Hit>>> {
        Box::pin(async move {
            let Some(tiff) = p.tiff().await? else {
                return Ok(None);
            };
            let Some(first) = tiff.ifds.first().filter(|_| !tiff.is_ndpi()) else {
                return Ok(None);
            };
            if !tiff.has(first, tag::TILE_WIDTH) || !tiff.has(first, METADATA) {
                return Ok(None);
            }
            let tiff = Arc::clone(tiff);
            let xml = p.tiff_string(0, METADATA).await?.unwrap_or_default();
            Ok(properties(&xml).map(|props| Hit {
                profile: ProfileId::GENERIC_TIFF,
                state: Box::new(Found { tiff, props }),
            }))
        })
    }

    fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, hit: Hit) -> BoxFut<'a, Result<SlideParts>> {
        Box::pin(async move {
            let found = hit
                .state
                .downcast::<Found>()
                .map_err(|_| corrupt(CorruptKind::Other, "ARGOS: a hit of another driver"))?;
            open(cx, *found).await
        })
    }
}

async fn open(cx: &OpenCtx<'_>, found: Found) -> Result<SlideParts> {
    let Found { tiff, mut props } = found;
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
            // a damaged associated image is left out; a failure of the storage, a limit or a
            // cancel fails the open
            match TiffImage::new(&tiff, blob, i).await {
                Ok(img) => associated.push((name.to_string(), img)),
                Err(e) if main_file_fails_the_open(&e) => return Err(e),
                Err(_) => {}
            }
        }
    }
    if levels.is_empty() {
        return Err(corrupt(
            CorruptKind::Other,
            format!("ARGOS: no level in focal plane {plane}"),
        ));
    }

    props.insert("openslide.vendor".into(), "argos".into());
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
    for (t, k) in [
        (tag::IMAGE_DESCRIPTION, "tiff.ImageDescription"),
        (tag::MAKE, "tiff.Make"),
        (tag::MODEL, "tiff.Model"),
        (tag::SOFTWARE, "tiff.Software"),
        (tag::DATE_TIME, "tiff.DateTime"),
    ] {
        if let Some(v) = cx.tiff_string(&tiff, i0, t).await? {
            props.insert(k.into(), v.to_string());
        }
    }
    if let Some(d) = props.get("tiff.ImageDescription").cloned() {
        props.insert("openslide.comment".into(), d);
    }
    tiff_resolution_mpp(&tiff, blob, ifd0, &mut props).await?;
    // scans are sparse: the rectangle of the level-0 tiles present (reads that tile table)
    let tile_bytes = cx.limits().tile_bytes.as_bytes();
    if let Some(regions) = levels[0].regions_now(&tiff, blob, cx.limits()).await?
        && let Some(b) = region_bounds(&regions)
    {
        props.insert("openslide.bounds-x".into(), b.x.to_string());
        props.insert("openslide.bounds-y".into(), b.y.to_string());
        props.insert("openslide.bounds-width".into(), b.width.to_string());
        props.insert("openslide.bounds-height".into(), b.height.to_string());
    }

    let base = (levels[0].width, levels[0].height);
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
        // missing tiles read as background: the groups of tiles present
        l.regions = Some(img.regions(main, 0, level, tile_bytes));
        sources.push(l);
    }
    let icc = tiff.bytes_at(ifd0, tag::ICC_PROFILE).map(|at| match at {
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
        vendor: Some(Vendor::Argos),
        flavor: "argos",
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

/// The box around `regions`, `None` when there are none.
fn region_bounds(regions: &[Region]) -> Option<Region> {
    let x0 = regions.iter().map(|r| r.x).min()?;
    let y0 = regions.iter().map(|r| r.y).min()?;
    let x1 = regions.iter().map(|r| r.x + r.width as i64).max()?;
    let y1 = regions.iter().map(|r| r.y + r.height as i64).max()?;
    Some(Region {
        x: x0,
        y: y0,
        width: (x1 - x0) as u64,
        height: (y1 - y0) as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn r(x: i64, y: i64, width: u64, height: u64) -> Region {
        Region {
            x,
            y,
            width,
            height,
        }
    }

    #[rstest]
    #[case::none(&[], None)]
    #[case::one(&[r(3, 4, 5, 6)], Some(r(3, 4, 5, 6)))]
    #[case::two_apart(&[r(100, 0, 10, 10), r(0, 50, 20, 5)], Some(r(0, 0, 110, 55)))]
    #[case::nested(&[r(0, 0, 100, 100), r(10, 10, 5, 5)], Some(r(0, 0, 100, 100)))]
    #[case::negative(&[r(-10, -20, 5, 5), r(0, 0, 1, 1)], Some(r(-10, -20, 11, 21)))]
    #[case::empty_region(&[r(7, 8, 0, 0)], Some(r(7, 8, 0, 0)))]
    fn bounds_of_regions(#[case] regions: &[Region], #[case] want: Option<Region>) {
        assert_eq!(region_bounds(regions), want);
    }
}
