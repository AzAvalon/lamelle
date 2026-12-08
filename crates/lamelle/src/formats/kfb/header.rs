//! Parsing the bytes of a KFB file: its first 0x60 bytes, its tile records and its image
//! records.
//!
//! Each structure of the file sits between two 4-byte tags. The first byte of a tag is `F1`
//! at the start of a structure and `FF` at its end, the second byte says what the structure
//! is, and the last two bytes are `EE EE`. The reader never searches for tags: it reads each
//! structure at the offset the header gives, and the tags only confirm it.

use crate::core::{
    cursor::{Cursor, Endian, wide},
    error::{Feature, Result, bail, unsupported},
    source::Container,
};

/// What a tagged structure holds: the second byte of its tags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum Part {
    /// The first 0x60 bytes of the file.
    Head = 1,
    /// The macro or the thumbnail.
    Picture = 2,
    Label = 3,
    /// One entry of the tile index.
    TileEntry = 4,
}

/// Whether `b` has the tag of `part` at `at`: `first` is `0xf1` (start) or `0xff` (end).
fn tagged(b: &[u8], at: usize, first: u8, part: Part) -> bool {
    at.checked_add(4)
        .and_then(|end| b.get(at..end))
        .is_some_and(|t| t == [first, part as u8, 0xee, 0xee])
}

/// Bytes the reader parses at the start of the file.
pub(super) const HEAD_BYTES: usize = 0x60;
/// Bytes of an entry of the tile index.
pub(super) const ENTRY_BYTES: usize = 64;
/// Bytes the reader fetches of an image record: its fields, up to its JPEG.
pub(super) const PICTURE_HEAD_BYTES: usize = 52;

/// `KFB\0` marks a brightfield file, `KFBF` a fluorescence one. Either comes right after the
/// start tag of the head.
const BRIGHTFIELD: [u8; 4] = *b"KFB\0";
const FLUORESCENCE: [u8; 4] = *b"KFBF";

/// Whether the file starts as a KFB file does. The start tag and a magic are both checked: a
/// file of another format will not hold both at these offsets.
pub(super) fn is_kfb(start: &[u8]) -> bool {
    let magic = start.get(4..8);
    start.len() >= HEAD_BYTES
        && tagged(start, 0, 0xf1, Part::Head)
        && (magic == Some(&BRIGHTFIELD[..]) || magic == Some(&FLUORESCENCE[..]))
}

/// What the head of the file states.
#[derive(Clone, Debug)]
pub(super) struct Header {
    /// Level 0, in pixels.
    pub width: u32,
    pub height: u32,
    /// Microns per pixel, one value for both axes.
    pub mpp: f32,
    /// The objective (20 for 20x); 0 when unset.
    pub objective: u32,
    /// The side of a whole tile (256 in the files described).
    pub tile_size: u32,
    /// Entries of the tile index, and where the index starts. Tile offsets count from there.
    pub entries: u32,
    pub index_at: u32,
    /// Where the label, the macro and the thumbnail records are; 0 when absent. The
    /// thumbnail record starts right after the index.
    pub label_at: u32,
    pub macro_at: u32,
    pub thumbnail_at: u32,
    pub version: f32,
    /// When the scan ended (Unix seconds); 0 when unset.
    pub scan_time: u32,
    /// The codec's name, as stated ("JPEG").
    pub codec: String,
    /// The scanner's tags after the head, as far as the bytes the probe read hold them.
    pub tags: Vec<ScanTag>,
}

/// One tag of the scanner's block after the head: an id and its bytes. Tag 29 is the
/// scanner's serial number; the others are kept as they are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ScanTag {
    pub id: u32,
    pub bytes: Vec<u8>,
}

/// The id of the scanner serial number tag.
pub(super) const SERIAL_TAG: u32 = 29;

impl ScanTag {
    /// The value as a number: 4 bytes.
    pub fn number(&self) -> Option<u32> {
        Some(u32::from_le_bytes(self.bytes.as_slice().try_into().ok()?))
    }

    /// The value as text: printable, without its trailing NULs; `None` when empty.
    pub fn text(&self) -> Option<String> {
        let s = String::from_utf8_lossy(&self.bytes);
        let s = s.trim_end_matches('\0').trim();
        (!s.is_empty() && !s.chars().any(char::is_control)).then(|| s.to_string())
    }
}

/// Most tags read, and most bytes of one: the block is metadata, a few hundred bytes.
const MAX_TAGS: u32 = 1024;
const MAX_TAG_BYTES: u64 = 1 << 20;

