//! Where the bytes of stored chunks are, and the checks of a location before anything is read there.

use super::{
    tables::{PlanError, Tables},
    window::image_level,
};
use crate::core::{
    cursor::saturating_usize,
    error::{CorruptKind, Limit, Result, corrupt},
    geom::Size,
    limits::Limits,
    source::{ChunkIndex, Layout, LevelSource, Loc, SlideDesc},
};

/// Where the bytes of one stored step are, or that the chunk is not stored.
#[derive(Clone, Debug)]
pub enum Resolved {
    /// `heavy`: the chunk's pixels are at least
    /// [`Decoders::heavy_pixels`](crate::core::source::Decoders::heavy_pixels).
    Stored { loc: Loc, heavy: bool },
    /// `locate_many` said `None`: apply
    /// [`LevelSource::missing`](crate::core::source::LevelSource::missing).
    Missing,
}

/// Where the bytes of `chunks` of the stored level `src` are, as its index says: not checked yet
/// ([`resolved`]). One `locate_many` per call, one location per chunk.
///
/// # Errors
///
/// The index needs table bytes, or cannot describe a chunk.
pub fn locate(
    src: &LevelSource,
    chunks: &[u64],
    t: &Tables<'_>,
) -> std::result::Result<Vec<Option<Loc>>, PlanError> {
    let Some(index) = index_of(src) else {
        return Err(PlanError::Fail(corrupt(
            CorruptKind::Inconsistent,
            "a derived level has no stored chunks to locate",
        )));
    };
    let mut located = Vec::with_capacity(chunks.len());
    index.locate_many(chunks, t, &mut located)?;
    if located.len() != chunks.len() {
        return Err(PlanError::Fail(corrupt(
            CorruptKind::Inconsistent,
            format!(
                "locate_many returned {} locations for {} chunks",
                located.len(),
                chunks.len()
            ),
        )));
    }
    debug_assert!(
        chunks.iter().zip(&located).all(|(&chunk, loc)| {
            let sized = loc.as_ref().and(index.sized(chunk));
            sized.is_none_or(|sized| loc.as_ref().is_some_and(|l| sized == (l.codec, l.size)))
        }),
        "a chunk located with another codec or size than its index gives without locating it"
    );
    Ok(located)
}

/// The codec and the size of `chunk` of the stored level `src`, when its index knows them without
/// looking for the chunk ([`ChunkIndex::sized`]).
pub fn sized(src: &LevelSource, chunk: u64) -> Option<(u16, Size)> {
    index_of(src)?.sized(chunk)
}

/// The index of a stored level.
fn index_of(src: &LevelSource) -> Option<&dyn ChunkIndex> {
    match &src.layout {
        Layout::Grid { index, .. } | Layout::Placed { index, .. } => Some(index.as_ref()),
        Layout::Derived(_) => None,
    }
}

/// A location of a chunk of `src`, checked before anything is read there.
///
/// # Errors
///
/// It is outside its blob or over a limit.
pub fn resolved(
    slide: &SlideDesc,
    src: &LevelSource,
    loc: Option<Loc>,
    dec: &dyn crate::core::source::Decoders,
    limits: &Limits,
) -> Result<Resolved> {
    let Some(loc) = loc else {
        return Ok(Resolved::Missing);
    };
    check_loc(slide, src, &loc, limits)?;
    let heavy = src
        .codecs
        .get(usize::from(loc.codec))
        .is_some_and(|codec| loc.size.pixels() >= dec.heavy_pixels(codec));
    Ok(Resolved::Stored { loc, heavy })
}

/// [`check_loc`] for a stored input of a synthesizer: `level` of `image` is the input's level.
pub(crate) fn check_input_loc(
    slide: &SlideDesc,
    image: u16,
    level: u16,
    loc: &Loc,
    limits: &Limits,
) -> Result<()> {
    let (_, src) = image_level(slide, image, level)?;
    check_loc(slide, src, loc, limits)
}

