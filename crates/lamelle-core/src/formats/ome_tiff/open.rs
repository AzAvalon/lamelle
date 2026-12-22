//! Opening an OME-TIFF: the main image chosen from the OME-XML, its SubIFDs as levels, images
//! named label, macro or thumbnail as associated images.

use std::sync::Arc;

use crate::core::{
    cursor::saturating_usize,
    error::{CorruptKind, Error, Feature, Result, corrupt, unsupported},
    io::{BoxFut, ProfileId},
    pixel::SampleLayout,
    source::{AssociatedDesc, Container, IccSource, ImageDesc, Metadata, Plane},
};

use crate::formats::{
    Driver, Hit, OpenCtx, Probe, SlideParts, background, bounds, check_level_count,
    main_file_fails_the_open, mean_downsample, mpp,
    properties::Properties,
    tiff::{BytesAt, Tiff, TiffImage, tag},
};

use super::xml::{Ome, OmeImage, add_openslide_properties, parse};

/// OME-TIFF: the first directory's description is OME-XML.
pub(crate) struct OmeTiff;

/// What the probe found: the directories, the description and its OME-XML.
struct Found {
    tiff: Arc<Tiff>,
    desc: Arc<str>,
    ome: Ome,
}

impl Driver for OmeTiff {
    fn container(&self) -> Container {
        Container::Tiff
    }

    fn name(&self) -> &'static str {
        "ome-tiff"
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
                .unwrap_or_else(|| Arc::from(""));
            // a description that is not OME-XML (or does not parse) is a generic TIFF
            let samples = |ifd: u64| {
                usize::try_from(ifd)
                    .ok()
                    .and_then(|i| tiff.ifds.get(i))
                    .and_then(|d| tiff.u64(d, tag::SAMPLES_PER_PIXEL))
                    .unwrap_or(1)
            };
            let Some(ome) = parse(&desc, samples) else {
                return Ok(None);
            };
            Ok(Some(Hit {
                profile: ProfileId::GENERIC_TIFF,
                state: Box::new(Found { tiff, desc, ome }),
            }))
        })
    }

    fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, hit: Hit) -> BoxFut<'a, Result<SlideParts>> {
        Box::pin(async move {
            let found = hit
                .state
                .downcast::<Found>()
                .map_err(|_| corrupt(CorruptKind::Other, "OME-TIFF: a hit of another driver"))?;
            open(cx, *found).await
        })
    }
}

/// The associated image an OME image name stands for (`label`, `macro`, `thumbnail`; Bio-Formats
/// names the series of converted slides `label image`, `macro image`...).
fn associated_name(name: &str) -> Option<&'static str> {
    let n = name.trim().to_ascii_lowercase();
    let n = n.strip_suffix(" image").unwrap_or(&n);
    match n {
        "label" => Some("label"),
        "macro" | "overview" => Some("macro"),
        "thumbnail" => Some("thumbnail"),
        _ => None,
    }
}

/// Why an image is not one plane of 8-bit RGB in this file, `None` when it is.
fn not_rgb8(tiff: &Tiff, main_ifds: usize, image: &OmeImage) -> Option<String> {
    if image.external {
        return Some("planes in another file".into());
    }
    if !image.pixel_type.eq_ignore_ascii_case("uint8") {
        return Some(format!("pixel type {}", image.pixel_type));
    }
    if image.size_z != 1 || image.size_t != 1 {
        return Some(format!("Z {} x T {} planes", image.size_z, image.size_t));
    }
    if image.size_c != 3 || image.samples_per_pixel != 3 {
        return Some(format!(
            "{} channels of {} samples",
            image.size_c, image.samples_per_pixel
        ));
    }
    let Some(ifd) = usize::try_from(image.ifd)
        .ok()
        .filter(|&i| i < main_ifds)
        .map(|i| &tiff.ifds[i])
    else {
        return Some(format!("directory {} of {main_ifds}", image.ifd));
    };
    let spp = tiff.u64(ifd, tag::SAMPLES_PER_PIXEL).unwrap_or(1);
    let size = (
        tiff.u64(ifd, tag::IMAGE_WIDTH).unwrap_or(0),
        tiff.u64(ifd, tag::IMAGE_LENGTH).unwrap_or(0),
    );
    if spp != 3 || size != (image.size_x, image.size_y) {
        return Some(format!(
            "directory {} holds {}x{} pixels of {spp} samples",
            image.ifd, size.0, size.1
        ));
    }
    None
}

/// Something of the file that is not read: an OME-TIFF image that is not 8-bit RGB.
#[cold]
fn not_read(what: String) -> Error {
    unsupported(
        Container::Tiff,
        Feature::Samples(format!("OME-TIFF image: {what}").into()),
    )
}

