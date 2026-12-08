//! The fixed header of a KFB file, the records of its tile index and its image records.
//!
//! Every structure is a record framed by two 4-byte markers: `F1 kk EE EE` opens a record of
//! kind `kk`, `FF kk EE EE` closes it. Kind 1 is the file header, 2 an image (macro or
//! thumbnail), 3 the label, 4 a tile of the index. The header gives the offset of each record
//! the reader needs; nothing is found by a scan of the file.

use crate::core::{
    cursor::{Cursor, Endian},
    error::{Feature, Result, bail, unsupported},
    source::Container,
};

/// Bytes of the fixed header the reader parses.
pub(super) const HEADER_LEN: usize = 0x60;
/// Bytes of one tile record of the index.
pub(super) const TILE_RECORD: usize = 64;
/// Bytes of the header of an image record; its JPEG follows.
pub(super) const IMAGE_RECORD: usize = 52;

/// The record kinds.
pub(super) const KIND_HEADER: u8 = 1;
pub(super) const KIND_IMAGE: u8 = 2;
pub(super) const KIND_LABEL: u8 = 3;
const KIND_TILE: u8 = 4;

/// Whether `b` holds, at `at`, the marker that opens (`F1`) or closes (`FF`) a record of `kind`.
fn marker(b: &[u8], at: usize, end: u8, kind: u8) -> bool {
    b.get(at..at + 4) == Some(&[end, kind, 0xee, 0xee][..])
}

fn opens(b: &[u8], at: usize, kind: u8) -> bool {
    marker(b, at, 0xf1, kind)
}

fn closes(b: &[u8], at: usize, kind: u8) -> bool {
    marker(b, at, 0xff, kind)
}

/// The two magics after the first marker: `KFB\0` for brightfield, `KFBF` for fluorescence.
const MAGIC: &[u8; 4] = b"KFB\0";
const MAGIC_FLUORESCENCE: &[u8; 4] = b"KFBF";

/// Whether `head` starts like a KFB file: the marker of the header record and a KFB magic.
/// Both are needed: the marker alone is four bytes that may occur anywhere.
pub(super) fn is_kfb(head: &[u8]) -> bool {
    head.len() >= HEADER_LEN
        && opens(head, 0, KIND_HEADER)
        && matches!(head.get(4..8), Some(m) if m == MAGIC || m == MAGIC_FLUORESCENCE)
}

/// The fixed header, as the file states it.
#[derive(Clone, Debug)]
pub(super) struct Header {
    pub version: f32,
    /// Records of the tile index.
    pub tiles: u32,
    pub width: u32,
    pub height: u32,
    /// The objective's magnification (20 for 20x); 0 when unset.
    pub objective: u32,
    /// Seconds the scan took, and when it ended (Unix time); 0 when unset.
    pub scan_seconds: u32,
    pub scan_time: u32,
    /// Offsets of the macro, label and thumbnail records; 0 when absent.
    pub macro_at: u32,
    pub label_at: u32,
    pub thumbnail_at: u32,
    /// Offset of the tile index. Tile offsets are relative to it.
    pub index_at: u32,
    /// Microns per pixel, the same on both axes.
    pub mpp: f32,
    /// The nominal tile side (256).
    pub tile_size: u32,
}

impl Header {
    /// Parses the first [`HEADER_LEN`] bytes of a file that [`is_kfb`] accepts.
    ///
    /// # Errors
    ///
    /// A fluorescence file, a tile codec other than JPEG, an empty image, or no tile index.
    pub fn parse(head: &[u8]) -> Result<Header> {
        if !is_kfb(head) {
            bail!(Unrecognised, "KFB: no header record");
        }
        if head.get(4..8) == Some(&MAGIC_FLUORESCENCE[..]) {
            return Err(unsupported(
                Container::Kfb,
                Feature::Layout("a fluorescence slide (KFBF)".into()),
            ));
        }
        let mut c = Cursor::new(head, Endian::Little);
        c.seek(0x0c)?;
        let version = c.f32()?;
        let tiles = c.u32()?;
        let height = c.u32()?;
        let width = c.u32()?;
        let objective = c.u32()?;
        let codec = c.take(8)?;
        let scan_seconds = c.u32()?;
        let scan_time = c.u32()?;
        c.seek(0x34)?;
        let macro_at = c.u32()?;
        let label_at = c.u32()?;
        let thumbnail_at = c.u32()?;
        c.seek(0x44)?;
        let index_at = c.u32()?;
        c.seek(0x4c)?;
        let mpp = c.f32()?;
        c.seek(0x58)?;
        let tile_size = c.u32()?;

        let name = codec.split(|&b| b == 0).next().unwrap_or_default();
        if !name.eq_ignore_ascii_case(b"JPEG") {
            return Err(unsupported(
                Container::Kfb,
                Feature::Compression(
                    format!("tile codec {:?}", String::from_utf8_lossy(name)).into(),
                ),
            ));
        }
        if width == 0 || height == 0 {
            bail!(Inconsistent, "KFB: an image of {width} x {height}");
        }
        if tiles == 0 || index_at == 0 {
            bail!(Inconsistent, "KFB: no tile index");
        }
        Ok(Header {
            version,
            tiles,
            width,
            height,
            objective,
            scan_seconds,
            scan_time,
            macro_at,
            label_at,
            thumbnail_at,
            index_at,
            mpp,
            tile_size,
        })
    }
}

