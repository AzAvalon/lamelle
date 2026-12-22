//! One JPEG of a VMS grid (or its map): its restart segments, located from the `.opt` offsets or
//! by scanning for restart markers, and the file ranges of a block of segments, which the
//! restart decoder joins into one JPEG frame.

use std::sync::Arc;

use bytes::Bytes;

use crate::{
    codecs::{JpegHeader, jpeg_header, jpeg_markers, max_segment_bytes},
    core::{
        cursor::wide,
        error::{CorruptKind, Result, bail, corrupt},
        plan::{PlanError, TableId, Tables},
        source::{BlobId, Ranges},
    },
    formats::OpenCtx,
};

/// Segments per decoded block (with 1x1 sampling): 4096x8 segments make 4096x256 blocks.
const BLOCK_SEGMENTS: u32 = 32;
/// Bytes read at a time when scanning for restart markers without a `.opt` bound.
const SCAN_CHUNK: u64 = 1 << 20;
/// Most bytes of one read up to the `.opt` bound: the rows of a block in one read, not a
/// recorded offset at the end of a sparse file.
const MAX_SCAN_READ: u64 = 64 << 20;
/// Most bytes of one scan piece asked for on a source with nothing at hand (held for one round,
/// [`Tables::scan_bytes`]); a quarter of [`Limits::tile_table_bytes`] at most. With the default
/// eight rounds, a JPEG of 2 GiB is scanned to its end in one read.
///
/// [`Limits::tile_table_bytes`]: crate::core::limits::Limits::tile_table_bytes
const MAX_SCAN_PIECE: u64 = 256 << 20;

/// The segment offsets of one MCU row: the start of each segment and the end of the row
/// (`across + 1` values).
type Row = Vec<u64>;

/// One JPEG of the grid (or the map).
pub(crate) struct Jpeg {
    pub(super) blob: BlobId,
    /// Its name in the slide's directory, for messages.
    pub(super) name: String,
    pub(super) len: u64,
    /// SOI .. SOS, copied into every decoded block.
    pub(super) header: Bytes,
    pub(super) h: JpegHeader,
    /// A segment: `restart_interval` MCUs of one MCU row.
    pub(super) seg_w: u32,
    pub(super) seg_h: u32,
    /// Whole segments across a row and whole MCU rows (OpenSlide's tile grid).
    pub(super) across: u32,
    pub(super) down: u32,
    /// Segments per decoded block.
    pub(super) block: u32,
    /// Offset of each MCU row's first segment from the `.opt` file (0: not given).
    pub(super) opt: Vec<u64>,
    /// The tables of its rows: `image` and `level` of their [`TableId`], the row the tag.
    pub(super) tables: (u16, u16),
}

