//! Opening a VSI: the ETS files of the data directory, each matched with its image of the
//! `.vsi` tag tree, the slide's stack picked, its levels and properties.

use std::{collections::HashSet, io::ErrorKind, sync::Arc};

use futures_util::future::join_all;
use smallvec::smallvec;

use crate::{
    core::{
        error::{CorruptKind, Error, Feature, Limit, Result, bail, corrupt, unsupported},
        geom::{Extent, Grid, Point, Size},
        io::{Access, Blob, MemBlob, ProfileId},
        log,
        source::{
            AssociatedDesc, BlobId, ChunkIndex, Codec, Container, Layout, LevelSource, Missing,
            Vendor,
        },
    },
    formats::{
        Format, FormatInfo, OpenCtx, Paths, Probe, SlideParts, fails_the_open,
        main_file_fails_the_open,
        properties::{Properties, fmt_f64},
        tiff::{Tiff, TiffImage},
    },
};

use super::{
    ets::{Ets, parse_ets, stack_number},
    reader::{EtsLevel, VsiIndex, VsiRegions},
    tags::{VsiImage, parse_tree},
};

/// Most bytes of the `.vsi` file read for its tag tree.
const TREE_BYTES: u64 = 256 << 20;

/// Olympus VSI: a `.vsi` slide (the extension decides: its pixels are in other files).
pub(crate) struct Vsi;

impl Format for Vsi {
    const INFO: FormatInfo = FormatInfo {
        name: "vsi",
        container: Container::Vsi,
        vendor: Some(Vendor::Olympus),
        flavor: "olympus",
        profile: ProfileId::VSI,
        paths: Paths::Index(&["vsi"]),
        samples: &[(
            "vsi",
            "s.vsi",
            &[
                "s.vsi",
                "_s_/stack1/frame_t.ets",
                "_s_/stack10001/frame_t.ets",
            ],
        )],
    };
    type Found = String;

    async fn probe(p: &Probe<'_>) -> Result<Option<String>> {
        if p.main().is_none() || !p.path().to_ascii_lowercase().ends_with(".vsi") {
            return Ok(None);
        }
        Ok(Some(p.path().to_string()))
    }

