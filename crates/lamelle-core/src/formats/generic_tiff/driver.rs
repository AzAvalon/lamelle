//! The generic TIFF driver.

use std::sync::Arc;

use crate::core::{
    error::{CorruptKind, Error, Feature, Result, corrupt, unsupported},
    io::{Blob, BoxFut, ProfileId},
    limits::Limits,
    pixel::SampleLayout,
    source::{Container, IccSource, ImageDesc, Metadata, Plane},
};

use crate::formats::{
    Driver, Hit, OpenCtx, Probe, SlideParts, background, bounds, check_level_count,
    main_file_fails_the_open, mean_downsample, mpp,
    properties::{Properties, tiff_resolution_mpp},
    tiff::{BytesAt, Tiff, TiffImage, tag},
};

/// Uncompressed strips are read in parts of at most this many pixels (about 3 MiB of RGB);
/// compressed strips are decoded whole and must hold at most
/// [`Limits::decode_pixels`](crate::core::limits::Limits::decode_pixels).
const STRIP_PART_PIXELS: u64 = 1 << 20;

/// The last TIFF driver: any TIFF the drivers before it did not take.
pub(in crate::formats) struct GenericTiff;

impl Driver for GenericTiff {
    fn container(&self) -> Container {
        Container::Tiff
    }

    fn name(&self) -> &'static str {
        "generic-tiff"
    }

    fn probe<'a>(&'a self, p: &'a Probe<'a>) -> BoxFut<'a, Result<Option<Hit>>> {
        Box::pin(async move {
            // an NDPI file is read by its own driver only: its directories use a dialect of
            // their own
            Ok(p.tiff().await?.filter(|t| !t.is_ndpi()).map(|t| Hit {
                profile: ProfileId::GENERIC_TIFF,
                state: Box::new(Arc::clone(t)),
            }))
        })
    }

    fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, hit: Hit) -> BoxFut<'a, Result<SlideParts>> {
        Box::pin(async move {
            let tiff = hit.state.downcast::<Arc<Tiff>>().map_err(|_| {
                corrupt(CorruptKind::Other, "generic TIFF: a hit of another driver")
            })?;
            open(cx, &tiff).await
        })
    }
}

async fn open(cx: &OpenCtx<'_>, tiff: &Tiff) -> Result<SlideParts> {
    let main = cx.main();
    let main_blob = cx.blob(main)?;
    let blob = main_blob.as_ref();
    let tiled = tiff.ifds.iter().any(|d| tiff.has(d, tag::TILE_WIDTH));
    let mut levels = if tiled {
        tiled_levels(blob, tiff).await?
    } else {
        stripped_levels(blob, tiff, cx.limits()).await?
    };
    levels.sort_by_key(|l| std::cmp::Reverse(l.width));
    let mut props = Properties::new();
    props.insert("openslide.vendor".into(), "generic-tiff".into());
    // both kinds of levels found at least one image; its description is the one the probes
    // read (directory 0, most often): not read again
    let first = &tiff.ifds[levels[0].ifd];
    if let Some(d) = cx
        .tiff_string(tiff, levels[0].ifd, tag::IMAGE_DESCRIPTION)
        .await?
    {
        props.insert("tiff.ImageDescription".into(), d.to_string());
        props.insert("openslide.comment".into(), d.to_string());
    }
    tiff_resolution_mpp(tiff, blob, first, &mut props).await?;
    let icc = tiff.bytes_at(first, tag::ICC_PROFILE).map(|at| match at {
        BytesAt::Inline(b) => IccSource::Bytes(b.into()),
        BytesAt::File(range) => IccSource::Range { blob: main, range },
    });
    let base = (levels[0].width, levels[0].height);
    let tile_bytes = cx.limits().tile_bytes.as_bytes();
    let sources = levels
        .iter()
        .enumerate()
        .map(|(i, img)| {
            let level = u16::try_from(i).map_err(|_| too_many_levels(levels.len()))?;
            let mut l = img.level(
                main,
                0,
                level,
                mean_downsample(base, (img.width, img.height)),
            );
            // missing tiles read as background: the groups of tiles present
            l.regions = Some(img.regions(main, 0, level, tile_bytes));
            Ok(l)
        })
        .collect::<Result<Vec<_>>>()?;
    let bg = background(&props);
    let meta = Metadata {
        container: Container::Tiff,
        vendor: None,
        flavor: "generic-tiff",
        mpp: mpp(&props),
        objective_power: None,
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
        associated: Vec::new(),
        icc,
    })
}

