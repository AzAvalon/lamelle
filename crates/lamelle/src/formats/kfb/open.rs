//! Opening a KFB file: the header, the tile index read in one request, the levels it holds,
//! and the macro, label and thumbnail.

use std::{mem::size_of, ops::Range, sync::Arc};

use smallvec::smallvec;

use crate::{
    core::{
        cursor::wide,
        error::{Feature, Limit, Result, bail, unsupported},
        geom::{Extent, Grid, Point, Size},
        io::{Access, BoxFut, ProfileId},
        pixel::SampleLayout,
        source::{
            BlobId, ChunkIndex, Codec, Container, FrameRule, ImageDesc, JpegColor, Layout,
            LevelSource, Metadata, Missing, Plane, Vendor,
        },
    },
    formats::{
        Driver, Hit, OpenCtx, Probe, SlideParts, background, mean_downsample, mpp,
        properties::Properties, restart::jpeg_image,
    },
};

use super::{
    header::{
        HEADER_LEN, Header, IMAGE_RECORD, KIND_IMAGE, KIND_LABEL, TILE_RECORD, TileRecord,
        image_jpeg, is_kfb, tile_record,
    },
    reader::{KfbIndex, KfbRegions, Tile},
};

/// The most levels a file may hold: each halves the one before, so 32 reach one pixel from
/// the largest image a `u32` can state. More is a crafted file.
const MAX_LEVELS: usize = 40;

/// The largest tile side taken from the header as the grid's pitch.
const MAX_TILE_SIDE: u32 = 1 << 16;

/// KFBio: a file starting with the header record and the `KFB` magic.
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
            let header = Header::parse(&p.head()[..HEADER_LEN])?;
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

