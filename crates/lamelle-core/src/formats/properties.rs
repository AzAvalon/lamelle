//! Slide properties shared by the readers: OpenSlide-compatible names and number formatting.

use std::collections::BTreeMap;

use crate::core::{error::Result, io::Blob};

use super::tiff::{Ifd, Tiff, tag};

/// Properties of a slide, by name (`openslide.mpp-x`, `aperio.AppMag`...).
pub(crate) type Properties = BTreeMap<String, String>;

/// Longest name, in bytes, of a property made of names the file nests or groups (elements of an
/// XML document, sections of an INI file); one longer is left out, with those under it. The
/// samples' longest have about a hundred bytes. Each property repeats the names above it: without
/// a bound, one long name over many short ones makes a file of a few megabytes hold gigabytes.
pub(crate) const MAX_NAME_BYTES: usize = 1024;

/// `openslide.mpp-*` and friends from TIFF resolution tags (centimetre or inch units).
pub(crate) async fn tiff_resolution_mpp(
    tiff: &Tiff,
    blob: &dyn Blob,
    ifd: &Ifd,
    props: &mut Properties,
) -> Result<()> {
    let unit = tiff.u64(ifd, tag::RESOLUTION_UNIT).unwrap_or(2);
    let um_per_unit = match unit {
        2 => 25400.0,
        3 => 10000.0,
        _ => return Ok(()),
    };
    for (t, key) in [
        (tag::X_RESOLUTION, "openslide.mpp-x"),
        (tag::Y_RESOLUTION, "openslide.mpp-y"),
    ] {
        if let Some(r) = tiff.f64_any(blob, ifd, t).await?
            && r > 0.0
            && r.is_finite()
        {
            props
                .entry(key.into())
                .or_insert_with(|| fmt_f64(um_per_unit / r));
        }
    }
    Ok(())
}

pub(crate) fn fmt_f64(v: f64) -> String {
    let s = format!("{v}");
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::task::block_on;
    use crate::formats::tiff::testutil::{self, V};
    use rstest::rstest;

    /// `openslide.mpp-*` from the resolution tags: inch (default) and centimetre units only,
    /// positive finite resolutions only.
    #[rstest]
    #[case::centimetre(Some(3), Some((100_000, 1)), Some((20_000, 1)), Some("0.1"), Some("0.5"))]
    #[case::inch(Some(2), Some((50_800, 1)), Some((25_400, 1)), Some("0.5"), Some("1"))]
    #[case::default_inch(None, Some((50_800, 1)), None, Some("0.5"), None)]
    #[case::no_unit(Some(1), Some((50_800, 1)), Some((50_800, 1)), None, None)]
    #[case::unknown_unit(Some(4), Some((50_800, 1)), Some((50_800, 1)), None, None)]
    #[case::zero(Some(3), Some((0, 1)), Some((10_000, 1)), None, Some("1"))]
    #[case::zero_denominator(Some(3), Some((1, 0)), Some((0, 0)), None, None)]
    #[case::fraction(Some(3), Some((1, 4)), None, Some("40000"), None)]
    #[case::absent(Some(3), None, None, None, None)]
    fn resolution_mpp(
        #[case] unit: Option<u16>,
        #[case] x: Option<(u32, u32)>,
        #[case] y: Option<(u32, u32)>,
        #[case] mpp_x: Option<&str>,
        #[case] mpp_y: Option<&str>,
    ) {
        let mut d = vec![(tag::IMAGE_WIDTH, V::Long(vec![1]))];
        if let Some(u) = unit {
            d.push((tag::RESOLUTION_UNIT, V::Short(vec![u])));
        }
        if let Some(r) = x {
            d.push((tag::X_RESOLUTION, V::Rational(vec![r])));
        }
        if let Some(r) = y {
            d.push((tag::Y_RESOLUTION, V::Rational(vec![r])));
        }
        let (f, t) = testutil::open(&[d], &[]);
        let mut props = Properties::new();
        block_on(tiff_resolution_mpp(&t, &f, &t.ifds[0], &mut props)).unwrap();
        assert_eq!(props.get("openslide.mpp-x").map(String::as_str), mpp_x);
        assert_eq!(props.get("openslide.mpp-y").map(String::as_str), mpp_y);
        assert_eq!(props.len(), mpp_x.iter().count() + mpp_y.iter().count());
    }

    /// Values a reader set first (from its own metadata) are kept; negative resolutions skipped.
    #[test]
    fn resolution_mpp_keeps_earlier_values() {
        let d = vec![
            (tag::RESOLUTION_UNIT, V::Short(vec![3])),
            (tag::X_RESOLUTION, V::Rational(vec![(10_000, 1)])),
            (
                tag::Y_RESOLUTION,
                V::Raw(
                    10,
                    1,
                    [(-10_000i32).to_le_bytes(), 1i32.to_le_bytes()].concat(),
                ),
            ),
        ];
        let (f, t) = testutil::open(&[d], &[]);
        let mut props = Properties::new();
        props.insert("openslide.mpp-x".into(), "0.25".into());
        block_on(tiff_resolution_mpp(&t, &f, &t.ifds[0], &mut props)).unwrap();
        assert_eq!(props["openslide.mpp-x"], "0.25");
        assert!(!props.contains_key("openslide.mpp-y"));
    }

    #[rstest]
    #[case(0.25, "0.25")]
    #[case(1.0, "1")]
    #[case(0.0, "0")]
    #[case(-0.0, "-0")]
    #[case(-2.5, "-2.5")]
    #[case(1e-7, "0.0000001")]
    #[case(1e21, "1000000000000000000000")]
    #[case(0.1 + 0.2, "0.30000000000000004")]
    #[case(f64::NAN, "NaN")]
    #[case(f64::INFINITY, "inf")]
    #[case(f64::NEG_INFINITY, "-inf")]
    fn numbers_formatted(#[case] v: f64, #[case] s: &str) {
        assert_eq!(fmt_f64(v), s);
    }
}
