//! Opening a CZI: the container, the metadata, the scenes and levels as OpenSlide builds them,
//! the associated images of the attachments.

use std::sync::Arc;

use smallvec::SmallVec;

use crate::{
    codecs::CodecSet,
    core::{
        cursor::wide,
        error::{ErrorKind, Result, bail},
        geom::{Extent, Grid, Point, Rect, Region, Size},
        io::{Access, Blob, BoxFut, ProfileId},
        pixel::SampleLayout,
        source::{
            AssociatedDesc, BlobId, Codec, Container, ImageDesc, Layout, LevelSource, Metadata,
            Missing, Placed, Plane, Vendor,
        },
    },
    formats::{
        Driver, Hit, OpenCtx, Probe, SlideParts, background, bounds, check_level_count, mpp,
        placed::Items, properties::Properties, restart::jpeg_image,
    },
};

use super::{
    container::{
        Attachment, Subblock, attachment_len, attachments, directory, file_header, is_czi,
        metadata_xml,
    },
    pixels,
    reader::{CziDecoder, CziIndex, CziRegions, Segment},
    xml,
};

/// Zeiss CZI: a file starting with the `ZISRAWFILE` segment.
pub(crate) struct Czi;

impl Driver for Czi {
    fn container(&self) -> Container {
        Container::Czi
    }

    fn name(&self) -> &'static str {
        "czi"
    }

    fn probe<'a>(&'a self, p: &'a Probe<'a>) -> BoxFut<'a, Result<Option<Hit>>> {
        Box::pin(async move {
            // one range per subblock, often megabytes: exact ranges, as the VSI tiles
            Ok((p.main().is_some() && is_czi(p.head())).then(|| Hit {
                profile: ProfileId::VSI,
                state: Box::new(()),
            }))
        })
    }

    fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, _: Hit) -> BoxFut<'a, Result<SlideParts>> {
        Box::pin(open(cx))
    }
}

/// A subblock of a level, at its position in the level's pixels.
struct Tile {
    x: i64,
    y: i64,
    /// Index in the subblock directory.
    sb: u32,
}

/// The codecs of a slide's subblocks: one per pixel type, compression and header length.
struct Codecs {
    set: Arc<CodecSet>,
    keys: Vec<(i32, i32, u64)>,
    list: SmallVec<[Codec; 1]>,
}

impl Codecs {
    /// The index of `sb`'s codec, added when new. `None` when lamelle does not read it.
    fn of(&mut self, sb: &Subblock) -> Option<u16> {
        let key = (sb.pixel_type, sb.compression, sb.header_len());
        if let Some(i) = self.keys.iter().position(|k| *k == key) {
            return u16::try_from(i).ok();
        }
        let inner = pixels::codec(sb)?;
        // a handful in a real file; 16 bits in a crafted one at most
        let i = u16::try_from(self.keys.len()).ok()?;
        self.keys.push(key);
        self.list.push(Codec::Custom(Arc::new(CziDecoder {
            header_len: key.2,
            inner,
            set: Arc::clone(&self.set),
        })));
        Some(i)
    }
}

