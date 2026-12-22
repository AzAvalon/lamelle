//! Opening a VMS: the key file's grid of JPEGs and its map, their `.opt` offsets, the levels
//! (each JPEG family at 1, 1/2, 1/4, 1/8) and the `hamamatsu.*` properties. A VMU key file goes
//! to [`open_vmu`].

use std::{collections::HashMap, sync::Arc};

use futures_util::future::join_all;
use smallvec::SmallVec;

use crate::{
    core::{
        error::{CorruptKind, Error, Feature, Result, bail, corrupt, unsupported},
        geom::{Extent, Grid, Point, Size},
        io::{Access, BoxFut, ProfileId},
        pixel::SampleLayout,
        source::{
            AssociatedDesc, Codec, Container, ImageDesc, Layout, LevelSource, Metadata, Missing,
            Plane, Vendor,
        },
    },
    formats::{
        Driver, Hit, OpenCtx, Probe, SlideParts, background, bounds, mean_downsample, mpp,
        placed::{ITEM_BYTES, Items},
        restart::{broken, jpeg_image, restart_codec},
    },
};

use super::{
    keyfile::{KeyFile, Kind, MAX_READ, detect},
    reader::{VmsIndex, VmsLevel},
    segments::Jpeg,
    vmu::open_vmu,
};

/// Hamamatsu VMS and VMU: a key file naming the images of the slide.
pub(crate) struct Vms;

impl Driver for Vms {
    fn container(&self) -> Container {
        Container::Vms
    }

    fn name(&self) -> &'static str {
        "vms"
    }

    fn probe<'a>(&'a self, p: &'a Probe<'a>) -> BoxFut<'a, Result<Option<Hit>>> {
        Box::pin(async move {
            let Some(main) = p.main() else {
                return Ok(None);
            };
            if !detect(main.len(), p.head()) {
                return Ok(None);
            }
            // a key file is at most 64 KiB: the head holds all of it
            Ok(Some(Hit {
                profile: ProfileId::VMS,
                state: Box::new((main.len(), p.head().to_vec())),
            }))
        })
    }

    fn open<'a>(&'a self, cx: &'a OpenCtx<'a>, hit: Hit) -> BoxFut<'a, Result<SlideParts>> {
        Box::pin(async move {
            let (len, text) = *hit
                .state
                .downcast::<(u64, Vec<u8>)>()
                .map_err(|_| corrupt(CorruptKind::Other, "VMS: a hit of another driver"))?;
            open(cx, len, &text).await
        })
    }
}

async fn open(cx: &OpenCtx<'_>, len: u64, text: &[u8]) -> Result<SlideParts> {
    let text = if len > MAX_READ { &[][..] } else { text };
    let kf = KeyFile::read(len, text)?;
    let (levels, props, associated) = if kf.kind == Kind::Vmu {
        open_vmu(cx, &kf).await?
    } else {
        open_vms(cx, &kf).await?
    };
    let bg = background(&props);
    let meta = Metadata {
        container: Container::Vms,
        vendor: Some(Vendor::Hamamatsu),
        flavor: "hamamatsu",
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
            levels,
        }],
        associated,
        icc: None,
    })
}

type Opened = (
    Vec<LevelSource>,
    crate::formats::properties::Properties,
    Vec<AssociatedDesc>,
);

