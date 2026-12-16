//! The chunks of a MIRAX level: its stored images, each in one data file, and the pieces they
//! are cut into, placed on the level. A stored image is decoded once for all of its pieces.

use std::{collections::HashMap, sync::Arc};

use smallvec::SmallVec;

use crate::{
    core::{
        error::{CorruptKind, Error, corrupt},
        geom::{Point, Rect, Region, Size},
        plan::{PlanError, Tables},
        source::{BlobId, ChunkIndex, Codec, DataRegions, FrameRule, JpegColor, Loc, Placed},
    },
    formats::regions::placed_groups,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ImageFormat {
    Jpeg,
    Png,
    Bmp,
}

impl ImageFormat {
    /// The codec of a level's stored images: a frame of exactly the level's image size.
    pub(super) fn codec(self) -> Codec {
        match self {
            ImageFormat::Jpeg => Codec::Jpeg {
                tables: None,
                color: JpegColor::Auto,
                invert: false,
                frame: FrameRule::Exact,
                overwritten_absent: false,
            },
            ImageFormat::Png => Codec::Png,
            ImageFormat::Bmp => Codec::Bmp,
        }
    }
}

/// One stored image of a level.
#[derive(Clone, Copy, Debug)]
pub(super) struct Stored {
    pub(super) file: u32,
    pub(super) offset: u64,
    pub(super) len: u64,
}

/// A piece of a stored image placed on the level.
#[derive(Clone, Copy, Debug)]
pub(super) struct MTile {
    pub(super) col: i64,
    pub(super) row: i64,
    pub(super) image: u32,
    /// Source rectangle in the stored image.
    pub(super) sx: u32,
    pub(super) sy: u32,
    pub(super) sw: u32,
    pub(super) sh: u32,
    /// Destination top-left, level pixels (rounded).
    pub(super) x: i64,
    pub(super) y: i64,
}

impl MTile {
    /// The placed item of this piece: chunk = its stored image.
    pub(super) fn placed(&self) -> Placed {
        Placed {
            dst: Rect::new(self.x, self.y, self.sw, self.sh),
            src: Point {
                x: i64::from(self.sx),
                y: i64::from(self.sy),
            },
            chunk: u64::from(self.image),
        }
    }
}

/// A data file of the slide, by its number in `Slidedat.ini`.
#[derive(Clone, Debug)]
pub(super) enum DataFile {
    Open(BlobId),
    /// No image names it: not opened.
    Unused,
    /// It did not open: the reads of its images fail, the others' do not.
    Failed {
        name: String,
        not_found: bool,
        why: String,
    },
}

impl DataFile {
    pub(super) fn blob(&self) -> Option<BlobId> {
        match self {
            DataFile::Open(id) => Some(*id),
            _ => None,
        }
    }

    /// The error of a read of an image in this file.
    pub(super) fn error(&self) -> Error {
        match self {
            DataFile::Failed {
                name,
                not_found: true,
                ..
            } => Error::NotFound { path: name.clone() },
            DataFile::Failed { name, why, .. } => {
                corrupt(CorruptKind::Other, format!("MRXS: {name}: {why}"))
            }
            _ => corrupt(CorruptKind::Inconsistent, "MRXS: a data file not opened"),
        }
    }
}

/// Where a level's stored images are: chunk `i` is image `i` of the level.
pub(super) struct MiraxIndex {
    pub(super) images: Vec<Stored>,
    pub(super) files: Arc<[DataFile]>,
    /// Pixels of every stored image of the level.
    pub(super) size: Size,
}

impl ChunkIndex for MiraxIndex {
    fn locate_many(
        &self,
        chunks: &[u64],
        _: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> Result<(), PlanError> {
        for &c in chunks {
            let Some(s) = usize::try_from(c).ok().and_then(|i| self.images.get(i)) else {
                out.push(None);
                continue;
            };
            let Some(file) = usize::try_from(s.file).ok().and_then(|f| self.files.get(f)) else {
                out.push(None);
                continue;
            };
            let Some(blob) = file.blob() else {
                return Err(PlanError::Fail(file.error()));
            };
            let mut ranges = SmallVec::new();
            ranges.push(s.offset..s.offset.saturating_add(s.len));
            out.push(Some(Loc {
                blob,
                ranges,
                codec: 0,
                size: self.size,
            }));
        }
        Ok(())
    }
}

/// The data regions of a level: the groups of tiles touching on the level's grid, each the box
/// around its tiles as placed.
pub(super) struct MiraxRegions {
    pub(super) cells: Vec<(i64, i64, Region)>,
}

impl MiraxRegions {
    pub(super) fn new(tiles: &[MTile]) -> MiraxRegions {
        MiraxRegions {
            cells: tiles
                .iter()
                .map(|t| {
                    let at = Region {
                        x: t.x,
                        y: t.y,
                        width: u64::from(t.sw),
                        height: u64::from(t.sh),
                    };
                    (t.col, t.row, at)
                })
                .collect(),
        }
    }
}

impl DataRegions for MiraxRegions {
    fn regions(&self, _: &Tables<'_>) -> Result<Vec<Region>, PlanError> {
        Ok(placed_groups(&self.cells))
    }
}

/// The level's items in paint order: a later tile at the same grid cell replaces an earlier
/// one; then (row, col), so the bottom-right tile ends up on top, like OpenSlide.
pub(super) fn paint_order(tiles: &[MTile]) -> Vec<MTile> {
    let mut cells: HashMap<(i64, i64), usize> = HashMap::with_capacity(tiles.len());
    for (i, t) in tiles.iter().enumerate() {
        cells.insert((t.col, t.row), i);
    }
    let mut keep: Vec<MTile> = cells.into_values().map(|i| tiles[i]).collect();
    keep.sort_unstable_by_key(|t| (t.row, t.col));
    keep
}
