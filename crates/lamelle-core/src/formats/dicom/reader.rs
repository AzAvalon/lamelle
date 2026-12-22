//! Where the frames of a DICOM level are: in the concatenation part holding them, found through
//! the part's frame index (and its positions, for sparse files).

use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::Arc,
};

use smallvec::{SmallVec, smallvec};

use crate::{
    core::{
        cursor::wide,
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

/// The frame of each tile a sparse part holds.
type Positions = Arc<HashMap<u64, u32>>;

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

    /// The positions of each sparse part, `None` for a full one. Those not at hand are asked for in
    /// one need: asked one part after the other, each would cost a round, and a cold read of a
    /// concatenation of many parts would pass `plan_rounds`.
    fn positions(&self, t: &Tables<'_>) -> Result<Vec<Option<Positions>>, PlanError> {
        let mut out = Vec::with_capacity(self.parts.len());
        let mut wants = SmallVec::new();
        for (pi, part) in self.parts.iter().enumerate() {
            if !part.sparse {
                out.push(None);
                continue;
            }
            match part.positions(t, self.ids(pi)?) {
                Ok(at) => out.push(Some(at)),
                Err(PlanError::Need(n)) => wants.extend(n.wants),
                Err(e) => return Err(e),
            }
        }
        if wants.is_empty() {
            return Ok(out);
        }
        Err(PlanError::Need(Need { wants }))
    }

    /// The part and its frame that hold each tile of `chunks` the level has: the first part's
    /// where several do. A part is looked at once, by its frames or by the tiles still sought,
    /// whichever are fewer: a level may have thousands of parts, and a read a million tiles.
    fn held(
        &self,
        chunks: &[u64],
        t: &Tables<'_>,
    ) -> Result<HashMap<u64, (usize, u32)>, PlanError> {
        let positions = self.positions(t)?;
        let mut sought: HashSet<u64> = chunks.iter().copied().collect();
        let mut held = HashMap::with_capacity(sought.len());
        for (pi, (part, at)) in self.parts.iter().zip(&positions).enumerate() {
            if sought.is_empty() {
                break;
            }
            let frames = at.as_ref().map_or(part.frames, |at| wide(at.len()));
            if frames >= wide(sought.len()) {
                sought.retain(|&idx| {
                    let frame = match at {
                        Some(at) => at.get(&idx).copied(),
                        None => part.full_frame(idx),
                    };
                    if let Some(frame) = frame {
                        held.insert(idx, (pi, frame));
                    }
                    frame.is_none()
                });
            } else if let Some(at) = at {
                for (&idx, &frame) in at.iter() {
                    if sought.remove(&idx) {
                        held.insert(idx, (pi, frame));
                    }
                }
            } else {
                let end = part.frame_offset.saturating_add(part.frames);
                for idx in part.frame_offset..end {
                    if let Some(frame) = part.full_frame(idx)
                        && sought.remove(&idx)
                    {
                        held.insert(idx, (pi, frame));
                    }
                }
            }
        }
        Ok(held)
    }

    /// Where frame `frame` of part `pi` is.
    fn loc(&self, pi: usize, frame: u32, t: &Tables<'_>) -> Result<Loc, PlanError> {
        let part = &self.parts[pi];
        let index = part.index(t, self.ids(pi)?)?;
        let (a, n) = part.frame_range(&index, frame, self.max)?;
        Ok(Loc {
            blob: part.blob,
            ranges: smallvec![a..a + n],
            codec: self.codecs[pi],
            // a part's own frames: one of another size than the level's tiles is painted within
            // its cells
            size: Size {
                w: part.tile_w,
                h: part.tile_h,
            },
        })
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
        let held = self.held(chunks, t)?;
        // the tables every chunk of the read misses, in one need, each part's asked for once
        let mut wants = Vec::new();
        let mut asked = HashSet::new();
        for idx in chunks {
            let Some(&(pi, frame)) = held.get(idx) else {
                out.push(None);
                continue;
            };
            match self.loc(pi, frame, t) {
                Ok(loc) => out.push(Some(loc)),
                Err(PlanError::Need(n)) => {
                    if asked.insert(pi) {
                        wants.extend(n.wants);
                    }
                }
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
        let positions = self.index.positions(t)?;
        let mut cells = Vec::new();
        for (p, at) in self.index.parts.iter().zip(&positions) {
            if let Some(at) = at {
                cells.extend(at.keys().filter(|&&idx| idx < n));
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