async fn open(cx: &OpenCtx<'_>, found: Found) -> Result<SlideParts> {
    let Found { tiff, desc, ome } = found;
    let main_blob = cx.blob(cx.main())?;
    let blob = main_blob.as_ref();
    let main_ifds = tiff.ifds.len();
    // the main image: the largest RGB one not named as an associated image
    let mut chosen: Option<&OmeImage> = None;
    let mut refused = None;
    for img in ome
        .images
        .iter()
        .filter(|i| associated_name(&i.name).is_none())
    {
        match not_rgb8(&tiff, main_ifds, img) {
            None => {
                let area = |i: &OmeImage| i.size_x.saturating_mul(i.size_y);
                if chosen.is_none_or(|m| area(img) > area(m)) {
                    chosen = Some(img);
                }
            }
            Some(why) => {
                refused.get_or_insert(why);
            }
        }
    }
    let Some(chosen) = chosen else {
        return Err(not_read(refused.unwrap_or_else(|| "no image".into())));
    };
    // a directory of the file: `not_rgb8` checked it
    let ifd0 = saturating_usize(chosen.ifd);
    let dir = tiff.ifds.get(ifd0).ok_or_else(|| {
        corrupt(
            CorruptKind::Other,
            format!("OME-TIFF: directory {}", chosen.ifd),
        )
    })?;
    let orientation = tiff.u64(dir, tag::ORIENTATION).unwrap_or(1);
    if orientation != 1 {
        return Err(unsupported(
            Container::Tiff,
            Feature::Layout(format!("OME-TIFF: orientation {orientation}").into()),
        ));
    }

    // levels: the full resolution directory, then its SubIFDs, each smaller than the one before;
    // the directories the probes share are not changed: the SubIFDs are added to a copy
    let mut tiff = Tiff::clone(&tiff);
    let subs = tiff.load_sub_ifds(blob, ifd0).await?;
    let mut levels = vec![TiffImage::with_planes(&tiff, blob, ifd0).await?];
    for i in subs {
        // turned or mirrored against the full resolution: no level of it
        if tiff.u64(&tiff.ifds[i], tag::ORIENTATION).unwrap_or(1) != 1 {
            continue;
        }
        // a damaged SubIFD or associated image is left out; a failure of the storage, a limit
        // or a cancel fails the open
        let img = match TiffImage::with_planes(&tiff, blob, i).await {
            Ok(img) => img,
            Err(e) if main_file_fails_the_open(&e) => return Err(e),
            Err(_) => continue,
        };
        let last = &levels[levels.len() - 1];
        if img.width < last.width && img.height < last.height {
            levels.push(img);
            check_level_count(levels.len())?;
        }
    }

    let mut associated: Vec<(String, TiffImage)> = Vec::new();
    for img in &ome.images {
        let Some(name) = associated_name(&img.name) else {
            continue;
        };
        if associated.iter().any(|(n, _)| n == name) || not_rgb8(&tiff, main_ifds, img).is_some() {
            continue;
        }
        // a directory of the file: `not_rgb8` checked it
        let i = saturating_usize(img.ifd);
        // its pixels would show turned or mirrored
        if tiff.u64(&tiff.ifds[i], tag::ORIENTATION).unwrap_or(1) != 1 {
            continue;
        }
        match TiffImage::with_planes(&tiff, blob, i).await {
            Ok(t) => associated.push((name.to_string(), t)),
            Err(e) if main_file_fails_the_open(&e) => return Err(e),
            Err(_) => {}
        }
    }

    let mut props = Properties::new();
    props.insert("openslide.vendor".into(), "ome-tiff".into());
    props.insert("openslide.comment".into(), desc.to_string());
    add_openslide_properties(&ome, chosen, &mut props);
    ome.add_properties(&mut props);

    let main = cx.main();
    let icc = tiff
        .bytes_at(&tiff.ifds[levels[0].ifd], tag::ICC_PROFILE)
        .map(|at| match at {
            BytesAt::Inline(b) => IccSource::Bytes(b.into()),
            BytesAt::File(range) => IccSource::Range { blob: main, range },
        });
    let base = (levels[0].width, levels[0].height);
    let tile_bytes = cx.limits().tile_bytes.as_bytes();
    let mut sources = Vec::with_capacity(levels.len());
    for (i, img) in levels.iter().enumerate() {
        let level = u16::try_from(i).map_err(|_| {
            unsupported(
                Container::Tiff,
                Feature::Layout(format!("{} levels", levels.len()).into()),
            )
        })?;
        let mut l = img.level(
            main,
            0,
            level,
            mean_downsample(base, (img.width, img.height)),
        );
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
        .collect();
    let bg = background(&props);
    let meta = Metadata {
        container: Container::Tiff,
        vendor: None,
        flavor: "ome-tiff",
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
#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats::tiff::testutil::{self, V};
    use rstest::rstest;

    #[rstest]
    #[case("macro", Some("macro"))]
    #[case("Label image", Some("label"))]
    #[case(" thumbnail ", Some("thumbnail"))]
    #[case("overview", Some("macro"))]
    #[case("OVERVIEW IMAGE", Some("macro"))]
    #[case("label  image", None)]
    #[case("image", None)]
    #[case(" image", None)]
    #[case("labels", None)]
    #[case("", None)]
    #[case("CMU-1", None)]
    fn associated_names(#[case] name: &str, #[case] want: Option<&str>) {
        assert_eq!(associated_name(name), want);
    }

    /// Why an image is not the main one: `pixels` attributes, the TiffData directory, the
    /// directory of the file (4 x 4 pixels of 3 samples).
    #[rstest]
    #[case::rgb8("Type=\"uint8\" SizeX=\"4\" SizeY=\"4\" SizeC=\"3\"", 3, 0, None)]
    #[case::uppercase_type("Type=\"UINT8\" SizeX=\"4\" SizeY=\"4\" SizeC=\"3\"", 3, 0, None)]
    #[case::uint16(
        "Type=\"uint16\" SizeX=\"4\" SizeY=\"4\" SizeC=\"3\"",
        3,
        0,
        Some("pixel type uint16")
    )]
    #[case::no_type("SizeX=\"4\" SizeY=\"4\" SizeC=\"3\"", 3, 0, Some("pixel type "))]
    #[case::z_stack(
        "Type=\"uint8\" SizeX=\"4\" SizeY=\"4\" SizeC=\"3\" SizeZ=\"2\"",
        3,
        0,
        Some("Z 2 x T 1 planes")
    )]
    #[case::one_channel(
        "Type=\"uint8\" SizeX=\"4\" SizeY=\"4\" SizeC=\"1\"",
        3,
        0,
        Some("1 channels of 3 samples")
    )]
    #[case::grey_channels(
        "Type=\"uint8\" SizeX=\"4\" SizeY=\"4\" SizeC=\"3\"",
        1,
        0,
        Some("3 channels of 1 samples")
    )]
    #[case::directory_past(
        "Type=\"uint8\" SizeX=\"4\" SizeY=\"4\" SizeC=\"3\"",
        3,
        1,
        Some("directory 1 of 1")
    )]
    #[case::directory_huge(
        "Type=\"uint8\" SizeX=\"4\" SizeY=\"4\" SizeC=\"3\"",
        3,
        u64::MAX,
        Some("directory 18446744073709551615 of 1")
    )]
    #[case::other_size(
        "Type=\"uint8\" SizeX=\"5\" SizeY=\"4\" SizeC=\"3\"",
        3,
        0,
        Some("directory 0 holds 4x4 pixels of 3 samples")
    )]
    fn not_rgb8_reasons(
        #[case] pixels: &str,
        #[case] spp: u32,
        #[case] ifd: u64,
        #[case] why: Option<&str>,
    ) {
        let xml = format!(
            "<OME><Image><Pixels {pixels}><Channel SamplesPerPixel=\"{spp}\"/>\
             <TiffData IFD=\"{ifd}\"/></Pixels></Image></OME>"
        );
        let ome = parse(&xml, |_| 1).unwrap();
        let (_, tiff) = testutil::open(
            &[vec![
                (tag::IMAGE_WIDTH, V::Long(vec![4])),
                (tag::IMAGE_LENGTH, V::Long(vec![4])),
                (tag::SAMPLES_PER_PIXEL, V::Short(vec![3])),
            ]],
            &[],
        );
        assert_eq!(not_rgb8(&tiff, 1, &ome.images[0]).as_deref(), why);
    }

    #[test]
    fn not_rgb8_of_other_directories() {
        let xml = "<OME UUID=\"a\"><Image><Pixels Type=\"uint8\" SizeX=\"4\" SizeY=\"4\" \
                   SizeC=\"3\"><Channel SamplesPerPixel=\"3\"/><TiffData IFD=\"0\">\
                   <UUID>b</UUID></TiffData></Pixels></Image></OME>";
        let ome = parse(xml, |_| 1).unwrap();
        let (_, tiff) = testutil::open(
            &[vec![
                (tag::IMAGE_WIDTH, V::Long(vec![4])),
                (tag::IMAGE_LENGTH, V::Long(vec![4])),
            ]],
            &[],
        );
        assert_eq!(
            not_rgb8(&tiff, 1, &ome.images[0]).as_deref(),
            Some("planes in another file")
        );
        let ome = parse(&xml.replace("<UUID>b</UUID>", ""), |_| 1).unwrap();
        // the directory has one sample a pixel (no SamplesPerPixel tag)
        assert_eq!(
            not_rgb8(&tiff, 1, &ome.images[0]).as_deref(),
            Some("directory 0 holds 4x4 pixels of 1 samples")
        );
        // directories past the main ones (SubIFDs loaded later) are not images of the XML
        assert_eq!(
            not_rgb8(&tiff, 0, &ome.images[0]).as_deref(),
            Some("directory 0 of 0")
        );
    }
}
