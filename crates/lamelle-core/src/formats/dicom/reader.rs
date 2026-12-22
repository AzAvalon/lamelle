//! Where the frames of a DICOM level are: in the concatenation part holding them, found through
//! the part's frame index (and its positions, for sparse files).

use std::{ops::Range, sync::Arc};

use smallvec::{SmallVec, smallvec};

use crate::{
    core::{
        error::{CorruptKind, corrupt},
        geom::{Grid, Region, Size},
        plan::{Need, PlanError, Tables},
        source::{BlobId, ChunkIndex, DataRegions, IccSource, Loc},
    },
    formats::regions::sparse_grid_regions,
};

use super::{
    file::{DcmFile, Ids},
    part10::Val,
};

pub(super) struct DcmLevel {
    pub(super) grid: Grid,
    /// Concatenation parts, by frame offset.
    pub(super) parts: Vec<Arc<DcmFile>>,
}

/// The frames of one level, or of one associated image (image `u16::MAX`): chunk
/// `row * columns + column` of its grid is the frame of the first part that holds that tile.
pub(super) struct DicomIndex {
    pub(super) parts: Vec<Arc<DcmFile>>,
    /// The level's codec of each part.
    pub(super) codecs: Vec<u16>,
    pub(super) image: u16,
    pub(super) level: u16,
    /// Most bytes of a frame: `Limits::tile_bytes` for a level, `image_bytes` for an
    /// associated image.
    pub(super) max: u64,
    /// An associated image too large to read whole: why its reads fail.
    pub(super) refused: Option<String>,
}

impl DicomIndex {
    fn ids(&self, part: usize) -> Result<Ids, PlanError> {
        let part = u16::try_from(part).map_err(|_| {
            PlanError::Fail(corrupt(
                CorruptKind::OutOfRange,
                "DICOM: a level of more than 65536 files",
            ))
        })?;
        Ok(Ids {
            image: self.image,
            level: self.level,
            part,
        })
    }

    /// The positions of the sparse parts from `first` on that are not at hand, in one need: asked
    /// one part after the other, each would cost a round, and a cold read of a concatenation of
    /// many parts would pass `plan_rounds`.
    fn positions_from(&self, first: usize, t: &Tables<'_>) -> Result<(), PlanError> {
        let mut wants = SmallVec::new();
        for (pi, part) in self.parts.iter().enumerate().skip(first) {
            if !part.sparse {
                continue;
            }
            match part.positions(t, self.ids(pi)?) {
                Ok(_) => {}
                Err(PlanError::Need(n)) => wants.extend(n.wants),
                Err(e) => return Err(e),
            }
        }
        if wants.is_empty() {
            return Ok(());
        }
        Err(PlanError::Need(Need { wants }))
    }

    /// Where tile `idx` is, `None` when no part holds it.
    fn locate(&self, idx: u64, t: &Tables<'_>) -> Result<Option<Loc>, PlanError> {
        for (pi, part) in self.parts.iter().enumerate() {
            let ids = self.ids(pi)?;
            let frame = match part.frame_for(idx, t, ids) {
                Err(PlanError::Need(mut need)) => {
                    // the parts after it are asked for with it
                    if let Err(e) = self.positions_from(pi + 1, t) {
                        let PlanError::Need(more) = e else {
                            return Err(e);
                        };
                        need.wants.extend(more.wants);
                    }
                    return Err(PlanError::Need(need));
                }
                got => got?,
            };
            if let Some(frame) = frame {
                let index = part.index(t, ids)?;
                let (a, n) = part.frame_range(&index, frame, self.max)?;
                return Ok(Some(Loc {
                    blob: part.blob,
                    ranges: smallvec![a..a + n],
                    codec: self.codecs[pi],
                    // a part's own frames: one of another size than the level's tiles is
                    // painted within its cells
                    size: Size {
                        w: part.tile_w,
                        h: part.tile_h,
                    },
                }));
            }
        }
        Ok(None)
    }
}

impl ChunkIndex for DicomIndex {
    fn locate_many(
        &self,
        chunks: &[u64],
        t: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> Result<(), PlanError> {
        if let Some(why) = &self.refused {
            return Err(PlanError::Fail(corrupt(
                CorruptKind::OutOfRange,
                why.clone(),
            )));
        }
        // the tables every chunk of the read misses, in one need
        let mut wants = Vec::new();
        for &idx in chunks {
            match self.locate(idx, t) {
                Ok(loc) => out.push(loc),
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

/// The groups of tiles a level's frames hold: sparse files (`TILED_SPARSE`) from their
/// per-frame positions, loaded here if no read did yet; full ones from their frame range.
/// The cells held are listed, not the grid: the header declares the grid (up to 2^31 one-pixel
/// tiles a side), the frames are what the files hold (at most 2^24 a file).
pub(super) struct DicomRegions {
    pub(super) index: Arc<DicomIndex>,
    pub(super) grid: Grid,
}

impl DataRegions for DicomRegions {
    fn regions(&self, t: &Tables<'_>) -> Result<Vec<Region>, PlanError> {
        let grid = &self.grid;
        let n = grid.cols().saturating_mul(grid.rows());
        self.index.positions_from(0, t)?;
        let mut cells = Vec::new();
        for (pi, p) in self.index.parts.iter().enumerate() {
            if p.sparse {
                let ids = self.index.ids(pi)?;
                cells.extend(p.positions(t, ids)?.keys().filter(|&&idx| idx < n));
            } else {
                let end = p.frame_offset.saturating_add(p.frames).min(n);
                cells.extend(p.frame_offset.min(end)..end);
            }
        }
        cells.sort_unstable();
        cells.dedup();
        if cells.len() as u64 == n {
            return Ok(vec![Region {
                x: 0,
                y: 0,
                width: grid.extent.w,
                height: grid.extent.h,
            }]);
        }
        Ok(sparse_grid_regions(&cells, grid))
    }
}

/// The ICC profile of the slide: the first optical path's of the largest level's first file,
/// inline or where it is in the file. One that is larger than `Limits::tag_bytes` fails when
/// it is read, as a TIFF tag's (real profiles are a few KiB to a few MiB, 13 MiB in GT450
/// slides; a crafted element claims up to 4 GiB).
pub(super) fn icc(f: &DcmFile) -> Option<IccSource> {
    match &f.icc {
        Some(Val::Bytes(_, b)) => Some(IccSource::Bytes(b.clone().into())),
        &Some(Val::Far(off, len)) => Some(IccSource::Range {
            blob: f.blob,
            range: off..off.saturating_add(len),
        }),
        _ => None,
    }
}
