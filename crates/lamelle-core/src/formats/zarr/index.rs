//! Where the chunks of a level are: in which file, and where its shard's index says.

use std::ops::Range;

use bytes::Bytes;

use crate::core::{
    cursor::saturating_usize,
    error::{CorruptKind, Feature, Limit, Result, corrupt, exceeded, unsupported},
    geom::{Grid, Rect, Size},
    plan::{Need, PlanError, Tables},
    source::{BlobId, ChunkIndex, Container, Loc, Ranges},
};

use super::{
    files::{MAX_READ_FILES, RECORD_HEAD, data_at, record_at},
    level::Array,
};

/// The offset and the length, in the index of a shard, of a chunk that is not stored.
const NOT_STORED: [u8; 16] = [0xff; 16];

/// The chunks of a level, one of each colour for a tile when the array stores colours apart.
pub(super) struct LevelIndex {
    pub blob: BlobId,
    /// The number of the level's first file.
    pub first: u64,
    /// Chunks across the level.
    pub cols: u64,
    pub array: Array,
    /// The most bytes of a stored chunk.
    pub most: u64,
}

impl LevelIndex {
    /// The files of a read, each looked at once: the record of the last one is at hand.
    fn record(
        &self,
        file: u64,
        last: &mut Option<(u64, Bytes)>,
        tables: &Tables<'_>,
    ) -> std::result::Result<Bytes, PlanError> {
        if let Some((n, record)) = last
            && *n == file
        {
            return Ok(record.clone());
        }
        let range = record_at(self.first + file, self.array.index.as_ref());
        let record = tables.bytes(self.blob, range)?;
        *last = Some((file, record.clone()));
        Ok(record)
    }

    /// Where the chunk `inner` of a file is in it, from the file's record; `None` when it is not
    /// stored.
    fn stored(&self, record: &[u8], inner: u64) -> Result<Option<Range<u64>>> {
        let damaged = |detail: String| corrupt(CorruptKind::OutOfRange, detail);
        let short = || damaged("Zarr: a file record cut short".into());
        let (head, entries) = record
            .split_first_chunk::<RECORD_HEAD>()
            .ok_or_else(short)?;
        let Some(file_len) = u64::from_le_bytes(*head).checked_sub(1) else {
            return Ok(None);
        };
        let (start, len) = match self.array.index {
            None => (0, file_len),
            Some(_) => {
                let (entries, _) = entries.as_chunks::<16>();
                let entry = entries.get(saturating_usize(inner)).ok_or_else(short)?;
                if *entry == NOT_STORED {
                    return Ok(None);
                }
                let [offset, len] = [0, 8].map(|at| {
                    let mut v = [0; 8];
                    v.copy_from_slice(&entry[at..at + 8]);
                    u64::from_le_bytes(v)
                });
                (offset, len)
            }
        };
        let end = start.checked_add(len).filter(|&end| end <= file_len);
        let Some(end) = end else {
            return Err(damaged(format!(
                "Zarr: a chunk of {len} bytes at {start}, past the end of its shard ({file_len})"
            )));
        };
        if len == 0 {
            return Err(damaged("Zarr: a chunk of no bytes".into()));
        }
        if len > self.most {
            return Err(exceeded(Limit::TileBytes, len, self.most));
        }
        if let Some(want) = self.array.stored.filter(|&want| want != len) {
            return Err(damaged(format!(
                "Zarr: a chunk of {len} bytes of samples, not {want}"
            )));
        }
        Ok(Some(start..end))
    }
}

impl ChunkIndex for LevelIndex {
    fn locate_many(
        &self,
        chunks: &[u64],
        t: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError> {
        let planes = if self.array.colors == 1 { 3 } else { 1 };
        // every record that is missing is asked for at once
        let mut wants = Need {
            wants: smallvec::SmallVec::new(),
        };
        let first = out.len();
        let mut last = None;
        for &chunk in chunks {
            let (y, x) = (chunk / self.cols, chunk % self.cols);
            let mut ranges = Ranges::new();
            let mut is_stored = false;
            for c in 0..planes {
                let (file, inner) = self.array.place(y, x, c);
                let record = match self.record(file, &mut last, t) {
                    Ok(record) => record,
                    Err(PlanError::Need(need)) => {
                        wants.wants.extend(need.wants);
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                let found = self.stored(&record, inner).map_err(PlanError::Fail)?;
                is_stored |= found.is_some();
                // a colour that is not stored has no bytes: its codec gives the fill value
                let within = found.unwrap_or(0..0);
                ranges.push(data_at(self.first + file, &within));
            }
            out.push(is_stored.then(|| Loc {
                blob: self.blob,
                ranges,
                codec: 0,
                size: self.array.tile,
            }));
        }
        if wants.wants.is_empty() {
            return Ok(());
        }
        out.truncate(first);
        // chunks of one shard ask for one record
        wants.wants.sort_unstable_by_key(|(_, r)| r.start);
        wants.wants.dedup();
        Err(PlanError::Need(wants))
    }

    /// Counts the files of the chunks of the read, which the storage is asked for one by one.
    fn check_read(&self, grid: &Grid, rect: Rect) -> Result<()> {
        let Some((cols, rows)) = grid.touched(rect) else {
            return Ok(());
        };
        let in_file = self.array.in_file;
        let across = cols.end.div_ceil(in_file.x) - cols.start / in_file.x;
        let down = rows.end.div_ceil(in_file.y) - rows.start / in_file.y;
        let files = across
            .saturating_mul(down)
            .saturating_mul(self.array.files.c);
        if files <= MAX_READ_FILES {
            return Ok(());
        }
        let detail = format!(
            "a read of {files} files, more than the {MAX_READ_FILES} one read may ask for: it \
             takes an image with a pyramid, larger chunks or shards, or a smaller read"
        );
        Err(unsupported(Container::Zarr, Feature::Layout(detail.into())))
    }

    /// Every chunk is stored whole.
    fn sized(&self, _: u64) -> Option<(u16, Size)> {
        Some((0, self.array.tile))
    }
}