    async fn open(cx: &OpenCtx<'_>, path: String) -> Result<SlideParts> {
        let path = path.as_str();
        let name = path.rsplit('/').next().unwrap_or(path);
        // the probe saw it end in `.vsi`, four ASCII bytes
        let stem = name.get(..name.len().saturating_sub(4)).unwrap_or_default();
        // the data directory: the first of these names that holds a stack
        let mut data_dirs = vec![format!("_{stem}_")];
        // the stem alone may name no directory of its own (`.vsi`, `...vsi`)
        if !matches!(stem, "" | "." | "..") {
            data_dirs.push(stem.to_string());
        }
        let mut stacks = Vec::new();
        for dir in &data_dirs {
            stacks = ets_files(cx, dir).await?;
            if !stacks.is_empty() {
                break;
            }
        }
        if stacks.is_empty() {
            bail!(
                Other,
                "VSI: no stack*/frame_*.ets in {}",
                data_dirs.join(" or ")
            );
        }

        let main = cx.main();
        let vsi = cx.blob(main)?;
        let n = vsi.len().min(TREE_BYTES);
        cx.limits().within(Limit::ReadBytes, n)?;
        let whole = cx.read(main, 0..n).await?;
        let (images, device) = parse_tree(&whole);
        // the macro and the label are directories of the .vsi TIFF: parsed from the bytes just read
        // when they are the whole file (a few MiB), so the parse reads nothing more
        let tiff_src: Arc<dyn Blob> = if n == vsi.len() {
            Arc::new(MemBlob::new(whole))
        } else {
            drop(whole);
            Arc::clone(&vsi)
        };
        let mut claimed = vec![false; images.len()];
        // the ETS files opened and parsed at once (round trips each on a store)
        let rels: Vec<String> = stacks.iter().map(|s| s.1.clone()).collect();
        let ids = cx.open_each(&rels).await?;
        let parsed_all = join_all(ids.into_iter().map(|id| async move {
            let id = id?;
            Ok::<_, Error>((id, parse_ets(cx, id).await))
        }))
        .await;
        // the stack the slide is read from: the largest ETS file of a stack numbered 10000 or more,
        // else the largest. One that does not read fails the open with its error: skipped, an
        // overview would open as the slide. The other stacks are skipped when they do not read, but
        // for the storage failing and the limits, which fail the open ([`fails_the_open`]).
        let largest = |numbered: bool| {
            (0..stacks.len())
                .filter(|&i| !numbered || stack_number(&stacks[i].0).is_some_and(|n| n >= 10000))
                .reduce(|a, b| if stacks[b].2 > stacks[a].2 { b } else { a })
        };
        let main_stack = largest(true).or_else(|| largest(false));
        // every stack in order, claiming its .vsi image (the order decides the matches)
        let mut parsed: Vec<(usize, BlobId, Ets, Option<VsiImage>)> = Vec::new();
        for (i, o) in parsed_all.into_iter().enumerate() {
            let read = o.and_then(|(id, e)| {
                let e = e?;
                if !matches!(e.codec, 0 | 2 | 3) {
                    return Err(unsupported(
                        Container::Vsi,
                        Feature::Compression(format!("ETS codec {}", e.codec).into()),
                    ));
                }
                Ok((id, e))
            });
            let (id, e) = match read {
                Ok(v) => v,
                Err(err) if Some(i) != main_stack && !fails_the_open(&err) => {
                    log::debug!("VSI: stack {} skipped: {err}", stacks[i].1);
                    continue;
                }
                Err(err) => return Err(err),
            };
            let m = images.iter().enumerate().position(|(k, im)| {
                !claimed[k]
                    && im.width > 0
                    && im.height > 0
                    && im.width.div_ceil(u64::from(e.tile_w)) == u64::from(e.l0.0)
                    && im.height.div_ceil(u64::from(e.tile_h)) == u64::from(e.l0.1)
            });
            if let Some(k) = m {
                claimed[k] = true;
            }
            parsed.push((i, id, e, m.map(|k| images[k].clone())));
        }
        let (_, ets_id, e, meta) = parsed
            .into_iter()
            .find(|(i, ..)| Some(*i) == main_stack)
            .ok_or_else(|| corrupt(CorruptKind::Other, "VSI: no readable stack"))?;
        if e.pixel_type != 2 || e.channels != 3 {
            return Err(unsupported(
                Container::Vsi,
                Feature::Samples("images other than 8-bit RGB".into()),
            ));
        }

        // levels: grids from the records, sizes from the .vsi boundary halved (else the grid)
        let mut grids = level_grids(&e.records)?;
        while grids.last().is_some_and(|g| g.2 == 0) {
            grids.pop();
        }
        if grids.is_empty() {
            bail!(Other, "VSI: no tiles");
        }
        let mut levels = Vec::with_capacity(grids.len());
        for &(cols, rows, _) in &grids {
            // bounded by `level_grids`: at most four cells a tile, plus 16
            let cells = usize::try_from(u64::from(cols) * u64::from(rows))
                .map_err(|_| corrupt(CorruptKind::OutOfRange, "VSI: sparse tile grid"))?;
            levels.push(EtsLevel {
                cols,
                rows,
                tiles: vec![(0, 0); cells],
            });
        }
        for &(l, x, y, off, len) in &e.records {
            if let Some(lv) = usize::try_from(l).ok().and_then(|l| levels.get_mut(l))
                && let Ok(i) = usize::try_from(u64::from(y) * u64::from(lv.cols) + u64::from(x))
                && let Some(t) = lv.tiles.get_mut(i)
            {
                *t = (off, len);
            }
        }
        let (mut w, mut h) = match &meta {
            Some(m) => (m.width, m.height),
            None => (
                u64::from(levels[0].cols) * u64::from(e.tile_w),
                u64::from(levels[0].rows) * u64::from(e.tile_h),
            ),
        };
        let tile = Size {
            w: e.tile_w,
            h: e.tile_h,
        };
        let tile_bytes = cx.limits().tile_bytes.as_bytes();
        let mut sources = Vec::with_capacity(levels.len());
        for (i, lv) in levels.into_iter().enumerate() {
            if i > 0 {
                (w, h) = (w.div_ceil(2), h.div_ceil(2));
            }
            let grid = Grid {
                extent: Extent { w, h },
                tile,
                origin: Point::default(),
                clipped_edge: false,
            };
            let index = Arc::new(VsiIndex {
                blob: ets_id,
                level: Arc::new(lv),
                grid,
                tile_bytes,
            });
            sources.push(LevelSource {
                extent: grid.extent,
                // at most 32 levels
                downsample: f64::from(1u32 << i.min(31)),
                tile_hint: tile,
                layout: Layout::Grid {
                    grid,
                    index: Arc::clone(&index) as Arc<dyn ChunkIndex>,
                },
                codecs: smallvec![Codec::Sniff { raw: e.codec == 0 }],
                missing: Missing::Background,
                access: Access::Tiles,
                regions: Some(Arc::new(VsiRegions(index))),
            });
        }

        let mut props = Properties::new();
        props.insert("openslide.vendor".into(), "olympus-vsi".into());
        props.insert(
            "olympus.scanner".into(),
            device.unwrap_or_else(|| "Olympus VS".into()),
        );
        if let Some((x, y)) = meta.as_ref().and_then(|m| m.mpp) {
            props.insert("openslide.mpp-x".into(), fmt_f64(x));
            props.insert("openslide.mpp-y".into(), fmt_f64(y));
        }
        let [r, g, b] = e.background;
        props.insert(
            "openslide.background-color".into(),
            format!("{r:02X}{g:02X}{b:02X}"),
        );
        // macro (directory 1) and label (directory 2) of the .vsi TIFF
        let mut associated = Vec::new();
        // left out when damaged; a failure of the storage, a limit or a cancel fails the open
        let tiff = match Tiff::open(tiff_src.as_ref(), cx.limits()).await {
            Ok(t) => t,
            Err(e) if main_file_fails_the_open(&e) => return Err(e),
            Err(_) => None,
        };
        for (ifd, name) in [(1usize, "macro"), (2, "label")] {
            let Some(t) = tiff.as_ref().filter(|t| ifd < t.ifds.len()) else {
                continue;
            };
            match TiffImage::new(t, tiff_src.as_ref(), ifd).await {
                Ok(img) => {
                    let k = u16::try_from(associated.len()).unwrap_or(u16::MAX);
                    associated.push(AssociatedDesc {
                        name: name.to_string(),
                        // tables of their own: image `u16::MAX` is no image of the slide's
                        source: img.level(main, u16::MAX, k, 1.0),
                    });
                }
                Err(e) if main_file_fails_the_open(&e) => return Err(e),
                Err(_) => {}
            }
        }
        Ok(SlideParts {
            properties: props,
            levels: sources,
            associated,
            icc: None,
        })
    }
}

