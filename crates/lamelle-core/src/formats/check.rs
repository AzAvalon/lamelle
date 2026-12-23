//! The check every slide passes when it opens, whatever its driver: the levels the engine may
//! count on. What a read may cost is not checked here: the reads are measured as they run
//! ([`Limits::decode_pixels`](crate::Limits::decode_pixels)), whatever their tiles.

use crate::core::{
    error::{CorruptKind, Result, corrupt},
    source::LevelSource,
};

/// Most levels of an image: a real pyramid has a dozen, and some formats draw a level from the
/// one before it, recursively.
const MAX_LEVELS: usize = 64;

/// No level is wider or taller.
pub(crate) const MAX_LEVEL_SIDE: u64 = 1 << 31;

/// Most bytes of metadata an open reads in one piece (an index, a tile table, an XML document).
/// The largest real ones are megabytes: the directory of a CZI of 100,000 subblocks takes 5 MiB,
/// the tile table of a VSI under 1 MiB.
pub(crate) const MAX_METADATA: u64 = 256 << 20;

/// Fails past [`MAX_LEVELS`] levels: a TIFF driver asks as it finds them, for a file may list
/// thousands of directories naming one image, and each level reads its tags and holds its tiles.
pub(crate) fn check_level_count(n: usize) -> Result<()> {
    if n > MAX_LEVELS {
        return Err(corrupt(
            CorruptKind::Other,
            format!("more than {MAX_LEVELS} levels"),
        ));
    }
    Ok(())
}

/// `side`, a computed length in pixels, rounded up.
///
/// # Errors
///
/// It is not a side a level may have, 1 to [`MAX_LEVEL_SIDE`].
pub(crate) fn level_side(side: f64) -> Result<u64> {
    let v = side.ceil();
    if !(v >= 1.0 && v <= MAX_LEVEL_SIDE as f64) {
        return Err(corrupt(
            CorruptKind::Other,
            format!("a level of {v} pixels"),
        ));
    }
    // a whole number within 1..=2^31: exact as a u64
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "checked above"
    )]
    Ok(v as u64)
}

/// Checks that an image has 1 to [`MAX_LEVELS`] levels of sides 1 to [`MAX_LEVEL_SIDE`], of tiles
/// with pixels and a positive downsample.
///
/// # Errors
///
/// A level that breaks one of these.
pub(crate) fn check_levels(levels: &[LevelSource]) -> Result<()> {
    if levels.is_empty() {
        return Err(corrupt(CorruptKind::Other, "0 levels"));
    }
    check_level_count(levels.len())?;
    for (i, l) in levels.iter().enumerate() {
        let side = 1..=MAX_LEVEL_SIDE;
        let (extent, tile) = (l.extent, l.tile_hint);
        if !side.contains(&extent.w)
            || !side.contains(&extent.h)
            || tile.w == 0
            || tile.h == 0
            || !(l.downsample.is_finite() && l.downsample > 0.0)
        {
            return Err(corrupt(
                CorruptKind::Other,
                format!(
                    "level {i}: {}x{} pixels, tiles {}x{}, downsample {}",
                    extent.w, extent.h, tile.w, tile.h, l.downsample
                ),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::{
        core::geom::{Extent, Size},
        formats::associated::failed,
    };

    /// Computed sides, rounded up: at least a pixel, at most the largest side.
    #[rstest]
    #[case::whole(256.0, Some(256))]
    #[case::part_of_a_pixel(256.004, Some(257))]
    #[case::under_a_pixel(0.004, Some(1))]
    #[case::zero(0.0, None)]
    #[case::negative(-0.02, None)]
    #[case::infinite(f64::INFINITY, None)]
    #[case::nan(f64::NAN, None)]
    #[case::largest(2_147_483_648.0, Some(1 << 31))]
    #[case::too_large(2_147_483_649.0, None)]
    fn computed_sides(#[case] side: f64, #[case] want: Option<u64>) {
        assert_eq!(level_side(side).ok(), want);
    }

    #[rstest]
    #[case::one_pixel(1, [1, 1], [1, 1], 1.0, true)]
    #[case::largest_sides(1, [MAX_LEVEL_SIDE; 2], [256, 256], 1.0, true)]
    #[case::too_wide(1, [MAX_LEVEL_SIDE + 1, 1], [256, 256], 1.0, false)]
    #[case::too_tall(1, [1, MAX_LEVEL_SIDE + 1], [256, 256], 1.0, false)]
    #[case::no_width(1, [0, 1], [256, 256], 1.0, false)]
    #[case::no_height(1, [1, 0], [256, 256], 1.0, false)]
    #[case::no_tile_width(1, [1, 1], [0, 256], 1.0, false)]
    #[case::no_tile_height(1, [1, 1], [256, 0], 1.0, false)]
    #[case::downsample_zero(1, [1, 1], [1, 1], 0.0, false)]
    #[case::downsample_nan(1, [1, 1], [1, 1], f64::NAN, false)]
    #[case::downsample_infinite(1, [1, 1], [1, 1], f64::INFINITY, false)]
    #[case::no_level(0, [1, 1], [1, 1], 1.0, false)]
    #[case::most_levels(MAX_LEVELS, [1, 1], [1, 1], 1.0, true)]
    #[case::too_many_levels(MAX_LEVELS + 1, [1, 1], [1, 1], 1.0, false)]
    fn levels_of_an_image(
        #[case] levels: usize,
        #[case] size: [u64; 2],
        #[case] tile: [u32; 2],
        #[case] downsample: f64,
        #[case] ok: bool,
    ) {
        let level = |_| LevelSource {
            extent: Extent {
                w: size[0],
                h: size[1],
            },
            tile_hint: Size {
                w: tile[0],
                h: tile[1],
            },
            downsample,
            ..failed("level", corrupt(CorruptKind::Other, "not read")).source
        };
        let levels: Vec<_> = (0..levels).map(level).collect();
        assert_eq!(check_levels(&levels).is_ok(), ok);
    }
}
