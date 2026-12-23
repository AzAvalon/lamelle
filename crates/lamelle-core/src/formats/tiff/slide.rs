//! What a slide read from the directories of its main TIFF file is made of, whatever its driver:
//! the levels, the associated images and the colour profile.

use super::{BytesAt, Tiff, TiffImage, tag};
use crate::{
    core::{
        error::{CorruptKind, Result, corrupt},
        io::Blob,
        source::{AssociatedDesc, BlobId, IccSource, LevelSource},
    },
    formats::{OpenCtx, mean_downsample, optional},
};

/// The levels of the slide's image: `images`, directories of the main file, largest first. A
/// tile the file leaves out reads as background, outside the data regions of its level.
///
/// # Errors
///
/// There is no image.
pub(crate) fn tiff_levels(cx: &OpenCtx<'_>, images: &[TiffImage]) -> Result<Vec<LevelSource>> {
    let Some(base) = images.first().map(|i| (i.width, i.height)) else {
        return Err(corrupt(CorruptKind::Other, "TIFF: no pyramid level"));
    };
    let main = cx.main();
    let tile_bytes = cx.limits().tile_bytes.as_bytes();
    Ok((0..)
        .zip(images)
        .map(|(level, image)| LevelSource {
            regions: Some(image.regions(main, 0, level, tile_bytes)),
            ..image.level(
                main,
                0,
                level,
                mean_downsample(base, (image.width, image.height)),
            )
        })
        .collect())
}

/// The associated image `name`: directory `ifd` of the main file, whose bytes are `file`. `None`
/// when it is damaged or not read ([`optional`]).
pub(crate) async fn tiff_image(
    name: &str,
    main: BlobId,
    file: &dyn Blob,
    tiff: &Tiff,
    ifd: usize,
) -> Result<Option<AssociatedDesc>> {
    let image = optional(TiffImage::with_planes(tiff, file, ifd).await)?;
    // tables of its own: image `u16::MAX` is no image of the slide's, and the parser reads
    // thousands of directories at most
    let table = u16::try_from(ifd).unwrap_or(u16::MAX);
    Ok(image.map(|image| AssociatedDesc {
        name: name.to_string(),
        source: image.level(main, u16::MAX, table, 1.0),
    }))
}

/// The name Aperio and Huron give the image of directory `ifd` when it is no level, as
/// OpenSlide tells them: the second directory is the thumbnail, then `NewSubfileType` 1 is the
/// label and 9 the macro.
pub(crate) fn name_by_subfile(tiff: &Tiff, ifd: usize) -> Option<&'static str> {
    match (ifd, tiff.u64(tiff.ifds.get(ifd)?, tag::NEW_SUBFILE_TYPE)) {
        (1, _) => Some("thumbnail"),
        (_, Some(1)) => Some("label"),
        (_, Some(9)) => Some("macro"),
        _ => None,
    }
}

impl Tiff {
    /// The colour profile of directory `ifd` of the main file.
    pub(crate) fn icc(&self, main: BlobId, ifd: usize) -> Option<IccSource> {
        Some(
            match self.bytes_at(self.ifds.get(ifd)?, tag::ICC_PROFILE)? {
                BytesAt::Inline(b) => IccSource::Bytes(b.into()),
                BytesAt::File(range) => IccSource::Range { blob: main, range },
            },
        )
    }
}
