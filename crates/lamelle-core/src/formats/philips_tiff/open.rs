//! Opening a Philips TIFF: tiled levels, their true sizes from the pixel spacings of the XML
//! description, associated images from directories or from the XML.

use std::sync::Arc;

use crate::core::{
    error::{CorruptKind, Feature, Result, corrupt, unsupported},
    geom::Extent,
    io::{BoxFut, ProfileId},
    pixel::SampleLayout,
    source::{AssociatedDesc, Container, IccSource, ImageDesc, Metadata, Plane, Vendor},
};

use crate::formats::{
    Driver, Hit, OpenCtx, Probe, SlideParts, background, bounds, check_level_count,
    main_file_fails_the_open, mean_downsample, mpp,
    properties::Properties,
    tiff::{BytesAt, Tiff, TiffImage, tag},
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
struct Found {
    tiff: Arc<Tiff>,
    props: Properties,
    spacings: Vec<(f64, f64)>,
    images: Vec<XmlImage>,
}

impl Driver for Philips {
    fn container(&self) -> Container {
        Container::Tiff
    }

    fn name(&self) -> &'static str {
        "philips"
    }

    fn probe<'a>(&'a self, p: &'a Probe<'a>) -> BoxFut<'a, Result<Option<Hit>>> {
        Box::pin(async move {
            let Some(tiff) = p.tiff().await? else {
                return Ok(None);
            };
            if tiff.is_ndpi() || tiff.ifds.is_empty() {
                return Ok(None);
            }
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
            if !(root.has_tag_name("DataObject")
                && root.attribute("ObjectType") == Some("DPUfsImport"))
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
                    let data =
                        image_of_type(root, typ).and_then(|o| attr(o, "PIM_DP_IMAGE_DATA"))?;
                    Some(XmlImage {
                        name,
                        typ,
                        text: data.text().map(str::to_string),
                    })
                })
                .collect();
            Ok(Some(Hit {
                profile: ProfileId::PHILIPS_TIFF,
                state: Box::new(Found {
                    tiff,
                    props,
                    spacings,
                    images,
                }),
            }))
        })
    }

    fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, hit: Hit) -> BoxFut<'a, Result<SlideParts>> {
        Box::pin(async move {
            let found = hit.state.downcast::<Found>().map_err(|_| {
                corrupt(CorruptKind::Other, "Philips TIFF: a hit of another driver")
            })?;
            open(cx, *found).await
        })
    }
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
            // a damaged associated image is left out; a failure of the storage, a limit or a
            // cancel fails the open
            match TiffImage::new(&tiff, blob, i).await {
                Ok(img) => associated.push((name.to_string(), img)),
                Err(e) if main_file_fails_the_open(&e) => return Err(e),
                Err(_) => {}
            }
        }
    }
    if levels.is_empty() {
        return Err(corrupt(CorruptKind::Other, "Philips TIFF: no tiled level"));
    }
    // the images of the XML whose name no directory gave
    let xml_images: Vec<AssociatedDesc> = images
        .into_iter()
        .filter(|img| !associated.iter().any(|(n, _)| n == img.name))
        .map(|img| xml_image(cx, &tiff, img))
        .collect();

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
    let icc = tiff
        .bytes_at(&tiff.ifds[levels[0].ifd], tag::ICC_PROFILE)
        .map(|at| match at {
            BytesAt::Inline(b) => IccSource::Bytes(b.into()),
            BytesAt::File(range) => IccSource::Range { blob: main, range },
        });
    let tile_bytes = cx.limits().tile_bytes.as_bytes();
    let mut sources = Vec::with_capacity(levels.len());
    for (i, (img, ds)) in levels.iter().zip(downsamples).enumerate() {
        let level = u16::try_from(i).map_err(|_| {
            unsupported(
                Container::Tiff,
                Feature::Layout(format!("{} levels", levels.len()).into()),
            )
        })?;
        let mut l = img.level(main, 0, level, ds);
        // missing tiles read as background: the groups of tiles present
        l.regions = Some(img.regions(main, 0, level, tile_bytes));
        sources.push(l);
    }
    let associated = associated
        .into_iter()
        .enumerate()
        .map(|(k, (name, img))| AssociatedDesc {
            name,
            // tables of their own: image `u16::MAX` is no image of the slide's
            source: img.level(main, u16::MAX, u16::try_from(k).unwrap_or(u16::MAX), 1.0),
        })
        .chain(xml_images)
        .collect();
    let bg = background(&props);
    let meta = Metadata {
        container: Container::Tiff,
        vendor: Some(Vendor::Philips),
        flavor: "philips",
        mpp: mpp(&props),
        objective_power: props
            .get("openslide.objective-power")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0),
        bounds: bounds(&props),
        background: bg,
    };
    Ok(SlideParts {
        meta,
        properties: props,
        images: vec![ImageDesc {
            plane: Plane::default(),
            layout: SampleLayout::RGB8,
            background: bg,
            levels: sources,
        }],
        associated,
        icc,
    })
}
