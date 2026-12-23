//! Opening a Huron TIFF: the tiled directories as levels, the thumbnail, label and macro images,
//! the `huron.*` properties from the description lines.

use std::sync::Arc;

use crate::core::{
    error::{Feature, Result, unsupported},
    io::ProfileId,
    source::{Container, Vendor},
};

use crate::formats::{
    Format, FormatInfo, OpenCtx, Paths, Probe, SlideParts, check_level_count,
    properties::{Properties, tiff_resolution_mpp},
    tiff::{Tiff, TiffImage, name_by_subfile, tag, tiff_image, tiff_levels},
};

/// Huron TissueScope: OpenSlide's rule, the first directory is tiled and its `Make` starts with
/// `Huron`.
pub(crate) struct Huron;

impl Format for Huron {
    const INFO: FormatInfo = FormatInfo {
        name: "huron",
        container: Container::Tiff,
        vendor: Some(Vendor::Huron),
        flavor: "huron",
        profile: ProfileId::GENERIC_TIFF,
        paths: Paths::Single(&["tif"]),
        samples: &[("huron", "s.tif", &["s.tif"])],
    };
    type Found = Arc<Tiff>;

    async fn probe(p: &Probe<'_>) -> Result<Option<Arc<Tiff>>> {
        let Some((tiff, first)) = p.plain_tiff().await? else {
            return Ok(None);
        };
        if !tiff.has(first, tag::TILE_WIDTH) {
            return Ok(None);
        }
        let tiff = Arc::clone(tiff);
        let huron = p
            .tiff_string(0, tag::MAKE)
            .await?
            .is_some_and(|m| m.starts_with("Huron"));
        // OpenSlide's next format after Aperio; the generic TIFF profile, as OME-TIFF
        Ok(huron.then_some(tiff))
    }

    async fn open(cx: &OpenCtx<'_>, tiff: Arc<Tiff>) -> Result<SlideParts> {
        let tiff = tiff.as_ref();
        let main = cx.main();
        let main_blob = cx.blob(main)?;
        let blob = main_blob.as_ref();
        let mut levels = Vec::new();
        let mut associated = Vec::new();
        for (i, ifd) in tiff.ifds.iter().enumerate() {
            // as OpenSlide: volumes are refused, whatever the directory
            if let Some(depth) = tiff.u64(ifd, tag::IMAGE_DEPTH).filter(|&d| d != 1) {
                return Err(unsupported(
                    Container::Tiff,
                    Feature::Layout(format!("Huron: ImageDepth {depth}").into()),
                ));
            }
            if tiff.has(ifd, tag::TILE_WIDTH) {
                levels.push(TiffImage::new(tiff, blob, i).await?);
                check_level_count(levels.len())?;
                continue;
            }
            let Some(name) = name_by_subfile(tiff, i) else {
                continue;
            };
            associated.extend(tiff_image(name, main, blob, tiff, i).await?);
        }

        let mut props = Properties::new();
        props.insert("openslide.vendor".into(), "huron".into());
        // OpenSlide keeps the description out of the properties: its lines are the huron.* ones
        let desc = cx
            .tiff_string(tiff, 0, tag::IMAGE_DESCRIPTION)
            .await?
            .unwrap_or_default();
        for (k, v) in description_properties(&desc) {
            props.insert(format!("huron.{k}"), v.to_string());
        }
        let d0 = &tiff.ifds[0];
        for (t, k) in [
            (tag::MAKE, "tiff.Make"),
            (tag::MODEL, "tiff.Model"),
            (tag::SOFTWARE, "tiff.Software"),
            (tag::DATE_TIME, "tiff.DateTime"),
        ] {
            if let Some(v) = cx.tiff_string(tiff, 0, t).await? {
                props.insert(k.into(), v.to_string());
            }
        }
        // no objective power: the description gives the resolution only (OpenSlide sets none either)
        tiff_resolution_mpp(tiff, blob, d0, &mut props).await?;

        Ok(SlideParts {
            properties: props,
            levels: tiff_levels(cx, &levels)?,
            associated,
            icc: tiff.icc(main, levels[0].ifd),
        })
    }
}

/// The `key = value` lines of the description ("Resolution = 0.40 um"), both sides trimmed; lines
/// without `=` are skipped.
fn description_properties(desc: &str) -> impl Iterator<Item = (&str, &str)> {
    desc.split('\n')
        .filter_map(|line| line.split_once('='))
        .map(|(k, v)| (k.trim(), v.trim()))
}

#[cfg(test)]
mod tests {
    use super::description_properties;
    use rstest::rstest;

    #[rstest]
    #[case::openslide_sample(
        "Scan Size = 2.41x4.20 mm\nResolution = 0.40 um\nno pair\nImageID = {D1=x}\n",
        &[("Scan Size", "2.41x4.20 mm"), ("Resolution", "0.40 um"), ("ImageID", "{D1=x}")]
    )]
    #[case::crlf("a = 1\r\nb=2\r\n", &[("a", "1"), ("b", "2")])]
    #[case::empty("", &[])]
    #[case::blank_lines("\n\n\n", &[])]
    #[case::first_equals_splits("k=v=w", &[("k", "v=w")])]
    #[case::empty_key("=x", &[("", "x")])]
    #[case::empty_value("k=", &[("k", "")])]
    #[case::spaces("  spaced key  =  v  ", &[("spaced key", "v")])]
    #[case::unicode("Résolution = 0,40 µm", &[("Résolution", "0,40 µm")])]
    #[case::tabs("\tk\t=\tv\t", &[("k", "v")])]
    #[case::cr_only("a=1\rb=2", &[("a", "1\rb=2")])]
    #[case::duplicates("a=1\na=2", &[("a", "1"), ("a", "2")])]
    fn description_lines(#[case] d: &str, #[case] want: &[(&str, &str)]) {
        let got: Vec<_> = description_properties(d).collect();
        assert_eq!(got, want);
    }
}