async fn open(cx: &OpenCtx<'_>) -> Result<SlideParts> {
    let main = cx.main();
    let file = cx.blob(main)?;
    let f = file.as_ref();
    let hdr = file_header(f, 0).await?;
    let subblocks = directory(f, &hdr).await?;
    let meta = xml::parse(&metadata_xml(f, &hdr).await?, cx.limits())?;
    let mut props = meta.props;
    props.insert("openslide.vendor".into(), "zeiss".into());

    // coordinates from the top-left of every subblock (they may be negative)
    let Some(x0) = subblocks.iter().map(|s| i64::from(s.x)).min() else {
        bail!(Inconsistent, "CZI: no subblocks");
    };
    let y0 = subblocks.iter().map(|s| i64::from(s.y)).min().unwrap_or(0);

    let max_ds = scenes(&subblocks, meta.scenes, x0, y0, &mut props)?;
    let mut downsamples: Vec<u32> = subblocks
        .iter()
        .map(|s| s.downsample)
        .filter(|&d| d <= max_ds)
        // a level has a pixel at least
        .filter(|&d| meta.width.min(meta.height) >= u64::from(d))
        .collect();
    downsamples.sort_unstable();
    downsamples.dedup();
    // before the levels are built, each by a pass over every subblock
    check_level_count(downsamples.len())?;

    let atts = attachments(f, &hdr).await?;
    // the other segments a subblock's bytes stop at
    let others: Vec<u64> = [hdr.directory, hdr.metadata, hdr.attachments]
        .into_iter()
        .filter(|&p| p > 0)
        .map(|p| hdr.base.saturating_add(p))
        .chain(atts.iter().map(|a| a.pos))
        .collect();
    let starts = starts(f.len(), &subblocks, &others);

    let mut codecs = Codecs {
        set: Arc::new(CodecSet::new()),
        keys: Vec::new(),
        list: SmallVec::new(),
    };
    // at most 2^32 subblocks: the directory's count is a u32
    let mut segments: Vec<Option<Segment>> = vec![None; subblocks.len()];
    let mut levels = Vec::new();
    // the levels' items, then their spatial indices, charged to `tile_table_bytes` before each
    // is built, as the other placed drivers charge theirs
    let mut placed = Items::default();
    for ds in downsamples {
        let (width, height) = (meta.width / u64::from(ds), meta.height / u64::from(ds));
        let mut tiles = Vec::new();
        for (i, s) in subblocks
            .iter()
            .enumerate()
            .filter(|(_, s)| s.downsample == ds)
        {
            pixels::check(s, cx.limits())?;
            let sb = u32::try_from(i).unwrap_or(u32::MAX);
            let Some(codec) = codecs.of(s) else {
                bail!(Other, "CZI: subblock {i} of no codec");
            };
            segments[i] = Some(Segment {
                pos: s.pos,
                extent: extent(&starts, s),
                codec,
                size: Size { w: s.w, h: s.h },
            });
            tiles.push(Tile {
                x: to_level(i64::from(s.x) - x0, ds),
                y: to_level(i64::from(s.y) - y0, ds),
                sb,
            });
        }
        tiles.sort_by_key(|t| paint_order(&subblocks[t.sb as usize]));
        let tile_w = tiles
            .iter()
            .map(|t| subblocks[t.sb as usize].w)
            .max()
            .unwrap_or(1);
        let tile_h = tiles
            .iter()
            .map(|t| subblocks[t.sb as usize].h)
            .max()
            .unwrap_or(1);
        let regions = scene_boxes(&tiles, &subblocks, meta.scenes);
        placed.charge(cx.limits(), wide(tiles.len()))?;
        let items = items(&tiles, &subblocks, width, height);
        levels.push((
            width,
            height,
            ds,
            Size {
                w: tile_w,
                h: tile_h,
            },
            items,
            regions,
        ));
    }
    if levels.is_empty() {
        bail!(Inconsistent, "CZI: no levels");
    }
    let segments: Arc<[Option<Segment>]> = segments.into();
    // each level's spatial index charged before it is built: positions from the file may file
    // an item in up to 64 buckets
    let mut out_levels = Vec::with_capacity(levels.len());
    for (width, height, ds, tile_hint, items, regions) in levels {
        let (items, spatial) = placed.index(cx.limits(), items)?;
        out_levels.push(LevelSource {
            extent: Extent {
                w: width,
                h: height,
            },
            downsample: f64::from(ds),
            tile_hint,
            layout: Layout::Placed {
                items,
                spatial,
                index: Arc::new(CziIndex {
                    blob: main,
                    segments: Arc::clone(&segments),
                }),
            },
            codecs: codecs.list.clone(),
            missing: Missing::Background,
            access: Access::Tiles,
            regions: Some(Arc::new(CziRegions(regions))),
        });
    }

    let mut associated = Vec::new();
    let mut named = Vec::new();
    for a in &atts {
        let name = match a.name.as_str() {
            "Label" => "label",
            "SlidePreview" => "macro",
            "Thumbnail" => "thumbnail",
            _ => continue,
        };
        // the first attachment of a name only: a directory may list one thousands of times
        if named.contains(&name) {
            continue;
        }
        named.push(name);
        // an image lamelle cannot read is left out, the slide still opens
        if let Some(img) = associated_image(cx, f, a, name, &starts).await? {
            associated.push(img);
        }
    }
    associated.sort_by(|a, b| a.name.cmp(&b.name));

    let bg = background(&props);
    let meta = Metadata {
        container: Container::Czi,
        vendor: Some(Vendor::Zeiss),
        flavor: "zeiss",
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
            levels: out_levels,
        }],
        associated,
        icc: None,
    })
}

/// A level-0 offset to the level, rounded to the nearest pixel (pyramid subblocks start at any
/// level-0 pixel: OpenSlide paints them at fractions of a pixel, resampled).
fn to_level(v: i64, ds: u32) -> i64 {
    (2 * v + i64::from(ds)).div_euclid(2 * i64::from(ds))
}

