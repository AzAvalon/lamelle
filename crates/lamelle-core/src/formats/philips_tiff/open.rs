//! Opening a Philips TIFF: tiled levels, their true sizes from the pixel spacings of the XML
//! description, associated images from directories or from the XML.

use std::sync::Arc;

use crate::core::{
    error::{CorruptKind, Result, corrupt},
    geom::Extent,
    io::ProfileId,
    source::{Container, Vendor},
};

use crate::formats::{
    Format, FormatInfo, OpenCtx, Paths, Probe, SlideParts, check_level_count, mean_downsample,
    properties::Properties,
    tiff::{Tiff, TiffImage, tag, tiff_image, tiff_levels},
    xml::{MAX_XML_NESTING, parse_xml},
};

use super::{
    reader::{XmlImage, xml_image},
    xml::{add_attrs, array_items, attr, image_of_type, objective, spacing},
};

/// Philips TIFF: Software `Philips...` and a `DPUfsImport` DataObject as the root of the first
/// directory's description, as OpenSlide detects it.
pub(crate) struct Philips;

/// What the probe read of the XML (parsed once: it can be megabytes): the `philips.*`
/// properties, the pixel spacing of each level, and the label and macro images it holds.
pub(crate) struct Found {
    tiff: Arc<Tiff>,
    props: Properties,
    spacings: Vec<(f64, f64)>,
    images: Vec<XmlImage>,
}

impl Format for Philips {
    const INFO: FormatInfo = FormatInfo {
        name: "philips",
        container: Container::Tiff,
        vendor: Some(Vendor::Philips),
        flavor: "philips",
        profile: ProfileId::PHILIPS_TIFF,
        paths: Paths::Single(&["tiff"]),
        samples: &[("philips", "s.tiff", &["s.tiff"])],
    };
    type Found = Found;

    async fn probe(p: &Probe<'_>) -> Result<Option<Found>> {
        let Some((tiff, _)) = p.plain_tiff().await? else {
            return Ok(None);
        };
        let tiff = Arc::clone(tiff);
        let desc = p
            .tiff_string(0, tag::IMAGE_DESCRIPTION)
            .await?
            .unwrap_or_default();
        if !desc.contains("DPUfsImport")
            || !p
                .tiff_string(0, tag::SOFTWARE)
                .await?
                .is_some_and(|s| s.starts_with("Philips"))
        {
            return Ok(None);
        }
        // a description naming the Philips XML: one that does not parse is the slide's error
        let doc = parse_xml(&desc, "Philips XML", MAX_XML_NESTING, Default::default())?;
        let root = doc.root_element();
        if !(root.has_tag_name("DataObject") && root.attribute("ObjectType") == Some("DPUfsImport"))
        {
            return Ok(None);
        }
        let mut props = Properties::new();
        add_attrs(root, "philips", &mut props);
        // the pixel spacing of each level, in order: level 0 divided by the downsample they
        // give is the level's true size
        let spacings = image_of_type(root, "WSI")
            .and_then(|w| attr(w, "PIIM_PIXEL_DATA_REPRESENTATION_SEQUENCE"))
            .map(|seq| {
                array_items(seq)
                    .filter_map(|o| {
                        attr(o, "DICOM_PIXEL_SPACING")
                            .and_then(|a| a.text())
                            .and_then(spacing)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let images = [("label", "LABELIMAGE"), ("macro", "MACROIMAGE")]
            .into_iter()
            .filter_map(|(name, typ)| {
                let data = image_of_type(root, typ).and_then(|o| attr(o, "PIM_DP_IMAGE_DATA"))?;
                Some(XmlImage {
                    name,
                    typ,
                    text: data.text().map(str::to_string),
                })
            })
            .collect();
        Ok(Some(Found {
            tiff,
            props,
            spacings,
            images,
        }))
    }

    async fn open(cx: &OpenCtx<'_>, found: Found) -> Result<SlideParts> {
        let Found {
            tiff,
            props: philips,
            spacings,
            images,
        } = found;
        let main = cx.main();
        let main_blob = cx.blob(main)?;
        let blob = main_blob.as_ref();
        let mut levels: Vec<TiffImage> = Vec::new();
        let mut associated = Vec::new();
        for (i, ifd) in tiff.ifds.iter().enumerate() {
            if tiff.has(ifd, tag::TILE_WIDTH) {
                levels.push(TiffImage::new(&tiff, blob, i).await?);
                check_level_count(levels.len())?;
            } else {
                let d = cx
                    .tiff_string(&tiff, i, tag::IMAGE_DESCRIPTION)
                    .await?
                    .unwrap_or_default();
                let name = if d.starts_with("Label") {
                    "label"
                } else if d.starts_with("Macro") {
                    "macro"
                } else {
                    continue;
                };
                associated.extend(tiff_image(name, main, blob, &tiff, i).await?);
            }
        }
        if levels.is_empty() {
            return Err(corrupt(CorruptKind::Other, "Philips TIFF: no tiled level"));
        }
        // the images of the XML whose name no directory gave
        let xml_images: Vec<_> = images
            .into_iter()
            .filter(|img| !associated.iter().any(|a| a.name == img.name))
            .map(|img| xml_image(cx, &tiff, img))
            .collect();
        associated.extend(xml_images);

        // true level sizes: level 0 divided by the integer downsample the pixel spacings give
        let (w0, h0) = (levels[0].width, levels[0].height);
        let use_spacing = spacings.len() == levels.len();
        let mut downsamples = Vec::with_capacity(levels.len());
        for (i, l) in levels.iter_mut().enumerate() {
            let mut ds = mean_downsample((w0, h0), (l.width, l.height));
            if use_spacing && i > 0 {
                let (s0, s) = (spacings[0], spacings[i]);
                // a sum that overflows gives no downsample
                let r = ((s.0 / s0.0 + s.1 / s0.1) / 2.0).round();
                // a quotient saturating to u64, checked below
                let (w, h) = ((w0 as f64 / r) as u64, (h0 as f64 / r) as u64);
                // the spacings clip the padding of the TIFF level, never add to it: other ratios
                // are no downsample, the level keeps its TIFF size; the tile grid stays the TIFF's,
                // its edge tiles clipped to the true size
                if r >= 1.0 && (1..=l.width).contains(&w) && (1..=l.height).contains(&h) {
                    ds = r;
                    l.level = Extent { w, h };
                }
            }
            downsamples.push(ds);
        }
        let mut sources = tiff_levels(cx, &levels)?;
        for (l, ds) in sources.iter_mut().zip(downsamples) {
            l.downsample = ds;
        }

        let mut props = Properties::new();
        props.insert("openslide.vendor".into(), "philips".into());
        props.extend(philips);
        if let Some((w, h)) = props
            .get("philips.DICOM_PIXEL_SPACING")
            .and_then(|s| spacing(s))
        {
            props.insert("openslide.mpp-x".into(), format!("{}", 1e3 * w));
            props.insert("openslide.mpp-y".into(), format!("{}", 1e3 * h));
        }
        if let Some(p) = props
            .get("philips.DICOM_DERIVATION_DESCRIPTION")
            .and_then(|d| objective(d))
        {
            props.insert("openslide.objective-power".into(), p.to_string());
        }
        Ok(SlideParts {
            properties: props,
            levels: sources,
            associated,
            icc: tiff.icc(main, levels[0].ifd),
        })
    }
}
