//! Hamamatsu VMU: the uncompressed sibling of VMS. The key file (group `[Uncompressed Virtual
//! Microscope Specimen]`) names one NGR image (level 0) and an NGR map (level 1), as OpenSlide
//! reads them: a 1 x 1 grid, no derived levels, tiles one NGR column wide and 64 rows high.

use std::sync::Arc;

use futures_util::future::join_all;
use smallvec::SmallVec;

use crate::{
    core::{
        error::{Result, bail},
        geom::Size,
        io::Access,
        plan::{PlanError, Tables},
        source::{AssociatedDesc, ChunkIndex, Codec, Layout, LevelSource, Loc, Missing, RawLayout},
    },
    formats::{OpenCtx, mean_downsample, properties::Properties},
};

use super::{keyfile::KeyFile, ngr::Ngr, open::macro_image};

/// The levels, properties and macro of a VMU.
pub(super) async fn open_vmu(
    cx: &OpenCtx<'_>,
    kf: &KeyFile,
) -> Result<(Vec<LevelSource>, Properties, Vec<AssociatedDesc>)> {
    // OpenSlide's assumptions: 12 bits per sample in 16-bit words, R G B order
    if kf.int("BitsPerPixel") != 36 {
        bail!(Other, "VMU: BitsPerPixel must be 36");
    }
    if kf.string("PixelOrder").as_deref() != Some("RGB") {
        bail!(Other, "VMU: PixelOrder must be RGB");
    }
    let map = kf.map_file()?;
    let mut paths = kf.image_files(1, 1)?;
    paths.push(map);
    let ids = cx.open_many(&paths).await?;
    let limits = cx.limits();
    let images = join_all(
        ids.iter()
            .zip(&paths)
            .map(|(&id, p)| Ngr::open(cx, id, p.clone(), limits)),
    )
    .await
    .into_iter()
    .collect::<Result<Vec<_>>>()?;

    // the image, then the map, in that order (OpenSlide does not sort them)
    let base = (u64::from(images[0].width), u64::from(images[0].height));
    let mut levels: Vec<LevelSource> = Vec::with_capacity(images.len());
    for n in images {
        let (w, h) = (u64::from(n.width), u64::from(n.height));
        let downsample = if levels.is_empty() {
            1.0
        } else {
            mean_downsample(base, (w, h))
        };
        if levels.last().is_some_and(|p| downsample < p.downsample) {
            bail!(Inconsistent, "VMU: the map is larger than the image");
        }
        let grid = n.grid();
        levels.push(LevelSource {
            extent: grid.extent,
            downsample,
            tile_hint: grid.tile,
            layout: Layout::Grid {
                grid,
                index: Arc::new(NgrIndex(n)),
            },
            codecs: SmallVec::from_buf([Codec::Raw(RawLayout::Ngr)]),
            missing: Missing::Background,
            access: Access::Tiles,
            regions: None,
        });
    }
    let props = kf.properties(base.0, base.1);
    let associated = macro_image(cx, kf).await?.into_iter().collect();
    Ok((levels, props, associated))
}

/// The tiles of one NGR image.
struct NgrIndex(Ngr);

impl ChunkIndex for NgrIndex {
    fn locate_many(
        &self,
        chunks: &[u64],
        _: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        let n = &self.0;
        let cols = n.grid().cols().max(1);
        for &i in chunks {
            let (col, row) = (i % cols, i / cols);
            let (offset, len) = n.tile_range(col, row);
            let mut ranges = SmallVec::new();
            ranges.push(offset..offset.saturating_add(len));
            out.push(Some(Loc {
                blob: n.blob,
                ranges,
                codec: 0,
                size: Size {
                    w: n.column_width,
                    h: n.tile_rows(row),
                },
            }));
        }
        Ok(())
    }
}
