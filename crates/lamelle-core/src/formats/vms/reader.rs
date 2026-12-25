//! The chunks of a VMS level: blocks of segments, each in the JPEG of its grid cell. A block is
//! one segment column of `block` MCU rows of one JPEG, the last of each JPEG shorter.

use std::sync::Arc;

use std::ops::Range;

use crate::core::{
    cursor::saturating_usize,
    error::{Feature, Result, unsupported},
    geom::{Point, Rect, Size},
    plan::{Need, PlanError, Tables},
    source::{BlobId, ChunkIndex, Container, Loc, Placed},
};

use super::segments::Jpeg;

/// A level: a grid of JPEGs (level 0) or the map, decoded at 1/denom.
pub(super) struct VmsLevel {
    /// Indices into the slide's JPEGs, row-major.
    pub(super) grid: Vec<usize>,
    pub(super) cols: usize,
    /// Segments across and MCU rows down of the grid's first JPEG: tile (col, row) of the level
    /// is in JPEG (col / across0, row / down0).
    pub(super) across0: u32,
    pub(super) down0: u32,
    pub(super) tiles_across: u32,
    pub(super) tiles_down: u32,
    pub(super) denom: u32,
}

/// A block: JPEG `jpeg`, segment column `col`, MCU rows `row..row + rows`, painted at `x`, `y`.
pub(super) struct Block {
    pub(super) jpeg: usize,
    pub(super) col: u32,
    pub(super) row: u32,
    pub(super) rows: u32,
    pub(super) x: i64,
    pub(super) y: i64,
}

impl Block {
    /// The chunk index of a placed level: the JPEG (16 bits), the column and the row (24 bits
    /// each; a JPEG of at most 65535 pixels has fewer segments and MCU rows). A JPEG index past
    /// 16 bits is refused, not taken modulo 2^16 for another JPEG: the key file allows 2^20
    /// JPEGs, `open_requests` (two a JPEG) keeps a grid below 2^16 today.
    fn arg(&self) -> Result<u64> {
        let Ok(jpeg) = u16::try_from(self.jpeg) else {
            return Err(unsupported(
                Container::Vms,
                Feature::Layout(format!("a placed level of JPEG {}", self.jpeg).into()),
            ));
        };
        Ok(u64::from(jpeg) << 48 | u64::from(self.col) << 24 | u64::from(self.row))
    }

    fn from_arg(a: u64) -> (usize, u32, u32) {
        (
            usize::try_from(a >> 48).unwrap_or(usize::MAX),
            (a >> 24 & 0xff_ffff) as u32,
            (a & 0xff_ffff) as u32,
        )
    }
}

impl VmsLevel {
    /// Pixels of a tile (one segment) at this level.
    fn tile(&self, jpegs: &[Jpeg]) -> (u32, u32) {
        let j0 = &jpegs[self.grid[0]];
        (j0.seg_w / self.denom, j0.seg_h / self.denom)
    }

    /// Blocks of one segment column, `top` MCU rows of the level down, are a grid: every JPEG
    /// of the level stacks the same number of rows a block, and the JPEGs above the last row
    /// hold whole blocks. Then the block size; else the blocks are placed one by one.
    pub(super) fn uniform_block(&self, jpegs: &[Jpeg]) -> Option<u32> {
        let b = jpegs[self.grid[0]].block;
        let same = self.grid.iter().all(|&j| jpegs[j].block == b);
        let rows = self.grid.len() / self.cols.max(1);
        (same && (b == 1 || rows <= 1 || self.down0.is_multiple_of(b))).then_some(b)
    }

    /// Every block of the level, top to bottom in each tile column.
    pub(super) fn blocks(&self, jpegs: &[Jpeg]) -> Vec<Block> {
        // counted first: the list is made once, at its size
        let mut out = Vec::with_capacity(saturating_usize(self.block_count(jpegs, u64::MAX)));
        self.each_block(jpegs, |b| {
            out.push(b);
            true
        });
        out
    }

    /// How many blocks [`VmsLevel::blocks`] lists, counted without the list: charged before
    /// the level's items are made. The count stops past `most`: a key file of a few KiB can
    /// name one JPEG a thousand times, of 2^26 blocks each.
    pub(super) fn block_count(&self, jpegs: &[Jpeg], most: u64) -> u64 {
        let mut n = 0u64;
        self.each_block(jpegs, |_| {
            n += 1;
            n <= most
        });
        n
    }

    /// Calls `f` with every block of the level, in the order of [`VmsLevel::blocks`], until it
    /// answers `false`.
    fn each_block(&self, jpegs: &[Jpeg], mut f: impl FnMut(Block) -> bool) {
        let (tw, th) = self.tile(jpegs);
        let (tw, th) = (i64::from(tw), i64::from(th));
        for gc in 0..self.tiles_across {
            let (jc, lc) = ((gc / self.across0) as usize, gc % self.across0);
            let mut gr = 0;
            while gr < self.tiles_down {
                let (jr, lr) = ((gr / self.down0) as usize, gr % self.down0);
                let jpeg = self.grid[jr * self.cols + jc];
                let j = &jpegs[jpeg];
                if lc >= j.across || lr >= j.down {
                    break;
                }
                let row = lr / j.block * j.block;
                let rows = j.block.min(j.down - row);
                let top = jr as u32 * self.down0 + row;
                let more = f(Block {
                    jpeg,
                    col: lc,
                    row,
                    rows,
                    x: i64::from(gc) * tw,
                    y: i64::from(top) * th,
                });
                if !more {
                    return;
                }
                gr = top + rows;
            }
        }
    }

