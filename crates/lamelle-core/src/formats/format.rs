//! What a format is to the registry: its facts ([`FormatInfo`]), how a file of it is told, and
//! how a slide of it opens ([`Format`]).

use crate::core::{
    error::Result,
    geom::Region,
    io::{MaybeSend, ProfileId},
    source::{AssociatedDesc, Container, IccSource, LevelSource, Metadata, Vendor},
};

use super::{OpenCtx, Probe, properties::Properties};

/// The facts of a format, stated once beside its driver. The registry, the paths
/// [`slide_path`](super::slide_path) knows and the fuzz targets are read from them.
pub(crate) struct FormatInfo {
    /// The driver's name, part of a slide's identity: two drivers that open one file must not
    /// share its cached chunks.
    pub name: &'static str,
    pub container: Container,
    pub vendor: Option<Vendor>,
    /// The name of the reader: the property `openslide.vendor`, unless the driver gives another.
    pub flavor: &'static str,
    /// How the files of a slide are fetched, set before the open reads further.
    pub profile: ProfileId,
    pub paths: Paths,
    /// The slides its fuzz targets and the conformance test open. Never empty.
    #[cfg_attr(
        not(feature = "fuzzing"),
        allow(dead_code, reason = "the fuzz targets only")
    )]
    pub samples: &'static [Sample],
}

/// The extensions, in lower case, of the path a slide is opened with.
pub(crate) enum Paths {
    /// Of the file that names the other files of the slide.
    Index(&'static [&'static str]),
    /// Of the only file of the slide.
    Single(&'static [&'static str]),
    /// Of the files of a slide opened by its directory.
    Directory(&'static [&'static str]),
    /// The name of the file a slide of many is opened with, the one nearest to the top. Its
    /// directory opens the slide too.
    Named(&'static str),
}

impl Paths {
    /// Whether `path` has one of the extensions, in any case.
    pub fn has_extension(&self, path: &str) -> bool {
        let name = path.rsplit('/').next().unwrap_or(path);
        let extension = name.rsplit_once('.').map_or("", |(_, e)| e);
        match self {
            Paths::Index(all) | Paths::Single(all) | Paths::Directory(all) => {
                all.iter().any(|e| e.eq_ignore_ascii_case(extension))
            }
            Paths::Named(_) => false,
        }
    }
}

/// What a caller says of the formats, for every slide of an engine.
#[derive(Clone, Debug, Default)]
pub(crate) struct FormatOptions {
    /// The codecs of Zarr arrays under names of the caller's.
    pub zarr_codecs: super::zarr::CodecNames,
}

/// A slide in memory, whose bytes a fuzz target or a seed (`fuzz/seeds/<target>/`) gives: the
/// target's name, the path the slide is opened with, and its files.
pub type Sample = (&'static str, &'static str, &'static [&'static str]);

/// What a driver finds in a slide. The rest of its description follows from the facts of the
/// format, its properties and its files.
pub(crate) struct SlideParts {
    pub properties: Properties,
    /// The levels of the slide's image, 8-bit RGB, largest first.
    pub levels: Vec<LevelSource>,
    pub associated: Vec<AssociatedDesc>,
    pub icc: Option<IccSource>,
}

/// One family of files.
pub(crate) trait Format: Send + Sync + 'static {
    const INFO: FormatInfo;

    /// What the probe read of the file, for the open.
    type Found: Send;

    /// Looks at what is already read, or awaits small memoised reads through [`Probe`]; `None`
    /// when the file is not of this format.
    fn probe(p: &Probe<'_>) -> impl Future<Output = Result<Option<Self::Found>>> + MaybeSend;

    fn open(
        cx: &OpenCtx<'_>,
        found: Self::Found,
    ) -> impl Future<Output = Result<SlideParts>> + MaybeSend;
}

impl FormatInfo {
    /// The description of a slide of this format with these properties.
    pub fn metadata(&self, props: &Properties) -> Metadata {
        Metadata {
            container: self.container,
            vendor: self.vendor,
            flavor: self.flavor,
            mpp: mpp(props),
            objective_power: positive(props, "openslide.objective-power"),
            bounds: bounds(props),
            background: background(props),
        }
    }
}

/// A positive finite number of the property `name`. The decimal separator may be a comma, as
/// some scanners write it (Aperio's `MPP = 0,4990`), which the property keeps.
fn positive(props: &Properties, name: &str) -> Option<f64> {
    props
        .get(name)
        .and_then(|v| v.replace(',', ".").parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
}

/// The background of a slide: `openslide.background-color` (`RRGGBB`), else white.
fn background(props: &Properties) -> [u8; 3] {
    props
        .get("openslide.background-color")
        .and_then(|v| u32::from_str_radix(v, 16).ok())
        .map_or([255; 3], |v| {
            let [_, r, g, b] = v.to_be_bytes();
            [r, g, b]
        })
}

/// `openslide.bounds-x`, `-y`, `-width` and `-height`, all four, as a region.
fn bounds(props: &Properties) -> Option<Region> {
    let get = |k: &str| props.get(k).and_then(|v| v.parse::<i64>().ok());
    let (x, y) = (get("openslide.bounds-x")?, get("openslide.bounds-y")?);
    let width = u64::try_from(get("openslide.bounds-width")?).ok()?;
    let height = u64::try_from(get("openslide.bounds-height")?).ok()?;
    Some(Region {
        x,
        y,
        width,
        height,
    })
}

/// `openslide.mpp-x` and `openslide.mpp-y`, both ([`Metadata::mpp`]).
fn mpp(props: &Properties) -> Option<(f64, f64)> {
    positive(props, "openslide.mpp-x").zip(positive(props, "openslide.mpp-y"))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn properties(given: &[(&str, &str)]) -> Properties {
        given
            .iter()
            .map(|(k, v)| (format!("openslide.{k}"), (*v).to_string()))
            .collect()
    }

    /// The bounds need their four properties, each a number that can be one.
    #[rstest]
    #[case::all(&[("bounds-height", "20")], true)]
    #[case::three(&[], false)]
    #[case::negative_height(&[("bounds-height", "-1")], false)]
    fn bounds_of_the_properties(#[case] more: &[(&str, &str)], #[case] given: bool) {
        let mut p = properties(&[
            ("bounds-x", "3"),
            ("bounds-y", "-4"),
            ("bounds-width", "10"),
        ]);
        p.append(&mut properties(more));
        let want = Region {
            x: 3,
            y: -4,
            width: 10,
            height: 20,
        };
        assert_eq!(bounds(&p), given.then_some(want));
    }

    #[rstest]
    #[case::point("0.4990", Some(0.499))]
    #[case::comma("0,4990", Some(0.499))]
    #[case::zero("0", None)]
    #[case::negative("-1", None)]
    #[case::infinite("inf", None)]
    #[case::nan("NaN", None)]
    #[case::text("40x", None)]
    fn positive_numbers(#[case] text: &str, #[case] want: Option<f64>) {
        assert_eq!(positive(&properties(&[("a", text)]), "openslide.a"), want);
    }
}