async fn open_vms(cx: &OpenCtx<'_>, kf: &KeyFile) -> Result<Opened> {
    let (cols, rows) = (kf.int("NoJpegColumns"), kf.int("NoJpegRows"));
    if cols < 1 || rows < 1 || cols.saturating_mul(rows) > 1 << 20 {
        bail!(OutOfRange, "VMS: {cols}x{rows} JPEGs");
    }
    // 1 to 2^20 each
    let (cols, rows) = (
        usize::try_from(cols).unwrap_or(0),
        usize::try_from(rows).unwrap_or(0),
    );
    let map = kf.map_file()?;
    let mut paths = kf.image_files(cols, rows)?;
    // the image JPEGs and the map, opened at once (on object stores, a few round trips each)
    paths.push(map);
    let ids = cx.open_many(&paths).await?;
    let mut jpegs = join_all(
        ids.iter()
            .zip(&paths)
            .enumerate()
            .map(|(i, (&id, p))| Jpeg::open(cx, id, p.clone(), i, true)),
    )
    .await
    .into_iter()
    .collect::<Result<Vec<_>>>()?;
    let j0 = &jpegs[0];
    for (i, j) in jpegs[..cols * rows].iter().enumerate() {
        let (c, r) = (i % cols, i / cols);
        if (j.seg_w, j.seg_h) != (j0.seg_w, j0.seg_h) {
            bail!(Inconsistent, "VMS: tile size of JPEG {i} differs");
        }
        if (c + 1 < cols && j.across != j0.across) || j.across > j0.across {
            bail!(Inconsistent, "VMS: tiles across of JPEG {i} inconsistent");
        }
        if (r + 1 < rows && j.down != j0.down) || j.down > j0.down {
            bail!(Inconsistent, "VMS: tiles down of JPEG {i} inconsistent");
        }
        // the last column (row) must agree within itself
        if j.across != jpegs[c].across || j.down != jpegs[r * cols].down {
            bail!(
                Inconsistent,
                "VMS: JPEG {i} does not line up with its column or row"
            );
        }
    }
    // .opt: 40-byte records, one per MCU row of every image JPEG in grid order
    if let Some(opt) = kf.string("OptimisationFile") {
        let path = kf.path(&opt)?;
        // a missing or unreadable .opt is no .opt
        if let Ok(id) = cx.open(&path).await {
            // only the records the JPEGs take
            let mcu_rows: u64 = jpegs[..cols * rows].iter().map(|j| u64::from(j.down)).sum();
            let flen = cx.blob(id)?.len().min(mcu_rows.saturating_mul(40));
            let data = if flen == 0 {
                bytes::Bytes::new()
            } else {
                cx.read(id, 0..flen).await?
            };
            let mut rec = data.as_chunks::<40>().0.iter();
            for j in &mut jpegs[..cols * rows] {
                let mut v = Vec::with_capacity(j.down as usize);
                for _ in 0..j.down {
                    match rec.next() {
                        Some(r) => v.push(u64::from_le_bytes(r.as_chunks::<8>().0[0])),
                        None => break,
                    }
                }
                if v.is_empty() {
                    // OpenSlide drops the file for the JPEGs after one it has nothing for
                    break;
                }
                j.opt = v;
            }
        }
    }

    // levels: the grid and the map, each at 1, 1/2, 1/4, 1/8 when the segment size divides;
    // by width, a later one replacing an earlier (the map replaces the grid at 1/8)
    let grid: Vec<usize> = (0..cols * rows).collect();
    let width0: u64 = (0..cols).map(|c| u64::from(jpegs[c].h.width)).sum();
    let height0: u64 = (0..rows).map(|r| u64::from(jpegs[r * cols].h.height)).sum();
    let mut by_width: Vec<(u64, u64, VmsLevel)> = Vec::new();
    let families = [
        (
            grid,
            cols,
            width0,
            height0,
            (0..cols).map(|c| jpegs[c].across).sum::<u32>(),
            (0..rows).map(|r| jpegs[r * cols].down).sum::<u32>(),
        ),
        {
            let m = &jpegs[cols * rows];
            (
                vec![cols * rows],
                1,
                u64::from(m.h.width),
                u64::from(m.h.height),
                m.across,
                m.down,
            )
        },
    ];
    for (g, gcols, w, h, ta, td) in families {
        let first = &jpegs[g[0]];
        for denom in [1u32, 2, 4, 8] {
            if denom > 1
                && (!first.seg_w.is_multiple_of(denom) || !first.seg_h.is_multiple_of(denom))
            {
                continue;
            }
            let (lw, lh) = (w / u64::from(denom), h / u64::from(denom));
            by_width.retain(|l| l.0 != lw);
            by_width.push((
                lw,
                lh,
                VmsLevel {
                    grid: g.clone(),
                    cols: gcols,
                    across0: first.across,
                    down0: first.down,
                    tiles_across: ta,
                    tiles_down: td,
                    denom,
                },
            ));
        }
    }
    by_width.sort_by_key(|l| std::cmp::Reverse(l.0));

    // one codec per distinct JPEG header and level scale: a block names it by a u16
    let jpegs: Arc<[Jpeg]> = jpegs.into();
    let base = (by_width[0].0, by_width[0].1);
    let mut levels: Vec<LevelSource> = Vec::with_capacity(by_width.len());
    // the items of each placed level, then its spatial index, charged before each is built
    //
    let mut placed = Items::default();
    for (w, h, l) in by_width {
        let ds = mean_downsample(base, (w, h));
        if levels.last().is_some_and(|p| ds < p.downsample) {
            bail!(Inconsistent, "VMS: level downsamples out of order");
        }
        let first = &jpegs[l.grid[0]];
        let (tw, th) = (first.seg_w / l.denom, first.seg_h / l.denom);
        let tile_hint = Size {
            w: tw,
            h: first.block * first.seg_h / l.denom,
        };
        // the decode of a level at 1/denom; denom is 1, 2, 4 or 8
        let shift = u8::try_from(l.denom.trailing_zeros()).unwrap_or(0);
        let (index, first) = distinct_headers(l.grid.iter().map(|&j| &jpegs[j].header[..]))?;
        let codecs: SmallVec<[Codec; 1]> = first
            .iter()
            .map(|&k| {
                let jp = &jpegs[l.grid[k]];
                restart_codec(
                    jp.header.clone(),
                    &jp.h,
                    Size {
                        w: jp.seg_w,
                        h: jp.seg_h,
                    },
                    true,
                    shift,
                )
            })
            .collect();
        let mut codec = vec![0u16; jpegs.len()];
        for (&j, &at) in l.grid.iter().zip(&index) {
            codec[j] = at;
        }
        let extent = Extent { w, h };
        // what the tiles cover: the rest of the level is background
        let tiled = Extent {
            w: u64::from(l.tiles_across) * u64::from(tw),
            h: u64::from(l.tiles_down) * u64::from(th),
        };
        let layout = match l.uniform_block(&jpegs) {
            Some(b) => {
                let index = VmsIndex {
                    jpegs: Arc::clone(&jpegs),
                    level: l,
                    codec,
                    grid_block: Some(b),
                };
                Layout::Grid {
                    grid: Grid {
                        extent: tiled,
                        tile: Size { w: tw, h: b * th },
                        origin: Point::default(),
                        clipped_edge: true,
                    },
                    index: Arc::new(index),
                }
            }
            None => {
                let most = cx.limits().tile_table_bytes.as_bytes() / ITEM_BYTES;
                placed.charge(cx.limits(), l.block_count(&jpegs, most))?;
                let (items, spatial) = placed.index(cx.limits(), l.items(&jpegs)?)?;
                let index = VmsIndex {
                    jpegs: Arc::clone(&jpegs),
                    level: l,
                    codec,
                    grid_block: None,
                };
                Layout::Placed {
                    items,
                    spatial,
                    index: Arc::new(index),
                }
            }
        };
        levels.push(LevelSource {
            extent,
            downsample: ds,
            tile_hint,
            layout,
            codecs,
            missing: Missing::Background,
            access: Access::Tiles,
            regions: None,
        });
    }

    let mut props = kf.properties(width0, height0);
    if let Some(c) = comment(&jpegs[0].header) {
        props.insert("openslide.comment".into(), c);
    }
    let associated = macro_image(cx, kf).await?.into_iter().collect();
    Ok((levels, props, associated))
}