pub(crate) fn check_loc(
    slide: &SlideDesc,
    src: &LevelSource,
    loc: &Loc,
    limits: &Limits,
) -> Result<()> {
    if usize::from(loc.codec) >= src.codecs.len() {
        return Err(corrupt(
            CorruptKind::Inconsistent,
            format!(
                "codec {} of a chunk, the level has {} codecs",
                loc.codec,
                src.codecs.len()
            ),
        ));
    }
    let blob = slide
        .blobs
        .get(saturating_usize(u64::from(loc.blob.0)))
        .ok_or_else(|| {
            corrupt(
                CorruptKind::OutOfRange,
                format!("blob {} is not one of this slide's blobs", loc.blob.0),
            )
        })?;
    let len = blob.len();
    let mut total = 0u64;
    for range in &loc.ranges {
        if range.start > range.end || range.end > len {
            return Err(corrupt(
                CorruptKind::OutOfRange,
                format!(
                    "range {}..{} outside blob {} of {len} bytes",
                    range.start, range.end, loc.blob.0
                ),
            ));
        }
        let n = range.end - range.start;
        limits.within(Limit::TileBytes, n)?;
        total = total.saturating_add(n);
    }
    limits.within(Limit::TileBytes, total)?;
    let pixels = u64::from(loc.size.w).saturating_mul(u64::from(loc.size.h));
    limits.within(Limit::DecodePixels, pixels)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            fixtures::{NoReduce, limit_of, slide},
            meta::MetaCache,
        },
        *,
    };
    use crate::core::{
        chunk::SlideId,
        error::Error,
        geom::{Extent, Grid, Point, Size},
        size::ByteSize,
        source::BlobId,
    };
    use std::sync::Arc;

    /// Locates every chunk at the same `Loc`, the case under test.
    struct OneLoc(Loc);

    impl ChunkIndex for OneLoc {
        fn locate_many(
            &self,
            chunks: &[u64],
            _: &Tables<'_>,
            out: &mut Vec<Option<Loc>>,
        ) -> std::result::Result<(), PlanError> {
            out.extend(chunks.iter().map(|_| Some(self.0.clone())));
            Ok(())
        }
    }

    /// `resolve` checks a location against its blob and the limits before the executor fetches
    /// it: a range past the blob, a range or a chunk over `tile_bytes`, a size over
    /// `decode_pixels`. The blob panics if it is read. Each limit is met by one case and passed
    /// by another.
    #[rstest::rstest]
    #[case::up_to_the_end_of_the_blob(&[(48, 64)], 4, None)]
    #[case::past_the_blob(&[(60, 65)], 4, Some(Err(CorruptKind::OutOfRange)))]
    #[case::reversed(&[(10, 5)], 4, Some(Err(CorruptKind::OutOfRange)))]
    #[case::one_range_at_tile_bytes(&[(0, 16)], 4, None)]
    #[case::one_range_over_tile_bytes(&[(0, 17)], 4, Some(Ok(Limit::TileBytes)))]
    #[case::ranges_over_tile_bytes_together(&[(0, 9), (20, 29)], 4, Some(Ok(Limit::TileBytes)))]
    #[case::at_decode_pixels(&[(0, 1)], 4, None)]
    #[case::over_decode_pixels(&[(0, 1)], 5, Some(Ok(Limit::DecodePixels)))]
    fn resolve_checks_every_location(
        #[case] ranges: &[(u64, u64)],
        #[case] side: u32,
        #[case] fails: Option<std::result::Result<Limit, CorruptKind>>,
    ) {
        let mut slide = slide();
        slide.images[0].levels[0].layout = Layout::Grid {
            grid: Grid {
                extent: Extent { w: 256, h: 256 },
                tile: Size { w: 64, h: 64 },
                origin: Point::default(),
                clipped_edge: true,
            },
            index: Arc::new(OneLoc(Loc {
                blob: BlobId(0),
                ranges: ranges.iter().map(|&(start, end)| start..end).collect(),
                codec: 0,
                size: Size { w: side, h: side },
            })),
        };
        let limits = Limits {
            tile_bytes: ByteSize::bytes(16),
            decode_pixels: 16,
            ..Limits::default()
        };
        let meta = MetaCache::new(1 << 20);
        let tables = Tables::new(&slide.blobs, &meta, SlideId(1), &limits);
        let src = &slide.images[0].levels[0];
        let got = locate(src, &[0], &tables).and_then(|mut located| {
            resolved(&slide, src, located.remove(0), &NoReduce, &limits).map_err(PlanError::Fail)
        });
        match (got, fails) {
            (Ok(r), None) => assert!(matches!(r, Resolved::Stored { .. })),
            (Err(PlanError::Fail(err)), Some(Ok(limit))) => {
                assert_eq!(limit_of(&err), Some(limit), "{err}");
            }
            (Err(PlanError::Fail(Error::Corrupt(c))), Some(Err(kind))) => assert_eq!(c.what, kind),
            (Err(PlanError::Fail(err)), want) => panic!("{err}, expected {want:?}"),
            (Err(PlanError::Need(n)), _) => panic!("asked for tables: {n:?}"),
            (Err(PlanError::Wait(w)), _) => panic!("waited: {w:?}"),
            (Ok(_), Some(want)) => panic!("accepted, expected {want:?}"),
        }
    }
}
