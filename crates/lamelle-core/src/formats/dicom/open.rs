//! Opening a DICOM series: the files of the directory parsed a few dozen at once, grouped into
//! levels (concatenations joined) and associated images, and the properties of the largest
//! level. The slide holds the files it reads, not the others of the directory.

use std::{collections::BTreeMap, panic::AssertUnwindSafe, sync::Arc};

use futures_util::{FutureExt, StreamExt, future::join, stream};
use smallvec::SmallVec;

use crate::{
    core::{
        cursor::wide,
        error::{CorruptKind, Error, Result, bail, corrupt},
        geom::{Extent, Grid, Point, Size},
        io::{Access, BoxFut, ProfileId, path::parent},
        log,
        pixel::SampleLayout,
        source::{
            AssociatedDesc, ChunkIndex, Codec, Container, ImageDesc, Layout, LevelSource, Metadata,
            Missing, Plane,
        },
    },
    formats::{
        Driver, Hit, Loose, OpenCtx, Probe, SlideParts, background, bounds, fails_the_open,
        mean_downsample, mpp, properties::Properties,
    },
};

use super::{
    file::{DcmFile, PixelData, parse_file},
    part10::{get_seq, get_str, tags},
    reader::{DcmLevel, DicomIndex, DicomRegions, icc},
};

/// A DICOM series given as its directory: detected first, before any file format.
pub(crate) struct DicomSeries;

/// A DICOM file (Part 10 magic): the series of its directory, after VSI and before VMS.
pub(crate) struct Dicom;

/// A file of a series opened by its own path: its Part 10 preamble ends in `DICM`.
fn is_dicom(head: &[u8]) -> bool {
    head.len() >= 132 && &head[128..132] == b"DICM"
}

fn hit(path: &str, file: bool) -> Hit {
    Hit {
        profile: ProfileId::DICOM,
        state: Box::new((path.to_string(), file)),
    }
}

fn open_hit<'a>(cx: &'a OpenCtx<'a>, hit: Hit) -> BoxFut<'a, Result<SlideParts>> {
    Box::pin(async move {
        let (path, file) = *hit
            .state
            .downcast::<(String, bool)>()
            .map_err(|_| corrupt(CorruptKind::Other, "DICOM: a hit of another driver"))?;
        open(cx, &path, file).await
    })
}

impl Driver for DicomSeries {
    fn container(&self) -> Container {
        Container::Dicom
    }

    fn name(&self) -> &'static str {
        "dicom"
    }

    fn probe<'a>(&'a self, p: &'a Probe<'a>) -> BoxFut<'a, Result<Option<Hit>>> {
        Box::pin(async move { Ok(p.is_dir().then(|| hit(p.path(), false))) })
    }

    fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, hit: Hit) -> BoxFut<'a, Result<SlideParts>> {
        open_hit(cx, hit)
    }
}

impl Driver for Dicom {
    fn container(&self) -> Container {
        Container::Dicom
    }

    fn name(&self) -> &'static str {
        "dicom"
    }

    fn probe<'a>(&'a self, p: &'a Probe<'a>) -> BoxFut<'a, Result<Option<Hit>>> {
        Box::pin(async move {
            Ok((p.main().is_some() && is_dicom(p.head())).then(|| hit(p.path(), true)))
        })
    }

    fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, hit: Hit) -> BoxFut<'a, Result<SlideParts>> {
        open_hit(cx, hit)
    }
}

/// A file of the series, and the file itself while the slide does not hold it (`None`: the
/// slide's main file, held from the start).
type Found = (DcmFile, Option<Loose>);

/// The files of a series that may be the slide's, chosen as they come in the order listed, so
/// that the open holds no other: a level's parts by size (one whole instance, or the parts of
/// one concatenation), the first associated image of each name.
#[derive(Default)]
struct Chosen {
    by_size: BTreeMap<(u64, u64), Vec<Found>>,
    associated: Vec<(String, Found)>,
}

/// The order of a level's parts: by place in the concatenation, then frame offset.
fn part_order(p: &DcmFile) -> (u64, u64) {
    (p.concat.as_ref().map_or(1, |c| c.1), p.frame_offset)
}

