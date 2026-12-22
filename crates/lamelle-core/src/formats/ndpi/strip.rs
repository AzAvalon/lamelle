//! One NDPI level as stored: a strip holding one JPEG, cut into restart segments. Where each
//! segment starts (McuStarts tags, or a scan for restart markers), and the file ranges of a
//! block of segments, which the restart decoder joins into one JPEG frame.

use std::{ops::Range, sync::Arc};

use bytes::Bytes;
use smallvec::SmallVec;

use crate::{
    codecs::{JpegHeader, jpeg_header, jpeg_markers, max_segment_bytes},
    core::{
        cursor::{saturating_usize, wide},
        error::{CorruptKind, Result, bail, corrupt},
        geom::Size,
        io::{Access, Blob, read},
        limits::Limits,
        log,
        plan::{Need, PlanError, TableId, Tables},
        source::{BlobId, Ranges},
    },
    formats::tiff::{Endian, Ifd, IntArray, Tiff, tag},
};

pub(super) const MCU_STARTS: u16 = 65426;
const MCU_STARTS_HIGH: u16 = 65432;

/// Most restart-marker segments in a strip: the real ones hold up to about 370 000 (a level 0
/// of 109 440 x 52 224 pixels).
const MAX_SEGMENTS: u64 = 1 << 26;
/// Bytes scanned at a time for restart markers, from the start of the entropy-coded data: a
/// scan that finds none for longer than a segment can be gives up at
/// the end of such a chunk.
const SCAN_CHUNK: u64 = 4 << 20;
/// Most chunks a scan asks for in one round, on a source with nothing at hand; fewer when
/// [`Limits::tile_table_bytes`] is small (an eighth of it at most).
const SCAN_ROUND_CHUNKS: u64 = 16;

/// Entries of the segment offsets between two rows of a block that are read with it: the real
/// strips have fewer segments a row (57 at a level 0 of 109 440 pixels), so a block is one
/// small read. Past it each row's entries are read alone: a row may declare 2^26 segments, and
/// a block of several would read hundreds of MiB to use a few offsets.
const NEAR_ENTRIES: u32 = 1024;

/// What the scan of a strip found in one [`SCAN_CHUNK`], kept as a table while the scan waits
/// for the bytes of the next chunks: a scan over a source with nothing at hand resumes from
/// these, without the bytes it read before.
struct ScanChunk {
    /// Segment starts found before the chunk (the start of the entropy-coded data counts).
    before: usize,
    /// The segment starts found in it.
    starts: Vec<u64>,
    /// Whether its last byte is 0xFF (a marker may straddle two chunks).
    after_ff: bool,
}

/// One native level: a strip holding one JPEG.
pub(super) struct Strip {
    pub(super) ifd: usize,
    pub(super) offset: u64,
    pub(super) len: u64,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) header: Bytes,
    pub(super) h: JpegHeader,
    /// Restart segments per row and column (1 x 1 without restart markers).
    pub(super) segs_x: u32,
    pub(super) segs_y: u32,
    pub(super) seg_w: u32,
    pub(super) seg_h: u32,
    /// Where the offsets of the segments come from.
    pub(super) source: Starts,
}

/// Where a strip's segment offsets come from.
pub(super) enum Starts {
    /// One segment: the whole scan.
    Single,
    /// The McuStarts (and McuStartsHigh) tags: each block reads the few entries it needs, so
    /// no read waits for the whole table (millions of entries at level 0) to be parsed.
    Tags { low: Values, high: Option<Values> },
    /// No usable tags: the strip is scanned for restart markers.
    Scan,
}

/// Where the values of a McuStarts tag are: in its entry, or a range of the file.
pub(super) struct Values {
    array: IntArray,
    /// Bytes a value.
    size: u64,
    endian: Endian,
}

impl Values {
    /// Values `first..first + count` into `out`.
    fn get(
        &self,
        t: &Tables<'_>,
        blob: BlobId,
        first: u64,
        count: u64,
        out: &mut Vec<u64>,
    ) -> std::result::Result<(), PlanError> {
        match &self.array {
            IntArray::Inline(v) => {
                let got = usize::try_from(first)
                    .ok()
                    .zip(usize::try_from(first.saturating_add(count)).ok())
                    .and_then(|(a, b)| v.get(a..b))
                    .ok_or_else(|| {
                        PlanError::Fail(corrupt(
                            CorruptKind::OutOfRange,
                            format!("McuStarts values {first}+{count} of {}", v.len()),
                        ))
                    })?;
                out.extend_from_slice(got);
            }
            IntArray::At { range, typ } => {
                let at = first
                    .checked_mul(self.size)
                    .and_then(|a| range.start.checked_add(a));
                let end = count
                    .checked_mul(self.size)
                    .zip(at)
                    .and_then(|(n, a)| a.checked_add(n));
                let (Some(at), Some(end)) = (at, end) else {
                    return Err(PlanError::Fail(corrupt(
                        CorruptKind::OutOfRange,
                        format!("McuStarts values {first}+{count} past the end of a file"),
                    )));
                };
                if end > range.end {
                    return Err(PlanError::Fail(corrupt(
                        CorruptKind::OutOfRange,
                        format!("McuStarts values {first}+{count} past the tag's values"),
                    )));
                }
                let bytes = t.bytes(blob, at..end)?;
                self.endian.ints_into(*typ, &bytes, out);
            }
        }
        Ok(())
    }
}

/// Bytes `at..at + n` of `blob`, fewer when the blob ends first; a start past its end is an
/// error.
async fn read_upto(blob: &dyn Blob, at: u64, n: u64) -> Result<Bytes> {
    let len = blob.len();
    if at >= len {
        bail!(
            OutOfRange,
            "read at {at} past the end of a file of {len} bytes"
        );
    }
    let end = at.saturating_add(n).min(len);
    if at >= end {
        return Ok(Bytes::new());
    }
    read(blob, at..end, Access::Metadata).await
}