    /// The placed items of [`VmsLevel::blocks`], in a list of their number: with the blocks,
    /// under the three items a block the open charges ([`ITEM_BYTES`]), and so with the
    /// list's `Arc` copy once the blocks are dropped.
    ///
    /// [`ITEM_BYTES`]: crate::formats::placed::ITEM_BYTES
    pub(super) fn items(&self, jpegs: &[Jpeg]) -> Result<Vec<Placed>> {
        let (tw, th) = self.tile(jpegs);
        let blocks = self.blocks(jpegs);
        let mut out = Vec::with_capacity(blocks.len());
        for b in &blocks {
            out.push(Placed {
                dst: Rect::new(b.x, b.y, tw, b.rows * th),
                src: Point::default(),
                chunk: b.arg()?,
            });
        }
        Ok(out)
    }
}

/// Where the blocks of one level are: a grid of `block` rows a block (chunk `row * across +
/// column`), or placed blocks (chunk [`Block::arg`]).
pub(super) struct VmsIndex {
    pub(super) jpegs: Arc<[Jpeg]>,
    pub(super) level: VmsLevel,
    /// The level's codec of each JPEG.
    pub(super) codec: Vec<u16>,
    /// Rows a block of a grid level; `None`: placed.
    pub(super) grid_block: Option<u32>,
}

impl VmsIndex {
    /// The JPEG, segment column, first MCU row and rows of chunk `index`; `None` when the
    /// level holds no tile there.
    fn block(&self, index: u64) -> Option<(usize, u32, u32, u32)> {
        let l = &self.level;
        let Some(b) = self.grid_block else {
            let (jpeg, col, row) = Block::from_arg(index);
            let j = self.jpegs.get(jpeg)?;
            if col >= j.across || row >= j.down {
                return None;
            }
            return Some((jpeg, col, row, j.block.min(j.down - row)));
        };
        let across = u64::from(l.tiles_across.max(1));
        let gc = u32::try_from(index % across).ok()?;
        let top = u32::try_from(index / across).ok()?.checked_mul(b)?;
        if top >= l.tiles_down {
            return None;
        }
        let (jc, lc) = ((gc / l.across0) as usize, gc % l.across0);
        let (jr, lr) = ((top / l.down0) as usize, top % l.down0);
        let jpeg = *l.grid.get(jr * l.cols + jc)?;
        let j = &self.jpegs[jpeg];
        if lc >= j.across || lr >= j.down {
            return None;
        }
        Some((jpeg, lc, lr, b.min(j.down - lr)))
    }
}

impl ChunkIndex for VmsIndex {
    /// Known without the scan for restart markers that finds a block's bytes.
    fn sized(&self, chunk: u64) -> Option<(u16, Size)> {
        let (jpeg, _, _, rows) = self.block(chunk)?;
        Some((self.codec[jpeg], self.jpegs[jpeg].block_size(rows)))
    }

    fn locate_many(
        &self,
        chunks: &[u64],
        t: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> Result<(), PlanError> {
        // every block's missing bytes in one need
        let mut wants = Vec::new();
        for &index in chunks {
            let Some((jpeg, col, row, rows)) = self.block(index) else {
                out.push(None);
                continue;
            };
            let j = &self.jpegs[jpeg];
            match j.block_ranges(t, col, row, rows) {
                Ok(ranges) => out.push(Some(Loc {
                    blob: j.blob,
                    ranges,
                    codec: self.codec[jpeg],
                    size: j.block_size(rows),
                })),
                Err(PlanError::Need(n)) => wants.extend(n.wants),
                Err(e) => return Err(e),
            }
        }
        if wants.is_empty() {
            return Ok(());
        }
        wants.sort_by_key(|(b, r): &(BlobId, Range<u64>)| (b.0, r.start, r.end));
        wants.dedup();
        Err(PlanError::Need(Need {
            wants: wants.into_iter().collect(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A placed block's chunk index holds its JPEG in 16 bits; JPEG 65535
    /// goes and comes back, JPEG 65536 is refused instead of naming JPEG 0.
    #[test]
    fn a_jpeg_index_past_16_bits_is_refused() {
        let block = |jpeg| Block {
            jpeg,
            col: 0xff_fffe,
            row: 0xff_fffd,
            rows: 1,
            x: 0,
            y: 0,
        };
        let a = block(65535).arg().unwrap();
        assert_eq!(Block::from_arg(a), (65535, 0xff_fffe, 0xff_fffd));
        let e = block(65536).arg().unwrap_err().to_string();
        assert!(e.contains("placed level of JPEG 65536"), "{e}");
    }
}
