//! Opening a KFB file: the head, the tile index fetched in one batch with the image records,
//! the levels of the index, and the label, macro and thumbnail. The rules follow
//! petunia-kfbio, tested on real slides; `specs/kfb.md` says where lamelle differs.

use std::{mem::size_of, ops::Range, sync::Arc};

use smallvec::smallvec;

use crate::{
    core::{
        cursor::wide,
        error::{Limit, Result, bail},
        geom::{Extent, Grid, Point, Rect, Region, Size},
        io::{Access, BoxFut, ProfileId},
        limits::Limits,
        pixel::SampleLayout,
        source::{
            BlobId, ChunkIndex, Codec, Container, DataRegions, FrameRule, ImageDesc, JpegColor,
            Layout, LevelSource, Metadata, Missing, Placed, Plane, Vendor,
        },
    },
    formats::{
        Driver, Hit, OpenCtx, Probe, SlideParts, background, mean_downsample, mpp,
        placed::{Items, Regions},
        properties::Properties,
        restart::jpeg_image,
    },
};

use super::{
    header::{
        ENTRY_BYTES, Entry, Header, Offsets, PICTURE_HEAD_BYTES, Part, SERIAL_TAG, entry, is_kfb,
        picture,
    },
    reader::{KfbIndex, KfbRegions, Tile},
};

/// The most magnifications (levels) a file may have. Halving a side of at most 2^32 pixels
/// reaches one pixel in 32 steps; 40 leaves room for repeated sizes. More is a crafted file.
const MAX_LEVELS: usize = 40;

/// KFBio: a file starting with the head's tag and a KFB magic.
pub(crate) struct Kfb;

impl Driver for Kfb {
    fn container(&self) -> Container {
        Container::Kfb
    }

    fn name(&self) -> &'static str {
        "kfb"
    }

    fn probe<'a>(&'a self, p: &'a Probe<'a>) -> BoxFut<'a, Result<Option<Hit>>> {
        Box::pin(async move {
            if p.main().is_none() || !is_kfb(p.head()) {
                return Ok(None);
            }
            let header = Header::parse(p.head())?;
            // small JPEG tiles stored one after another, as DICOM frames
            Ok(Some(Hit {
                profile: ProfileId::DICOM,
                state: Box::new(header),
            }))
        })
    }

    fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, hit: Hit) -> BoxFut<'a, Result<SlideParts>> {
        Box::pin(async move {
            let Ok(header) = hit.state.downcast::<Header>() else {
                bail!(Other, "KFB: a hit of another driver");
            };
            open(cx, *header).await
        })
    }
}

async fn open(cx: &OpenCtx<'_>, h: Header) -> Result<SlideParts> {
    let main = cx.main();
    let file_len = cx.blob(main)?.len();
    let limits = cx.limits();

    // the index is fetched whole, then kept as two tables of its tiles: charged first
    let count = u64::from(h.entries);
    let index_len = count * wide(ENTRY_BYTES);
    let kept = wide(size_of::<Entry>() + size_of::<Tile>());
    limits.within(
        Limit::TileTableBytes,
        index_len.saturating_add(count * kept),
    )?;
    let index_at = u64::from(h.index_at);
    let Some(index_end) = index_at
        .checked_add(index_len)
        .filter(|&end| end <= file_len)
    else {
        bail!(
            Truncated,
            "KFB: an index of {count} tiles at {index_at}, past the end of the file ({file_len})"
        );
    };
    // the thumbnail record follows the index: where it starts confirms the tile count
    if u64::from(h.thumbnail_at) != index_end {
        bail!(
            Inconsistent,
            "KFB: {count} tiles end the index at {index_end}, but the thumbnail starts at {}",
            h.thumbnail_at
        );
    }

    // the image records' fields, in the same batch as the index
    let pictures: Vec<(&str, Part, u64)> = [
        ("label", Part::Label, h.label_at),
        ("macro", Part::Picture, h.macro_at),
        ("thumbnail", Part::Picture, h.thumbnail_at),
    ]
    .into_iter()
    .map(|(name, part, at)| (name, part, u64::from(at)))
    .filter(|&(_, _, at)| at > 0 && at.saturating_add(wide(PICTURE_HEAD_BYTES)) <= file_len)
    .collect();
    let ranges: Vec<Range<u64>> = std::iter::once(index_at..index_end)
        .chain(
            pictures
                .iter()
                .map(|&(_, _, at)| at..at + wide(PICTURE_HEAD_BYTES)),
        )
        .collect();
    let got = cx.read_many(main, &ranges).await?;
    let Some((index, heads)) = got.split_first() else {
        bail!(Truncated, "KFB: the index was not read");
    };

    let offsets = Offsets::for_file(file_len);
    let mut entries = Vec::with_capacity(index.len() / ENTRY_BYTES);
    for (n, e) in index.as_chunks::<ENTRY_BYTES>().0.iter().enumerate() {
        entries.push(entry(e, wide(n), h.index_at, offsets)?);
    }
    let levels = levels(&h, entries, main, limits)?;

    let mut associated = Vec::new();
    for (&(name, part, at), head) in pictures.iter().zip(heads) {
        // a record that is not an image, or whose JPEG is not in the file, is left out
        if let Some((from, to)) = picture(head, at, part, file_len) {
            associated.push(jpeg_image(cx, name, main, from..to).await?);
        }
    }

    let props = properties(&h, levels.len());
    let bg = background(&props);
    let meta = Metadata {
        container: Container::Kfb,
        vendor: Some(Vendor::Kfbio),
        flavor: "kfbio",
        mpp: mpp(&props),
        objective_power: (h.objective > 0).then(|| f64::from(h.objective)),
        bounds: None,
        background: bg,
    };
    Ok(SlideParts {
        meta,
        properties: props,
        images: vec![ImageDesc {
            plane: Plane::default(),
            layout: SampleLayout::RGB8,
            background: bg,
            levels,
        }],
        associated,
        icc: None,
    })
}

