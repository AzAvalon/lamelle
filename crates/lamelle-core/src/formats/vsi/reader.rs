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
    formats::regions::sparse_grid_regions,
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
        // the cells of the table, not of the grid: a header may declare a size far past the
        // tiles kept
        let (cols, rows) = (grid.cols(), grid.rows());
        let held: Vec<u64> = (0..rows.min(u64::from(ix.level.rows)))
            .flat_map(|row| {
                (0..cols.min(u64::from(ix.level.cols)))
                    .filter(move |&col| ix.location(col, row).is_some())
                    .map(move |col| row.saturating_mul(cols).saturating_add(col))
            })
            .collect();
        if grid.chunks() == u64::try_from(held.len()).ok() {
            return Ok(vec![Region {
                x: 0,
                y: 0,
                width: grid.extent.w,
                height: grid.extent.h,
            }]);
        }
        Ok(sparse_grid_regions(&held, grid))
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::core::{
        chunk::SlideId,
        geom::{Extent, Point},
        limits::Limits,
        plan::MetaCache,
    };

    /// The regions of `held` tiles, (column, row), of a table of `table` cells in a grid of
    /// `grid` cells of 512 pixels.
    fn regions(grid: (u64, u64), table: (u32, u32), held: &[(u32, u32)]) -> Vec<Region> {
        let mut tiles = vec![(0, 0); (table.0 * table.1) as usize];
        for &(col, row) in held {
            tiles[(row * table.0 + col) as usize] = (100, 10);
        }
        let ix = VsiIndex {
            blob: BlobId(1),
            level: Arc::new(EtsLevel {
                cols: table.0,
                rows: table.1,
                tiles,
            }),
            grid: Grid {
                extent: Extent {
                    w: 512 * grid.0 - 12,
                    h: 512 * grid.1,
                },
                tile: Size { w: 512, h: 512 },
                origin: Point::default(),
                clipped_edge: false,
            },
            tile_bytes: 1 << 20,
        };
        let cache = MetaCache::new(1 << 20);
        let tables = Tables::new(&[], &cache, SlideId(1), &Limits::DEFAULT);
        VsiRegions(Arc::new(ix)).regions(&tables).unwrap()
    }

    /// One box a group of tiles, the whole level when it holds every one; tiles of the table
    /// past the grid are not in it, and a grid far larger than the table takes no time nor memory.
    #[test]
    fn regions_follow_the_tiles_of_the_table() {
        let r = |x, y, width, height| Region {
            x,
            y,
            width,
            height,
        };
        let two = [(0, 0), (1, 0), (2, 1)];
        assert_eq!(
            regions((3, 2), (3, 2), &two),
            [r(0, 0, 1024, 512), r(1024, 512, 500, 512)]
        );
        let all = [(0, 0), (1, 0), (0, 1), (1, 1)];
        assert_eq!(regions((2, 2), (2, 2), &all), [r(0, 0, 1012, 1024)]);
        // a table wider than the grid: its last column is not the grid's next row
        assert_eq!(regions((2, 2), (3, 2), &two), [r(0, 0, 1012, 512)]);
        assert_eq!(regions((2, 2), (3, 2), &[]), []);
        // 2^30 cells: a pass over the grid takes far longer than one over the table's six
        let t = Instant::now();
        assert_eq!(regions((1 << 15, 1 << 15), (3, 2), &two).len(), 2);
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    }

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