/// The scanner's tags: after the head's end tag, a count, then `id`, `length` and the bytes
/// of each. As many as `start` holds whole; an empty list when the head has no end tag.
fn scan_tags(start: &[u8]) -> Vec<ScanTag> {
    let mut out = Vec::new();
    if !tagged(start, HEAD_BYTES - 4, 0xff, Part::Head) {
        return out;
    }
    let mut c = Cursor::new(start, Endian::Little);
    let Ok(count) = c.seek(wide(HEAD_BYTES)).and_then(|()| c.u32()) else {
        return out;
    };
    for _ in 0..count.min(MAX_TAGS) {
        let (Ok(id), Ok(len)) = (c.u32(), c.u32()) else {
            break;
        };
        if u64::from(len) > MAX_TAG_BYTES {
            break;
        }
        let Ok(bytes) = c.take(u64::from(len)) else {
            break;
        };
        out.push(ScanTag {
            id,
            bytes: bytes.to_vec(),
        });
    }
    out
}

impl Header {
    /// Reads the head of a file [`is_kfb`] accepts.
    ///
    /// # Errors
    ///
    /// A fluorescence file, tiles in a codec other than JPEG, an index offset past 4 GiB, an
    /// image of no pixels, or no tile index.
    pub fn parse(start: &[u8]) -> Result<Header> {
        if !is_kfb(start) {
            bail!(Unrecognised, "KFB: no head tag and magic");
        }
        if start.get(4..8) == Some(&FLUORESCENCE[..]) {
            return Err(unsupported(
                Container::Kfb,
                Feature::Layout("a fluorescence slide (KFBF)".into()),
            ));
        }
        let c = Cursor::new(start, Endian::Little);
        let at = |pos: u64| -> Result<Cursor<'_>> {
            let mut c = c.clone();
            c.seek(pos)?;
            Ok(c)
        };
        let codec = at(0x20)?.take(8)?;
        let codec = codec.split(|&b| b == 0).next().unwrap_or_default();
        if !codec.eq_ignore_ascii_case(b"JPEG") {
            return Err(unsupported(
                Container::Kfb,
                Feature::Compression(
                    format!("tiles in {:?}", String::from_utf8_lossy(codec)).into(),
                ),
            ));
        }
        // the high half of a 64-bit index offset, if the field is one: files past 4 GiB are
        // not described
        if at(0x48)?.u32()? != 0 {
            return Err(unsupported(
                Container::Kfb,
                Feature::Layout("an index offset past 4 GiB".into()),
            ));
        }
        let h = Header {
            width: at(0x18)?.u32()?,
            height: at(0x14)?.u32()?,
            mpp: at(0x4c)?.f32()?,
            objective: at(0x1c)?.u32()?,
            tile_size: at(0x58)?.u32()?,
            entries: at(0x10)?.u32()?,
            index_at: at(0x44)?.u32()?,
            label_at: at(0x38)?.u32()?,
            macro_at: at(0x34)?.u32()?,
            thumbnail_at: at(0x3c)?.u32()?,
            version: at(0x0c)?.f32()?,
            scan_time: at(0x2c)?.u32()?,
            codec: String::from_utf8_lossy(codec).into_owned(),
            tags: scan_tags(start),
        };
        if h.width == 0 || h.height == 0 {
            bail!(Inconsistent, "KFB: an image of {} x {}", h.width, h.height);
        }
        if h.entries == 0 || h.index_at == 0 {
            bail!(Inconsistent, "KFB: no tile index");
        }
        // the thumbnail record follows the index: the index lies between the two offsets
        if h.thumbnail_at <= h.index_at {
            bail!(
                Inconsistent,
                "KFB: the tile index at {} does not end before the thumbnail at {}",
                h.index_at,
                h.thumbnail_at
            );
        }
        Ok(h)
    }
}

/// How the offsets of a file's tiles are read, decided once for the file by its length.
///
/// An entry stores a tile's offset as that offset minus the index's: a negative value, as the
/// tiles come before the index. One description reads all 64 bits of it as a signed number,
/// the other only its low 32 bits. The index starts below 4 GiB (the head says so in 32 bits),
/// and so do the tiles before it: in a file below 4 GiB the low 32 bits, added to the index's
/// offset modulo 2^32, give the exact offset whatever the high half holds. A larger file needs
/// the whole signed value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Offsets {
    Low32,
    Signed64,
}

impl Offsets {
    pub fn for_file(len: u64) -> Offsets {
        if len <= 1 << 32 {
            Offsets::Low32
        } else {
            Offsets::Signed64
        }
    }
}