/// The levels, largest first: the tiles of each magnification, as petunia-kfbio reads them.
///
/// A level's size is the extent of its tiles. Level 0's must be the head's image size: a file
/// read with a field mistaken for another (the entry count for the width, x for y) fails
/// here rather than opening at a wrong size. A level the size of the level before is left
/// out (the files end with two of 1 x 1); one larger fails the open.
fn levels(
    h: &Header,
    mut entries: Vec<Entry>,
    blob: BlobId,
    limits: &Limits,
) -> Result<Vec<LevelSource>> {
    // stable: the entries of a level stay in index order
    entries.sort_by(|a, b| b.mag.total_cmp(&a.mag));
    let groups: Vec<&[Entry]> = entries
        .chunk_by(|a, b| a.mag == b.mag)
        .take(MAX_LEVELS + 1)
        .collect();
    if groups.len() > MAX_LEVELS {
        bail!(
            Inconsistent,
            "KFB: more than {MAX_LEVELS} magnifications in the index"
        );
    }
    let base = (u64::from(h.width), u64::from(h.height));
    let mut placed = Items::default();
    let mut out: Vec<LevelSource> = Vec::with_capacity(groups.len());
    let mut last: Option<(u64, u64)> = None;
    for (i, group) in groups.iter().enumerate() {
        let size = group.iter().fold((0u64, 0u64), |(w, h), t| {
            (
                w.max(u64::from(t.x) + u64::from(t.w)),
                h.max(u64::from(t.y) + u64::from(t.h)),
            )
        });
        if i == 0 && size != base {
            bail!(
                Inconsistent,
                "KFB: the head states {} x {}, but the level-0 tiles cover {} x {}",
                base.0,
                base.1,
                size.0,
                size.1
            );
        }
        match last {
            Some(l) if l == size => continue,
            Some(l) if size.0 > l.0 || size.1 > l.1 => bail!(
                Inconsistent,
                "KFB: a level of {} x {} after one of {} x {}",
                size.0,
                size.1,
                l.0,
                l.1
            ),
            _ => {}
        }
        last = Some(size);
        out.push(level(group, size, base, blob, limits, &mut placed)?);
    }
    if out.is_empty() {
        bail!(Inconsistent, "KFB: an empty tile index");
    }
    Ok(out)
}