impl Strip {
    pub(super) async fn new(
        tiff: &Tiff,
        blob: &dyn Blob,
        ifd: usize,
        limits: &Limits,
    ) -> Result<Strip> {
        let d = &tiff.ifds[ifd];
        let offsets = tiff
            .u64s(blob, d, tag::STRIP_OFFSETS)
            .await?
            .unwrap_or_default();
        let counts = tiff
            .u64s(blob, d, tag::STRIP_BYTE_COUNTS)
            .await?
            .unwrap_or_default();
        if offsets.len() != 1 || counts.len() != 1 {
            bail!(Other, "NDPI directory {ifd}: {} strips", offsets.len());
        }
        let (offset, len) = (offsets[0], counts[0]);
        if offset.checked_add(len).is_none() {
            bail!(
                OutOfRange,
                "NDPI directory {ifd}: strip of {len} bytes at {offset}"
            );
        }
        let mut n: u64 = 64 << 10;
        let (header, h) = loop {
            let b = read_upto(blob, offset, n.min(len)).await?;
            match jpeg_header(&b)? {
                Some(h) => {
                    // the header is kept with the bytes read for it
                    tiff.charge_tag_bytes(wide(b.len()))?;
                    break (b.slice(..h.len), h);
                }
                None if n < len && n < 16 << 20 => n *= 4,
                None => bail!(Truncated, "NDPI directory {ifd}: no JPEG scan"),
            }
        };
        let tw: u32 = tiff.int(d, tag::IMAGE_WIDTH, 0)?;
        let th: u32 = tiff.int(d, tag::IMAGE_LENGTH, 0)?;
        let (width, height) = if h.restart_interval == 0 && h.width > 0 && h.height > 0 {
            (h.width, h.height)
        } else {
            (tw, th)
        };
        if width == 0 || height == 0 {
            bail!(Other, "NDPI directory {ifd}: empty image");
        }
        let (segs_x, segs_y, seg_w, seg_h) = if h.restart_interval == 0 {
            if u64::from(width) * u64::from(height) > limits.decode_pixels {
                bail!(
                    Other,
                    "NDPI directory {ifd}: {width}x{height} JPEG without restart markers"
                );
            }
            (1, 1, width, height)
        } else {
            let ri = h.restart_interval;
            let mcus_per_row = width.div_ceil(h.mcu_w);
            if ri > mcus_per_row || !mcus_per_row.is_multiple_of(ri) {
                bail!(
                    Inconsistent,
                    "NDPI directory {ifd}: restart interval {ri} does not divide {mcus_per_row} MCUs"
                );
            }
            let Some(seg_w) = h.mcu_w.checked_mul(ri) else {
                bail!(
                    OutOfRange,
                    "NDPI directory {ifd}: restart interval {ri} of {} pixels",
                    h.mcu_w
                );
            };
            (mcus_per_row / ri, height.div_ceil(h.mcu_h), seg_w, h.mcu_h)
        };
        // every segment ends with a 2-byte marker: more than that fit in the strip is a lie (and
        // the scan for restart markers allocates an offset per segment); the strip's length
        // alone does not bound them (a sparse file can be any length)
        let segs = u64::from(segs_x) * u64::from(segs_y);
        if segs > len / 2 + 1 || segs > MAX_SEGMENTS {
            bail!(
                Inconsistent,
                "NDPI directory {ifd}: {segs_x}x{segs_y} segments in {len} bytes"
            );
        }
        Ok(Strip {
            ifd,
            offset,
            len,
            width,
            height,
            header,
            h,
            segs_x,
            segs_y,
            seg_w,
            seg_h,
            source: Starts::Single,
        }
        .with_source(tiff, d))
    }

    /// Picks the source of the segment offsets (from the tag entries, without reading them).
    fn with_source(mut self, tiff: &Tiff, d: &Ifd) -> Strip {
        let n = wide(self.segments());
        let values = |t: u16| {
            let e = tiff.entry(d, t).filter(|e| e.count == n)?;
            let array = tiff.endian.int_array(&e, n).ok()?;
            let size = match &array {
                IntArray::Inline(_) => 0,
                IntArray::At { range, .. } => (range.end - range.start) / n,
            };
            Some(Values {
                array,
                size,
                endian: tiff.endian,
            })
        };
        self.source = if n == 1 {
            Starts::Single
        } else {
            let high = tiff
                .entry(d, MCU_STARTS_HIGH)
                .map(|_| values(MCU_STARTS_HIGH));
            match (values(MCU_STARTS), high) {
                (Some(low), None) => Starts::Tags { low, high: None },
                (Some(low), Some(Some(high))) => Starts::Tags {
                    low,
                    high: Some(high),
                },
                _ => Starts::Scan,
            }
        };
        self
    }

    /// Segments of the strip (at most [`MAX_SEGMENTS`]).
    pub(super) fn segments(&self) -> usize {
        saturating_usize(u64::from(self.segs_x) * u64::from(self.segs_y))
    }

    /// Where the entropy-coded data starts and the strip ends.
    fn span(&self) -> (u64, u64) {
        // the header is a prefix of the strip and the strip's end does not wrap (checked at
        // open)
        (
            self.offset.saturating_add(wide(self.h.len)),
            self.offset.saturating_add(self.len),
        )
    }