/// The ETS files of the data directory `data` (relative to the slide's directory):
/// `stack*/frame_*.ets`, with the stack's folder name and the file's size, sorted by path. None
/// when there is no such directory.
async fn ets_files(cx: &OpenCtx<'_>, data: &str) -> Result<Vec<(String, String, u64)>> {
    let name = |p: &str| p.rsplit('/').next().unwrap_or(p).to_string();
    let entries = match cx.list(data).await {
        Ok(entries) => entries,
        // a file of that name next to the slide
        Err(Error::Io(e)) if e.kind() == ErrorKind::NotADirectory => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let dirs: Vec<String> = entries
        .into_iter()
        .filter(|e| e.is_dir)
        .map(|e| name(&e.path))
        .filter(|d| d.starts_with("stack"))
        .collect();
    // every stack listed at once (a request each on a store)
    let listed = join_all(dirs.iter().map(|d| {
        let rel = format!("{data}/{d}");
        async move { cx.list(&rel).await }
    }))
    .await;
    let mut out = Vec::new();
    for (dir, entries) in dirs.iter().zip(listed) {
        for e in entries? {
            let file = name(&e.path);
            let lower = file.to_ascii_lowercase();
            if !e.is_dir && lower.starts_with("frame_") && lower.ends_with(".ets") {
                out.push((dir.clone(), format!("{data}/{dir}/{file}"), e.len));
            }
        }
    }
    out.sort_by(|a, b| a.1.split('/').cmp(b.1.split('/')));
    Ok(out)
}

/// The grid of each level, (columns, rows, distinct tiles), from the tile records. A grid is
/// allocated a cell per column and row: one far larger than its tiles (a few records far out)
/// is refused. Tiles are counted once per cell: a record repeated many times (one cell
/// recorded again and again) would else pass for as many tiles.
fn level_grids(records: &[(u32, u32, u32, u64, u32)]) -> Result<Vec<(u32, u32, usize)>> {
    // levels are below 32 (checked when the table is read)
    let n_levels = records.iter().map(|r| r.0 + 1).max().unwrap_or(0) as usize;
    let mut grids = vec![(0u32, 0u32, 0usize); n_levels];
    let mut cells = HashSet::with_capacity(records.len());
    for r in records {
        let g = &mut grids[r.0 as usize];
        let new = usize::from(cells.insert((r.0, r.1, r.2)));
        *g = (g.0.max(r.1 + 1), g.1.max(r.2 + 1), g.2 + new);
    }
    for g in &grids {
        if g.2 > 0 && u64::from(g.0) * u64::from(g.1) > 4 * g.2 as u64 + 16 {
            bail!(OutOfRange, "VSI: sparse tile grid");
        }
    }
    Ok(grids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_grids_count_each_cell_once() {
        // a 2x2 grid, full
        let full: Vec<_> = (0..4).map(|i| (0, i % 2, i / 2, 1, 1)).collect();
        assert_eq!(level_grids(&full).unwrap(), [(2, 2, 4)]);
        // a 100x100 grid of one cell recorded 10 000 times, and its far corner
        let mut repeated = vec![(0, 0, 0, 1, 1); 10_000];
        repeated.push((0, 99, 99, 1, 1));
        assert_eq!(
            level_grids(&repeated).err().unwrap().to_string(),
            "corrupt file: VSI: sparse tile grid"
        );
        // as many distinct cells: a real grid
        let distinct: Vec<_> = (0..10_000).map(|i| (0, i % 100, i / 100, 1, 1)).collect();
        assert_eq!(level_grids(&distinct).unwrap(), [(100, 100, 10_000)]);
    }
}
