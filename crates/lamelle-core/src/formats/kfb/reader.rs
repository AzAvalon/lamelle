//! Where the tiles of a KFB level are: the index records of the level, by grid cell, parsed at
//! open. A cell without a record is background.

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

/// A stored tile: its grid cell (`row * cols + col`), its JPEG's bytes, its own size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Tile {
    pub cell: u64,
    pub offset: u64,
    pub len: u32,
    pub size: Size,
}

/// The tiles of one level, sorted by cell, one a cell.
pub(super) struct KfbIndex {
    pub blob: BlobId,
    pub tiles: Vec<Tile>,
}

impl KfbIndex {
    fn find(&self, cell: u64) -> Option<&Tile> {
        let i = self.tiles.binary_search_by_key(&cell, |t| t.cell).ok()?;
        self.tiles.get(i)
    }
}

impl ChunkIndex for KfbIndex {
    fn locate_many(
        &self,
        chunks: &[u64],
        _: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> Result<(), PlanError> {
        out.extend(chunks.iter().map(|&c| {
            self.find(c).map(|t| Loc {
                blob: self.blob,
                // the open checked that the range is in the file
                ranges: smallvec![t.offset..t.offset + u64::from(t.len)],
                codec: 0,
                size: t.size,
            })
        }));
        Ok(())
    }
}

/// The groups of tiles a level holds.
pub(super) struct KfbRegions {
    pub index: Arc<KfbIndex>,
    pub grid: Grid,
}

impl DataRegions for KfbRegions {
    fn regions(&self, _: &Tables<'_>) -> Result<Vec<Region>, PlanError> {
        let n = self.index.tiles.len() as u64;
        if self.grid.chunks() == Some(n) {
            return Ok(vec![Region {
                x: 0,
                y: 0,
                width: self.grid.extent.w,
                height: self.grid.extent.h,
            }]);
        }
        let cells: Vec<u64> = self.index.tiles.iter().map(|t| t.cell).collect();
        Ok(sparse_grid_regions(&cells, &self.grid))
    }
}
