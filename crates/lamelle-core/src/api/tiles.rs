//! The grid of stored tiles of a level.

use crate::core::geom::{Grid, Region};

/// The grid of stored chunks of one level. Not [`Level::tile_width`](super::Level::tile_width):
/// for NDPI and VMS this is the block grid.
#[derive(Clone, Copy, Debug)]
pub struct TileGrid {
    grid: Grid,
}

impl TileGrid {
    pub(crate) fn new(grid: Grid) -> Option<TileGrid> {
        (grid.cols() > 0 && grid.rows() > 0).then_some(TileGrid { grid })
    }

    /// Nominal stored-chunk width, padding included.
    #[must_use]
    pub fn tile_width(&self) -> u32 {
        self.grid.tile.w
    }

    /// Nominal stored-chunk height, padding included.
    #[must_use]
    pub fn tile_height(&self) -> u32 {
        self.grid.tile.h
    }

    /// Chunks across.
    #[must_use]
    pub fn cols(&self) -> u64 {
        self.grid.cols()
    }

    /// Chunks down.
    #[must_use]
    pub fn rows(&self) -> u64 {
        self.grid.rows()
    }

    /// The stored chunk `(col, row)`, in level pixels. `None` when it is outside the grid.
    /// Edge tiles that are stored full size may extend past the level; [`TileGrid::valid_size`]
    /// is the part inside it.
    #[must_use]
    pub fn rect(&self, col: u32, row: u32) -> Option<Region> {
        let index = self.index(col, row)?;
        let size = self.grid.stored_size(index)?;
        let cols = self.cols();
        let (c, r) = (index % cols, index / cols);
        Some(Region {
            x: self
                .grid
                .origin
                .x
                .saturating_add_unsigned(c.saturating_mul(u64::from(self.grid.tile.w))),
            y: self
                .grid
                .origin
                .y
                .saturating_add_unsigned(r.saturating_mul(u64::from(self.grid.tile.h))),
            width: u64::from(size.w),
            height: u64::from(size.h),
        })
    }

    /// Chunk index of `(col, row)`. `None` outside the grid or past `u64`.
    #[must_use]
    pub fn index(&self, col: u32, row: u32) -> Option<u64> {
        let (col, row) = (u64::from(col), u64::from(row));
        let cols = self.cols();
        if col >= cols || row >= self.rows() {
            return None;
        }
        row.checked_mul(cols)?.checked_add(col)
    }

    /// The part of `(col, row)` inside the level. Padding outside the level is not included.
    #[must_use]
    pub fn valid_size(&self, col: u32, row: u32) -> Option<(u32, u32)> {
        let region = self.rect(col, row)?;
        if self.grid.clipped_edge {
            return Some((
                u32::try_from(region.width).unwrap_or(u32::MAX),
                u32::try_from(region.height).unwrap_or(u32::MAX),
            ));
        }
        Some((
            inside(region.x, region.width, self.grid.extent.w),
            inside(region.y, region.height, self.grid.extent.h),
        ))
    }
}

/// Pixels of `span` that lie in `0..level`.
fn inside(origin: i64, span: u64, level: u64) -> u32 {
    let start = origin.max(0);
    let end = origin.saturating_add_unsigned(span);
    let end = i64::try_from(level).map_or(end, |n| end.min(n));
    u32::try_from(end.saturating_sub(start)).unwrap_or(0)
}
