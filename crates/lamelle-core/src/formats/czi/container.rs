//! The ZISRAW container: segments (a 32-byte header, then their data), the file header, the
//! subblock directory, the metadata segment and the attachment directory. Every size and offset
//! read from the file is checked against the file before it is used or allocated.

use std::ops::Range;

use bytes::Bytes;

use crate::core::{
    cursor::to_usize,
    error::{CorruptKind, Error, Feature, Result, bail, corrupt, unsupported},
    io::{Access, Blob, read},
    log,
    source::Container,
};

/// Segment header: a 16-byte identifier, the allocated and the used size of the data after it.
pub(super) const SEGMENT_HEADER: u64 = 32;
/// The fixed part of a subblock segment's data (sizes, its directory entry, padding), at least.
const SUBBLOCK_DATA_MIN: u64 = 256;
/// Directory entry of schema DV without its dimensions, and one dimension entry.
const ENTRY_DV: usize = 32;
const DIMENSION: usize = 20;
/// Attachment directory entry (schema A1).
const ENTRY_A1: usize = 128;
/// Data offset of the directory, metadata and attachment segments: header + 256 bytes.
const FIXED_DATA: u64 = SEGMENT_HEADER + 256;
/// [`FIXED_DATA`] as a length of bytes read.
const FIXED_DATA_LEN: usize = 288;
const _: () = assert!(FIXED_DATA_LEN as u64 == FIXED_DATA);

/// Dimensions a directory entry may have: more is no real file (they have 4 to 9).
const MAX_DIMENSIONS: u32 = 64;
/// The subblock directory, the metadata XML and the attachment directory are read whole: none
/// is this large in a real file (a 100,000-subblock slide has a 5 MiB directory).
const MAX_SEGMENT: u64 = 256 << 20;

pub(super) const PIXEL_BGR24: i32 = 3;
pub(super) const PIXEL_BGR48: i32 = 4;

pub(super) const COMPRESSION_NONE: i32 = 0;
pub(super) const COMPRESSION_JPEG_XR: i32 = 4;
pub(super) const COMPRESSION_ZSTD0: i32 = 5;
pub(super) const COMPRESSION_ZSTD1: i32 = 6;

/// The `ZISRAWFILE` segment of a CZI file (or of one embedded in an attachment).
pub(super) struct FileHeader {
    /// Where the CZI starts in the file: segment positions are relative to it.
    pub(super) base: u64,
    pub(super) directory: u64,
    pub(super) metadata: u64,
    pub(super) attachments: u64,
}

/// One subblock of the directory: an image of one plane at one position and scale.
#[derive(Clone, Copy, Debug)]
pub(super) struct Subblock {
    /// Absolute file position of its segment.
    pub(super) pos: u64,
    pub(super) pixel_type: i32,
    pub(super) compression: i32,
    /// Level-0 position (any origin, possibly negative).
    pub(super) x: i32,
    pub(super) y: i32,
    /// Stored size in pixels.
    pub(super) w: u32,
    pub(super) h: u32,
    /// Level-0 size / stored size along the longer stored side, rounded to the closest integer, as OpenSlide.
    pub(super) downsample: u32,
    /// Scene (`S`), 0 without one.
    pub(super) scene: i32,
    /// Mosaic index (`M`): the order of overlapping camera tiles, 0 without one.
    pub(super) m: i32,
    pub(super) dimensions: u32,
}

impl Subblock {
    /// Offset of the subblock's metadata in its segment: the segment header and the fixed data
    /// part, longer than 256 bytes only for entries of many dimensions.
    pub(super) fn header_len(&self) -> u64 {
        let entry = (ENTRY_DV + DIMENSION * self.dimensions as usize) as u64;
        SEGMENT_HEADER + SUBBLOCK_DATA_MIN.max(16 + entry)
    }

    /// Bytes per pixel of the pixel types read (BGR24, BGR48).
    pub(super) fn bytes_per_pixel(&self) -> usize {
        if self.pixel_type == PIXEL_BGR48 { 6 } else { 3 }
    }
}

/// An entry of the attachment directory.
pub(super) struct Attachment {
    /// `Label`, `SlidePreview`, `Thumbnail`...
    pub(super) name: String,
    /// `JPG`, `CZI`, `ZIP`...
    pub(super) file_type: String,
    /// Absolute file position of its segment.
    pub(super) pos: u64,
}

impl Attachment {
    /// Where its data starts (after the 288-byte attachment segment header).
    pub(super) fn data_pos(&self) -> u64 {
        self.pos + FIXED_DATA
    }
}

/// The `N` bytes at `o`, or none.
fn bytes_at<const N: usize>(b: &[u8], o: usize) -> Option<[u8; N]> {
    b.get(o..o.checked_add(N)?)?.try_into().ok()
}

/// The `i32` at `o` of a segment or an entry, whose length is checked before its fields are read.
fn i32_at(b: &[u8], o: usize) -> Result<i32> {
    bytes_at(b, o).map(i32::from_le_bytes).ok_or_else(truncated)
}

/// The `u64` at `o`, as [`i32_at`].
fn u64_at(b: &[u8], o: usize) -> Result<u64> {
    bytes_at(b, o).map(u64::from_le_bytes).ok_or_else(truncated)
}

fn truncated() -> Error {
    corrupt(
        CorruptKind::Truncated,
        "CZI: field past the end of its segment",
    )
}

/// Up to `n` bytes of `f` at `pos`: fewer at its end, none past it.
async fn read_upto(f: &dyn Blob, pos: u64, n: u64) -> Result<Bytes> {
    let end = pos.saturating_add(n).min(f.len());
    if pos >= end {
        return Ok(Bytes::new());
    }
    read(f, pos..end, Access::Metadata).await
}

/// `n` bytes of `f` at `pos`.
async fn read_exact(f: &dyn Blob, pos: u64, n: u64) -> Result<Bytes> {
    let end = pos.checked_add(n).ok_or_else(truncated)?;
    read(f, pos..end, Access::Metadata).await
}