/// The order lamelle paints a level's subblocks in, later on top: by mosaic index, the highest
/// on top, as ZEISS defines it and as its own pyramid levels were computed (on the uncompressed
/// sample, level 1 matches level 0 reduced with the highest index on top twice as closely as
/// with the lowest). OpenSlide sorts the same way but paints with the SATURATE operator, under
/// which the first pixel painted stays: where its camera tiles overlap, the lowest index shows.
/// Pyramid subblocks do not overlap; among equal indices, OpenSlide's order reversed.
fn paint_order(s: &Subblock) -> (i32, i32, i32) {
    (s.m, s.y, s.x)
}

/// The placed items of a level's tiles, in paint order: each subblock at its position, cut at
/// the level's edge as the stored tiles of other formats; one wholly past it is left out.
fn items(tiles: &[Tile], subblocks: &[Subblock], width: u64, height: u64) -> Vec<Placed> {
    let (lw, lh) = (
        i64::try_from(width).unwrap_or(i64::MAX),
        i64::try_from(height).unwrap_or(i64::MAX),
    );
    // a list of one item a tile, made once: with the tiles, and with its `Arc` copy later,
    // under the three items a tile the open charges (`ITEM_BYTES`)
    let mut out = Vec::with_capacity(tiles.len());
    out.extend(tiles.iter().filter_map(|t| {
        let sb = &subblocks[t.sb as usize];
        let tw = i64::from(sb.w).min(lw.saturating_sub(t.x));
        let th = i64::from(sb.h).min(lh.saturating_sub(t.y));
        // both within the subblock's `u32` size when positive
        let (Ok(tw), Ok(th)) = (u32::try_from(tw), u32::try_from(th)) else {
            return None;
        };
        (tw > 0 && th > 0).then(|| Placed {
            dst: Rect::new(t.x, t.y, tw, th),
            src: Point::default(),
            chunk: u64::from(t.sb),
        })
    }));
    out
}

/// Checks the scenes, adds `openslide.region[i].*` (each scene's level-0 subblocks), and returns
/// the largest downsample every scene has: coarser levels would miss scenes.
fn scenes(
    subblocks: &[Subblock],
    count: u64,
    x0: i64,
    y0: i64,
    props: &mut Properties,
) -> Result<u32> {
    let Some(n) = usize::try_from(count)
        .ok()
        .filter(|&n| n <= subblocks.len())
    else {
        bail!(
            Inconsistent,
            "CZI: {count} scenes in {} subblocks",
            subblocks.len()
        );
    };
    let mut max_ds = vec![0u32; n];
    let mut bounds = vec![(i64::MAX, i64::MAX, i64::MIN, i64::MIN); n];
    for s in subblocks {
        let Some(i) = usize::try_from(s.scene).ok().filter(|&i| i < n) else {
            bail!(
                Inconsistent,
                "CZI: subblock of scene {} in {n} scenes",
                s.scene
            );
        };
        max_ds[i] = max_ds[i].max(s.downsample);
        if s.downsample == 1 {
            let (x, y) = (i64::from(s.x) - x0, i64::from(s.y) - y0);
            let b = &mut bounds[i];
            *b = (
                b.0.min(x),
                b.1.min(y),
                b.2.max(x + i64::from(s.w)),
                b.3.max(y + i64::from(s.h)),
            );
        }
    }
    for (i, (&ds, &(x1, y1, x2, y2))) in max_ds.iter().zip(&bounds).enumerate() {
        if ds == 0 {
            bail!(Inconsistent, "CZI: no subblocks for scene {i}");
        }
        // a scene without level-0 subblocks has no bounds to give
        if x1 <= x2 {
            for (k, v) in [
                ("x", x1),
                ("y", y1),
                ("width", x2 - x1),
                ("height", y2 - y1),
            ] {
                props.insert(format!("openslide.region[{i}].{k}"), v.to_string());
            }
        }
    }
    Ok(max_ds.into_iter().min().unwrap_or(1))
}

/// Where segments start: every subblock's, the other segments the file lists, and its end.
fn starts(len: u64, subblocks: &[Subblock], others: &[u64]) -> Vec<u64> {
    let mut starts: Vec<u64> = subblocks
        .iter()
        .map(|s| s.pos)
        .chain(others.iter().copied())
        .collect();
    starts.push(len);
    starts.sort_unstable();
    starts.dedup();
    starts
}