impl Chosen {
    /// Adds a file of the series; one that is not the slide's is dropped, so closed, at once: a
    /// repeated instance, a second label, another flavour, a file of a size whose level is
    /// chosen. A level is the first whole instance of its size, else the parts of the first
    /// concatenation (the file the caller opened is added first); parts of two concatenations
    /// are of two images.
    fn add(&mut self, (f, file): Found) {
        let name = match f.flavor.as_str() {
            "VOLUME" => {
                let level = self.by_size.entry((f.width, f.height)).or_default();
                if level.iter().any(|(p, _)| p.sop == f.sop) {
                    return;
                }
                if let Some((chosen, _)) = level.first() {
                    match (&chosen.concat, &f.concat) {
                        (Some((chosen, _)), Some((uid, _))) if chosen == uid => {}
                        // a whole instance rather than parts
                        (Some(_), None) => level.clear(),
                        _ => {
                            log::debug!(
                                "DICOM: file {} skipped, not of the {}x{} level chosen",
                                f.path,
                                f.width,
                                f.height
                            );
                            return;
                        }
                    }
                }
                level.push((f, file));
                return;
            }
            "LABEL" => "label",
            "OVERVIEW" => "macro",
            "THUMBNAIL" => "thumbnail",
            _ => return,
        };
        if !self.associated.iter().any(|(n, _)| n == name) {
            self.associated.push((name.to_string(), (f, file)));
        }
    }
}

/// Files of the directory opened and parsed at once: on a store each costs round trips, and a
/// directory may hold thousands of files, each a descriptor while it is open.
const SIBLINGS_AT_ONCE: usize = 32;

/// Opens and parses the file at `rel`, not held: the file and its parse when it is a WSI file
/// of DICOM, else `None`, and the file is closed. A file that is gone, refused, of another
/// format or damaged, or whose parse panics, is skipped (`None`); the storage failing on it,
/// or a limit, fails the open ([`fails_the_open`]).
async fn sibling(cx: &OpenCtx<'_>, rel: &str) -> Result<Option<(DcmFile, Loose)>> {
    let skip = |e: Error| {
        if fails_the_open(&e) {
            Err(e)
        } else {
            log::debug!("DICOM: file {rel} skipped: {e}");
            Ok(None)
        }
    };
    let (file, head) = match cx.sniff(rel, 132).await {
        Ok(f) => f,
        Err(e) => return skip(e),
    };
    if !is_dicom(&head) {
        return Ok(None);
    }
    match AssertUnwindSafe(parse_file(cx, file.view(), Some(head), rel))
        .catch_unwind()
        .await
    {
        Ok(Ok(f)) => Ok(f.map(|f| (f, file))),
        Ok(Err(e)) => skip(e),
        Err(_) => {
            log::debug!("DICOM: file {rel} skipped, its parse panicked");
            Ok(None)
        }
    }
}

