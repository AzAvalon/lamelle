//! The generic TIFF driver.

use std::sync::Arc;

use crate::core::{
    error::{CorruptKind, Feature, Result, corrupt, unsupported},
    io::{Blob, ProfileId},
    limits::Limits,
    source::Container,
};

use crate::formats::{
    Format, FormatInfo, OpenCtx, Paths, Probe, SlideParts, check_level_count, optional,
    properties::{Properties, tiff_resolution_mpp},
    tiff::{Tiff, TiffImage, tag, tiff_levels},
};

/// Uncompressed strips are read in parts of at most this many pixels (about 3 MiB of RGB);
/// compressed strips are decoded whole and must hold at most
/// [`Limits::decode_pixels`](crate::core::limits::Limits::decode_pixels).
const STRIP_PART_PIXELS: u64 = 1 << 20;

/// The last TIFF driver: any TIFF the drivers before it did not take.
pub(in crate::formats) struct GenericTiff;

impl Format for GenericTiff {
    const INFO: FormatInfo = FormatInfo {
        name: "generic-tiff",
        container: Container::Tiff,
        vendor: None,
        flavor: "generic-tiff",
        profile: ProfileId::GENERIC_TIFF,
        paths: Paths::Single(&["tif", "tiff", "svslide"]),
        samples: &[("generic-tiff", "s.tif", &["s.tif"])],
    };
    type Found = Arc<Tiff>;

    async fn probe(p: &Probe<'_>) -> Result<Option<Arc<Tiff>>> {
        // an NDPI file is read by its own driver only: its directories use a dialect of
        // their own
        Ok(p.plain_tiff().await?.map(|(t, _)| Arc::clone(t)))
    }

    async fn open(cx: &OpenCtx<'_>, tiff: Arc<Tiff>) -> Result<SlideParts> {
        let tiff = tiff.as_ref();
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
        Ok(SlideParts {
            properties: props,
            levels: tiff_levels(cx, &levels)?,
            associated: Vec::new(),
            icc: tiff.icc(main, levels[0].ifd),
        })
    }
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
            let image = TiffImage::new(tiff, blob, i).await;
            let image = if levels.is_empty() {
                Some(image?)
            } else {
                optional(image)?
            };
            levels.extend(image);
            check_level_count(levels.len())?;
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
        levels.extend(optional(stripped_level(blob, tiff, i, limits).await)?);
        check_level_count(levels.len())?;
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