#[cold]
fn too_many_levels(n: usize) -> Error {
    unsupported(
        Container::Tiff,
        Feature::Layout(format!("{n} levels").into()),
    )
}

/// Fails unless rows run top to bottom, left to right: others would show mirrored or turned.
fn check_orientation(tiff: &Tiff, i: usize) -> Result<()> {
    let orientation = tiff.u64(&tiff.ifds[i], tag::ORIENTATION).unwrap_or(1);
    if orientation != 1 {
        return Err(unsupported(
            Container::Tiff,
            Feature::Layout(format!("directory {i}: orientation {orientation}").into()),
        ));
    }
    Ok(())
}

/// Every tiled directory; the first must be readable, later ones are skipped when damaged (a
/// failure of the storage, a limit or a cancel fails the open).
async fn tiled_levels(blob: &dyn Blob, tiff: &Tiff) -> Result<Vec<TiffImage>> {
    let mut levels = Vec::new();
    for (i, ifd) in tiff.ifds.iter().enumerate() {
        if tiff.has(ifd, tag::TILE_WIDTH) {
            check_orientation(tiff, i)?;
            match TiffImage::new(tiff, blob, i).await {
                Ok(img) => {
                    levels.push(img);
                    check_level_count(levels.len())?;
                }
                Err(e) if levels.is_empty() || main_file_fails_the_open(&e) => return Err(e),
                Err(_) => {}
            }
        }
    }
    if levels.is_empty() {
        return Err(corrupt(CorruptKind::Other, "TIFF: no tiled image"));
    }
    Ok(levels)
}

/// A TIFF without tiles: its largest stripped image, plus the directories marked as reduced
/// copies of it (NewSubfileType bit 0) that are smaller with the same aspect ratio. Thumbnails
/// of another shape, labels and other pages are left out.
async fn stripped_levels(blob: &dyn Blob, tiff: &Tiff, limits: &Limits) -> Result<Vec<TiffImage>> {
    let size = |i: usize| {
        let d = &tiff.ifds[i];
        (
            tiff.u64(d, tag::IMAGE_WIDTH).unwrap_or(0),
            tiff.u64(d, tag::IMAGE_LENGTH).unwrap_or(0),
        )
    };
    let stripped: Vec<usize> = tiff
        .ifds
        .iter()
        .enumerate()
        .filter(|(_, d)| tiff.has(d, tag::STRIP_OFFSETS))
        .map(|(i, _)| i)
        .collect();
    // the first of the largest on ties
    let Some(main) = stripped.iter().copied().reduce(|best, i| {
        let (a, b) = (size(best), size(i));
        if b.0.saturating_mul(b.1) > a.0.saturating_mul(a.1) {
            i
        } else {
            best
        }
    }) else {
        return Err(corrupt(CorruptKind::Other, "TIFF: no image"));
    };
    check_orientation(tiff, main)?;
    let mut levels = vec![stripped_level(blob, tiff, main, limits).await?];
    let (w0, h0) = size(main);
    for i in stripped {
        let (w, h) = size(i);
        let reduced = tiff.u64(&tiff.ifds[i], tag::NEW_SUBFILE_TYPE).unwrap_or(0) & 1 == 1;
        // w / h = w0 / h0, each side rounded either way
        let same_shape = (u128::from(h) * u128::from(w0)).abs_diff(u128::from(w) * u128::from(h0))
            <= u128::from(w0) + u128::from(h0);
        if i == main || !reduced || w >= w0 || h >= h0 || w == 0 || h == 0 || !same_shape {
            continue;
        }
        if check_orientation(tiff, i).is_err() {
            continue;
        }
        match stripped_level(blob, tiff, i, limits).await {
            Ok(img) => {
                levels.push(img);
                check_level_count(levels.len())?;
            }
            Err(e) if main_file_fails_the_open(&e) => return Err(e),
            Err(_) => {}
        }
    }
    Ok(levels)
}

/// Directory `i` as a level: uncompressed strips cut into parts, compressed strips bounded.
async fn stripped_level(
    blob: &dyn Blob,
    tiff: &Tiff,
    i: usize,
    limits: &Limits,
) -> Result<TiffImage> {
    let mut img = TiffImage::new(tiff, blob, i).await?;
    img.split_strips(STRIP_PART_PIXELS)?;
    let (w, h) = (img.width, u64::from(img.tile.h));
    if w.saturating_mul(h) > limits.decode_pixels {
        return Err(unsupported(
            Container::Tiff,
            Feature::Layout(format!("directory {i}: strips of {w}x{h} pixels").into()),
        ));
    }
    Ok(img)
}