/// Opens the series of the file at `path` (`file`, blob 0 of the open), or the series in the
/// directory `path`.
async fn open(cx: &OpenCtx<'_>, path: &str, file: bool) -> Result<SlideParts> {
    // the directory listed, relative to the slide's directory, and its files' prefix there: a
    // file's own directory, or the series directory (named by its last component)
    let path = path.trim_end_matches('/');
    let (dir, prefix) = if file {
        (String::new(), String::new())
    } else {
        let name = path.rsplit('/').next().unwrap_or(path);
        if name.is_empty() {
            (String::new(), String::new())
        } else {
            (name.to_string(), format!("{name}/"))
        }
    };
    let listed_dir = if file {
        parent(path).to_string()
    } else {
        path.to_string()
    };
    // the first file is parsed while the directory is listed: two round trips at once on
    // object stores
    let first = async {
        if !file {
            return Ok(None);
        }
        let mut f = parse_file(cx, cx.blob(cx.main())?, None, path).await?;
        if let Some(f) = &mut f {
            f.blob = cx.main();
        }
        f.map(Some).ok_or_else(|| Error::unknown_format(path))
    };
    let (listed, first) = join(cx.list(&dir), first).await;
    // the files of the series as they come (the first is the slide's main file, held); each
    // file that cannot be one of the slide's is closed at once
    let mut found = Chosen::default();
    let mut series = None;
    if let Some(f) = first? {
        series = Some(f.series.clone());
        found.add((f, None));
    }
    let rels: Vec<String> = listed?
        .into_iter()
        .filter(|e| !e.is_dir && (!file || e.path != path))
        .map(|e| {
            let name = e.path.strip_prefix(listed_dir.as_str()).unwrap_or(&e.path);
            format!("{prefix}{}", name.trim_start_matches('/'))
        })
        .collect();
    // siblings opened and parsed a few at once, in the order listed; the files of other series
    // and other files are closed as they are found
    let mut parsed = stream::iter(
        rels.iter()
            .cloned()
            .map(|rel| async move { sibling(cx, &rel).await }),
    )
    .buffered(SIBLINGS_AT_ONCE);
    while let Some(got) = parsed.next().await {
        let Some((f, file)) = got? else {
            continue;
        };
        if series.is_none() {
            series = Some(f.series.clone());
        }
        if Some(&f.series) == series.as_ref() {
            found.add((f, Some(file)));
        }
    }
    drop(parsed);
    let Chosen {
        by_size,
        associated,
    } = found;
    // the slide holds the files it reads
    let held = |(mut f, file): Found| {
        if let Some(file) = file {
            f.blob = cx.keep(file);
        }
        f
    };
    if by_size.is_empty() {
        bail!(Other, "{}: no DICOM pyramid level", path);
    }
    let mut levels: Vec<DcmLevel> = Vec::new();
    for ((w, h), mut parts) in by_size {
        parts.sort_by_key(|(p, _)| part_order(p));
        let grid = Grid {
            extent: Extent { w, h },
            tile: Size {
                w: parts[0].0.tile_w,
                h: parts[0].0.tile_h,
            },
            origin: Point::default(),
            clipped_edge: false,
        };
        if parts[0].0.concat.is_some() {
            // every part must be there: the tiles of one that is not would read as background
            let incomplete = |what: String| {
                corrupt(
                    CorruptKind::Inconsistent,
                    format!("DICOM: the {w}x{h} level is an incomplete concatenation: {what}"),
                )
            };
            let mut numbers: Vec<u64> = parts.iter().map(|(p, _)| part_order(p).0).collect();
            numbers.dedup();
            if let Some((missing, _)) = (1..).zip(numbers).find(|(want, got)| got > want) {
                return Err(incomplete(format!("part {missing} is missing")));
            }
            if let Some(total) = parts.iter().filter_map(|(p, _)| p.concat_total).max()
                && wide(parts.len()) < total
            {
                return Err(incomplete(format!("{} of its {total} parts", parts.len())));
            }
            // a full tiling holds every frame; a sparse one may lack tiles
            if parts.iter().all(|(p, _)| !p.sparse) {
                let frames = grid.cols().saturating_mul(grid.rows());
                let mut ranges: Vec<(u64, u64)> = parts
                    .iter()
                    .map(|(p, _)| (p.frame_offset, p.frames))
                    .collect();
                ranges.sort_unstable();
                let mut held = 0;
                for (offset, n) in ranges {
                    if offset > held {
                        break;
                    }
                    held = held.max(offset.saturating_add(n));
                }
                if held < frames {
                    return Err(incomplete(format!(
                        "no part holds frame {held} of {frames}"
                    )));
                }
            }
        }
        levels.push(DcmLevel {
            grid,
            parts: parts.into_iter().map(|p| Arc::new(held(p))).collect(),
        });
    }
    levels.sort_by(|a, b| {
        b.grid
            .extent
            .w
            .cmp(&a.grid.extent.w)
            .then(b.grid.extent.h.cmp(&a.grid.extent.h))
    });

    let mut props = Properties::new();
    props.insert("openslide.vendor".into(), "dicom".into());
    let e0 = &levels[0].parts[0].elems;
    if let Some(ps) = get_seq(e0, tags::SHARED_GROUPS)
        .and_then(|s| s.first())
        .and_then(|i| get_seq(i, tags::PIXEL_MEASURES))
        .and_then(|s| s.first())
        .and_then(|i| get_str(i, tags::PIXEL_SPACING))
    {
        let v: Vec<f64> = ps
            .split('\\')
            .filter_map(|x| x.trim().replace(',', ".").parse().ok())
            .collect();
        if v.len() == 2 && v.iter().all(|s| s.is_finite() && *s > 0.0) {
            props.insert("openslide.mpp-x".into(), format!("{}", v[1] * 1000.0));
            props.insert("openslide.mpp-y".into(), format!("{}", v[0] * 1000.0));
        }
    }
    if let Some(p) = get_seq(e0, tags::OPTICAL_PATH)
        .and_then(|s| s.first())
        .and_then(|i| get_str(i, tags::OBJECTIVE_POWER))
    {
        props.insert("openslide.objective-power".into(), p);
    }
    for (tag, k) in [
        (tags::BARCODE, "openslide.barcode"),
        (tags::MANUFACTURER, "dicom.Manufacturer"),
        (tags::MODEL, "dicom.ManufacturerModelName"),
        (tags::DEVICE_SERIAL, "dicom.DeviceSerialNumber"),
        (tags::SERIES_UID, "dicom.SeriesInstanceUID"),
    ] {
        if let Some(v) = get_str(e0, tag) {
            props.insert(k.into(), v);
        }
    }
    let limits = cx.limits();
    let base = (levels[0].grid.extent.w, levels[0].grid.extent.h);
    let icc = icc(&levels[0].parts[0]);
    let mut sources = Vec::with_capacity(levels.len());
    for (i, l) in levels.into_iter().enumerate() {
        let level = u16::try_from(i)
            .map_err(|_| corrupt(CorruptKind::OutOfRange, "DICOM: more than 65536 levels"))?;
        let ext = l.grid.extent;
        sources.push(source(
            l.grid,
            l.parts,
            0,
            level,
            limits.tile_bytes.as_bytes(),
            None,
            mean_downsample(base, (ext.w, ext.h)),
            true,
        )?);
    }
    let mut assoc = Vec::with_capacity(associated.len());
    for (k, (name, f)) in associated.into_iter().enumerate() {
        let f = held(f);
        let grid = Grid {
            extent: Extent {
                w: f.width,
                h: f.height,
            },
            tile: Size {
                w: f.tile_w,
                h: f.tile_h,
            },
            origin: Point::default(),
            clipped_edge: false,
        };
        // read whole: at most 2^28 pixels
        let refused = f
            .width
            .checked_mul(f.height)
            .is_none_or(|n| n > 1 << 28)
            .then(|| format!("DICOM {name}: {}x{} pixels", f.width, f.height));
        // tables of their own: image `u16::MAX` is no image of the slide's
        let level = u16::try_from(k).unwrap_or(u16::MAX);
        let src = source(
            grid,
            vec![Arc::new(f)],
            u16::MAX,
            level,
            limits.image_bytes.as_bytes(),
            refused,
            1.0,
            false,
        )?;
        assoc.push(AssociatedDesc { name, source: src });
    }
    let bg = background(&props);
    let meta = Metadata {
        container: Container::Dicom,
        vendor: None,
        flavor: "dicom",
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
        associated: assoc,
        icc,
    })
}