/// The bytes of a subblock's segment a read fetches: up to the next segment the file lists, at
/// most what its header, metadata and largest data can take.
fn extent(starts: &[u64], s: &Subblock) -> u64 {
    let next = starts[starts
        .partition_point(|&p| p <= s.pos)
        .min(starts.len() - 1)];
    let cap = s.header_len() + (64 << 10) + pixels::max_data_len(s);
    next.saturating_sub(s.pos).min(cap)
}

/// The box of each scene's subblocks on a level.
fn scene_boxes(tiles: &[Tile], subblocks: &[Subblock], scenes: u64) -> Vec<Region> {
    // at most the subblocks' count (`scenes` checked it)
    let n = usize::try_from(scenes).unwrap_or(0);
    let mut boxes = vec![(i64::MAX, i64::MAX, i64::MIN, i64::MIN); n];
    for t in tiles {
        let s = &subblocks[t.sb as usize];
        let (w, h) = (i64::from(s.w), i64::from(s.h));
        let Some(b) = usize::try_from(s.scene).ok().and_then(|i| boxes.get_mut(i)) else {
            continue;
        };
        *b = (
            b.0.min(t.x),
            b.1.min(t.y),
            b.2.max(t.x + w),
            b.3.max(t.y + h),
        );
    }
    boxes
        .into_iter()
        .filter(|b| b.0 < b.2)
        .map(|(x1, y1, x2, y2)| Region {
            x: x1,
            y: y1,
            width: x2.abs_diff(x1),
            height: y2.abs_diff(y1),
        })
        .collect()
}

/// A JPEG attachment, or an embedded CZI of one subblock lamelle reads; `None` when it is
/// neither (left out).
async fn associated_image(
    cx: &OpenCtx<'_>,
    f: &dyn Blob,
    a: &Attachment,
    name: &str,
    starts: &[u64],
) -> Result<Option<AssociatedDesc>> {
    match a.file_type.as_str() {
        "JPG" => {
            let Some(len) = left_out(attachment_len(f, a).await)? else {
                return Ok(None);
            };
            let pos = a.data_pos();
            jpeg_image(cx, name, cx.main(), pos..pos + len)
                .await
                .map(Some)
        }
        "CZI" => {
            let Some(hdr) = left_out(file_header(f, a.data_pos()).await)? else {
                return Ok(None);
            };
            let Some(sbs) = left_out(directory(f, &hdr).await)? else {
                return Ok(None);
            };
            match sbs.as_slice() {
                [sb] if pixels::check(sb, cx.limits()).is_ok() => {
                    Ok(subblock_image(cx.main(), name, sb, starts))
                }
                _ => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

/// `r`, or `None` when it failed on what the file holds (an attachment lamelle does not read is
/// left out); a failed fetch or a limit fails the open.
fn left_out<T>(r: Result<T>) -> Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e) if matches!(e.kind(), ErrorKind::BadInput | ErrorKind::Unsupported) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The associated image of one subblock, read whole.
fn subblock_image(
    blob: BlobId,
    name: &str,
    sb: &Subblock,
    starts: &[u64],
) -> Option<AssociatedDesc> {
    let mut codecs = Codecs {
        set: Arc::new(CodecSet::new()),
        keys: Vec::new(),
        list: SmallVec::new(),
    };
    let codec = codecs.of(sb)?;
    let size = Size { w: sb.w, h: sb.h };
    let extent = Extent {
        w: u64::from(sb.w),
        h: u64::from(sb.h),
    };
    let segments: Arc<[Option<Segment>]> = Arc::new([Some(Segment {
        pos: sb.pos,
        extent: self::extent(starts, sb),
        codec,
        size,
    })]);
    Some(AssociatedDesc {
        name: name.to_string(),
        source: LevelSource {
            extent,
            downsample: 1.0,
            tile_hint: size,
            layout: Layout::Grid {
                grid: Grid {
                    extent,
                    tile: size,
                    origin: Point::default(),
                    clipped_edge: true,
                },
                index: Arc::new(CziIndex { blob, segments }),
            },
            codecs: codecs.list,
            missing: Missing::Background,
            access: Access::Tiles,
            regions: None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn level_positions_round_to_nearest() {
        assert_eq!(to_level(0, 2), 0);
        assert_eq!(to_level(1, 2), 1);
        assert_eq!(to_level(5, 4), 1);
        assert_eq!(to_level(6, 4), 2);
        assert_eq!(to_level(7, 16), 0);
        assert_eq!(to_level(8, 16), 1);
        assert_eq!(to_level(10, 1), 10);
    }
}