/// Text of a fixed-size field, up to its first NUL.
fn fixed_str(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// Whether `data` starts with the `ZISRAWFILE` segment of a CZI file.
pub(super) fn is_czi(data: &[u8]) -> bool {
    data.starts_with(b"ZISRAWFILE\0")
}

/// Checks the identifier of the segment at `pos` and returns its header (the used size).
async fn segment(f: &dyn Blob, pos: u64, id: &str) -> Result<(Bytes, u64)> {
    let h = read_upto(f, pos, FIXED_DATA).await?;
    if h.len() < FIXED_DATA_LEN || !h.starts_with(id.as_bytes()) {
        bail!(Unrecognised, "CZI: no {id} segment at {pos}");
    }
    let used = u64_at(&h, 24)?;
    Ok((h, used))
}

/// Absolute position of a segment `rel` bytes into the CZI starting at `base`.
fn absolute(f: &dyn Blob, base: u64, rel: u64, what: &str) -> Result<u64> {
    match base.checked_add(rel) {
        Some(p) if rel > 0 && p < f.len() => Ok(p),
        _ => bail!(OutOfRange, "CZI: {what} at {rel}, outside the file"),
    }
}

pub(super) async fn file_header(f: &dyn Blob, base: u64) -> Result<FileHeader> {
    let h = read_upto(f, base, 112).await?;
    if h.len() < 112 || !is_czi(&h) {
        bail!(Unrecognised, "CZI: no ZISRAWFILE segment at {base}");
    }
    // after the version, two GUIDs and the file part (4 bytes: the positions are not aligned)
    Ok(FileHeader {
        base,
        directory: u64_at(&h, 84)?,
        metadata: u64_at(&h, 92)?,
        attachments: u64_at(&h, 104)?,
    })
}

/// The subblock directory, with positions made absolute. Dimensions other than X, Y, the scene
/// (S), the mosaic index (M) and planes at index 0 (C, Z, T...) are refused: lamelle reads
/// one plane.
pub(super) async fn directory(f: &dyn Blob, hdr: &FileHeader) -> Result<Vec<Subblock>> {
    let pos = absolute(f, hdr.base, hdr.directory, "subblock directory")?;
    let (h, used) = segment(f, pos, "ZISRAWDIRECTORY").await?;
    let count = i32_at(&h, 32)?;
    // the entries follow 128 bytes of the data part
    let len = used.saturating_sub(128);
    let start = pos + SEGMENT_HEADER + 128;
    let entries = u32::try_from(count)
        .ok()
        .filter(|&n| u64::from(n) <= len / ENTRY_DV as u64);
    let Some(entries) = entries
        .filter(|_| len <= MAX_SEGMENT && start.checked_add(len).is_some_and(|e| e <= f.len()))
    else {
        bail!(
            OutOfRange,
            "CZI: subblock directory of {count} entries in {len} bytes"
        );
    };
    let buf = read_exact(f, start, len).await?;
    let mut p = &buf[..];
    // at most `len / 32` entries, `len` within 256 MiB
    let mut out = Vec::with_capacity(to_usize(u64::from(entries))?);
    for i in 0..entries {
        let (sb, rest) = entry(p, hdr.base).map_err(|e| match e {
            Error::Corrupt(c) => corrupt(c.what, format!("CZI: directory entry {i}: {}", c.detail)),
            e => e,
        })?;
        if sb.pos >= f.len() {
            bail!(
                OutOfRange,
                "CZI: subblock {i} at {} outside the file",
                sb.pos
            );
        }
        out.push(sb);
        p = rest;
    }
    if !p.is_empty() {
        bail!(
            Inconsistent,
            "CZI: {} bytes after the subblock directory",
            p.len()
        );
    }
    Ok(out)
}

/// One directory entry of schema DV and its dimensions; the bytes after it.
fn entry(p: &[u8], base: u64) -> Result<(Subblock, &[u8])> {
    if p.len() < ENTRY_DV || &p[..2] != b"DV" {
        bail!(Unrecognised, "not a DV entry");
    }
    let ndim = i32_at(p, 28)?;
    let Some(dims) = u32::try_from(ndim)
        .ok()
        .filter(|&n| n <= MAX_DIMENSIONS && p.len() >= ENTRY_DV + DIMENSION * n as usize)
    else {
        bail!(OutOfRange, "{ndim} dimensions");
    };
    let ndim = dims as usize;
    // a subblock in another file of a multi-file CZI: its position is in that file, not this one
    match i32_at(p, 14)? {
        0 => {}
        part if part > 0 => {
            return Err(unsupported(
                Container::Czi,
                Feature::Layout(format!("multi-file CZI (subblock in file part {part})").into()),
            ));
        }
        part => bail!(OutOfRange, "file part {part}"),
    }
    let rel = u64_at(p, 6)?;
    let mut sb = Subblock {
        pos: base.saturating_add(rel),
        pixel_type: i32_at(p, 2)?,
        compression: i32_at(p, 18)?,
        x: 0,
        y: 0,
        w: 0,
        h: 0,
        downsample: 0,
        scene: 0,
        m: 0,
        dimensions: dims,
    };
    for d in p[ENTRY_DV..ENTRY_DV + DIMENSION * ndim]
        .as_chunks::<DIMENSION>()
        .0
    {
        let name = fixed_str(&d[..4]);
        let (start, size, stored) = (i32_at(d, 4)?, i32_at(d, 8)?, i32_at(d, 16)?);
        match name.as_str() {
            "X" | "Y" => {
                let (Ok(len), Some(stored_len)) = (
                    u32::try_from(size),
                    u32::try_from(stored).ok().filter(|&s| s > 0),
                ) else {
                    bail!(OutOfRange, "{name} of size {size} stored as {stored}");
                };
                // DIV_ROUND_CLOSEST, as OpenSlide
                let ds = (len + stored_len / 2) / stored_len;
                if !(1..=1 << 16).contains(&ds) {
                    bail!(OutOfRange, "{name} of size {size} stored as {stored}");
                }
                // the longer stored side gives the downsample: a side of a few pixels, at the
                // edge of a scene, rounds to another one than its level's
                let other = if name == "X" { sb.h } else { sb.w };
                if stored_len > other || (stored_len == other && name == "X") {
                    sb.downsample = ds;
                }
                if name == "X" {
                    (sb.x, sb.w) = (start, stored_len);
                } else {
                    (sb.y, sb.h) = (start, stored_len);
                }
            }
            "S" => sb.scene = start,
            "M" => sb.m = start,
            // one plane: channel 0, focus plane 0, time point 0...
            _ if start == 0 => {}
            _ => {
                return Err(unsupported(
                    Container::Czi,
                    Feature::Layout(format!("planes other than 0 ({name} = {start})").into()),
                ));
            }
        }
    }
    if sb.w == 0 || sb.h == 0 {
        bail!(Inconsistent, "no X or Y dimension");
    }
    Ok((sb, &p[ENTRY_DV + DIMENSION * ndim..]))
}

/// The metadata XML (UTF-8).
pub(super) async fn metadata_xml(f: &dyn Blob, hdr: &FileHeader) -> Result<String> {
    let pos = absolute(f, hdr.base, hdr.metadata, "metadata")?;
    let (h, _) = segment(f, pos, "ZISRAWMETADATA").await?;
    let len = i32_at(&h, 32)?;
    let Some(n) = u64::try_from(len).ok().filter(|&n| n <= MAX_SEGMENT) else {
        bail!(OutOfRange, "CZI: metadata of {len} bytes");
    };
    // `pos` is within the file
    let xml = read_exact(f, pos + FIXED_DATA, n).await?;
    String::from_utf8(xml.to_vec())
        .map_err(|_| corrupt(CorruptKind::Other, "CZI: metadata is not UTF-8"))
}

/// The attachment directory; empty when the file has none.
pub(super) async fn attachments(f: &dyn Blob, hdr: &FileHeader) -> Result<Vec<Attachment>> {
    if hdr.attachments == 0 {
        return Ok(Vec::new());
    }
    let pos = absolute(f, hdr.base, hdr.attachments, "attachment directory")?;
    let (h, _) = segment(f, pos, "ZISRAWATTDIR").await?;
    let count = i32_at(&h, 32)?;
    let start = pos + FIXED_DATA;
    let Some(len) = u64::try_from(count)
        .ok()
        .map(|n| n * ENTRY_A1 as u64)
        .filter(|&len| len <= MAX_SEGMENT && start + len <= f.len())
    else {
        bail!(OutOfRange, "CZI: attachment directory of {count} entries");
    };
    let buf = read_exact(f, start, len).await?;
    let mut out = Vec::with_capacity(buf.len() / ENTRY_A1);
    for e in buf.as_chunks::<ENTRY_A1>().0 {
        // attachments are optional (associated images): a damaged entry is left out alone
        if &e[..2] != b"A1" {
            log::debug!("CZI: attachment entry not of schema A1, skipped");
            continue;
        }
        // in another file of a multi-file CZI: its position is in that file, not this one
        let part = i32_at(e, 20)?;
        if part != 0 {
            log::debug!("CZI: attachment in file part {part}, skipped");
            continue;
        }
        let pos = match absolute(f, hdr.base, u64_at(e, 12)?, "attachment") {
            Ok(p) => p,
            Err(err) => {
                log::debug!("CZI: attachment skipped: {err}");
                continue;
            }
        };
        out.push(Attachment {
            name: fixed_str(&e[48..128]),
            file_type: fixed_str(&e[40..48]),
            pos,
        });
    }
    Ok(out)
}

/// Data size of the attachment segment at `pos`.
pub(super) async fn attachment_len(f: &dyn Blob, a: &Attachment) -> Result<u64> {
    let (h, _) = segment(f, a.pos, "ZISRAWATTACH").await?;
    let len = i32_at(&h, 32)?;
    u64::try_from(len)
        .ok()
        .filter(|&n| a.data_pos().checked_add(n).is_some_and(|e| e <= f.len()))
        .ok_or_else(|| {
            corrupt(
                CorruptKind::OutOfRange,
                format!("CZI: attachment {} of {len} bytes", a.name),
            )
        })
}

/// Where a subblock's pixel data is in the bytes of its segment (`seg`, read from its start;
/// `header_len` is [`Subblock::header_len`]): `Some(range)` when they hold it, `None` when the
/// data goes past them.
pub(super) fn data_in(header_len: u64, seg: &[u8]) -> Result<Option<Range<usize>>> {
    let (meta, size) = sizes(seg)?;
    let Some(start) = header_len.checked_add(meta) else {
        return Ok(None);
    };
    Ok(start
        .checked_add(size)
        .filter(|&end| end <= seg.len() as u64)
        // both within `seg`'s length: the conversions are exact
        .and_then(|end| Some(usize::try_from(start).ok()?..usize::try_from(end).ok()?)))
}

/// The metadata and data sizes of a subblock segment, from its first 48 bytes.
fn sizes(seg: &[u8]) -> Result<(u64, u64)> {
    if seg.len() < 48 || !seg.starts_with(b"ZISRAWSUBBLOCK") {
        bail!(Unrecognised, "CZI: no subblock segment");
    }
    let (meta, size) = (i32_at(seg, 32)?, u64_at(seg, 40)?);
    // a size past i64::MAX is negative to the format
    let (Ok(meta), Ok(_)) = (u64::try_from(meta), i64::try_from(size)) else {
        bail!(OutOfRange, "CZI: subblock of {} bytes", size as i64);
    };
    Ok((meta, size))
}

#[cfg(test)]
pub(super) mod tests {
    use rstest::rstest;

    use super::*;
    use crate::core::{io::MemBlob, task::block_on};

    fn mem(b: Vec<u8>) -> MemBlob {
        MemBlob::new(b)
    }

    /// A segment: identifier, allocated = used = `data.len()`, data.
    pub(crate) fn seg(id: &str, data: &[u8]) -> Vec<u8> {
        let mut s = vec![0u8; 32];
        s[..id.len()].copy_from_slice(id.as_bytes());
        s[16..24].copy_from_slice(&(data.len() as u64).to_le_bytes());
        s[24..32].copy_from_slice(&(data.len() as u64).to_le_bytes());
        s.extend_from_slice(data);
        s
    }

    /// A DV entry: pixel type, file position, compression, dimensions (name, start, size,
    /// stored size).
    pub(crate) fn dv(pt: i32, pos: u64, comp: i32, dims: &[(&str, i32, i32, i32)]) -> Vec<u8> {
        let mut e = vec![0u8; 32];
        e[..2].copy_from_slice(b"DV");
        e[2..6].copy_from_slice(&pt.to_le_bytes());
        e[6..14].copy_from_slice(&pos.to_le_bytes());
        e[18..22].copy_from_slice(&comp.to_le_bytes());
        e[28..32].copy_from_slice(&(dims.len() as i32).to_le_bytes());
        for (n, start, size, stored) in dims {
            let mut d = vec![0u8; 20];
            d[..n.len()].copy_from_slice(n.as_bytes());
            d[4..8].copy_from_slice(&start.to_le_bytes());
            d[8..12].copy_from_slice(&size.to_le_bytes());
            d[16..20].copy_from_slice(&stored.to_le_bytes());
            e.extend_from_slice(&d);
        }
        e
    }

    #[test]
    fn entries_and_dimensions() {
        let e = dv(
            3,
            1000,
            5,
            &[
                ("X", -10, 512, 256),
                ("Y", 4, 512, 256),
                ("C", 0, 1, 1),
                ("S", 1, 1, 1),
                ("M", 7, 1, 1),
            ],
        );
        let mut two = e.clone();
        two.extend_from_slice(&e);
        let (sb, rest) = entry(&two, 100).unwrap();
        assert_eq!(rest.len(), e.len());
        assert_eq!((sb.pos, sb.pixel_type, sb.compression), (1100, 3, 5));
        assert_eq!(
            (sb.x, sb.y, sb.w, sb.h, sb.downsample),
            (-10, 4, 256, 256, 2)
        );
        assert_eq!((sb.scene, sb.m, sb.dimensions), (1, 7, 5));
        assert_eq!(sb.header_len(), 288);
        // a second channel or focus plane is another image
        let c1 = dv(3, 0, 0, &[("X", 0, 8, 8), ("Y", 0, 8, 8), ("C", 1, 1, 1)]);
        assert!(matches!(entry(&c1, 0), Err(Error::Unsupported { .. })));
        // refusals: `entries_refused`
        // many dimensions: the fixed part grows past 256 bytes
        let many: Vec<(&str, i32, i32, i32)> = [("X", 0, 8, 8), ("Y", 0, 8, 8)]
            .into_iter()
            .chain(["Z", "T", "R", "I", "H", "V", "B", "C", "S", "M"].map(|n| (n, 0, 1, 1)))
            .collect();
        let (sb, _) = entry(&dv(3, 0, 0, &many), 0).unwrap();
        assert_eq!(sb.header_len(), 32 + 16 + 32 + 20 * 12);
    }

    #[test]
    fn directory_bounds() {
        let entries = [dv(3, 512, 0, &[("X", 0, 4, 4), ("Y", 0, 4, 4)])].concat();
        let mut d = vec![0u8; 128];
        d[..4].copy_from_slice(&1i32.to_le_bytes());
        d.extend_from_slice(&entries);
        let mut f = vec![0u8; 112];
        f[..10].copy_from_slice(b"ZISRAWFILE");
        f[84..92].copy_from_slice(&256u64.to_le_bytes());
        f.resize(256, 0);
        f.extend_from_slice(&seg("ZISRAWDIRECTORY", &d));
        f.resize(1024, 0);
        let file = mem(f.clone());
        let h = block_on(file_header(&file, 0)).unwrap();
        let sbs = block_on(directory(&file, &h)).unwrap();
        assert_eq!((sbs.len(), sbs[0].pos), (1, 512));
        // more entries than bytes for them
        let mut g = f.clone();
        g[256 + 32..256 + 36].copy_from_slice(&1000i32.to_le_bytes());
        assert_eq!(
            block_on(directory(&mem(g), &h)).err().unwrap().to_string(),
            "corrupt file: CZI: subblock directory of 1000 entries in 72 bytes"
        );
        // used size past the end of the file
        g = f.clone();
        g[256 + 24..256 + 32].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(
            block_on(directory(&mem(g), &h)).err().unwrap().to_string(),
            "corrupt file: CZI: subblock directory of 1 entries in 18446744073709551487 bytes"
        );
        // a subblock outside the file
        g = f.clone();
        g[256 + 160 + 6..256 + 160 + 14].copy_from_slice(&5000u64.to_le_bytes());
        assert_eq!(
            block_on(directory(&mem(g), &h)).err().unwrap().to_string(),
            "corrupt file: CZI: subblock 0 at 5000 outside the file"
        );
        // no directory segment there
        let h2 = FileHeader {
            directory: 300,
            ..h
        };
        assert_eq!(
            block_on(directory(&file, &h2)).err().unwrap().to_string(),
            "corrupt file: CZI: no ZISRAWDIRECTORY segment at 300"
        );
    }

    #[test]
    fn subblock_data() {
        let sb = Subblock {
            pos: 0,
            pixel_type: 3,
            compression: 0,
            x: 0,
            y: 0,
            w: 1,
            h: 1,
            downsample: 1,
            scene: 0,
            m: 0,
            dimensions: 2,
        };
        let mut d = vec![0u8; 256];
        d[..4].copy_from_slice(&5i32.to_le_bytes());
        d[8..16].copy_from_slice(&3u64.to_le_bytes());
        d.extend_from_slice(b"<m/>\0abc");
        let s = seg("ZISRAWSUBBLOCK", &d);
        assert_eq!(data_in(sb.header_len(), &s).unwrap(), Some(293..296));
        assert_eq!(data_in(sb.header_len(), &s[..295]).unwrap(), None);
        let mut neg = s;
        neg[32..36].copy_from_slice(&(-1i32).to_le_bytes());
        assert_eq!(
            data_in(sb.header_len(), &neg).err().unwrap().to_string(),
            "corrupt file: CZI: subblock of 3 bytes"
        );
        assert_eq!(
            data_in(sb.header_len(), b"ZISRAWFILE")
                .err()
                .unwrap()
                .to_string(),
            "corrupt file: CZI: no subblock segment"
        );
    }

    fn xy(x: (i32, i32, i32), y: (i32, i32, i32)) -> Vec<u8> {
        dv(3, 0, 0, &[("X", x.0, x.1, x.2), ("Y", y.0, y.1, y.2)])
    }

    /// Directory entries refused, with what is wrong.
    #[rstest]
    #[case::not_dv({ let mut e = xy((0, 8, 8), (0, 8, 8)); e[1] = b'W'; e }, "not a DV entry")]
    #[case::short(xy((0, 8, 8), (0, 8, 8))[..31].to_vec(), "not a DV entry")]
    #[case::negative_dimensions({ let mut e = xy((0, 8, 8), (0, 8, 8)); e[28..32].copy_from_slice(&(-1i32).to_le_bytes()); e }, "-1 dimensions")]
    #[case::sixty_five_dimensions({ let mut e = xy((0, 8, 8), (0, 8, 8)); e[28..32].copy_from_slice(&65i32.to_le_bytes()); e }, "65 dimensions")]
    #[case::dimensions_cut(xy((0, 8, 8), (0, 8, 8))[..71].to_vec(), "2 dimensions")]
    #[case::negative_x_size(xy((0, -1, 8), (0, 8, 8)), "X of size -1 stored as 8")]
    #[case::zero_x_stored(xy((0, 8, 0), (0, 8, 8)), "X of size 8 stored as 0")]
    #[case::negative_y_stored(xy((0, 8, 8), (0, 8, -8)), "Y of size 8 stored as -8")]
    // downsample: size / stored rounded to the closest, 1 to 65536
    #[case::downsample_zero(xy((0, 3, 8), (0, 8, 8)), "X of size 3 stored as 8")]
    #[case::downsample_past_2_16(xy((0, 65537 * 2, 2), (0, 8, 8)), "X of size 131074 stored as 2")]
    #[case::downsample_i32_max(xy((0, i32::MAX, 1), (0, 8, 8)), "X of size 2147483647 stored as 1")]
    #[case::no_y(dv(3, 0, 0, &[("X", 0, 8, 8)]), "no X or Y dimension")]
    #[case::no_dimension(dv(3, 0, 0, &[]), "no X or Y dimension")]
    fn entries_refused(#[case] e: Vec<u8>, #[case] what: &str) {
        let err = entry(&e, 0).err().unwrap();
        assert_eq!(err.to_string(), format!("corrupt file: {what}"));
    }

    #[rstest]
    #[case::exact((0, 8, 8), 1)]
    #[case::rounded_up((0, 3, 2), 2)]
    #[case::rounded_down((0, 5, 4), 1)]
    #[case::half_up((0, 12, 8), 2)]
    #[case::largest((0, 65536, 1), 65536)]
    #[case::size_zero((0, 0, 1), 0)]
    fn downsamples(#[case] x: (i32, i32, i32), #[case] ds: u32) {
        match entry(&xy(x, x), 0) {
            Ok((sb, rest)) => {
                assert_eq!((sb.downsample, sb.w, rest.len()), (ds, x.2 as u32, 0));
            }
            Err(e) => assert_eq!(
                (ds, e.to_string()),
                (0, "corrupt file: X of size 0 stored as 1".into())
            ),
        }
    }

    /// A subblock's downsample comes from its longer stored side: on the last few pixels of a
    /// scene, a side of one or two stored pixels rounds to another downsample than its level's.
    #[rstest]
    #[case::narrow((0, 3, 1), (0, 512, 256), 2)]
    #[case::narrow_of_one_pixel((0, 1, 1), (0, 1024, 256), 4)]
    #[case::low((0, 512, 256), (0, 3, 1), 2)]
    #[case::square((0, 512, 256), (0, 512, 256), 2)]
    fn downsamples_of_edge_subblocks(
        #[case] x: (i32, i32, i32),
        #[case] y: (i32, i32, i32),
        #[case] ds: u32,
    ) {
        assert_eq!(entry(&xy(x, y), 0).unwrap().0.downsample, ds);
    }

    /// Other planes than 0 are another image (Unsupported); named dimensions keep their start.
    #[rstest]
    #[case::channel_1("C", 1, false)]
    #[case::focus_minus_1("Z", -1, false)]
    #[case::time_max("T", i32::MAX, false)]
    #[case::channel_0("C", 0, true)]
    #[case::scene_negative("S", -3, true)]
    #[case::mosaic_max("M", i32::MAX, true)]
    #[case::unnamed("", 0, true)]
    fn planes(#[case] name: &str, #[case] start: i32, #[case] ok: bool) {
        let e = dv(
            3,
            0,
            0,
            &[("X", 0, 8, 8), ("Y", 0, 8, 8), (name, start, 1, 1)],
        );
        match entry(&e, 0) {
            Ok((sb, _)) => {
                assert!(ok);
                assert_eq!(
                    (sb.scene, sb.m),
                    match name {
                        "S" => (start, 0),
                        "M" => (0, start),
                        _ => (0, 0),
                    }
                );
            }
            Err(e) => {
                assert!(!ok);
                assert!(matches!(e, Error::Unsupported { .. }), "{e}");
                assert!(
                    e.to_string().contains(&format!("({name} = {start})")),
                    "{e}"
                );
            }
        }
    }

    /// A subblock in another file of a multi-file CZI is refused (Unsupported), not read at its
    /// position in this file; a negative file part is damage.
    #[rstest]
    #[case::part_1(1)]
    #[case::part_max(i32::MAX)]
    #[case::part_negative(-1)]
    #[case::part_min(i32::MIN)]
    fn subblocks_in_other_file_parts_are_refused(#[case] part: i32) {
        let mut e = xy((0, 8, 8), (0, 8, 8));
        e[14..18].copy_from_slice(&part.to_le_bytes());
        let err = entry(&e, 0).err().unwrap();
        if part > 0 {
            assert!(matches!(err, Error::Unsupported { .. }), "{err}");
            assert!(
                err.to_string()
                    .contains(&format!("multi-file CZI (subblock in file part {part})")),
                "{err}"
            );
        } else {
            assert_eq!(err.to_string(), format!("corrupt file: file part {part}"));
        }
        // file part 0 is this file
        e[14..18].copy_from_slice(&0i32.to_le_bytes());
        assert!(entry(&e, 0).is_ok());
    }

    #[test]
    fn positions_saturate() {
        let (sb, _) = entry(
            &dv(3, u64::MAX - 1, 0, &[("X", 0, 8, 8), ("Y", 0, 8, 8)]),
            10,
        )
        .unwrap();
        assert_eq!(sb.pos, u64::MAX);
    }

    #[rstest]
    #[case::two(2, 288)]
    #[case::ten(10, 288)]
    #[case::eleven(11, 32 + 16 + 32 + 220)]
    #[case::twelve(12, 32 + 16 + 32 + 240)]
    #[case::sixty_four(64, 32 + 16 + 32 + 1280)]
    fn subblock_header_lengths(#[case] dimensions: u32, #[case] want: u64) {
        let sb = Subblock {
            dimensions,
            ..sub()
        };
        assert_eq!(sb.header_len(), want);
    }

    fn sub() -> Subblock {
        Subblock {
            pos: 0,
            pixel_type: 3,
            compression: 0,
            x: 0,
            y: 0,
            w: 1,
            h: 1,
            downsample: 1,
            scene: 0,
            m: 0,
            dimensions: 2,
        }
    }

    #[rstest]
    #[case(PIXEL_BGR24, 3)]
    #[case(PIXEL_BGR48, 6)]
    #[case(0, 3)]
    fn bytes_per_pixel(#[case] pixel_type: i32, #[case] want: usize) {
        assert_eq!(
            Subblock {
                pixel_type,
                ..sub()
            }
            .bytes_per_pixel(),
            want
        );
    }

    #[rstest]
    #[case::nul_ended(b"Label\0junk", "Label")]
    #[case::whole(b"JPG", "JPG")]
    #[case::empty(b"", "")]
    #[case::nul_first(b"\0abc", "")]
    #[case::not_utf8(b"a\xffb\0", "a\u{fffd}b")]
    fn fixed_strings(#[case] b: &[u8], #[case] want: &str) {
        assert_eq!(fixed_str(b), want);
    }

    #[rstest]
    #[case::inside(0, 99, Ok(99))]
    #[case::base(50, 49, Ok(99))]
    #[case::zero(0, 0, Err(()))]
    #[case::at_the_end(0, 100, Err(()))]
    #[case::overflow(u64::MAX, 1, Err(()))]
    #[case::rel_max(1, u64::MAX, Err(()))]
    fn absolute_positions(
        #[case] base: u64,
        #[case] rel: u64,
        #[case] want: std::result::Result<u64, ()>,
    ) {
        let f = mem(vec![0; 100]);
        match want {
            Ok(p) => assert_eq!(absolute(&f, base, rel, "x").unwrap(), p),
            Err(()) => assert_eq!(
                absolute(&f, base, rel, "x").unwrap_err().to_string(),
                format!("corrupt file: CZI: x at {rel}, outside the file")
            ),
        }
    }

    /// A file: the file header at `base` (directory, metadata, attachments relative to it),
    /// then the segments, each at its position.
    fn file_of(base: u64, rel: [u64; 3], segs: &[(u64, Vec<u8>)]) -> Vec<u8> {
        let mut f = vec![0u8; base as usize];
        let mut h = vec![0u8; 112];
        h[..11].copy_from_slice(b"ZISRAWFILE\0");
        h[84..92].copy_from_slice(&rel[0].to_le_bytes());
        h[92..100].copy_from_slice(&rel[1].to_le_bytes());
        h[104..112].copy_from_slice(&rel[2].to_le_bytes());
        f.extend_from_slice(&h);
        for (at, s) in segs {
            let at = (base + at) as usize;
            if f.len() < at + s.len() {
                f.resize(at + s.len(), 0);
            }
            f[at..at + s.len()].copy_from_slice(s);
        }
        f
    }

    #[test]
    fn file_headers() {
        let f = mem(file_of(1000, [1, 2, 3], &[]));
        let h = block_on(file_header(&f, 1000)).unwrap();
        assert_eq!(
            (h.base, h.directory, h.metadata, h.attachments),
            (1000, 1, 2, 3)
        );
        for at in [0, 999, 1001] {
            let e = block_on(file_header(&f, at)).err().unwrap().to_string();
            assert_eq!(
                e,
                format!("corrupt file: CZI: no ZISRAWFILE segment at {at}")
            );
        }
        let cut = mem(file_of(0, [1, 2, 3], &[])[..111].to_vec());
        assert_eq!(
            block_on(file_header(&cut, 0)).err().unwrap().to_string(),
            "corrupt file: CZI: no ZISRAWFILE segment at 0"
        );
        assert!(is_czi(b"ZISRAWFILE\0"));
        assert!(!is_czi(b"ZISRAWFILE"));
        assert!(!is_czi(b"ZISRAWFILE1"));
    }

    /// The metadata segment: its length at byte 32 of the header, the XML 288 bytes in.
    fn metadata(xml: &[u8], len: i32) -> Vec<u8> {
        let mut d = vec![0u8; 256];
        d[..4].copy_from_slice(&len.to_le_bytes());
        d.extend_from_slice(xml);
        seg("ZISRAWMETADATA", &d)
    }

    #[rstest]
    #[case::fine(metadata(b"<a/>", 4), Ok("<a/>"))]
    #[case::empty(metadata(b"", 0), Ok(""))]
    #[case::shorter_length(metadata(b"<a/>xx", 4), Ok("<a/>"))]
    #[case::negative(metadata(b"<a/>", -1), Err("CZI: metadata of -1 bytes"))]
    #[case::past_256_mib(metadata(b"<a/>", (256 << 20) + 1), Err("CZI: metadata of 268435457 bytes"))]
    #[case::past_the_end(metadata(b"<a/>", 5), Err("outside a blob of 404 bytes"))]
    #[case::not_utf8(metadata(b"<\xff/>", 4), Err("CZI: metadata is not UTF-8"))]
    #[case::other_segment(seg("ZISRAWATTDIR", &[0; 256]), Err("CZI: no ZISRAWMETADATA segment at 112"))]
    #[case::header_cut(seg("ZISRAWMETADATA", &[0; 200]), Err("CZI: no ZISRAWMETADATA segment at 112"))]
    fn metadata_segments(#[case] m: Vec<u8>, #[case] want: std::result::Result<&str, &str>) {
        let f = mem(file_of(0, [0, 112, 0], &[(112, m)]));
        let h = block_on(file_header(&f, 0)).unwrap();
        match want {
            Ok(x) => assert_eq!(block_on(metadata_xml(&f, &h)).unwrap(), x),
            Err(w) => {
                let e = block_on(metadata_xml(&f, &h)).unwrap_err().to_string();
                assert!(e.contains(w), "{e}");
            }
        }
    }

    /// An attachment directory of entries (schema, position, type, name).
    fn attdir(count: i32, entries: &[(&[u8; 2], u64, &str, &str)]) -> Vec<u8> {
        let mut d = vec![0u8; 256];
        d[..4].copy_from_slice(&count.to_le_bytes());
        for (schema, pos, ty, name) in entries {
            let mut e = vec![0u8; 128];
            e[..2].copy_from_slice(*schema);
            e[12..20].copy_from_slice(&pos.to_le_bytes());
            e[40..40 + ty.len()].copy_from_slice(ty.as_bytes());
            e[48..48 + name.len()].copy_from_slice(name.as_bytes());
            d.extend_from_slice(&e);
        }
        seg("ZISRAWATTDIR", &d)
    }

    fn attach(len: i32, data: usize) -> Vec<u8> {
        let mut d = vec![0u8; 256];
        d[..4].copy_from_slice(&len.to_le_bytes());
        d.extend(std::iter::repeat_n(7, data));
        seg("ZISRAWATTACH", &d)
    }

    #[test]
    fn attachment_directories() {
        let a = attdir(
            2,
            &[
                (b"A1", 1000, "JPG", "Label"),
                (b"A1", 2000, "CZI", "SlidePreview"),
            ],
        );
        let f = mem(file_of(
            0,
            [0, 0, 112],
            &[(112, a), (1000, attach(10, 10)), (2000, attach(4, 4))],
        ));
        let h = block_on(file_header(&f, 0)).unwrap();
        let at = block_on(attachments(&f, &h)).unwrap();
        let got: Vec<_> = at
            .iter()
            .map(|a| (a.name.as_str(), a.file_type.as_str(), a.pos, a.data_pos()))
            .collect();
        assert_eq!(
            got,
            [
                ("Label", "JPG", 1000, 1288),
                ("SlidePreview", "CZI", 2000, 2288)
            ]
        );
        assert_eq!(block_on(attachment_len(&f, &at[0])).unwrap(), 10);
        // the last one ends the file
        assert_eq!(block_on(attachment_len(&f, &at[1])).unwrap(), 4);
        // none
        let none = FileHeader {
            attachments: 0,
            ..h
        };
        assert!(block_on(attachments(&f, &none)).unwrap().is_empty());
    }

    #[rstest]
    #[case::negative_count(attdir(-1, &[]), "CZI: attachment directory of -1 entries")]
    #[case::count_past_the_end(attdir(100, &[(b"A1", 1000, "JPG", "L")]), "CZI: attachment directory of 100 entries")]
    #[case::count_max(attdir(i32::MAX, &[]), "CZI: attachment directory of 2147483647 entries")]
    fn attachment_directories_refused(#[case] a: Vec<u8>, #[case] what: &str) {
        let f = mem(file_of(0, [0, 0, 112], &[(112, a), (1000, attach(1, 1))]));
        let h = block_on(file_header(&f, 0)).unwrap();
        assert_eq!(
            block_on(attachments(&f, &h)).err().unwrap().to_string(),
            format!("corrupt file: {what}")
        );
    }

    /// A damaged entry (not of schema A1, outside the file) is left out, the others kept.
    #[rstest]
    // entries past the ones written: zeros, not A1
    #[case::count_past_the_entries(attdir(3, &[(b"A1", 1000, "JPG", "L")]), 1)]
    #[case::not_a1(attdir(1, &[(b"A2", 1000, "JPG", "L")]), 0)]
    #[case::position_zero(attdir(1, &[(b"A1", 0, "JPG", "L")]), 0)]
    #[case::position_past_the_end(attdir(1, &[(b"A1", 1 << 20, "JPG", "L")]), 0)]
    fn damaged_attachment_entries_are_skipped(#[case] a: Vec<u8>, #[case] kept: usize) {
        let f = mem(file_of(0, [0, 0, 112], &[(112, a), (1000, attach(1, 1))]));
        let h = block_on(file_header(&f, 0)).unwrap();
        assert_eq!(block_on(attachments(&f, &h)).unwrap().len(), kept);
    }

    /// An attachment in another file of a multi-file CZI is left out, the others kept.
    #[rstest]
    #[case::part_1(1)]
    #[case::part_negative(-1)]
    fn attachments_in_other_file_parts_are_skipped(#[case] part: i32) {
        let mut a = attdir(
            2,
            &[(b"A1", 1000, "JPG", "Label"), (b"A1", 1000, "JPG", "Macro")],
        );
        // the second entry's file part: segment header, 256 bytes, one entry, offset 20
        let at = 32 + 256 + 128 + 20;
        a[at..at + 4].copy_from_slice(&part.to_le_bytes());
        let f = mem(file_of(0, [0, 0, 112], &[(112, a), (1000, attach(1, 1))]));
        let h = block_on(file_header(&f, 0)).unwrap();
        let names: Vec<_> = block_on(attachments(&f, &h))
            .unwrap()
            .into_iter()
            .map(|a| a.name)
            .collect();
        assert_eq!(names, ["Label"]);
    }

    #[rstest]
    #[case::negative(attach(-1, 0), "CZI: attachment L of -1 bytes")]
    #[case::one_past(attach(5, 4), "CZI: attachment L of 5 bytes")]
    #[case::other_segment(seg("ZISRAWSUBBLOCK", &[0; 256]), "CZI: no ZISRAWATTACH segment at 1000")]
    fn attachment_lengths_refused(#[case] seg_bytes: Vec<u8>, #[case] what: &str) {
        let f = mem(file_of(0, [0, 0, 0], &[(1000, seg_bytes)]));
        let a = Attachment {
            name: "L".into(),
            file_type: "JPG".into(),
            pos: 1000,
        };
        assert_eq!(
            block_on(attachment_len(&f, &a)).err().unwrap().to_string(),
            format!("corrupt file: {what}")
        );
    }

    /// A directory segment: count at byte 32, entries 128 bytes into the data.
    fn directory_seg(count: i32, entries: &[Vec<u8>]) -> Vec<u8> {
        let mut d = vec![0u8; 128];
        d[..4].copy_from_slice(&count.to_le_bytes());
        entries.iter().for_each(|e| d.extend_from_slice(e));
        seg("ZISRAWDIRECTORY", &d)
    }

    #[rstest]
    #[case::negative(directory_seg(-1, &[]), "corrupt file: CZI: subblock directory of -1 entries in 0 bytes")]
    #[case::bytes_after(directory_seg(0, &[xy((0, 8, 8), (0, 8, 8))]), "corrupt file: CZI: 72 bytes after the subblock directory")]
    #[case::bad_entry(directory_seg(1, &[{ let mut e = xy((0, 8, 8), (0, 8, 8)); e[0] = 0; e }]), "corrupt file: CZI: directory entry 0: not a DV entry")]
    #[case::second_entry(directory_seg(2, &[dv(3, 200, 0, &[("X", 0, 8, 8), ("Y", 0, 8, 8)]), xy((0, 8, 8), (0, -2, 8))]), "corrupt file: CZI: directory entry 1: Y of size -2 stored as 8")]
    #[case::subblock_at_the_end(directory_seg(1, &[dv(3, 4096, 0, &[("X", 0, 8, 8), ("Y", 0, 8, 8)])]), "corrupt file: CZI: subblock 0 at 4096 outside the file")]
    #[case::other_plane(directory_seg(1, &[dv(3, 200, 0, &[("X", 0, 8, 8), ("Y", 0, 8, 8), ("C", 2, 1, 1)])]), "CZI: unsupported planes other than 0 (C = 2)")]
    fn directories_refused(#[case] d: Vec<u8>, #[case] what: &str) {
        let mut b = file_of(0, [112, 0, 0], &[(112, d)]);
        b.resize(4096, 0);
        let f = mem(b);
        let h = block_on(file_header(&f, 0)).unwrap();
        assert_eq!(block_on(directory(&f, &h)).err().unwrap().to_string(), what);
    }

    /// Subblock data sizes: negative metadata or data sizes, data past the end, sums that
    /// overflow.
    #[rstest]
    #[case::negative_meta(-1, 3, "CZI: subblock of 3 bytes")]
    #[case::negative_size(0, -1, "CZI: subblock of -1 bytes")]
    #[case::size_min(0, i64::MIN, "CZI: subblock of -9223372036854775808 bytes")]
    fn subblock_sizes_refused(#[case] meta: i32, #[case] size: i64, #[case] what: &str) {
        let mut d = vec![0u8; 256];
        d[..4].copy_from_slice(&meta.to_le_bytes());
        d[8..16].copy_from_slice(&size.to_le_bytes());
        let s = seg("ZISRAWSUBBLOCK", &d);
        assert_eq!(
            data_in(sub().header_len(), &s).unwrap_err().to_string(),
            format!("corrupt file: {what}")
        );
    }

    #[test]
    fn subblock_data_at_the_limits() {
        let mut d = vec![0u8; 256];
        d[..4].copy_from_slice(&i32::MAX.to_le_bytes());
        d[8..16].copy_from_slice(&i64::MAX.to_le_bytes());
        let s = seg("ZISRAWSUBBLOCK", &d);
        assert_eq!(data_in(sub().header_len(), &s).unwrap(), None);
        // empty data right at the end of the segment
        let mut d = vec![0u8; 256];
        d[8..16].copy_from_slice(&0u64.to_le_bytes());
        let s = seg("ZISRAWSUBBLOCK", &d);
        assert_eq!(data_in(sub().header_len(), &s).unwrap(), Some(288..288));
        // 47 bytes: no sizes
        assert!(data_in(sub().header_len(), &seg("ZISRAWSUBBLOCK", &[0; 15])).is_err());
    }
}