impl Jpeg {
    pub(super) async fn open(
        cx: &OpenCtx<'_>,
        blob: BlobId,
        name: String,
        index: usize,
        block: bool,
    ) -> Result<Jpeg> {
        let len = cx.blob(blob)?.len();
        let mut want = 8u64 << 10;
        let (h, bytes) = loop {
            let b = if len == 0 {
                Bytes::new()
            } else {
                cx.read(blob, 0..want.min(len)).await?
            };
            match jpeg_header(&b)? {
                Some(h) => break (h, b),
                None if wide(b.len()) < want => {
                    bail!(Truncated, "VMS: JPEG {name} truncated")
                }
                None if want >= 1 << 20 => bail!(Other, "VMS: JPEG header over 4 MiB"),
                None => want *= 8,
            }
        };
        let components = bytes.get(h.sof + 9).copied().unwrap_or(0);
        if components != 3 {
            bail!(Other, "VMS: JPEG with {components} components");
        }
        if h.restart_interval == 0 {
            bail!(Other, "VMS: JPEG {name} has no restart markers");
        }
        let mcus_per_row = h.width.div_ceil(h.mcu_w);
        if h.restart_interval > mcus_per_row || !mcus_per_row.is_multiple_of(h.restart_interval) {
            bail!(
                Inconsistent,
                "VMS: restart interval {} for {mcus_per_row} MCUs per row",
                h.restart_interval
            );
        }
        if !h.width.is_multiple_of(h.mcu_w) {
            bail!(
                Inconsistent,
                "VMS: JPEG width {} not a multiple of its MCU",
                h.width
            );
        }
        // the interval divides the MCUs of a row: the segment is at most the image's width
        let (seg_w, seg_h) = (h.mcu_w * h.restart_interval, h.mcu_h);
        let (across, down) = (h.width / seg_w, h.height / seg_h);
        // sampling factors of every component 1x1: segments stack without changing pixels (a
        // SOF too short for three components is not)
        let sampling_1x1 = (0..3).all(|c| bytes.get(h.sof + 10 + 3 * c + 1) == Some(&0x11));
        // a grid of at most 2^20 JPEGs and the map
        let index = u32::try_from(index).unwrap_or(u32::MAX);
        Ok(Jpeg {
            blob,
            name,
            len,
            header: bytes.slice(..h.len),
            seg_w,
            seg_h,
            across,
            down,
            block: if block && sampling_1x1 {
                BLOCK_SEGMENTS
            } else {
                1
            },
            opt: Vec::new(),
            tables: ((index >> 16) as u16, (index & 0xffff) as u16),
            h,
        })
    }

    fn row_table(&self, r: u32) -> TableId {
        TableId {
            image: self.tables.0,
            level: self.tables.1,
            tag: r,
        }
    }

    /// Start of MCU row `r` from the `.opt` file, checked to follow a restart marker (as
    /// OpenSlide, a recorded offset that does not is an error, not a reason to scan). A marker
    /// of another number than the row's names another row's start: the row is scanned for.
    fn opt_start(&self, t: &Tables<'_>, r: u32) -> std::result::Result<Option<u64>, PlanError> {
        let Some(&o) = self.opt.get(r as usize).filter(|&&o| o != 0) else {
            return Ok(None);
        };
        if o < wide(self.h.len) + 2 || o >= self.len {
            return Err(PlanError::Fail(corrupt(
                CorruptKind::OutOfRange,
                format!("VMS: recorded position {o} outside {}", self.name),
            )));
        }
        let m = t.bytes(self.blob, o - 2..o)?;
        if m.len() != 2 || m[0] != 0xff || !(0xd0..=0xd7).contains(&m[1]) {
            return Err(PlanError::Fail(corrupt(
                CorruptKind::Inconsistent,
                format!(
                    "VMS: restart marker not found at recorded position {} of {}",
                    o - 2,
                    self.name
                ),
            )));
        }
        // RSTn counts segments mod 8: the one before row r ends segment r * across - 1
        let want = (u64::from(r) * u64::from(self.across)).wrapping_sub(1) % 8;
        if r > 0 && u64::from(m[1] - 0xd0) != want {
            return Ok(None);
        }
        Ok(Some(o))
    }

    /// The segments of MCU rows `r0..r1`. Rows not known yet are found by one forward scan for
    /// restart markers from the nearest known row start (a `.opt` entry or the end of a
    /// scanned row), in one read when the `.opt` gives where row `r1` starts. Each row found
    /// is kept once per slide.
    fn rows(
        &self,
        t: &Tables<'_>,
        r0: u32,
        r1: u32,
    ) -> std::result::Result<Vec<Arc<Row>>, PlanError> {
        let mut out = Vec::with_capacity(r1.saturating_sub(r0) as usize);
        for r in r0..r1 {
            match t.peek::<Row>(self.row_table(r)) {
                Some(row) => out.push(row),
                None => {
                    let found = self.scan(t, r, r1)?;
                    // rows r.. as scanned from the nearest known start
                    let skip = found.len().saturating_sub((r1 - r) as usize);
                    out.extend(found.into_iter().skip(skip));
                    break;
                }
            }
        }
        Ok(out)
    }

