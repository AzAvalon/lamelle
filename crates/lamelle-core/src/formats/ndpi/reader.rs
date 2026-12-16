//! The chunks of an NDPI level: blocks of restart segments of one strip, decoded at 1, 1/2,
//! 1/4 or 1/8. A block's location reads only the McuStarts entries of its own segments.

use std::sync::Arc;

use smallvec::SmallVec;

use crate::core::{
    error::{CorruptKind, corrupt},
    plan::{Need, PlanError, TableId, Tables},
    source::{BlobId, ChunkIndex, Loc},
};

use super::strip::{Strip, merged};

/// One level: a strip decoded at 1/`denom`, in blocks of `kx` x `ky` segments.
pub(super) struct NdpiLevel {
    pub(super) strip: usize,
    pub(super) denom: u32,
    /// Segments per block.
    pub(super) kx: u32,
    pub(super) ky: u32,
    /// The level's size and its block size, in its pixels.
    pub(super) width: u64,
    pub(super) height: u64,
    pub(super) tile_w: u32,
    pub(super) tile_h: u32,
}

impl NdpiLevel {
    /// Blocks across.
    pub(super) fn cols(&self) -> u64 {
        self.width.div_ceil(u64::from(self.tile_w.max(1)))
    }
}

/// Where the blocks of one level are.
pub(super) struct NdpiIndex {
    pub(super) blob: BlobId,
    pub(super) strip: Arc<Strip>,
    /// The strip's scanned segment offsets, when it has to be scanned: one table for every
    /// level decoded from the strip.
    pub(super) table: TableId,
    pub(super) kx: u32,
    pub(super) ky: u32,
    pub(super) cols: u64,
}

impl ChunkIndex for NdpiIndex {
    fn locate_many(
        &self,
        chunks: &[u64],
        t: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> Result<(), PlanError> {
        // every block's missing table bytes in one need
        let mut wants = Vec::new();
        for &index in chunks {
            let (col, row) = (index % self.cols.max(1), index / self.cols.max(1));
            let c0 = u32::try_from(col).ok().and_then(|c| c.checked_mul(self.kx));
            let r0 = u32::try_from(row).ok().and_then(|r| r.checked_mul(self.ky));
            let (Some(c0), Some(r0)) = (c0, r0) else {
                return Err(PlanError::Fail(corrupt(
                    CorruptKind::OutOfRange,
                    format!("NDPI block {index} past the level"),
                )));
            };
            match self
                .strip
                .block(t, self.blob, self.table, c0, r0, self.kx, self.ky)
            {
                Ok((ranges, size)) => out.push(Some(Loc {
                    blob: self.blob,
                    ranges,
                    codec: 0,
                    size,
                })),
                Err(PlanError::Need(n)) => wants.extend(n.wants),
                Err(e) => return Err(e),
            }
        }
        if wants.is_empty() {
            return Ok(());
        }
        let wants: SmallVec<_> = merged(wants).into_iter().collect();
        Err(PlanError::Need(Need { wants }))
    }
}