/// One record of the tile index, its offset already absolute.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct TileRecord {
    /// Position and size in the pixels of its level. Edge tiles are stored cropped.
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    /// The magnification of its level (20.0, 10.0, ...): the level it belongs to.
    pub mag: f32,
    pub offset: u64,
    pub len: u32,
}

/// Parses record `i` of the index (`r`, [`TILE_RECORD`] bytes). `index_at` is the index's
/// offset and `file_len` the file's length.
///
/// The offset field is the tile's offset minus the index's: negative, since the tiles come
/// before the index. Read as a signed 64-bit value it lands in the file. A field whose high 32
/// bits are zero may hold only the low 32 bits of that value (wrapped modulo 2^32): it is read
/// that way when the first reading does not land in the file.
///
/// # Errors
///
/// The record is not framed as a tile, states an empty tile or a magnification that is not a
/// positive number, or its bytes are not in the file.
pub(super) fn tile_record(r: &[u8], i: u64, index_at: u64, file_len: u64) -> Result<TileRecord> {
    if !opens(r, 0, KIND_TILE) || !closes(r, 60, KIND_TILE) {
        bail!(Unrecognised, "KFB: tile record {i} is not framed as one");
    }
    let mut c = Cursor::new(r, Endian::Little);
    c.seek(4)?;
    let (x, y, w, h) = (c.u32()?, c.u32()?, c.u32()?, c.u32()?);
    let mag = c.f32()?;
    c.seek(32)?;
    let len = c.u32()?;
    let rel = c.i64()?;
    if w == 0 || h == 0 || len == 0 {
        bail!(
            Inconsistent,
            "KFB: tile record {i} of {w} x {h}, {len} bytes"
        );
    }
    if !(mag.is_finite() && mag > 0.0) {
        bail!(Inconsistent, "KFB: tile record {i} of magnification {mag}");
    }
    let fits = |at: u64| {
        at.checked_add(u64::from(len))
            .is_some_and(|end| end <= file_len)
    };
    let signed = index_at.checked_add_signed(rel).filter(|&at| fits(at));
    // only a field whose high 32 bits are zero is read as 32 bits: other values are damage
    let wrapped = u32::try_from(rel)
        .ok()
        .zip(u32::try_from(index_at).ok())
        // the low 32 bits of the sum
        .map(|(rel, index)| u64::from(index.wrapping_add(rel)))
        .filter(|&at| fits(at));
    let Some(offset) = signed.or(wrapped) else {
        bail!(
            OutOfRange,
            "KFB: tile record {i}: {len} bytes at {rel} from the index, outside the file"
        );
    };
    Ok(TileRecord {
        x,
        y,
        w,
        h,
        mag,
        offset,
        len,
    })
}

