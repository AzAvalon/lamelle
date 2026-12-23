//! Slide properties shared by the readers: OpenSlide-compatible names and number formatting.

use std::collections::BTreeMap;

use crate::core::{
    cursor::wide,
    error::{Limit, Result},
    geom::Region,
    io::Blob,
    limits::Limits,
};

use super::{
    OpenCtx,
    tiff::{Ifd, Tiff, tag},
};

/// Properties of a slide, by name (`openslide.mpp-x`, `aperio.AppMag`...).
pub(crate) type Properties = BTreeMap<String, String>;

/// Longest name, in bytes, of a property made of names the file nests or groups: the samples'
/// longest have about a hundred.
pub(crate) const MAX_NAME_BYTES: usize = 1024;

/// Properties named `prefix.name` after their place in metadata the file nests or groups (the
/// elements of an XML document, the sections of an INI file). Each repeats the names above it, so
/// one long name over many short ones would make a file of a few megabytes hold gigabytes: a
/// property named past [`MAX_NAME_BYTES`] is left out, and the names and values made take at most
/// [`Limits::tag_bytes`], a value set twice counted twice.
pub(crate) struct Nested<'l> {
    props: Properties,
    bytes: u64,
    limits: &'l Limits,
}

impl<'l> Nested<'l> {
    pub fn new(limits: &'l Limits) -> Nested<'l> {
        Nested {
            props: Properties::new(),
            bytes: 0,
            limits,
        }
    }

    /// # Errors
    ///
    /// The properties would take more than [`Limits::tag_bytes`].
    pub fn insert(&mut self, prefix: &str, name: &str, value: &str) -> Result<()> {
        let len = prefix.len() + 1 + name.len();
        if len > MAX_NAME_BYTES {
            return Ok(());
        }
        self.bytes += wide(len + value.len());
        self.limits.within(Limit::TagBytes, self.bytes)?;
        self.props
            .insert(format!("{prefix}.{name}"), value.to_string());
        Ok(())
    }

    pub fn into_properties(self) -> Properties {
        self.props
    }
}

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

/// The `tiff.*` strings about the scanner in directory `ifd`.
pub(crate) async fn tiff_scanner(
    cx: &OpenCtx<'_>,
    tiff: &Tiff,
    ifd: usize,
    props: &mut Properties,
) -> Result<()> {
    for (t, k) in [
        (tag::MAKE, "tiff.Make"),
        (tag::MODEL, "tiff.Model"),
        (tag::SOFTWARE, "tiff.Software"),
        (tag::DATE_TIME, "tiff.DateTime"),
    ] {
        if let Some(v) = cx.tiff_string(tiff, ifd, t).await? {
            props.insert(k.into(), v.to_string());
        }
    }
    Ok(())
}

/// The description of directory `ifd`: `tiff.ImageDescription` and `openslide.comment`.
pub(crate) async fn tiff_description(
    cx: &OpenCtx<'_>,
    tiff: &Tiff,
    ifd: usize,
    props: &mut Properties,
) -> Result<()> {
    if let Some(d) = cx.tiff_string(tiff, ifd, tag::IMAGE_DESCRIPTION).await? {
        props.insert("tiff.ImageDescription".into(), d.to_string());
        props.insert("openslide.comment".into(), d.to_string());
    }
    Ok(())
}

/// `openslide.mpp-x` and `openslide.mpp-y`: the width and the height of a pixel in micrometres,
/// when both are sizes.
pub(crate) fn set_mpp(props: &mut Properties, (x, y): (f64, f64)) {
    if is_size(x) && is_size(y) {
        set_mpp_each(props, (x, y));
    }
}

/// [`set_mpp`] of a format that states each axis apart: each one that is a size.
pub(crate) fn set_mpp_each(props: &mut Properties, (x, y): (f64, f64)) {
    for (k, v) in [("openslide.mpp-x", x), ("openslide.mpp-y", y)] {
        if is_size(v) {
            props.insert(k.into(), fmt_f64(v));
        }
    }
}

fn is_size(v: f64) -> bool {
    v.is_finite() && v > 0.0
}

/// `openslide.bounds-*`: the part of level 0 that holds the scan.
pub(crate) fn set_bounds(props: &mut Properties, r: Region) {
    set_box(props, "openslide.bounds-", r);
}

/// `openslide.region[n].*`: a scanned area of level 0.
pub(crate) fn set_region(props: &mut Properties, n: usize, r: Region) {
    set_box(props, &format!("openslide.region[{n}]."), r);
}

fn set_box(props: &mut Properties, prefix: &str, r: Region) {
    props.insert(format!("{prefix}x"), r.x.to_string());
    props.insert(format!("{prefix}y"), r.y.to_string());
    props.insert(format!("{prefix}width"), r.width.to_string());
    props.insert(format!("{prefix}height"), r.height.to_string());
}

pub(crate) fn fmt_f64(v: f64) -> String {
    format!("{v}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{size::ByteSize, task::block_on};
    use crate::formats::tiff::testutil::{self, V};
    use rstest::rstest;

    /// A name past the limit is left out; past `tag_bytes`, all names and values together, none
    /// more is made.
    #[test]
    fn nested_names_are_bounded() {
        let limits = Limits {
            tag_bytes: ByteSize::kib(4),
            ..Limits::DEFAULT
        };
        let mut nested = Nested::new(&limits);
        let longest = "p".repeat(MAX_NAME_BYTES - 2);
        nested.insert(&longest, "ab", "left out").unwrap();
        for v in ["", "again", "last"] {
            nested.insert(&longest, "a", v).unwrap();
        }
        // three names of 1024 bytes and 9 of values: 1015 left
        nested.insert("q", "a", &"v".repeat(1012)).unwrap();
        let e = nested.insert("q", "", "").unwrap_err();
        assert!(e.to_string().contains("tag_bytes"), "{e}");
        let props = nested.into_properties();
        assert_eq!(props.len(), 2);
        assert_eq!(props[&format!("{longest}.a")], "last");
    }

    /// The two axes together, or each apart.
    #[rstest]
    #[case::both((0.25, 0.5), 2, 2)]
    #[case::x_alone((0.25, 0.0), 0, 1)]
    #[case::y_alone((f64::NAN, 0.5), 0, 1)]
    #[case::neither((-0.25, f64::INFINITY), 0, 0)]
    fn pixel_sizes(#[case] size: (f64, f64), #[case] together: usize, #[case] each: usize) {
        let mut props = Properties::new();
        set_mpp(&mut props, size);
        assert_eq!(props.len(), together);
        props.clear();
        set_mpp_each(&mut props, size);
        assert_eq!(props.len(), each);
    }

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