/// One level. Its cells are the size of its widest and tallest tiles (edge tiles are
/// narrower or shorter). When every tile starts on a cell, the level is a grid, and a cell
/// stated twice shows its last entry. Otherwise the tiles are placed where they say, later
/// entries on top.
fn level(
    group: &[Entry],
    size: (u64, u64),
    base: (u64, u64),
    blob: BlobId,
    limits: &Limits,
    placed: &mut Items,
) -> Result<LevelSource> {
    let tile = Size {
        w: group.iter().map(|t| t.w).max().unwrap_or(1),
        h: group.iter().map(|t| t.h).max().unwrap_or(1),
    };
    let extent = Extent {
        w: size.0,
        h: size.1,
    };
    let grid = Grid {
        extent,
        tile,
        origin: Point::default(),
        clipped_edge: true,
    };
    let codecs = smallvec![Codec::Jpeg {
        tables: None,
        color: JpegColor::Auto,
        invert: false,
        // a stream of a whole cell at most: edge tiles are cut, or stored whole
        frame: FrameRule::Within(tile),
        overwritten_absent: false,
    }];
    let on_grid = grid.chunks().is_some()
        && group
            .iter()
            .all(|t| t.x.is_multiple_of(tile.w) && t.y.is_multiple_of(tile.h));
    let (layout, regions): (Layout, Arc<dyn DataRegions>) = if on_grid {
        let cols = grid.cols();
        let mut tiles: Vec<Tile> = group
            .iter()
            .map(|t| Tile {
                // within the grid: the tiles are within the level and on the grid
                cell: u64::from(t.y / tile.h) * cols + u64::from(t.x / tile.w),
                offset: t.offset,
                len: t.len,
                size: Size { w: t.w, h: t.h },
            })
            .collect();
        // stable: a cell's entries stay in index order, and the last one is kept
        tiles.sort_by_key(|t| t.cell);
        tiles.dedup_by(|later, kept| {
            let same = later.cell == kept.cell;
            if same {
                *kept = *later;
            }
            same
        });
        let index = Arc::new(KfbIndex { blob, tiles });
        (
            Layout::Grid {
                grid,
                index: Arc::clone(&index) as Arc<dyn ChunkIndex>,
            },
            Arc::new(KfbRegions { index, grid }),
        )
    } else {
        placed.charge(limits, wide(group.len()))?;
        let tiles: Vec<Tile> = group
            .iter()
            .enumerate()
            .map(|(n, t)| Tile {
                cell: wide(n),
                offset: t.offset,
                len: t.len,
                size: Size { w: t.w, h: t.h },
            })
            .collect();
        let items: Vec<Placed> = group
            .iter()
            .enumerate()
            .map(|(n, t)| Placed {
                dst: Rect::new(i64::from(t.x), i64::from(t.y), t.w, t.h),
                src: Point::default(),
                chunk: wide(n),
            })
            .collect();
        let (items, spatial) = placed.index(limits, items)?;
        let whole = Region {
            x: 0,
            y: 0,
            width: size.0,
            height: size.1,
        };
        (
            Layout::Placed {
                items,
                spatial,
                index: Arc::new(KfbIndex { blob, tiles }),
            },
            Arc::new(Regions(vec![whole])),
        )
    };
    Ok(LevelSource {
        extent,
        downsample: mean_downsample(base, size),
        tile_hint: tile,
        layout,
        codecs,
        missing: Missing::Background,
        access: Access::Tiles,
        regions: Some(regions),
    })
}

/// `openslide.*` and `kfbio.*` properties, named as petunia-kfbio names them; a field left
/// unset is not listed.
fn properties(h: &Header, levels: usize) -> Properties {
    let mut p = Properties::new();
    p.insert("openslide.vendor".into(), "kfbio".into());
    if h.mpp.is_finite() && h.mpp > 0.0 {
        // one pixel size for both axes: the file states one
        p.insert("openslide.mpp-x".into(), h.mpp.to_string());
        p.insert("openslide.mpp-y".into(), h.mpp.to_string());
    }
    if h.objective > 0 {
        p.insert("openslide.objective-power".into(), h.objective.to_string());
    }
    if h.version.is_finite() && h.version > 0.0 {
        p.insert("kfbio.version".into(), h.version.to_string());
    }
    p.insert("kfbio.codec".into(), h.codec.clone());
    p.insert("kfbio.tile_size".into(), h.tile_size.to_string());
    p.insert("kfbio.tile_count".into(), h.entries.to_string());
    if h.scan_time > 0 {
        p.insert("kfbio.scan_unix_time".into(), h.scan_time.to_string());
    }
    for t in &h.tags {
        let value = match (t.id, t.number(), t.text()) {
            (SERIAL_TAG, _, Some(s)) => {
                p.insert("kfbio.scanner_serial".into(), s);
                continue;
            }
            (_, Some(v), _) => v.to_string(),
            (_, None, Some(s)) => s,
            _ => continue,
        };
        p.insert(format!("kfbio.tag_{}", t.id), value);
    }
    p.insert("kfbio.levels".into(), levels.to_string());
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head() -> Header {
        Header {
            width: 96,
            height: 64,
            mpp: 0.25,
            objective: 40,
            tile_size: 32,
            entries: 1,
            index_at: 1,
            label_at: 0,
            macro_at: 0,
            thumbnail_at: 65,
            version: 2.0,
            scan_time: 0,
            codec: "JPEG".into(),
            tags: Vec::new(),
        }
    }

    #[test]
    fn unset_fields_are_not_listed() {
        let mut h = head();
        (h.mpp, h.version, h.objective) = (f32::NAN, 0.0, 0);
        let p = properties(&h, 3);
        for k in [
            "openslide.mpp-x",
            "kfbio.version",
            "openslide.objective-power",
            "kfbio.scan_unix_time",
        ] {
            assert!(!p.contains_key(k), "{k}");
        }
        assert_eq!(p.get("kfbio.levels").map(String::as_str), Some("3"));
    }
}