/// One entry of the tile index, its offset made absolute.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Entry {
    /// The magnification of the tile's level (20.0, 10.0, ...).
    pub mag: f32,
    /// The tile's place in its level, and its own size (smaller at the edges).
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub offset: u64,
    pub len: u32,
}

/// Reads entry `n` of the index from `e` ([`ENTRY_BYTES`]), in a file whose index starts at
/// `index_at`. The tile's bytes must lie before the index.
///
/// # Errors
///
/// The entry lacks its tags, has a tile of no pixels or no bytes, a magnification that is not
/// a positive number, or bytes that do not lie before the index.
pub(super) fn entry(e: &[u8], n: u64, index_at: u32, offsets: Offsets) -> Result<Entry> {
    if !tagged(e, 0, 0xf1, Part::TileEntry) || !tagged(e, 60, 0xff, Part::TileEntry) {
        bail!(Unrecognised, "KFB: index entry {n} lacks its tags");
    }
    let mut c = Cursor::new(e, Endian::Little);
    c.seek(4)?;
    let (x, y, w, h, mag) = (c.u32()?, c.u32()?, c.u32()?, c.u32()?, c.f32()?);
    c.seek(32)?;
    let (len, rel) = (c.u32()?, c.i64()?);
    if w == 0 || h == 0 || len == 0 {
        bail!(
            Inconsistent,
            "KFB: index entry {n}: {w} x {h} pixels in {len} bytes"
        );
    }
    if !(mag.is_finite() && mag > 0.0) {
        bail!(Inconsistent, "KFB: index entry {n} at magnification {mag}");
    }
    let index = u64::from(index_at);
    let offset = match offsets {
        // the low half of the field, as the low half of the sum
        Offsets::Low32 => Some(u64::from(index_at.wrapping_add(rel as u32))),
        Offsets::Signed64 => index.checked_add_signed(rel),
    };
    match offset {
        Some(at) if at.saturating_add(u64::from(len)) <= index => Ok(Entry {
            mag,
            x,
            y,
            w,
            h,
            offset: at,
            len,
        }),
        _ => bail!(
            OutOfRange,
            "KFB: index entry {n}: {len} bytes at {rel} from the index, not before it"
        ),
    }
}