    /// Scans for the rows from the nearest known start before `first` up to `r1`; the rows
    /// found, from that start.
    fn scan(
        &self,
        t: &Tables<'_>,
        first: u32,
        r1: u32,
    ) -> std::result::Result<Vec<Arc<Row>>, PlanError> {
        let mut k = first;
        let start = loop {
            if k == 0 {
                break wide(self.h.len);
            }
            if let Some(v) = t.peek::<Row>(self.row_table(k - 1)) {
                break v[self.across as usize];
            }
            if let Some(o) = self.opt_start(t, k)? {
                break o;
            }
            k -= 1;
        };
        let len = self.len;
        let bound = match r1 < self.down {
            true => self
                .opt
                .get(r1 as usize)
                .copied()
                .filter(|&o| o > start && o <= len),
            false => None,
        };
        let n = self.across as usize;
        // no segment is longer: a scan that passes this many bytes without a marker gives up
        // instead of reading a sparse file to its end
        let gap = max_segment_bytes(self.seg_w, self.seg_h);
        let mut found = Vec::new();
        let mut row = k;
        let mut cur = Vec::with_capacity(n + 1);
        cur.push(start);
        let (mut pos, mut after_ff) = (start, false);
        'scan: while row < r1 {
            if pos >= len {
                // the last segment of the file may end at its end without a marker
                if row + 1 == self.down && cur.len() == n {
                    cur.push(len);
                    found.push(self.keep(t, row, cur)?);
                    return Ok(found);
                }
                return Err(PlanError::Fail(corrupt(
                    CorruptKind::Inconsistent,
                    format!(
                        "VMS: {} segments in MCU row {row} of {}, expected {n}",
                        cur.len() - 1,
                        self.name
                    ),
                )));
            }
            let want = match bound {
                Some(e) if e > pos => (e - pos).min(MAX_SCAN_READ),
                _ => SCAN_CHUNK,
            };
            // at most MAX_SCAN_READ or SCAN_CHUNK
            let end = pos + want.min(len - pos);
            let buf = match t.scan_bytes(self.blob, pos..end) {
                Ok(b) => b,
                Err(PlanError::Need(_)) => {
                    // the rows found are kept and the piece is held for one round only: the
                    // next round scans again from the last row found, here `start` or after
                    let resume = found
                        .last()
                        .map_or(start, |r: &Arc<Row>| r[self.across as usize]);
                    let piece = self.piece(t, resume, pos, bound, (row, r1));
                    return Err(t.scan_need(self.blob, pos..end, resume..resume + piece));
                }
                Err(e) => return Err(e),
            };
            for i in jpeg_markers(&buf, after_ff) {
                let next = pos + wide(i) + 1;
                cur.push(next);
                if cur.len() == n + 1 {
                    let done = std::mem::replace(&mut cur, Vec::with_capacity(n + 1));
                    found.push(self.keep(t, row, done)?);
                    row += 1;
                    if row >= r1 {
                        break 'scan;
                    }
                    cur.push(next);
                }
            }
            after_ff = buf.last() == Some(&0xff);
            pos += wide(buf.len());
            let last = cur.last().copied().unwrap_or(start);
            if pos - last > gap {
                return Err(PlanError::Fail(corrupt(
                    CorruptKind::Inconsistent,
                    format!(
                        "VMS: no restart marker in {} bytes after {last} of {}",
                        pos - last,
                        self.name
                    ),
                )));
            }
        }
        Ok(found)
    }

    /// Bytes of the scan piece to ask for from `resume` (a row start kept, at most `pos`, where
    /// the scan stopped for want of bytes), scanning for rows `rows.0..rows.1`, at most to the
    /// end of the JPEG: up to the `.opt` bound when there is one; else the most of what a
    /// proportional guess of where row `rows.1` ends, twice the last piece, and the rest of the
    /// JPEG over the rounds left, at most [`MAX_SCAN_PIECE`], in whole [`SCAN_CHUNK`]s from
    /// `resume` (the scan's reads, so the last of them is not cut by the piece's end).
    fn piece(
        &self,
        t: &Tables<'_>,
        resume: u64,
        pos: u64,
        bound: Option<u64>,
        rows: (u32, u32),
    ) -> u64 {
        let rest = self.len - resume;
        if let Some(e) = bound.filter(|&e| e > pos) {
            // the scan's read from `pos`, from `resume` on
            return (pos - resume + (e - pos).min(MAX_SCAN_READ)).min(rest);
        }
        let grown = SCAN_CHUNK.saturating_mul(1 << t.rounds().min(8));
        let even = rest.div_ceil(t.rounds_left().max(1));
        // rows `row..r1` of the rows `row..down` left, the rows taken as equally long
        let (row, r1) = rows;
        let left = u64::from(self.down.saturating_sub(row)).max(1);
        let guess =
            u128::from(rest) * u128::from(r1.saturating_sub(row) + 1) * 5 / (u128::from(left) * 4);
        let guess = u64::try_from(guess).unwrap_or(u64::MAX);
        let cap = MAX_SCAN_PIECE
            .min(t.table_bytes_limit() / 4)
            .max(SCAN_CHUNK);
        let piece = grown
            .max(even)
            .max(guess)
            .max(pos - resume + SCAN_CHUNK)
            .min(cap);
        piece
            .div_ceil(SCAN_CHUNK)
            .saturating_mul(SCAN_CHUNK)
            .min(rest)
    }

    /// Keeps row `r`'s offsets for the slide; the row.
    fn keep(&self, t: &Tables<'_>, r: u32, row: Row) -> std::result::Result<Arc<Row>, PlanError> {
        let weight = row.len().saturating_mul(8);
        t.parsed::<Row>(self.row_table(r), move |_| Ok((row, weight)))
    }

    /// File ranges of the segments of column `c`, rows `r0..r0 + k`.
    pub(super) fn block_ranges(
        &self,
        t: &Tables<'_>,
        c: u32,
        r0: u32,
        k: u32,
    ) -> std::result::Result<Ranges, PlanError> {
        let rows = self.rows(t, r0, r0.saturating_add(k))?;
        let mut out = Ranges::new();
        for row in &rows {
            let (Some(&a), Some(&b)) = (row.get(c as usize), row.get(c as usize + 1)) else {
                return Err(PlanError::Fail(corrupt(
                    CorruptKind::Inconsistent,
                    "VMS: MCU row not found",
                )));
            };
            match out.last_mut() {
                Some(last) if last.end == a => last.end = b,
                _ => out.push(a..b),
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        ops::Range,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::*;
    use crate::{
        codecs::jpeg_header,
        core::{
            chunk::SlideId,
            cursor::saturating_usize,
            io::{Access, Blob, BoxFut, Version},
            limits::Limits,
            plan::MetaCache,
        },
    };

    /// A file of `len` zero bytes that holds nothing (a sparse file, or with `at_hand` false,
    /// one on a store), counting the bytes it hands out.
    struct Holes {
        len: u64,
        at_hand: bool,
        read: AtomicU64,
    }

    impl Blob for Holes {
        fn len(&self) -> u64 {
            self.len
        }

        fn version(&self) -> Option<Version> {
            None
        }

        fn try_get(&self, r: Range<u64>) -> Option<Bytes> {
            // past 128 MiB handed out, nothing more: a scan that does not stop asks for more
            // instead of reading the terabyte
            let n = r.end - r.start;
            if !self.at_hand || self.read.load(Ordering::Relaxed) + n > 128 << 20 {
                return None;
            }
            self.read.fetch_add(n, Ordering::Relaxed);
            Some(Bytes::from(vec![0; saturating_usize(n)]))
        }

        fn get<'a>(&'a self, _: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
            Box::pin(std::future::ready(Err(corrupt(
                CorruptKind::Other,
                "no fetch in a plan",
            ))))
        }
    }

    /// A test JPEG header: 32x16, 3 components 1x1, restart interval 2 MCUs
    /// (segments 16x8, two per row).
    fn header() -> Vec<u8> {
        let mut b = vec![0xff, 0xd8, 0xff, 0xdd, 0, 4, 0, 2];
        b.extend_from_slice(&[
            0xff, 0xc0, 0, 17, 8, 0, 16, 0, 32, 3, 1, 0x11, 0, 2, 0x11, 1, 3, 0x11, 1,
        ]);
        b.extend_from_slice(&[0xff, 0xda, 0, 12, 3, 1, 0, 2, 0x11, 3, 0x11, 0, 63, 0]);
        b
    }

    /// The JPEG of [`header`] as [`Jpeg::open`] makes it, blob 0 of `len` bytes.
    fn jpeg(len: u64, opt: Vec<u64>) -> Jpeg {
        let b = header();
        let h = jpeg_header(&b).unwrap().unwrap();
        Jpeg {
            blob: BlobId(0),
            name: "holes.jpg".into(),
            len,
            header: Bytes::from(b[..h.len].to_vec()),
            seg_w: 16,
            seg_h: 8,
            across: 2,
            down: 2,
            block: BLOCK_SEGMENTS,
            opt,
            tables: (0, 0),
            h,
        }
    }

    /// A level of 1000 JPEGs of 2^26 blocks each: counted no further than asked.
    #[test]
    fn blocks_are_counted_up_to_a_bound() {
        let jpegs = [Jpeg {
            across: 1 << 13,
            down: 1 << 13,
            block: 1,
            ..jpeg(0, Vec::new())
        }];
        let level = super::super::reader::VmsLevel {
            grid: vec![0; 1000],
            cols: 1,
            across0: 1 << 13,
            down0: 1 << 13,
            tiles_across: 1 << 13,
            tiles_down: 1000 << 13,
            denom: 1,
        };
        assert_eq!(level.block_count(&jpegs, 5000), 5001);
    }

    /// The header, then a terabyte of zeros; the scan gives up after its
    /// first read (64 MiB at most) instead of reading the file's length, with or without a `.opt`
    /// bound at the end of the file. On a store, it asks for a piece, not the file.
    #[test]
    fn a_scan_stops_where_no_segment_could_reach() {
        let h = wide(header().len());
        for opt in [vec![], vec![h, (1 << 40) - 1]] {
            for at_hand in [true, false] {
                let file = Arc::new(Holes {
                    len: 1 << 40,
                    at_hand,
                    read: AtomicU64::new(0),
                });
                let blobs: Vec<Arc<dyn Blob>> = vec![file.clone()];
                let cache = MetaCache::new(1 << 30);
                let limits = Limits::default();
                let t = Tables::new(&blobs, &cache, SlideId(1), &limits);
                let j = jpeg(1 << 40, opt.clone());
                match (j.block_ranges(&t, 0, 0, 1), at_hand) {
                    (Err(PlanError::Fail(e)), true) => {
                        let e = e.to_string();
                        assert!(e.contains("no restart marker"), "{e}");
                        assert!(file.read.load(Ordering::Relaxed) <= 64 << 20);
                    }
                    (Err(PlanError::Need(n)), false) => {
                        let asked: u64 = n.wants.iter().map(|(_, r)| r.end - r.start).sum();
                        assert!(asked <= MAX_SCAN_PIECE, "{:?}", n.wants);
                    }
                    (Err(PlanError::Fail(e)), false) => panic!("{opt:?}: {e}"),
                    (Err(PlanError::Need(n)), true) => panic!("{opt:?}: need {:?}", n.wants),
                    (Err(PlanError::Wait(w)), _) => panic!("{opt:?}: {w:?}"),
                    (Ok(r), _) => panic!("{opt:?}: {r:?}"),
                }
            }
        }
    }
}
