//! Opening a VSI: the ETS files of the data directory, each matched with its image of the
//! `.vsi` tag tree, the slide's stack picked, its levels and properties.

use std::{io::ErrorKind, sync::Arc};

use futures_util::future::join_all;
use smallvec::smallvec;

use crate::{
    core::{
        cursor::wide,
        error::{CorruptKind, Error, Feature, Result, bail, corrupt, unsupported},
        geom::{Extent, Grid, Point, Size},
        io::{Access, Blob, MemBlob, ProfileId},
        log,
        source::{BlobId, Codec, Container, LevelSource, Missing, Vendor},
    },
    formats::{
        Format, FormatInfo, MAX_METADATA, OpenCtx, Paths, Probe, SlideParts,
        cells::{Cell, Cells},
        fails_the_open, optional,
        properties::{Properties, set_mpp},
        tiff::{Tiff, tiff_image},
    },
};

use super::{
    ets::{Ets, parse_ets, stack_number},
    tags::{VsiImage, parse_tree},
};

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
        // its tag tree, from the start of the file
        let n = vsi.len().min(MAX_METADATA);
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

        // levels: tiles from the records, sizes from the .vsi boundary halved (else the grid)
        let Some(last) = e.records.iter().map(|r| r.level).max() else {
            bail!(Other, "VSI: no tiles");
        };
        let tile = Size {
            w: e.tile_w,
            h: e.tile_h,
        };
        let (mut w, mut h) = match &meta {
            Some(m) => (m.width, m.height),
            None => {
                let ends = e.records.iter().filter(|r| r.level == 0);
                let (cols, rows) = ends.fold((0, 0), |(c, r), t| (c.max(t.x + 1), r.max(t.y + 1)));
                (
                    u64::from(cols) * u64::from(tile.w),
                    u64::from(rows) * u64::from(tile.h),
                )
            }
        };
        cx.charge_table(wide(e.records.len() * size_of::<Cell>()))?;
        let tile_bytes = cx.limits().tile_bytes.as_bytes();
        let mut sources = Vec::new();
        // below 32: checked when the table is read
        for i in 0..=last {
            if i > 0 {
                (w, h) = (w.div_ceil(2), h.div_ceil(2));
            }
            let grid = Grid {
                extent: Extent { w, h },
                tile,
                origin: Point::default(),
                clipped_edge: false,
            };
            let tiles = e
                .records
                .iter()
                .filter(|r| r.level == i && u64::from(r.x) < grid.cols())
                .map(|r| Cell {
                    cell: u64::from(r.y) * grid.cols() + u64::from(r.x),
                    offset: r.offset,
                    // one longer than the limit is background, as one without bytes
                    len: if u64::from(r.len) > tile_bytes {
                        0
                    } else {
                        r.len
                    },
                    size: tile,
                })
                .filter(|t| grid.chunks().is_none_or(|n| t.cell < n))
                .collect();
            let (layout, regions) = Cells::new(ets_id, tiles).on(grid);
            sources.push(LevelSource {
                extent: grid.extent,
                downsample: f64::from(1u32 << i),
                tile_hint: tile,
                layout,
                codecs: smallvec![Codec::Sniff { raw: e.codec == 0 }],
                missing: Missing::Background,
                access: Access::Tiles,
                regions: Some(regions),
            });
        }

        let mut props = Properties::new();
        props.insert("openslide.vendor".into(), "olympus-vsi".into());
        props.insert(
            "olympus.scanner".into(),
            device.unwrap_or_else(|| "Olympus VS".into()),
        );
        if let Some((x, y)) = meta.as_ref().and_then(|m| m.mpp) {
            set_mpp(&mut props, (x, y));
        }
        let [r, g, b] = e.background;
        props.insert(
            "openslide.background-color".into(),
            format!("{r:02X}{g:02X}{b:02X}"),
        );
        // macro (directory 1) and label (directory 2) of the .vsi TIFF
        let mut associated = Vec::new();
        if let Some(Some(tiff)) = optional(Tiff::open(tiff_src.as_ref(), cx.limits()).await)? {
            for (ifd, name) in [(1, "macro"), (2, "label")] {
                associated.extend(tiff_image(name, main, tiff_src.as_ref(), &tiff, ifd).await?);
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
