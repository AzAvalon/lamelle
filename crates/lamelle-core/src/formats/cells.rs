//! The tiles of a level listed at open, each stored whole in one file: ETS records of a VSI,
//! index records of a KFB. A cell without a tile is background, outside the data regions.

use std::sync::Arc;

use smallvec::smallvec;

use crate::core::{
    geom::{Grid, Region, Size},
    plan::{PlanError, Tables},
    source::{BlobId, ChunkIndex, DataRegions, Layout, Loc},
};

use super::regions::sparse_grid_regions;

/// A stored tile: its cell (row major, or the number of a placed item), its bytes, its size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Cell {
    pub cell: u64,
    pub offset: u64,
    pub len: u32,
    pub size: Size,
}

/// The tiles of one level, sorted by cell, one a cell. Memory follows the tiles the file lists,
/// not the grid its header declares.
pub(crate) struct Cells {
    blob: BlobId,
    tiles: Vec<Cell>,
}

impl Cells {
    /// `tiles` of the file `blob`, in the order the file lists them: of several for one cell, the
    /// last is kept. One without bytes is no tile. The caller checked that each is in the file; a
    /// read checks its length against `Limits::tile_bytes`.
    pub fn new(blob: BlobId, mut tiles: Vec<Cell>) -> Cells {
        // stable: the tiles of a cell stay in the order of the file
        tiles.sort_by_key(|t| t.cell);
        tiles.dedup_by(|later, kept| {
            let same = later.cell == kept.cell;
            if same {
                *kept = *later;
            }
            same
        });
        tiles.retain(|t| t.len > 0);
        Cells { blob, tiles }
    }

    /// The layout and the data regions of the level these tiles make on `grid`.
    pub fn on(self, grid: Grid) -> (Layout, Arc<dyn DataRegions>) {
        let cells = Arc::new(self);
        let index = Arc::clone(&cells) as Arc<dyn ChunkIndex>;
        (
            Layout::Grid { grid, index },
            Arc::new(CellRegions { cells, grid }),
        )
    }
}

impl ChunkIndex for Cells {
    fn locate_many(
        &self,
        chunks: &[u64],
        _: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> Result<(), PlanError> {
        out.extend(chunks.iter().map(|c| {
            let at = self.tiles.binary_search_by_key(c, |t| t.cell).ok()?;
            let t = self.tiles.get(at)?;
            Some(Loc {
                blob: self.blob,
                ranges: smallvec![t.offset..t.offset.saturating_add(t.len.into())],
                codec: 0,
                size: t.size,
            })
        }));
        Ok(())
    }
}

/// The groups of tiles a level holds.
struct CellRegions {
    cells: Arc<Cells>,
    grid: Grid,
}

impl DataRegions for CellRegions {
    fn regions(&self, _: &Tables<'_>) -> Result<Vec<Region>, PlanError> {
        let cells: Vec<u64> = self.cells.tiles.iter().map(|t| t.cell).collect();
        Ok(sparse_grid_regions(&cells, &self.grid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{chunk::SlideId, limits::Limits, plan::MetaCache};

    /// The last tile listed for a cell is the one read. A tile of no bytes reads as
    /// background, and does not bring back the one it replaced.
    #[test]
    fn one_tile_a_cell() {
        let tile = |cell, offset, len| Cell {
            cell,
            offset,
            len,
            size: Size { w: 1, h: 1 },
        };
        let listed = vec![
            tile(7, 10, 5),
            tile(2, 20, u32::MAX),
            tile(4, 40, 0),
            tile(5, 50, 9),
            tile(7, 60, 6),
            tile(5, 70, 0),
        ];
        let cells = Cells::new(BlobId(1), listed);
        let cache = MetaCache::new(1 << 20);
        let tables = Tables::new(&[], &cache, SlideId(1), &Limits::DEFAULT);
        let mut out = Vec::new();
        cells
            .locate_many(&[7, 2, 4, 5, 6], &tables, &mut out)
            .unwrap();
        let ranges: Vec<_> = out
            .into_iter()
            .map(|l| l.map(|l| (l.ranges[0].start, l.ranges[0].end)))
            .collect();
        let whole = (20, 20 + u64::from(u32::MAX));
        assert_eq!(ranges, [Some((60, 66)), Some(whole), None, None, None]);
    }
}