/// The JPEG of the image record at `at`, as a range of the file. `head` holds the record's
/// first [`PICTURE_HEAD_BYTES`]. `None` when that is not an image record of `part` (both tags,
/// a size), or its JPEG is not in the file: the image is then left out.
pub(super) fn picture(head: &[u8], at: u64, part: Part, file_len: u64) -> Option<(u64, u64)> {
    let mut c = Cursor::new(head, Endian::Little);
    c.seek(8).ok()?;
    let (height, width) = (c.u32().ok()?, c.u32().ok()?);
    c.seek(20).ok()?;
    let (len, fields) = (c.u32().ok()?, c.u32().ok()?);
    let end_tag = usize::try_from(fields).ok()?.checked_sub(4)?;
    let framed = tagged(head, 0, 0xf1, part) && tagged(head, end_tag, 0xff, part);
    if !framed || width == 0 || height == 0 || len == 0 {
        return None;
    }
    let from = at.checked_add(u64::from(fields))?;
    let to = from.checked_add(u64::from(len))?;
    (to <= file_len).then_some((from, to))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::core::error::{Error, ErrorKind};

    /// A head of a 1000 x 600 image, 48 entries at 9000.
    fn start() -> Vec<u8> {
        let mut b = vec![0u8; HEAD_BYTES];
        let mut set = |at: usize, v: &[u8]| b[at..at + v.len()].copy_from_slice(v);
        set(0, &[0xf1, 1, 0xee, 0xee]);
        set(4, &BRIGHTFIELD);
        set(0x0c, &2.0f32.to_le_bytes());
        set(0x10, &48u32.to_le_bytes());
        set(0x14, &600u32.to_le_bytes());
        set(0x18, &1000u32.to_le_bytes());
        set(0x1c, &40u32.to_le_bytes());
        set(0x20, b"jpeg");
        set(0x3c, &12072u32.to_le_bytes());
        set(0x44, &9000u32.to_le_bytes());
        set(0x4c, &0.125f32.to_le_bytes());
        set(0x58, &512u32.to_le_bytes());
        b
    }

    #[test]
    fn reads_the_head() {
        let h = Header::parse(&start()).unwrap();
        assert_eq!(
            (
                h.width,
                h.height,
                h.entries,
                h.index_at,
                h.objective,
                h.tile_size
            ),
            (1000, 600, 48, 9000, 40, 512)
        );
        assert_eq!((h.mpp, h.version), (0.125, 2.0));
        assert_eq!(h.codec, "jpeg");
        assert!(h.tags.is_empty(), "no end tag, no scanner tags");
    }

    /// The scanner's block: as many tags as the bytes hold whole.
    #[test]
    fn scanner_tags() {
        let mut b = start();
        b[0x5c..0x60].copy_from_slice(&[0xff, 1, 0xee, 0xee]);
        b.extend_from_slice(&3u32.to_le_bytes());
        for (id, v) in [(29u32, &b"SN-0042\0"[..]), (7, &5u32.to_le_bytes()[..])] {
            b.extend_from_slice(&id.to_le_bytes());
            b.extend_from_slice(&u32::try_from(v.len()).unwrap().to_le_bytes());
            b.extend_from_slice(v);
        }
        // the third tag claims more bytes than the head holds
        b.extend_from_slice(&9u32.to_le_bytes());
        b.extend_from_slice(&u32::MAX.to_le_bytes());
        let tags = Header::parse(&b).unwrap().tags;
        assert_eq!(tags.len(), 2);
        assert_eq!(tags[0].text().as_deref(), Some("SN-0042"));
        assert_eq!(
            (tags[1].id, tags[1].number(), tags[1].text()),
            (7, Some(5), None)
        );
    }

    /// Changes to a good head, and whether the file is still taken for KFB.
    #[rstest]
    #[case::as_written(|_: &mut Vec<u8>| {}, true)]
    #[case::fluorescence(|b: &mut Vec<u8>| b[7] = b'F', true)]
    #[case::lower_case_magic(|b: &mut Vec<u8>| b[4..7].copy_from_slice(b"kfb"), false)]
    #[case::end_tag_first(|b: &mut Vec<u8>| b[0] = 0xff, false)]
    #[case::other_part(|b: &mut Vec<u8>| b[1] = 4, false)]
    #[case::one_byte_short(|b: &mut Vec<u8>| b.truncate(HEAD_BYTES - 1), false)]
    fn detection(#[case] change: fn(&mut Vec<u8>), #[case] kfb: bool) {
        let mut b = start();
        change(&mut b);
        assert_eq!(is_kfb(&b), kfb);
    }

    /// Changes to a good head, and the error that names them.
    #[rstest]
    #[case::fluorescence(|b: &mut Vec<u8>| b[7] = b'F', ErrorKind::Unsupported, "KFBF")]
    #[case::near_codec_name(|b: &mut Vec<u8>| b[0x20..0x28].copy_from_slice(b"JPEG2000"), ErrorKind::Unsupported, "JPEG2000")]
    #[case::index_past_4_gib(|b: &mut Vec<u8>| b[0x48] = 1, ErrorKind::Unsupported, "past 4 GiB")]
    #[case::no_height(|b: &mut Vec<u8>| b[0x14..0x18].fill(0), ErrorKind::BadInput, "1000 x 0")]
    #[case::no_entries(|b: &mut Vec<u8>| b[0x10..0x14].fill(0), ErrorKind::BadInput, "no tile index")]
    #[case::no_index(|b: &mut Vec<u8>| b[0x44..0x48].fill(0), ErrorKind::BadInput, "no tile index")]
    #[case::no_thumbnail(|b: &mut Vec<u8>| b[0x3c..0x40].fill(0), ErrorKind::BadInput, "before the thumbnail at 0")]
    fn refusals(#[case] change: fn(&mut Vec<u8>), #[case] kind: ErrorKind, #[case] what: &str) {
        let mut b = start();
        change(&mut b);
        let e = Header::parse(&b).unwrap_err();
        assert_eq!(e.kind(), kind, "{e}");
        assert!(e.to_string().contains(what), "{e}");
        if kind == ErrorKind::Unsupported {
            assert!(matches!(e, Error::Unsupported { .. }));
        }
    }

    /// An entry of a 300 x 200 tile at (600, 400), `len` bytes, offset field `rel`.
    fn index_entry(rel: i64, len: u32) -> Vec<u8> {
        let mut e = vec![0u8; ENTRY_BYTES];
        let mut set = |at: usize, v: &[u8]| e[at..at + v.len()].copy_from_slice(v);
        set(0, &[0xf1, 4, 0xee, 0xee]);
        set(4, &600u32.to_le_bytes());
        set(8, &400u32.to_le_bytes());
        set(12, &300u32.to_le_bytes());
        set(16, &200u32.to_le_bytes());
        set(20, &5f32.to_le_bytes());
        set(32, &len.to_le_bytes());
        set(36, &rel.to_le_bytes());
        set(60, &[0xff, 4, 0xee, 0xee]);
        e
    }

    /// Below 4 GiB the low half is enough: sign-extended, zero or anything in the high half.
    #[rstest]
    #[case::signed(-7000)]
    #[case::low_half_only(i64::from(-7000i32 as u32))]
    #[case::high_half_garbage(i64::from(-7000i32 as u32) | 0x1234_5678 << 32)]
    fn offsets_below_4_gib(#[case] rel: i64) {
        let e = entry(&index_entry(rel, 50), 3, 9000, Offsets::Low32).unwrap();
        assert_eq!(
            (e.offset, e.len, e.x, e.y, e.w, e.h),
            (2000, 50, 600, 400, 300, 200)
        );
    }

    /// Past 4 GiB the whole signed field counts: another high half is an error, never an
    /// offset somewhere else in the file.
    #[test]
    fn offsets_past_4_gib() {
        assert_eq!(Offsets::for_file(1 << 32), Offsets::Low32);
        assert_eq!(Offsets::for_file((1 << 32) + 1), Offsets::Signed64);
        let e = entry(&index_entry(-7000, 50), 0, 9000, Offsets::Signed64).unwrap();
        assert_eq!(e.offset, 2000);
        for rel in [
            i64::from(-7000i32 as u32),
            i64::from(-7000i32 as u32) | 0x10 << 32,
        ] {
            let e = entry(&index_entry(rel, 50), 0, 9000, Offsets::Signed64).unwrap_err();
            assert!(e.to_string().contains("not before it"), "{e}");
        }
    }

    #[rstest]
    #[case::into_the_index(index_entry(-40, 50), "not before it")]
    #[case::before_the_file(index_entry(-9001, 50), "not before it")]
    #[case::no_bytes(index_entry(-7000, 0), "in 0 bytes")]
    #[case::no_end_tag({ let mut e = index_entry(-7000, 50); e[63] = 0; e }, "lacks its tags")]
    #[case::zero_mag({ let mut e = index_entry(-7000, 50); e[20..24].fill(0); e }, "magnification 0")]
    #[case::short(index_entry(-7000, 50)[..36].to_vec(), "lacks its tags")]
    fn bad_entries(#[case] e: Vec<u8>, #[case] what: &str) {
        let err = entry(&e, 11, 9000, Offsets::Low32).unwrap_err();
        assert!(err.to_string().contains(what), "{err}");
        assert_eq!(err.kind(), ErrorKind::BadInput, "{err}");
    }

    /// A 64 x 48 label record whose JPEG has 300 bytes.
    fn label() -> Vec<u8> {
        let mut r = vec![0u8; PICTURE_HEAD_BYTES];
        r[0..4].copy_from_slice(&[0xf1, 3, 0xee, 0xee]);
        r[8..12].copy_from_slice(&48u32.to_le_bytes());
        r[12..16].copy_from_slice(&64u32.to_le_bytes());
        r[20..24].copy_from_slice(&300u32.to_le_bytes());
        r[24..28].copy_from_slice(&52u32.to_le_bytes());
        r[48..52].copy_from_slice(&[0xff, 3, 0xee, 0xee]);
        r
    }

    #[test]
    fn pictures() {
        assert_eq!(picture(&label(), 500, Part::Label, 852), Some((552, 852)));
        assert_eq!(picture(&label(), 500, Part::Label, 851), None, "cut short");
        assert_eq!(picture(&label(), 500, Part::Picture, 9999), None, "a label");
        let mut no_end = label();
        no_end[48] = 0xf1;
        assert_eq!(picture(&no_end, 500, Part::Label, 9999), None, "no end tag");
        let mut no_width = label();
        no_width[12..16].fill(0);
        assert_eq!(picture(&no_width, 500, Part::Label, 9999), None, "no width");
        let mut long_fields = label();
        long_fields[24..28].copy_from_slice(&80u32.to_le_bytes());
        assert_eq!(
            picture(&long_fields, 500, Part::Label, 9999),
            None,
            "fields past the head"
        );
        assert_eq!(
            picture(&label(), u64::MAX - 100, Part::Label, u64::MAX),
            None
        );
        assert_eq!(picture(&label()[..30], 500, Part::Label, 9999), None);
    }
}