/// Largest macro JPEG read (a few hundred KiB on scanners), within
/// [`Limits::image_bytes`](crate::core::limits::Limits::image_bytes) too.
const MAX_MACRO_BYTES: u64 = 64 << 20;

/// The `macro` associated image: the whole `MacroImage` JPEG (VMS and VMU), when the key file
/// names one and it exists (an associated image: the levels do not need it).
pub(super) async fn macro_image(cx: &OpenCtx<'_>, kf: &KeyFile) -> Result<Option<AssociatedDesc>> {
    let Some(path) = kf.macro_file() else {
        return Ok(None);
    };
    let id = match cx.open(&path?).await {
        Ok(id) => id,
        Err(Error::NotFound { .. }) => return Ok(None),
        Err(e) => return Err(e),
    };
    let len = cx.blob(id)?.len();
    if len > MAX_MACRO_BYTES.min(cx.limits().image_bytes.as_bytes()) {
        let e = corrupt(CorruptKind::Other, format!("macro JPEG of {len} bytes"));
        return Ok(Some(broken("macro", &e)));
    }
    jpeg_image(cx, "macro", id, 0..len).await.map(Some)
}

/// The first COM segment of a JPEG header, up to its first NUL.
fn comment(header: &[u8]) -> Option<String> {
    let mut i = 2;
    while i + 4 <= header.len() && header[i] == 0xff {
        let m = header[i + 1];
        let len = u16::from_be_bytes([header[i + 2], header[i + 3]]) as usize;
        if m == 0xfe {
            let p = header.get(i + 4..i + 2 + len)?;
            let end = p.iter().position(|&b| b == 0).unwrap_or(p.len());
            return Some(String::from_utf8_lossy(&p[..end]).into_owned());
        }
        if m == 0xda {
            return None;
        }
        i += 2 + len;
    }
    None
}