    /// Offsets of segments `first..=first + count` into `v` (`count + 1` values; segment `i`
    /// spans `[v[i], v[i + 1])`, the last value of the strip being its end).
    fn bounds(
        &self,
        t: &Tables<'_>,
        blob: BlobId,
        table: TableId,
        first: usize,
        count: usize,
        v: &mut Vec<u64>,
    ) -> std::result::Result<(), PlanError> {
        v.clear();
        let n = self.segments();
        if first.checked_add(count).is_none_or(|end| end > n) {
            return Err(PlanError::Fail(corrupt(
                CorruptKind::OutOfRange,
                format!(
                    "NDPI directory {}: segments {first}+{count} of {n}",
                    self.ifd
                ),
            )));
        }
        let (start, end) = self.span();
        let Starts::Tags { low, high } = &self.source else {
            if matches!(self.source, Starts::Single) {
                v.extend([start, end]);
            } else {
                v.extend_from_slice(&self.scanned(t, blob, table)?[first..=first + count]);
            }
            return Ok(());
        };
        if !self.tag_bounds(low, high.as_ref(), t, blob, first, count, v)? {
            // inconsistent tags: fall back to the markers
            v.clear();
            v.extend_from_slice(&self.scanned(t, blob, table)?[first..=first + count]);
        }
        Ok(())
    }

    /// The offsets [`Strip::bounds`] gives, from the McuStarts tags `low` and `high`; `false`
    /// when they are inconsistent (not increasing, or outside the strip).
    #[allow(clippy::too_many_arguments)]
    fn tag_bounds(
        &self,
        low: &Values,
        high: Option<&Values>,
        t: &Tables<'_>,
        blob: BlobId,
        first: usize,
        count: usize,
        v: &mut Vec<u64>,
    ) -> std::result::Result<bool, PlanError> {
        let n = self.segments();
        let (start, end) = self.span();
        // tag entries 1..n hold segment starts relative to the strip (entry 0 is the scan start)
        let (a, b) = (first.max(1), (first + count).min(n - 1));
        let (mut lo, mut hi) = (Vec::new(), Vec::new());
        if a <= b {
            let len = wide(b - a + 1);
            let got_lo = low.get(t, blob, wide(a), len, &mut lo);
            let got_hi = match high {
                Some(h) => h.get(t, blob, wide(a), len, &mut hi),
                None => Ok(()),
            };
            joined(got_lo, got_hi)?;
        }
        v.clear();
        v.extend((first..=first + count).map(|i| match i {
            0 => start,
            i if i == n => end,
            i => {
                let k = i - a;
                // wrapping tags land past the end: the check below refuses them
                let rel = lo[k] | hi.get(k).copied().unwrap_or(0).checked_shl(32).unwrap_or(0);
                self.offset.saturating_add(rel)
            }
        }));
        Ok(v.windows(2).all(|w| w[0] < w[1]) && v[0] >= start && v[count] <= end)
    }

    /// Every segment offset, from a scan of the strip for restart markers, once per slide.
    fn scanned(
        &self,
        t: &Tables<'_>,
        blob: BlobId,
        table: TableId,
    ) -> std::result::Result<Arc<Vec<u64>>, PlanError> {
        t.parsed::<Vec<u64>>(table, |t| {
            let n = self.segments();
            log::debug!("NDPI: no usable McuStarts, scanning the strip for {n} restart markers");
            // an offset a segment, plus the end, against the slide's table bytes before the
            // scan allocates them
            let weight = wide(n).saturating_add(1).saturating_mul(8);
            t.within(weight)?;
            let s = self.scan(n, t, blob, table)?;
            Ok((s, saturating_usize(weight)))
        })
    }

    /// Finds the segment boundaries by scanning the strip's entropy-coded data for restart
    /// markers, [`SCAN_CHUNK`] bytes at a time, each taken from `t` as a scan
    /// ([`Tables::scan_bytes`]).
    ///
    /// A segment holds `seg_w` x `seg_h` pixels: its entropy-coded bytes cannot exceed
    /// [`max_segment_bytes`], so the scan stops once that many bytes pass without a marker,
    /// instead of reading the strip's whole length (which a sparse file makes any size).
    ///
    /// When a chunk is not at hand, what the chunks scanned so far found is kept (a
    /// [`ScanChunk`] table each) and the next chunks are asked for in one piece. The executor
    /// holds that piece for one round only and keeps none of its bytes: the scan resumes from
    /// the chunks kept, so its memory is one piece and the offsets, whatever the strip's length,
    /// and its rounds only move forward (they are not charged against `plan_rounds`).
    fn scan(
        &self,
        n: usize,
        t: &Tables<'_>,
        blob: BlobId,
        table: TableId,
    ) -> std::result::Result<Vec<u64>, PlanError> {
        // grown as markers are found: `n` comes from the header, the markers from the file
        let mut s = Vec::with_capacity(n.saturating_add(1).min(1 << 16));
        let (start, end) = self.span();
        let gap = max_segment_bytes(self.seg_w, self.seg_h);
        s.push(start);
        let mut after_ff = false;
        // the chunks scanned by this call: (chunk, segment starts before it, after its last)
        let mut fresh: Vec<(u64, usize, usize, bool)> = Vec::new();
        let mut k = 0u64;
        while s.len() < n {
            let pos = start.saturating_add(k.saturating_mul(SCAN_CHUNK));
            if pos >= end {
                break;
            }
            let id = chunk_table(table, k, self.ifd)?;
            if let Some(c) = t
                .peek::<ScanChunk>(id)
                .filter(|c| c.before == s.len() && c.starts.len() <= n - s.len())
            {
                s.extend_from_slice(&c.starts);
                after_ff = c.after_ff;
                k += 1;
                continue;
            }
            let stop = pos.saturating_add(SCAN_CHUNK).min(end);
            let buf = match t.scan_bytes(blob, pos..stop) {
                Ok(b) => b,
                Err(PlanError::Need(_)) => {
                    self.keep(t, table, &s, &fresh)?;
                    let chunks =
                        (t.table_bytes_limit() / 8 / SCAN_CHUNK).clamp(1, SCAN_ROUND_CHUNKS);
                    let piece = pos..pos.saturating_add(chunks * SCAN_CHUNK).min(end);
                    return Err(t.scan_need(blob, pos..stop, piece));
                }
                Err(e) => return Err(e),
            };
            if wide(buf.len()) != stop - pos {
                return Err(PlanError::Fail(corrupt(
                    CorruptKind::Truncated,
                    format!(
                        "NDPI directory {}: {} bytes of the strip at {pos}, {} asked",
                        self.ifd,
                        buf.len(),
                        stop - pos
                    ),
                )));
            }
            let before = s.len();
            // restart markers only (EOI ends the strip)
            for i in jpeg_markers(&buf, after_ff).filter(|&i| buf[i] != 0xd9) {
                s.push(pos + wide(i) + 1);
                if s.len() == n {
                    break;
                }
            }
            after_ff = buf.last() == Some(&0xff);
            fresh.push((k, before, s.len(), after_ff));
            let last = s[s.len() - 1];
            if s.len() < n && stop - last > gap {
                return Err(PlanError::Fail(corrupt(
                    CorruptKind::Inconsistent,
                    format!(
                        "NDPI directory {}: no restart marker in {} bytes after segment {}",
                        self.ifd,
                        stop - last,
                        s.len() - 1
                    ),
                )));
            }
            k += 1;
        }
        if s.len() != n {
            return Err(PlanError::Fail(corrupt(
                CorruptKind::Inconsistent,
                format!(
                    "NDPI directory {}: found {} restart segments, expected {n}",
                    self.ifd,
                    s.len()
                ),
            )));
        }
        s.push(end);
        Ok(s)
    }

