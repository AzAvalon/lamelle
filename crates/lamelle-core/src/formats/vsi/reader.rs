//! Where the tiles of a VSI level are: one ETS tile per grid cell, found in the tile table read
//! at open.

use std::sync::Arc;

use smallvec::smallvec;

use crate::{
    core::{
        geom::{Grid, Region, Size},
        plan::{PlanError, Tables},
        source::{BlobId, ChunkIndex, DataRegions, Loc},
    },
    formats::regions::grid_regions,
};

/// A level of the ETS pyramid: its tile grid and where each tile is (length 0: missing).
pub(super) struct EtsLevel {
    pub(super) cols: u32,
    pub(super) rows: u32,
    pub(super) tiles: Vec<(u64, u32)>,
}

/// The tiles of one level: chunk `row * columns + column` of the level's grid, in ETS file
/// `blob`.
pub(super) struct VsiIndex {
    pub(super) blob: BlobId,
    pub(super) level: Arc<EtsLevel>,
    pub(super) grid: Grid,
    /// A tile longer than this reads as missing: `Limits::tile_bytes` of the open.
    pub(super) tile_bytes: u64,
}

impl VsiIndex {
    /// File range of tile (col, row), `None` when the table has none.
    fn location(&self, col: u64, row: u64) -> Option<(u64, u64)> {
        let l = &self.level;
        if col >= u64::from(l.cols) || row >= u64::from(l.rows) {
            return None;
        }
        // within the table's grid, which holds a cell for each
        let i = usize::try_from(row * u64::from(l.cols) + col).ok()?;
        let &(off, len) = l.tiles.get(i)?;
        // a length no tile has reads as a missing tile, as in TIFF
        (len > 0 && u64::from(len) <= self.tile_bytes).then_some((off, u64::from(len)))
    }

    /// The column and row of chunk `index` of the grid.
    fn cell(&self, index: u64) -> (u64, u64) {
        let cols = self.grid.cols().max(1);
        (index % cols, index / cols)
    }
}

impl ChunkIndex for VsiIndex {
    fn locate_many(
        &self,
        chunks: &[u64],
        _: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> Result<(), PlanError> {
        let size = Size {
            w: self.grid.tile.w,
            h: self.grid.tile.h,
        };
        for &index in chunks {
            let (col, row) = self.cell(index);
            out.push(self.location(col, row).map(|(off, len)| Loc {
                blob: self.blob,
                // checked at open: every record within its file
                ranges: smallvec![off..off.saturating_add(len)],
                codec: 0,
                size,
            }));
        }
        Ok(())
    }
}

/// The groups of tiles the ETS table lists.
pub(super) struct VsiRegions(pub(super) Arc<VsiIndex>);

impl DataRegions for VsiRegions {
    fn regions(&self, _: &Tables<'_>) -> Result<Vec<Region>, PlanError> {
        let ix = &self.0;
        let grid = &ix.grid;
        let present: Vec<bool> = (0..grid.rows())
            .flat_map(|row| (0..grid.cols()).map(move |col| (col, row)))
            .map(|(col, row)| ix.location(col, row).is_some())
            .collect();
        if present.iter().all(|&p| p) {
            return Ok(vec![Region {
                x: 0,
                y: 0,
                width: grid.extent.w,
                height: grid.extent.h,
            }]);
        }
        Ok(grid_regions(&present, grid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        geom::{Extent, Point},
        limits::Limits,
    };

    #[test]
    fn tiles_longer_than_any_tile_read_as_missing() {
        let ix = VsiIndex {
            blob: BlobId(1),
            level: Arc::new(EtsLevel {
                cols: 3,
                rows: 1,
                tiles: vec![(100, 5000), (200, u32::MAX), (300, 256 << 20)],
            }),
            grid: Grid {
                extent: Extent { w: 1536, h: 512 },
                tile: Size { w: 512, h: 512 },
                origin: Point::default(),
                clipped_edge: false,
            },
            tile_bytes: Limits::DEFAULT.tile_bytes.as_bytes(),
        };
        assert_eq!(ix.location(0, 0), Some((100, 5000)));
        assert_eq!(ix.location(1, 0), None, "4 GiB");
        assert_eq!(
            ix.location(2, 0),
            Some((300, Limits::DEFAULT.tile_bytes.as_bytes()))
        );
    }
}
