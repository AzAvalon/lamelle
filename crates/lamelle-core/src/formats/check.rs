//! The check every slide passes when it opens, whatever its driver: the levels the engine may
//! count on. What a read may cost is not checked here: the reads are measured as they run
//! ([`Limits::decode_pixels`](crate::Limits::decode_pixels)), whatever their tiles.

use crate::core::{
    error::{CorruptKind, Result, corrupt},
    source::{ImageDesc, LevelSource},
};

/// Most levels of an image: a real pyramid has a dozen, and some formats draw a level from the
/// one before it, recursively.
const MAX_LEVELS: usize = 64;

/// No level is wider or taller.
pub(crate) const MAX_LEVEL_SIDE: u64 = 1 << 31;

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

/// Checks that a slide has an image, and the levels of its main one, the first ([`check_levels`]).
/// A slide whose main image is good opens whatever its other images are.
///
/// # Errors
///
/// No image, or a level of the main image that breaks a rule.
pub(crate) fn check_images(images: &[ImageDesc]) -> Result<()> {
    check_levels(images.first().map_or(&[], |main| &main.levels))
}

/// Checks that an image has 1 to [`MAX_LEVELS`] levels of sides 1 to [`MAX_LEVEL_SIDE`], of tiles
/// with pixels and a positive downsample.
///
/// # Errors
///
/// A level that breaks one of these.
fn check_levels(levels: &[LevelSource]) -> Result<()> {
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
        core::{
            geom::{Extent, Size},
            pixel::SampleLayout,
            source::Plane,
        },
        formats::restart::failed,
    };

    #[rstest]
    #[case::none(&[], false)]
    #[case::one(&[1], true)]
    #[case::bad_main(&[0, 1], false)]
    #[case::bad_second(&[1, 0], true)]
    fn the_main_image_is_checked(#[case] sides: &[u64], #[case] ok: bool) {
        let image = |&side: &u64| ImageDesc {
            plane: Plane::default(),
            layout: SampleLayout::RGB8,
            background: [255; 3],
            levels: vec![LevelSource {
                extent: Extent { w: side, h: side },
                tile_hint: Size { w: 1, h: 1 },
                ..failed("level", corrupt(CorruptKind::Other, "not read")).source
            }],
        };
        let images: Vec<_> = sides.iter().map(image).collect();
        assert_eq!(check_images(&images).is_ok(), ok);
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