    /// Keeps what the chunks `fresh` of a scan found (their segment starts in `s`), for the scan
    /// to resume from when their bytes are gone.
    fn keep(
        &self,
        t: &Tables<'_>,
        table: TableId,
        s: &[u64],
        fresh: &[(u64, usize, usize, bool)],
    ) -> std::result::Result<(), PlanError> {
        for &(k, before, after, after_ff) in fresh {
            let starts = s.get(before..after).unwrap_or_default().to_vec();
            let weight = starts.len().saturating_mul(8).saturating_add(32);
            t.parsed::<ScanChunk>(chunk_table(table, k, self.ifd)?, move |_| {
                Ok((
                    ScanChunk {
                        before,
                        starts,
                        after_ff,
                    },
                    weight,
                ))
            })?;
        }
        Ok(())
    }

    /// The file ranges and the frame of the block of segments [c0, c0+kx) x [r0, r0+ky): per
    /// segment row, kx consecutive segments; rows that follow each other in the file merged.
    /// The block is clipped to the strip's segments.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn block(
        &self,
        t: &Tables<'_>,
        blob: BlobId,
        table: TableId,
        c0: u32,
        r0: u32,
        kx: u32,
        ky: u32,
    ) -> std::result::Result<(Ranges, Size), PlanError> {
        if c0 >= self.segs_x || r0 >= self.segs_y {
            return Err(PlanError::Fail(corrupt(
                CorruptKind::OutOfRange,
                format!(
                    "NDPI directory {}: block at segment ({c0}, {r0}) of {}x{}",
                    self.ifd, self.segs_x, self.segs_y
                ),
            )));
        }
        let kx = kx.min(self.segs_x - c0);
        let ky = ky.min(self.segs_y - r0);
        // within the strip's segments, at most MAX_SEGMENTS
        let sx = self.segs_x as usize;
        let index = |c: u32, r: u32| r as usize * sx + c as usize;
        let mut ranges = Ranges::new();
        let mut v = Vec::new();
        let far = self.segs_x - kx > NEAR_ENTRIES;
        match &self.source {
            Starts::Tags { low, high } if far => {
                // the entries every row misses, in one need
                let mut wants = SmallVec::new();
                let mut sound = true;
                for r in r0..r0 + ky {
                    let first = index(c0, r);
                    match self.tag_bounds(low, high.as_ref(), t, blob, first, kx as usize, &mut v) {
                        Ok(rising) => {
                            sound &= rising && ranges.last().is_none_or(|above| above.end <= v[0]);
                            self.row_ranges(&v, first, c0, r, kx, 1, &mut ranges);
                        }
                        Err(PlanError::Need(n)) => wants.extend(n.wants),
                        Err(e) => return Err(e),
                    }
                }
                if !wants.is_empty() {
                    return Err(PlanError::Need(Need { wants }));
                }
                if !sound {
                    // inconsistent tags: fall back to the markers
                    ranges.clear();
                    let starts = self.scanned(t, blob, table)?;
                    self.row_ranges(&starts, 0, c0, r0, kx, ky, &mut ranges);
                }
            }
            Starts::Scan if far => {
                let starts = self.scanned(t, blob, table)?;
                self.row_ranges(&starts, 0, c0, r0, kx, ky, &mut ranges);
            }
            _ => {
                let first = index(c0, r0);
                let last = index(c0 + kx, r0 + ky - 1);
                self.bounds(t, blob, table, first, last - first, &mut v)?;
                self.row_ranges(&v, first, c0, r0, kx, ky, &mut ranges);
            }
        }
        let w = if self.segs_x == 1 && self.h.restart_interval == 0 {
            self.width
        } else {
            kx.saturating_mul(self.seg_w)
        };
        let h = ky
            .saturating_mul(self.seg_h)
            .min(self.height - r0 * self.seg_h);
        Ok((ranges, Size { w, h }))
    }
}

impl Strip {
    /// Adds to `ranges`, per segment row of a block, its file range; rows that follow each other
    /// in the file merged. `starts` holds the offsets of segments `base..`.
    #[allow(clippy::too_many_arguments)]
    fn row_ranges(
        &self,
        starts: &[u64],
        base: usize,
        c0: u32,
        r0: u32,
        kx: u32,
        ky: u32,
        ranges: &mut Ranges,
    ) {
        for r in r0..r0 + ky {
            let i = r as usize * self.segs_x as usize + c0 as usize - base;
            let (a, b) = (starts[i], starts[i + kx as usize]);
            match ranges.last_mut() {
                Some(last) if last.end == a => last.end = b,
                _ => ranges.push(a..b),
            }
        }
    }
}