/// Where the JPEG of an image record is: its range in the file. `None` when the record at that
/// offset is not an image of `kind`, or its JPEG is not in the file: the image is left out.
pub(super) fn image_jpeg(r: &[u8], at: u64, kind: u8, file_len: u64) -> Option<(u64, u64)> {
    if !opens(r, 0, kind) {
        return None;
    }
    let mut c = Cursor::new(r, Endian::Little);
    c.seek(20).ok()?;
    let len = u64::from(c.u32().ok()?);
    let header = u64::from(c.u32().ok()?);
    if len == 0 || header < 8 {
        return None;
    }
    let start = at.checked_add(header)?;
    let end = start.checked_add(len)?;
    (end <= file_len).then_some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::error::{Error, ErrorKind};

    fn head() -> Vec<u8> {
        let mut b = vec![0u8; HEADER_LEN];
        b[0..4].copy_from_slice(&[0xf1, 1, 0xee, 0xee]);
        b[4..8].copy_from_slice(MAGIC);
        b[0x0c..0x10].copy_from_slice(&1.7f32.to_le_bytes());
        b[0x10..0x14].copy_from_slice(&6u32.to_le_bytes());
        b[0x14..0x18].copy_from_slice(&300u32.to_le_bytes());
        b[0x18..0x1c].copy_from_slice(&700u32.to_le_bytes());
        b[0x1c..0x20].copy_from_slice(&20u32.to_le_bytes());
        b[0x20..0x24].copy_from_slice(b"JPEG");
        b[0x44..0x48].copy_from_slice(&4096u32.to_le_bytes());
        b[0x4c..0x50].copy_from_slice(&0.25f32.to_le_bytes());
        b[0x58..0x5c].copy_from_slice(&256u32.to_le_bytes());
        b
    }

    fn record(rel: i64, len: u32) -> Vec<u8> {
        let mut r = vec![0u8; 64];
        r[0..4].copy_from_slice(&[0xf1, 4, 0xee, 0xee]);
        for (at, v) in [(4, 256u32), (8, 0), (12, 256), (16, 100)] {
            r[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        r[20..24].copy_from_slice(&20f32.to_le_bytes());
        r[32..36].copy_from_slice(&len.to_le_bytes());
        r[36..44].copy_from_slice(&rel.to_le_bytes());
        r[60..64].copy_from_slice(&[0xff, 4, 0xee, 0xee]);
        r
    }

    /// The fields at their offsets: the tile count at 0x10 is not the width, which is at 0x18.
    #[test]
    fn parses_the_fields() {
        let h = Header::parse(&head()).unwrap();
        assert_eq!((h.width, h.height, h.tiles), (700, 300, 6));
        assert_eq!((h.objective, h.tile_size, h.index_at), (20, 256, 4096));
        assert!((h.mpp - 0.25).abs() < 1e-9 && (h.version - 1.7).abs() < 1e-6);
    }

    #[test]
    fn detection_needs_the_marker_and_the_magic() {
        assert!(is_kfb(&head()));
        let mut b = head();
        b[4..8].copy_from_slice(b"TIFF");
        assert!(!is_kfb(&b));
        let mut b = head();
        b[0] = 0;
        assert!(!is_kfb(&b));
        assert!(!is_kfb(&head()[..HEADER_LEN - 1]));
        assert!(!is_kfb(b"KFB\0"));
    }

    /// Fluorescence files and codecs other than JPEG are refused by name.
    #[test]
    fn refuses_what_it_does_not_read() {
        let mut b = head();
        b[4..8].copy_from_slice(MAGIC_FLUORESCENCE);
        let e = Header::parse(&b).unwrap_err();
        assert!(matches!(e, Error::Unsupported { .. }) && e.to_string().contains("KFBF"));
        let mut b = head();
        b[0x20..0x24].copy_from_slice(b"HEVC");
        let e = Header::parse(&b).unwrap_err();
        assert!(e.to_string().contains("HEVC"), "{e}");
    }

    #[test]
    fn refuses_an_empty_image_or_no_index() {
        for (at, what) in [
            (0x18, "image"),
            (0x14, "image"),
            (0x10, "index"),
            (0x44, "index"),
        ] {
            let mut b = head();
            b[at..at + 4].fill(0);
            let e = Header::parse(&b).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
            assert!(e.to_string().contains(what), "{e}");
        }
    }

    /// The offset field read as signed from the index, or as its low 32 bits wrapped.
    #[test]
    fn tile_offsets_from_the_index() {
        let t = tile_record(&record(-3000, 100), 0, 4096, 5000).unwrap();
        assert_eq!(
            (t.x, t.y, t.w, t.h, t.offset, t.len),
            (256, 0, 256, 100, 1096, 100)
        );
        // only the low 32 bits stored: 2^32 - 3000
        let low = i64::from((-3000i64) as u32);
        let t = tile_record(&record(low, 100), 0, 4096, 5000).unwrap();
        assert_eq!(t.offset, 1096);
    }

    #[test]
    fn refuses_bad_tile_records() {
        let cases: [(Vec<u8>, &str); 6] = [
            (record(-5000, 100), "outside the file"),
            (record(-3000, 4000), "outside the file"),
            (record(1 << 40, 100), "outside the file"),
            (record(-3000, 0), "0 bytes"),
            (
                {
                    let mut r = record(-3000, 100);
                    r[61] = 3;
                    r
                },
                "not framed",
            ),
            (
                {
                    let mut r = record(-3000, 100);
                    r[20..24].copy_from_slice(&f32::NAN.to_le_bytes());
                    r
                },
                "magnification",
            ),
        ];
        for (r, what) in cases {
            let e = tile_record(&r, 7, 4096, 5000).unwrap_err();
            assert!(e.to_string().contains(what), "{e}");
            assert_eq!(e.kind(), ErrorKind::BadInput, "{e}");
        }
        // a short record is refused, not read past its end
        assert!(tile_record(&record(-3000, 100)[..40], 0, 4096, 5000).is_err());
    }

    #[test]
    fn image_records() {
        let mut r = vec![0u8; IMAGE_RECORD];
        r[0..4].copy_from_slice(&[0xf1, 2, 0xee, 0xee]);
        r[20..24].copy_from_slice(&500u32.to_le_bytes());
        r[24..28].copy_from_slice(&52u32.to_le_bytes());
        assert_eq!(image_jpeg(&r, 1000, KIND_IMAGE, 1552), Some((1052, 1552)));
        assert_eq!(image_jpeg(&r, 1000, KIND_IMAGE, 1551), None, "past the end");
        assert_eq!(image_jpeg(&r, 1000, KIND_LABEL, 9999), None, "another kind");
        assert_eq!(image_jpeg(&r, u64::MAX - 10, KIND_IMAGE, u64::MAX), None);
        assert_eq!(image_jpeg(&r[..20], 1000, KIND_IMAGE, 9999), None);
    }
}