/// The level (or associated image) of `parts` on `grid`: a codec for each distinct encoding of
/// its parts, the frames found by a [`DicomIndex`], and its data regions when `regions`.
#[allow(clippy::too_many_arguments)]
fn source(
    grid: Grid,
    parts: Vec<Arc<DcmFile>>,
    image: u16,
    level: u16,
    max: u64,
    refused: Option<String>,
    downsample: f64,
    regions: bool,
) -> Result<LevelSource> {
    // one codec a distinct encoding of the level's files
    let key = |p: &DcmFile| {
        (
            p.codec,
            p.samples,
            matches!(p.pixel, PixelData::Encapsulated { .. }),
        )
    };
    let mut keys = Vec::new();
    let mut codecs: SmallVec<[Codec; 1]> = SmallVec::new();
    let mut of_part = Vec::with_capacity(parts.len());
    for p in &parts {
        let k = key(p);
        let at = match keys.iter().position(|x| *x == k) {
            Some(at) => at,
            None => {
                keys.push(k);
                codecs.push(p.decoder());
                keys.len() - 1
            }
        };
        of_part.push(
            u16::try_from(at).map_err(|_| {
                corrupt(CorruptKind::OutOfRange, "DICOM: more than 65536 encodings")
            })?,
        );
    }
    let index = Arc::new(DicomIndex {
        parts,
        codecs: of_part,
        image,
        level,
        max,
        refused,
    });
    Ok(LevelSource {
        extent: grid.extent,
        downsample,
        tile_hint: grid.tile,
        layout: Layout::Grid {
            grid,
            index: Arc::clone(&index) as Arc<dyn ChunkIndex>,
        },
        codecs,
        missing: Missing::Background,
        access: Access::Tiles,
        regions: regions.then(|| Arc::new(DicomRegions { index, grid }) as _),
    })
}