/// The table of chunk `k` of the scan of the strip whose offsets are `table`.
fn chunk_table(table: TableId, k: u64, ifd: usize) -> std::result::Result<TableId, PlanError> {
    let tag = u32::try_from(k).map_err(|_| {
        PlanError::Fail(corrupt(
            CorruptKind::OutOfRange,
            format!("NDPI directory {ifd}: a strip too long to scan"),
        ))
    })?;
    Ok(TableId { tag, ..table })
}

/// Two table reads of one round: both needs in one, or the first failure.
fn joined(
    a: std::result::Result<(), PlanError>,
    b: std::result::Result<(), PlanError>,
) -> std::result::Result<(), PlanError> {
    match (a, b) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(PlanError::Need(a)), Err(PlanError::Need(b))) => {
            let mut wants = a.wants;
            wants.extend(b.wants);
            Err(PlanError::Need(Need { wants }))
        }
        (Err(e), _) | (_, Err(e)) => Err(e),
    }
}

/// Ranges of a need, sorted, those that overlap or touch merged.
pub(super) fn merged(mut wants: Vec<(BlobId, Range<u64>)>) -> Vec<(BlobId, Range<u64>)> {
    wants.sort_by_key(|(b, r)| (b.0, r.start, r.end));
    let mut out: Vec<(BlobId, Range<u64>)> = Vec::with_capacity(wants.len());
    for (b, r) in wants {
        match out.last_mut() {
            Some((lb, lr)) if *lb == b && r.start <= lr.end => lr.end = lr.end.max(r.end),
            _ => out.push((b, r)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use rstest::rstest;

    use super::*;
    use crate::{
        core::{
            chunk::SlideId,
            io::{BoxFut, MemBlob, Version},
            plan::MetaCache,
            size::ByteSize,
            task::block_on,
        },
        formats::tiff::testutil::{self, V},
    };

    /// `f` with the tables of one read over `blob`, blob 0 of the slide.
    fn with_tables<R>(blob: Arc<dyn Blob>, f: impl FnOnce(&Tables<'_>) -> R) -> R {
        let blobs = vec![blob];
        let cache = MetaCache::new(1 << 30);
        let limits = Limits::default();
        let t = Tables::new(&blobs, &cache, SlideId(1), &limits);
        f(&t)
    }

    fn ok<T>(r: std::result::Result<T, PlanError>) -> T {
        match r {
            Ok(v) => v,
            Err(PlanError::Fail(e)) => panic!("{e}"),
            Err(PlanError::Need(n)) => panic!("need {:?}", n.wants),
            Err(PlanError::Wait(w)) => panic!("{w:?}"),
        }
    }

    fn fails<T>(r: std::result::Result<T, PlanError>) -> String {
        match r {
            Ok(_) => panic!("succeeded"),
            Err(PlanError::Fail(e)) => e.to_string(),
            Err(PlanError::Need(n)) => panic!("need {:?}", n.wants),
            Err(PlanError::Wait(w)) => panic!("{w:?}"),
        }
    }

    const TABLE: TableId = TableId {
        image: 0,
        level: 0,
        tag: MCU_STARTS as u32,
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
            if !self.at_hand {
                return None;
            }
            self.read.fetch_add(r.end - r.start, Ordering::Relaxed);
            Some(Bytes::from(vec![0; saturating_usize(r.end - r.start)]))
        }

        fn get<'a>(&'a self, _: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
            Box::pin(std::future::ready(Err(corrupt(
                CorruptKind::Other,
                "no fetch in a plan",
            ))))
        }
    }

    /// A strip of `segs.0` x `segs.1` segments of `seg` x `seg` pixels at `offset`, `len`
    /// bytes, its header `hlen` bytes.
    fn strip(
        offset: u64,
        len: u64,
        hlen: usize,
        segs: (u32, u32),
        seg: u32,
        source: Starts,
    ) -> Strip {
        Strip {
            ifd: 0,
            offset,
            len,
            width: segs.0 * seg,
            height: segs.1 * seg,
            header: Bytes::from(vec![0; hlen]),
            h: JpegHeader {
                len: hlen,
                sof: 0,
                width: segs.0 * seg,
                height: segs.1 * seg,
                restart_interval: 1,
                mcu_w: seg,
                mcu_h: seg,
            },
            segs_x: segs.0,
            segs_y: segs.1,
            seg_w: seg,
            seg_h: seg,
            source,
        }
    }

    #[test]
    fn a_scan_stops_where_no_segment_could_reach() {
        // a 1 TiB strip of 2^26 declared 64x8 px segments, all zeros: the scan gives up after
        // the first chunk instead of reading the strip's length
        let mut s = strip(0, 1 << 40, 0, (1 << 9, 1 << 11), 8, Starts::Scan);
        s.seg_w = 64;
        let file = Arc::new(Holes {
            len: 1 << 40,
            at_hand: true,
            read: AtomicU64::new(0),
        });
        let e = with_tables(file.clone(), |t| {
            fails(s.scan(1 << 20, t, BlobId(0), TABLE))
        });
        assert!(e.contains("no restart marker"), "{e}");
        assert!(file.read.load(Ordering::Relaxed) <= 4 << 20);
        // on a store: the first round of chunks asked for (16 of 4 MiB under the default
        // limits), not the strip
        let file = Arc::new(Holes {
            len: 1 << 40,
            at_hand: false,
            read: AtomicU64::new(0),
        });
        let need = with_tables(file, |t| match s.scan(1 << 20, t, BlobId(0), TABLE) {
            Err(PlanError::Need(n)) => n.wants.to_vec(),
            _ => panic!("a need"),
        });
        assert_eq!(need, [(BlobId(0), 0..64 << 20)]);
    }

    /// Entropy data of three segments: restart markers after bytes 1 and 7, a stuffed 0xFF in
    /// between, EOI at the end (12 bytes).
    const STREAM: [u8; 12] = [
        0x11, 0xff, 0xd0, 0x22, 0xff, 0x00, 0x33, 0xff, 0xd1, 0x44, 0xff, 0xd9,
    ];

    fn mem(b: Vec<u8>) -> Arc<dyn Blob> {
        Arc::new(MemBlob::new(b))
    }

    #[test]
    fn scans_find_each_segment() {
        let s = strip(0, 12, 0, (3, 1), 8, Starts::Scan);
        let f = mem(STREAM.to_vec());
        assert_eq!(
            with_tables(f.clone(), |t| ok(s.scan(3, t, BlobId(0), TABLE))),
            [0, 3, 9, 12]
        );
        let e = with_tables(f, |t| fails(s.scan(4, t, BlobId(0), TABLE)));
        assert_eq!(
            e,
            "corrupt file: NDPI directory 0: found 3 restart segments, expected 4"
        );
        // the header skipped: a marker in it does not count
        let mut b = vec![0xff, 0xd0, 0, 0];
        b.extend_from_slice(&STREAM);
        let s = strip(0, 16, 4, (3, 1), 8, Starts::Scan);
        assert_eq!(
            with_tables(mem(b), |t| ok(s.scan(3, t, BlobId(0), TABLE))),
            [4, 7, 13, 16]
        );
    }

    /// A marker split by the 4 MiB scan chunks: its 0xFF the last byte of one, its code the
    /// first of the next.
    #[test]
    fn scans_find_markers_across_chunks() {
        const CHUNK: usize = 4 << 20;
        let mut b = vec![0u8; CHUNK + 8];
        b[CHUNK - 1] = 0xff;
        b[CHUNK] = 0xd3;
        b[CHUNK + 6] = 0xff;
        b[CHUNK + 7] = 0xd9;
        let s = strip(0, (CHUNK + 8) as u64, 0, (2, 1), 1024, Starts::Scan);
        assert_eq!(
            with_tables(mem(b), |t| ok(s.scan(2, t, BlobId(0), TABLE))),
            [0, CHUNK as u64 + 1, CHUNK as u64 + 8]
        );
    }

    /// A file none of whose bytes are at hand (on a store): the test's rounds fetch them.
    struct Cold(Vec<u8>);

    impl Blob for Cold {
        fn len(&self) -> u64 {
            wide(self.0.len())
        }

        fn version(&self) -> Option<Version> {
            None
        }

        fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
            None
        }

        fn get<'a>(&'a self, _: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
            Box::pin(std::future::ready(Err(corrupt(
                CorruptKind::Other,
                "no fetch in a plan",
            ))))
        }
    }

    /// The marker of `scans_find_markers_across_chunks` (its 0xFF the
    /// last byte of the first 4 MiB chunk) on a source with nothing at hand, under a
    /// `tile_table_bytes` of 8 MiB: one chunk a round, so the scan resumes from the first
    /// chunk's kept table, which must carry the trailing 0xFF into the next round.
    #[test]
    fn a_marker_across_chunks_at_a_round_boundary() {
        const CHUNK: usize = 4 << 20;
        let mut b = vec![0u8; CHUNK + 8];
        b[CHUNK - 1] = 0xff;
        b[CHUNK] = 0xd3;
        b[CHUNK + 6] = 0xff;
        b[CHUNK + 7] = 0xd9;
        let s = strip(0, (CHUNK + 8) as u64, 0, (2, 1), 1024, Starts::Scan);
        let file = Arc::new(Cold(b));
        let blobs: Vec<Arc<dyn Blob>> = vec![file.clone()];
        let cache = MetaCache::new(1 << 30);
        let limits = Limits {
            tile_table_bytes: ByteSize::mib(8),
            ..Limits::default()
        };
        let t = Tables::new(&blobs, &cache, SlideId(1), &limits);
        // the executor's rounds: each need's pieces held for the next call
        let mut asked = Vec::new();
        let got = loop {
            match s.scan(2, &t, BlobId(0), TABLE) {
                Ok(v) => break v,
                Err(PlanError::Need(n)) => {
                    assert!(asked.len() < 4, "rounds {asked:?}");
                    let mut wants = n.wants.to_vec();
                    let scans = ok(t.begin_round(&mut wants, |_, _, _| {}));
                    for ((blob, r), missed) in wants.iter().zip(scans) {
                        assert!(missed.is_some(), "a scan piece");
                        let bytes = &file.0[saturating_usize(r.start)..saturating_usize(r.end)];
                        ok(t.hold(*blob, r.clone(), Bytes::copy_from_slice(bytes)));
                        asked.push(r.clone());
                    }
                }
                Err(PlanError::Wait(w)) => panic!("{w:?}"),
                Err(PlanError::Fail(e)) => panic!("{e}"),
            }
        };
        let c = CHUNK as u64;
        assert_eq!(asked, [0..c, c..c + 8], "one chunk a round");
        assert_eq!(got, [0, c + 1, c + 8]);
        assert_eq!(t.rounds(), 0, "forward rounds are free");
    }

    /// Per segment row of a block, its range; rows that follow each other in the file merged.
    #[rstest]
    #[case::two_rows_apart(1, 0, 2, 2, &[100, 110, 120, 130, 140, 150, 160], 1, &[(100, 120), (140, 160)])]
    #[case::whole_rows_merged(0, 0, 4, 2, &[0, 10, 20, 30, 40, 50, 60, 70, 80], 0, &[(0, 80)])]
    #[case::first_segment(0, 0, 1, 1, &[5, 9], 0, &[(5, 9)])]
    #[case::second_row_alone(0, 1, 4, 1, &[40, 50, 60, 70, 80], 4, &[(40, 80)])]
    fn block_row_ranges(
        #[case] c0: u32,
        #[case] r0: u32,
        #[case] kx: u32,
        #[case] ky: u32,
        #[case] starts: &[u64],
        #[case] base: usize,
        #[case] want: &[(u64, u64)],
    ) {
        let s = strip(0, 1000, 0, (4, 3), 8, Starts::Scan);
        let mut ranges = Ranges::new();
        s.row_ranges(starts, base, c0, r0, kx, ky, &mut ranges);
        let got: Vec<(u64, u64)> = ranges.iter().map(|r| (r.start, r.end)).collect();
        assert_eq!(got, want);
    }

    /// A file at hand counting the bytes it hands out.
    struct Counted(Vec<u8>, AtomicU64);

    impl Blob for Counted {
        fn len(&self) -> u64 {
            wide(self.0.len())
        }

        fn version(&self) -> Option<Version> {
            None
        }

        fn try_get(&self, r: Range<u64>) -> Option<Bytes> {
            self.1.fetch_add(r.end - r.start, Ordering::Relaxed);
            let at = |p| usize::try_from(p).unwrap();
            Some(Bytes::copy_from_slice(self.0.get(at(r.start)..at(r.end))?))
        }

        fn get<'a>(&'a self, _: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
            Box::pin(std::future::ready(Err(corrupt(
                CorruptKind::Other,
                "no fetch in a plan",
            ))))
        }
    }

    /// 4 rows of 2^18 segments of 2 bytes, McuStarts naming each (a table of 4 MiB): a block of
    /// 2 x 4 segments reads the 3 entries of each of its rows, not the rows between. Missing,
    /// they are one need. Entries out of order between two rows make the strip be scanned.
    #[test]
    fn a_block_of_long_rows_reads_its_own_entries() {
        let (sx, sy) = (1u32 << 18, 4u32);
        let table = u64::from(sx * sy) * 4;
        let file = |edit: Option<(u32, u32)>| {
            let mut b: Vec<u8> = (0..sx * sy).flat_map(|i| (2 * i).to_le_bytes()).collect();
            if let Some((i, v)) = edit {
                let at = i as usize * 4;
                b[at..at + 4].copy_from_slice(&v.to_le_bytes());
            }
            // the strip: a restart marker a segment, EOI at the end
            b.extend([0xff, 0xd0].repeat((sx * sy) as usize - 1));
            b.extend([0xff, 0xd9]);
            b
        };
        let source = || Starts::Tags {
            low: Values {
                array: IntArray::At {
                    range: 0..table,
                    typ: 4,
                },
                size: 4,
                endian: Endian { little: true },
            },
            high: None,
        };
        let s = strip(table, table / 2, 0, (sx, sy), 8, source());
        let want: Vec<(u64, u64)> = (0..u64::from(sy))
            .map(|r| table + 2 * (r * u64::from(sx) + 5))
            .map(|a| (a, a + 4))
            .collect();
        let pairs = |r: &Ranges| r.iter().map(|r| (r.start, r.end)).collect::<Vec<_>>();
        let counted = Arc::new(Counted(file(None), AtomicU64::new(0)));
        let (ranges, size) = with_tables(counted.clone(), |t| {
            ok(s.block(t, BlobId(0), TABLE, 5, 0, 2, sy))
        });
        assert_eq!(
            (pairs(&ranges), size),
            (want.clone(), Size { w: 16, h: 32 })
        );
        assert_eq!(counted.1.load(Ordering::Relaxed), 4 * 3 * 4);
        let needs = with_tables(Arc::new(Cold(file(None))), |t| {
            match s.block(t, BlobId(0), TABLE, 5, 0, 2, sy) {
                Err(PlanError::Need(n)) => n.wants.len(),
                _ => panic!("a need"),
            }
        });
        assert_eq!(needs, 4);
        // the last row's entries before the third's
        let e = with_tables(mem(file(Some((3 * sx + 5, 0)))), |t| {
            ok(s.block(t, BlobId(0), TABLE, 5, 0, 2, sy))
        });
        assert_eq!(pairs(&e.0), want);
    }

    /// One segment: the scan from the end of the header to the end of the strip.
    #[test]
    fn bounds_of_a_single_segment() {
        let s = strip(1000, 500, 20, (1, 1), 8, Starts::Single);
        let mut v = vec![7];
        with_tables(mem(vec![]), |t| {
            ok(s.bounds(t, BlobId(0), TABLE, 0, 1, &mut v));
            assert_eq!(v, [1020, 1500]);
            let e = fails(s.bounds(t, BlobId(0), TABLE, 0, 2, &mut v));
            assert_eq!(e, "corrupt file: NDPI directory 0: segments 0+2 of 1");
        });
    }

    /// A TIFF whose extra bytes are [`STREAM`] (the strip), with McuStarts `low` (and
    /// McuStartsHigh `high`); the strip reading its offsets from them.
    fn tagged(low: Vec<u32>, high: Option<Vec<u32>>) -> (Arc<dyn Blob>, Strip) {
        let mut d = vec![(MCU_STARTS, V::Long(low))];
        if let Some(h) = high {
            d.push((MCU_STARTS_HIGH, V::Long(h)));
        }
        let (bytes, at) = testutil::build(&[d], &STREAM);
        let f = MemBlob::new(bytes);
        let tiff = block_on(Tiff::open(&f, &Limits::DEFAULT)).unwrap().unwrap();
        let s =
            strip(u64::from(at), 12, 0, (3, 1), 8, Starts::Scan).with_source(&tiff, &tiff.ifds[0]);
        (Arc::new(f), s)
    }

    /// Segment offsets from the tags, relative to the strip; tags out of order or past the
    /// strip replaced by a scan.
    #[rstest]
    #[case::tags(vec![0, 3, 9], None, 0, 3, &[0, 3, 9, 12])]
    #[case::tags_with_high_words(vec![0, 3, 9], Some(vec![0, 0, 0]), 0, 3, &[0, 3, 9, 12])]
    #[case::middle(vec![0, 3, 9], None, 1, 1, &[3, 9])]
    #[case::last(vec![0, 3, 9], None, 2, 1, &[9, 12])]
    #[case::not_at_markers(vec![0, 4, 8], None, 0, 3, &[0, 4, 8, 12])]
    #[case::out_of_order(vec![0, 9, 3], None, 0, 3, &[0, 3, 9, 12])]
    #[case::past_the_strip(vec![0, 3, 100], None, 0, 3, &[0, 3, 9, 12])]
    // a block before the last segment: its last value is a tag value, past the strip
    #[case::past_the_strip_before_the_last(vec![0, 3, 100], None, 1, 1, &[3, 9])]
    #[case::high_word_past_the_strip(vec![0, 3, 9], Some(vec![0, 1, 0]), 0, 3, &[0, 3, 9, 12])]
    #[case::duplicate(vec![0, 3, 3], None, 0, 3, &[0, 3, 9, 12])]
    // past 2^64 once the strip offset is added: inconsistent, scanned
    #[case::wrapping(vec![0, u32::MAX, 9], Some(vec![0, u32::MAX, 0]), 0, 3, &[0, 3, 9, 12])]
    fn bounds_from_tags(
        #[case] low: Vec<u32>,
        #[case] high: Option<Vec<u32>>,
        #[case] first: usize,
        #[case] count: usize,
        #[case] want: &[u64],
    ) {
        let (f, s) = tagged(low, high);
        assert!(matches!(s.source, Starts::Tags { .. }));
        let mut v = Vec::new();
        with_tables(f, |t| {
            ok(s.bounds(t, BlobId(0), TABLE, first, count, &mut v))
        });
        let rel: Vec<u64> = v.iter().map(|o| o - s.offset).collect();
        assert_eq!(rel, want);
    }

    /// Where the offsets come from: tags of the right count, else a scan; one segment needs
    /// none.
    #[test]
    fn segment_offset_sources() {
        let (_, s) = tagged(vec![0, 3], None);
        assert!(matches!(s.source, Starts::Scan), "too few McuStarts");
        let (_, s) = tagged(vec![0, 3, 9], Some(vec![0, 0]));
        assert!(matches!(s.source, Starts::Scan), "too few McuStartsHigh");
        let (_, s) = tagged(vec![0, 3, 9], Some(vec![0, 0, 0]));
        assert!(matches!(s.source, Starts::Tags { high: Some(_), .. }));
        let (_, tiff) = testutil::open(&[vec![(MCU_STARTS, V::Long(vec![0]))]], &[]);
        let s = strip(0, 12, 0, (1, 1), 8, Starts::Scan).with_source(&tiff, &tiff.ifds[0]);
        assert!(matches!(s.source, Starts::Single));
    }

    /// Strips refused before their JPEG header is read: several strips, none.
    #[rstest]
    #[case::two(vec![(tag::STRIP_OFFSETS, V::Long(vec![8, 9])), (tag::STRIP_BYTE_COUNTS, V::Long(vec![1, 1]))], "NDPI directory 0: 2 strips")]
    #[case::none(vec![(tag::IMAGE_WIDTH, V::Long(vec![1]))], "NDPI directory 0: 0 strips")]
    #[case::counts_missing(vec![(tag::STRIP_OFFSETS, V::Long(vec![8]))], "NDPI directory 0: 1 strips")]
    #[case::not_a_jpeg(vec![(tag::STRIP_OFFSETS, V::Long(vec![0])), (tag::STRIP_BYTE_COUNTS, V::Long(vec![8]))], "no SOI")]
    fn strips_refused(#[case] d: testutil::Dir, #[case] msg: &str) {
        let (f, tiff) = testutil::open(&[d], &[]);
        let e = block_on(Strip::new(&tiff, &f, 0, &Limits::DEFAULT))
            .err()
            .expect("refused");
        assert!(e.to_string().contains(msg), "{e}");
    }

    /// Crafted geometry is refused at open: more segments than the strip's bytes could end,
    /// a restart interval that does not divide the MCUs of a row, a level without restart
    /// markers past `decode_pixels`.
    #[rstest]
    #[case::segments_past_the_bytes(256, 8, 1, 41, "32x1 segments in 41 bytes")]
    #[case::interval_not_dividing(24, 8, 2, 4096, "does not divide 3 MCUs")]
    #[case::no_restart_too_large(1 << 15, 1 << 13, 0, 4096, "without restart markers")]
    fn strip_geometry_refused(
        #[case] w: u32,
        #[case] h: u32,
        #[case] ri: u16,
        #[case] len: u32,
        #[case] msg: &str,
    ) {
        // a header of a 3-component 4:4:4 frame of w x h (DRI `ri`), then zeros
        let mut j = vec![0xff, 0xd8];
        if ri > 0 {
            j.extend_from_slice(&[0xff, 0xdd, 0, 4]);
            j.extend_from_slice(&ri.to_be_bytes());
        }
        j.extend_from_slice(&[0xff, 0xc0, 0, 17, 8]);
        j.extend_from_slice(&(h.min(65535) as u16).to_be_bytes());
        j.extend_from_slice(&(w.min(65535) as u16).to_be_bytes());
        j.extend_from_slice(&[3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0]);
        j.extend_from_slice(&[0xff, 0xda, 0, 12, 3, 1, 0, 2, 0, 3, 0, 0, 63, 0]);
        j.resize(j.len().max(len as usize), 0);
        let d = vec![
            (tag::IMAGE_WIDTH, V::Long(vec![w])),
            (tag::IMAGE_LENGTH, V::Long(vec![h])),
            (tag::STRIP_OFFSETS, V::At(vec![0])),
            (tag::STRIP_BYTE_COUNTS, V::Long(vec![len])),
        ];
        let (f, tiff) = testutil::open(&[d], &j);
        let e = block_on(Strip::new(&tiff, &f, 0, &Limits::DEFAULT))
            .err()
            .expect("refused");
        assert!(e.to_string().contains(msg), "{e}");
    }
}