/// The associated images: name, offset of the record, record kind.
fn image_records(h: &Header) -> [(&'static str, u32, u8); 3] {
    [
        ("label", h.label_at, KIND_LABEL),
        ("macro", h.macro_at, KIND_IMAGE),
        ("thumbnail", h.thumbnail_at, KIND_IMAGE),
    ]
}

async fn open(cx: &OpenCtx<'_>, h: Header) -> Result<SlideParts> {
    let main = cx.main();
    let file_len = cx.blob(main)?.len();
    let limits = cx.limits();

    // the index is read whole and kept as two tables of its tiles: charged first
    let count = u64::from(h.tiles);
    let index_len = count * wide(TILE_RECORD);
    let kept = wide(size_of::<TileRecord>() + size_of::<Tile>());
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

    // the image records' headers in the same batch as the index
    let images: Vec<(&str, u8, u64)> = image_records(&h)
        .into_iter()
        .map(|(name, at, kind)| (name, kind, u64::from(at)))
        .filter(|&(_, _, at)| at > 0 && at.saturating_add(wide(IMAGE_RECORD)) <= file_len)
        .collect();
    let ranges: Vec<Range<u64>> = std::iter::once(index_at..index_end)
        .chain(images.iter().map(|&(_, _, at)| at..at + wide(IMAGE_RECORD)))
        .collect();
    let got = cx.read_many(main, &ranges).await?;
    let Some((index, records)) = got.split_first() else {
        bail!(Truncated, "KFB: the index was not read");
    };

    let mut tiles = Vec::with_capacity(index.len() / TILE_RECORD);
    for (i, r) in index.as_chunks::<TILE_RECORD>().0.iter().enumerate() {
        tiles.push(tile_record(r, wide(i), index_at, file_len)?);
    }
    let levels = levels(&h, tiles, main)?;

    let mut associated = Vec::new();
    for (&(name, kind, at), r) in images.iter().zip(records) {
        // a record that is not an image, or whose JPEG is not in the file, is left out
        if let Some((start, end)) = image_jpeg(r, at, kind, file_len) {
            associated.push(jpeg_image(cx, name, main, start..end).await?);
        }
    }

    let props = properties(&h);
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

/// The levels of the index, largest first.
///
/// A level is the tiles of one magnification. Its size is the header's image size divided by
/// its downsample (the largest magnification over its own), rounded down, or the extent of its
/// tiles when they reach further: background tiles are not stored, so the tiles alone may stop
/// short of the edge. The tiles of level 0 must lie within the header's size. A level of the
/// same size as the one before it (the pyramid ends with two 1 x 1 levels) is left out.
fn levels(h: &Header, mut records: Vec<TileRecord>, blob: BlobId) -> Result<Vec<LevelSource>> {
    records.sort_by(|a, b| b.mag.total_cmp(&a.mag));
    let groups: Vec<&[TileRecord]> = records.chunk_by(|a, b| a.mag == b.mag).collect();
    if groups.len() > MAX_LEVELS {
        bail!(
            Inconsistent,
            "KFB: {} magnifications in the index",
            groups.len()
        );
    }
    let Some(top) = groups.first().and_then(|g| g.first()).map(|t| t.mag) else {
        bail!(Inconsistent, "KFB: an empty tile index");
    };
    let base = (u64::from(h.width), u64::from(h.height));
    let mut out: Vec<LevelSource> = Vec::with_capacity(groups.len());
    let mut last = base;
    for (i, group) in groups.iter().enumerate() {
        let reach = group.iter().fold((0u64, 0u64), |(w, h), t| {
            (
                w.max(u64::from(t.x) + u64::from(t.w)),
                h.max(u64::from(t.y) + u64::from(t.h)),
            )
        });
        let size = if i == 0 {
            if reach.0 > base.0 || reach.1 > base.1 {
                bail!(
                    Inconsistent,
                    "KFB: level 0 tiles reach {} x {}, past the image's {} x {}",
                    reach.0,
                    reach.1,
                    base.0,
                    base.1
                );
            }
            base
        } else {
            let ds = f64::from(top) / f64::from(group[0].mag);
            // `as` saturates: a float past u64 is u64::MAX, NaN 0
            let scaled = |v: u64| (v as f64 / ds).floor() as u64;
            (
                scaled(base.0).max(reach.0).max(1),
                scaled(base.1).max(reach.1).max(1),
            )
        };
        if i > 0 && size == last {
            continue;
        }
        if size.0 > last.0 || size.1 > last.1 {
            bail!(
                Inconsistent,
                "KFB: a level of {} x {} after one of {} x {}",
                size.0,
                size.1,
                last.0,
                last.1
            );
        }
        last = size;
        out.push(level(h, group, size, base, blob, i)?);
    }
    Ok(out)
}

/// The tile side of a level's grid: the header's when every tile sits on it, else the largest
/// tile's. Edge tiles are stored cropped, so the largest is a whole tile. `None` when the tiles
/// sit on neither grid.
fn pitch(h: &Header, tiles: &[TileRecord]) -> Option<Size> {
    let largest = Size {
        w: tiles.iter().map(|t| t.w).max().unwrap_or(1),
        h: tiles.iter().map(|t| t.h).max().unwrap_or(1),
    };
    let header = (1..=MAX_TILE_SIDE).contains(&h.tile_size).then_some(Size {
        w: h.tile_size,
        h: h.tile_size,
    });
    header.into_iter().chain([largest]).find(|p| {
        tiles
            .iter()
            .all(|t| t.x.is_multiple_of(p.w) && t.y.is_multiple_of(p.h) && t.w <= p.w && t.h <= p.h)
    })
}

fn level(
    h: &Header,
    group: &[TileRecord],
    size: (u64, u64),
    base: (u64, u64),
    blob: BlobId,
    i: usize,
) -> Result<LevelSource> {
    let Some(tile) = pitch(h, group) else {
        return Err(unsupported(
            Container::Kfb,
            Feature::Layout(format!("tiles off a grid at magnification {}", group[0].mag).into()),
        ));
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
    if grid.chunks().is_none() {
        bail!(
            OutOfRange,
            "KFB: level {i} of {} x {} tiles",
            grid.cols(),
            grid.rows()
        );
    }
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
    // a cell stated twice keeps the first record
    tiles.sort_by_key(|t| t.cell);
    tiles.dedup_by_key(|t| t.cell);
    let index = Arc::new(KfbIndex { blob, tiles });
    Ok(LevelSource {
        extent,
        downsample: mean_downsample(base, size),
        tile_hint: tile,
        layout: Layout::Grid {
            grid,
            index: Arc::clone(&index) as Arc<dyn ChunkIndex>,
        },
        codecs: smallvec![Codec::Jpeg {
            tables: None,
            color: JpegColor::Auto,
            invert: false,
            // a stream of the nominal tile at most: edge tiles are cropped or stored whole
            frame: FrameRule::Within(tile),
            overwritten_absent: false,
        }],
        missing: Missing::Background,
        access: Access::Tiles,
        regions: Some(Arc::new(KfbRegions { index, grid })),
    })
}

/// `openslide.*` and `kfbio.*` properties from the header.
fn properties(h: &Header) -> Properties {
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
    p.insert("kfbio.version".into(), h.version.to_string());
    p.insert("kfbio.objective".into(), h.objective.to_string());
    p.insert("kfbio.mpp".into(), h.mpp.to_string());
    p.insert("kfbio.tile-size".into(), h.tile_size.to_string());
    p.insert("kfbio.tile-count".into(), h.tiles.to_string());
    if h.scan_time > 0 {
        p.insert("kfbio.scan-time".into(), h.scan_time.to_string());
    }
    if h.scan_seconds > 0 {
        p.insert("kfbio.scan-seconds".into(), h.scan_seconds.to_string());
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(tile_size: u32) -> Header {
        Header {
            version: 1.7,
            tiles: 1,
            width: 40,
            height: 20,
            objective: 20,
            scan_seconds: 0,
            scan_time: 0,
            macro_at: 0,
            label_at: 0,
            thumbnail_at: 0,
            index_at: 1,
            mpp: 0.5,
            tile_size,
        }
    }

    fn t(x: u32, y: u32, w: u32, h: u32) -> TileRecord {
        TileRecord {
            x,
            y,
            w,
            h,
            mag: 20.0,
            offset: 0,
            len: 1,
        }
    }

    /// The header's tile side when the tiles sit on it, else the largest tile.
    #[test]
    fn the_pitch_of_a_level() {
        let edge = [t(0, 0, 16, 16), t(16, 0, 8, 16)];
        assert_eq!(pitch(&header(16), &edge), Some(Size { w: 16, h: 16 }));
        // a header tile side the tiles do not sit on
        assert_eq!(pitch(&header(32), &edge), Some(Size { w: 16, h: 16 }));
        assert_eq!(pitch(&header(0), &edge), Some(Size { w: 16, h: 16 }));
        // one cropped tile alone: a grid of its size
        assert_eq!(
            pitch(&header(16), &[t(0, 0, 5, 3)]),
            Some(Size { w: 16, h: 16 })
        );
        assert_eq!(
            pitch(&header(0), &[t(0, 0, 5, 3)]),
            Some(Size { w: 5, h: 3 })
        );
        // off any grid
        assert_eq!(
            pitch(&header(16), &[t(0, 0, 16, 16), t(10, 0, 16, 16)]),
            None
        );
    }
}