/// Per item of `headers`, the index of its header among the distinct ones in the order first
/// met; and the item where each distinct one is first met. A block names its level's codec by a
/// `u16`: more than 65,536 distinct headers in a level are refused.
fn distinct_headers<'a>(headers: impl Iterator<Item = &'a [u8]>) -> Result<(Vec<u16>, Vec<usize>)> {
    let mut seen: HashMap<&[u8], u16> = HashMap::new();
    let (mut index, mut first) = (Vec::new(), Vec::new());
    for (k, h) in headers.enumerate() {
        let at = match seen.get(h) {
            Some(&at) => at,
            None => {
                let at = u16::try_from(first.len()).map_err(|_| {
                    unsupported(
                        Container::Vms,
                        Feature::Layout("more than 65536 JPEG headers in a level".into()),
                    )
                })?;
                seen.insert(h, at);
                first.push(k);
                at
            }
        };
        index.push(at);
    }
    Ok((index, first))
}

#[cfg(test)]
mod tests {
    use super::distinct_headers;

    /// A level holds up to 65,536 distinct JPEG headers,
    /// one codec each; one more is refused (a grid that large needs more than `open_requests`
    /// allows, so a file cannot reach it today: the count is tested here).
    #[test]
    fn a_level_holds_65536_jpeg_headers_and_no_more() {
        let headers: Vec<[u8; 3]> = (0..=65536u32)
            .map(|i| [(i >> 16) as u8, (i >> 8) as u8, i as u8])
            .collect();
        let many = || headers[..65536].iter().map(|h| &h[..]);
        let (index, first) = distinct_headers(many().chain(many())).unwrap();
        assert_eq!(first.len(), 65536);
        assert_eq!(first[65535], 65535);
        assert_eq!(index.len(), 2 * 65536);
        assert_eq!(
            (index[65535], index[65536], index[2 * 65536 - 1]),
            (65535, 0, 65535)
        );
        let e = distinct_headers(headers.iter().map(|h| &h[..])).unwrap_err();
        assert!(
            e.to_string()
                .contains("more than 65536 JPEG headers in a level"),
            "{e}"
        );
    }
}
