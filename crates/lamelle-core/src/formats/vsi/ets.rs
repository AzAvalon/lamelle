//! An ETS file (`stack*/frame_*.ets`): its SIS and ETS headers and its tile table.

use crate::{
    core::{
        cursor::to_usize,
        error::CorruptKind,
        error::{Limit, Result, bail, corrupt, exceeded},
        source::BlobId,
    },
    formats::{
        OpenCtx,
        fields::{le_u32, le_u64},
    },
};

/// JPEG 2000 codestream and JP2 file signatures.
pub(super) const J2K: [u8; 4] = [0xff, 0x4f, 0xff, 0x51];
pub(super) const JP2: [u8; 8] = [0, 0, 0, 0x0c, b'j', b'P', b' ', b' '];

/// Most tile records in a table: the largest real one holds about 20 000 (a 48 502 x 77 578
/// slide, every level); 16 M records is 600 MiB of table.
const MAX_RECORDS: u64 = 1 << 24;

/// An ETS file's header and tile table.
pub(super) struct Ets {
    pub(super) pixel_type: u32,
    pub(super) channels: u32,
    pub(super) codec: u32,
    pub(super) tile_w: u32,
    pub(super) tile_h: u32,
    pub(super) background: [u8; 3],
    /// (level, x, y, offset, length), records with other axes 0 only.
    pub(super) records: Vec<(u32, u32, u32, u64, u32)>,
    /// Level-0 grid from every record.
    pub(super) l0: (u32, u32),
}

/// Parses the ETS file `id`: its header (the first 8 KiB), its tile table (one read, within
/// `tile_table_bytes`) and the first bytes of its first tile.
pub(super) async fn parse_ets(cx: &OpenCtx<'_>, id: BlobId) -> Result<Ets> {
    let flen = cx.blob(id)?.len();
    let h = cx.read(id, 0..flen.min(8192)).await?;
    if h.len() < 64 || &h[0..4] != b"SIS\0" || le_u32(&h, 4) != Some(64) {
        bail!(Unrecognised, "ETS: no SIS header");
    }
    // every field read below is inside a length checked before it
    let truncated = || {
        corrupt(
            CorruptKind::Truncated,
            "ETS: truncated header or tile record",
        )
    };
    let u32_at = |b: &[u8], at: usize| le_u32(b, at).ok_or_else(truncated);
    let u64_at = |b: &[u8], at: usize| le_u64(b, at).ok_or_else(truncated);
    let ndim = to_usize(u64::from(u32_at(&h, 12)?))?;
    // checked against the header read below: an offset past usize cannot be in it
    let ets = usize::try_from(u64_at(&h, 16)?).unwrap_or(usize::MAX);
    let ets_len = u64::from(u32_at(&h, 24)?);
    let table = u64_at(&h, 32)?;
    let n = u64::from(u32_at(&h, 40)?);
    if !(4..=6).contains(&ndim) {
        bail!(Unrecognised, "ETS: {ndim} dimensions");
    }
    if ets.checked_add(148).is_none_or(|end| end > h.len()) || &h[ets..ets + 4] != b"ETS\0" {
        bail!(Unrecognised, "ETS: no ETS header");
    }
    let (pixel_type, channels, codec) = (
        u32_at(&h, ets + 8)?,
        u32_at(&h, ets + 12)?,
        u32_at(&h, ets + 20)?,
    );
    let (tile_w, tile_h) = (u32_at(&h, ets + 28)?, u32_at(&h, ets + 32)?);
    if tile_w == 0 || tile_h == 0 {
        bail!(Inconsistent, "ETS: zero tile size");
    }
    if !matches!(pixel_type, 2 | 4) || !(1..=4).contains(&channels) {
        bail!(
            Unrecognised,
            "ETS: pixel type {pixel_type} with {channels} channels"
        );
    }
    let bg = &h[ets + 108..];
    // 1 to 4 channels
    let c = to_usize(u64::from(channels))? - 1;
    let background = [bg[0], bg[1.min(c)], bg[2.min(c)]];
    // 4 to 6 dimensions: at most 44 bytes a record
    let rs = 4 + 4 * ndim + 16;
    let table_len = n * rs as u64;
    // the file's length alone does not bound the table: a sparse file can be any length
    if n > MAX_RECORDS {
        bail!(OutOfRange, "ETS: {n} tile records");
    }
    if table.checked_add(table_len).is_none_or(|end| end > flen) {
        bail!(OutOfRange, "ETS: tile table past the end of the file");
    }
    // the table is read whole at open: a tile table of the slide, and one read
    let max = cx.limits().tile_table_bytes.as_bytes();
    if table_len > max {
        return Err(exceeded(Limit::TileTableBytes, table_len, max));
    }
    cx.limits().within(Limit::ReadBytes, table_len)?;
    let t = cx.read(id, table..table + table_len).await?;
    let mut records = Vec::with_capacity(t.len() / rs);
    let mut l0 = (0, 0);
    let first_tile = (ets as u64) + ets_len;
    for r in t.chunks_exact(rs) {
        if to_usize(u64::from(u32_at(r, 0)?))? != ndim {
            bail!(Inconsistent, "ETS: bad tile record");
        }
        let slot = |i: usize| u32_at(r, 4 + 4 * i);
        let (x, y, level) = (slot(0)?, slot(1)?, slot(ndim - 1)?);
        let off = u64_at(r, 4 + 4 * ndim)?;
        let len = u32_at(r, 12 + 4 * ndim)?;
        if off == 0 || off.checked_add(u64::from(len)).is_none_or(|e| e > flen) || off < first_tile
        {
            bail!(OutOfRange, "ETS: tile at {off} outside the data");
        }
        // levels and grids are allocated from these: a few levels, thousands of tiles a side
        if level >= 32 || x >= 1 << 24 || y >= 1 << 24 {
            bail!(OutOfRange, "ETS: tile ({x}, {y}) of level {level}");
        }
        if level == 0 {
            l0 = (l0.0.max(x + 1), l0.1.max(y + 1));
        }
        if (2..ndim - 1).all(|i| matches!(slot(i), Ok(0))) {
            records.push((level, x, y, off, len));
        }
    }
    // the first tile's codec, when recognisable, must be the declared one
    if let (Some(r), 2 | 3) = (t.chunks_exact(rs).next(), codec) {
        let off = u64_at(r, 4 + 4 * ndim)?;
        // checked with every record above: within the file
        let head = cx.read(id, off..flen.min(off.saturating_add(16))).await?;
        let sniffed = match () {
            _ if head.starts_with(&J2K) || head.starts_with(&JP2) => Some(3),
            _ if head.starts_with(&[0xff, 0xd8, 0xff]) => Some(2),
            _ => None,
        };
        if sniffed.is_some_and(|s| s != codec) {
            bail!(
                Inconsistent,
                "ETS: tiles are not of the declared codec {codec}"
            );
        }
    }
    Ok(Ets {
        pixel_type,
        channels,
        codec,
        tile_w,
        tile_h,
        background,
        records,
        l0,
    })
}

/// Digits of a stack folder's name, concatenated.
pub(super) fn stack_number(dir: &str) -> Option<u64> {
    let digits: String = dir.chars().filter(char::is_ascii_digit).collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use std::{ops::Range, sync::Arc};

    use bytes::Bytes;
    use rstest::rstest;

    use super::*;
    use crate::{
        core::{
            error::Error,
            io::{Access, Blob, BoxFut, MemBlob, MemDir, Version},
            limits::Limits,
            size::ByteSize,
            task::block_on,
        },
        formats::test_cx,
    };

    /// Parses `blob` as the ETS file of a slide, within `limits`.
    fn parse_with(blob: Arc<dyn Blob>, limits: Limits) -> Result<Ets> {
        let mut dir = MemDir::new();
        dir.insert("s/f.ets", blob).unwrap();
        let cx = test_cx(&dir, "s/s.vsi", &limits);
        block_on(async {
            let id = cx.open("f.ets").await?;
            parse_ets(&cx, id).await
        })
    }

    fn parse(bytes: Vec<u8>) -> Result<Ets> {
        parse_with(Arc::new(MemBlob::new(bytes)), Limits::DEFAULT)
    }

    /// A file of `len` bytes, `head` then zeros, whose bytes past 1 MiB are never read: a
    /// sparse file of a terabyte.
    struct Sparse {
        head: Vec<u8>,
        len: u64,
    }

    impl Blob for Sparse {
        fn len(&self) -> u64 {
            self.len
        }

        fn version(&self) -> Option<Version> {
            None
        }

        fn try_get(&self, r: Range<u64>) -> Option<Bytes> {
            if r.end > 1 << 20 {
                return None;
            }
            let mut v = vec![0; usize::try_from(r.end - r.start).ok()?];
            for (i, b) in v.iter_mut().enumerate() {
                let at = usize::try_from(r.start).ok()? + i;
                *b = self.head.get(at).copied().unwrap_or(0);
            }
            Some(Bytes::from(v))
        }

        fn get<'a>(&'a self, _: &'a [Range<u64>], _: Access) -> BoxFut<'a, Result<Vec<Bytes>>> {
            Box::pin(std::future::ready(Err(corrupt(
                CorruptKind::Other,
                "a read past the first MiB of a sparse file",
            ))))
        }
    }

    #[test]
    fn ets_header_and_tile_table() {
        let mut f = vec![0u8; 64];
        f[..4].copy_from_slice(b"SIS\0");
        f[4..8].copy_from_slice(&64u32.to_le_bytes());
        f[12..16].copy_from_slice(&4u32.to_le_bytes());
        f[16..24].copy_from_slice(&64u64.to_le_bytes());
        f[24..28].copy_from_slice(&228u32.to_le_bytes());
        let mut e = vec![0u8; 228];
        e[..4].copy_from_slice(b"ETS\0");
        for (o, v) in [(8, 2u32), (12, 3), (20, 3), (28, 256), (32, 128)] {
            e[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        e[108..111].copy_from_slice(&[250, 240, 230]);
        f.extend_from_slice(&e);
        // two J2K tiles of level 0 and one of another channel (dropped)
        let tile = f.len() as u64;
        f.extend_from_slice(&[0xff, 0x4f, 0xff, 0x51, 0, 0, 0, 0]);
        let table = f.len() as u64;
        for (x, c) in [(0u32, 0u32), (1, 0), (1, 1)] {
            for v in [4u32, x, 0, c, 0] {
                f.extend_from_slice(&v.to_le_bytes());
            }
            f.extend_from_slice(&tile.to_le_bytes());
            f.extend_from_slice(&8u32.to_le_bytes());
            f.extend_from_slice(&0u32.to_le_bytes());
        }
        f[32..40].copy_from_slice(&table.to_le_bytes());
        f[40..44].copy_from_slice(&3u32.to_le_bytes());
        let e = parse(f.clone()).unwrap();
        assert_eq!((e.codec, e.tile_w, e.tile_h, e.l0), (3, 256, 128, (2, 1)));
        assert_eq!(e.background, [250, 240, 230]);
        assert_eq!(e.records.len(), 2);
        // declared JPEG, stored JPEG 2000: the stack is refused
        f[64 + 20] = 2;
        assert_eq!(
            parse(f).err().unwrap().to_string(),
            "corrupt file: ETS: tiles are not of the declared codec 2"
        );
        assert_eq!(stack_number("stack10001"), Some(10001));
        assert_eq!(stack_number("stack1x2"), Some(12));
    }

    /// A tile count the file's length allows only because the file is sparse (a terabyte with
    /// no blocks): refused before the table is read.
    #[test]
    fn tile_tables_are_bounded_on_sparse_files() {
        let mut f = vec![0u8; 64];
        f[..4].copy_from_slice(b"SIS\0");
        f[4..8].copy_from_slice(&64u32.to_le_bytes());
        f[12..16].copy_from_slice(&4u32.to_le_bytes());
        f[16..24].copy_from_slice(&64u64.to_le_bytes());
        f[24..28].copy_from_slice(&228u32.to_le_bytes());
        f[32..40].copy_from_slice(&4096u64.to_le_bytes());
        f[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut e = vec![0u8; 228];
        e[..4].copy_from_slice(b"ETS\0");
        for (o, v) in [(8, 2u32), (12, 3), (20, 3), (28, 256), (32, 256)] {
            e[o..o + 4].copy_from_slice(&v.to_le_bytes());
        }
        f.extend_from_slice(&e);
        let e = parse_with(
            Arc::new(Sparse {
                head: f,
                len: 1 << 40,
            }),
            Limits::DEFAULT,
        )
        .err()
        .unwrap()
        .to_string();
        assert!(e.contains("tile records"), "{e}");
    }

    /// An ETS file of the tests: what each one changes.
    #[derive(Clone)]
    struct F {
        ndim: u32,
        pixel_type: u32,
        channels: u32,
        codec: u32,
        tile: (u32, u32),
        background: [u8; 4],
        /// Tile records: every slot (x, y, ..., level), offset, length.
        records: Vec<(Vec<u32>, u64, u32)>,
        /// The first tile's bytes.
        tile_bytes: Vec<u8>,
        patch: fn(&mut Vec<u8>),
    }

    fn f() -> F {
        F {
            ndim: 4,
            pixel_type: 2,
            channels: 3,
            codec: 2,
            tile: (512, 512),
            background: [10, 20, 30, 40],
            records: vec![(vec![0, 0, 0, 0], 0, 8)],
            tile_bytes: vec![0xff, 0xd8, 0xff, 0xe0, 0, 0, 0, 0],
            patch: |_| {},
        }
    }

    /// Where the tiles start: SIS (64) and ETS (228) headers.
    const TILES: u64 = 64 + 228;

    impl F {
        fn bytes(&self) -> Vec<u8> {
            let mut b = vec![0u8; 64];
            b[..4].copy_from_slice(b"SIS\0");
            b[4..8].copy_from_slice(&64u32.to_le_bytes());
            b[12..16].copy_from_slice(&self.ndim.to_le_bytes());
            b[16..24].copy_from_slice(&64u64.to_le_bytes());
            b[24..28].copy_from_slice(&228u32.to_le_bytes());
            let mut e = vec![0u8; 228];
            e[..4].copy_from_slice(b"ETS\0");
            for (o, v) in [
                (8, self.pixel_type),
                (12, self.channels),
                (20, self.codec),
                (28, self.tile.0),
                (32, self.tile.1),
            ] {
                e[o..o + 4].copy_from_slice(&v.to_le_bytes());
            }
            e[108..112].copy_from_slice(&self.background);
            b.extend_from_slice(&e);
            b.extend_from_slice(&self.tile_bytes);
            let table = b.len() as u64;
            for (slots, off, len) in &self.records {
                b.extend_from_slice(&(slots.len() as u32).to_le_bytes());
                for v in slots {
                    b.extend_from_slice(&v.to_le_bytes());
                }
                b.extend_from_slice(&(TILES + off).to_le_bytes());
                b.extend_from_slice(&len.to_le_bytes());
                b.extend_from_slice(&0u32.to_le_bytes());
            }
            b[32..40].copy_from_slice(&table.to_le_bytes());
            b[40..44].copy_from_slice(&(self.records.len() as u32).to_le_bytes());
            (self.patch)(&mut b);
            b
        }

        fn parse(&self) -> Result<Ets> {
            parse(self.bytes())
        }
    }

    #[rstest]
    #[case::not_sis(F { patch: |b| b[0] = b'X', ..f() }, "ETS: no SIS header")]
    #[case::sis_size_65(F { patch: |b| b[4] = 65, ..f() }, "ETS: no SIS header")]
    #[case::sixty_three_bytes(F { patch: |b| b.truncate(63), ..f() }, "ETS: no SIS header")]
    #[case::three_dimensions(F { ndim: 3, ..f() }, "ETS: 3 dimensions")]
    #[case::seven_dimensions(F { ndim: 7, ..f() }, "ETS: 7 dimensions")]
    #[case::ets_at_u64_max(F { patch: |b| b[16..24].copy_from_slice(&u64::MAX.to_le_bytes()), ..f() }, "ETS: no ETS header")]
    #[case::ets_one_past(F { patch: |b| { let n = b.len().min(8192) as u64 - 147; b[16..24].copy_from_slice(&n.to_le_bytes()) }, ..f() }, "ETS: no ETS header")]
    #[case::not_ets(F { patch: |b| b[64] = b'X', ..f() }, "ETS: no ETS header")]
    #[case::zero_tile_width(F { tile: (0, 512), ..f() }, "ETS: zero tile size")]
    #[case::zero_tile_height(F { tile: (512, 0), ..f() }, "ETS: zero tile size")]
    #[case::pixel_type_3(F { pixel_type: 3, ..f() }, "ETS: pixel type 3 with 3 channels")]
    #[case::no_channel(F { channels: 0, ..f() }, "ETS: pixel type 2 with 0 channels")]
    #[case::five_channels(F { channels: 5, ..f() }, "ETS: pixel type 2 with 5 channels")]
    #[case::records_past_2_24(F { patch: |b| b[40..44].copy_from_slice(&((1u32 << 24) + 1).to_le_bytes()), ..f() }, "ETS: 16777217 tile records")]
    #[case::table_past_the_end(F { patch: |b| b[40..44].copy_from_slice(&2u32.to_le_bytes()), ..f() }, "ETS: tile table past the end of the file")]
    #[case::table_at_u64_max(F { patch: |b| b[32..40].copy_from_slice(&u64::MAX.to_le_bytes()), ..f() }, "ETS: tile table past the end of the file")]
    #[case::record_of_5_slots(F { records: vec![(vec![0; 5], 0, 8)], ..f() }, "ETS: bad tile record")]
    #[case::offset_zero(F { patch: |b| { let at = b.len() - 16; b[at..at + 8].fill(0) }, ..f() }, "ETS: tile at 0 outside the data")]
    #[case::in_the_headers(F { patch: |b| { let at = b.len() - 16; b[at..at + 8].copy_from_slice(&(TILES - 1).to_le_bytes()) }, ..f() }, "ETS: tile at 291 outside the data")]
    #[case::length_past_the_end(F { records: vec![(vec![0; 4], 0, 1 << 20)], ..f() }, "outside the data")]
    #[case::offset_overflow(F { patch: |b| { let at = b.len() - 16; b[at..at + 8].copy_from_slice(&u64::MAX.to_le_bytes()) }, ..f() }, "ETS: tile at 18446744073709551615 outside the data")]
    #[case::level_32(F { records: vec![(vec![0, 0, 0, 32], 0, 8)], ..f() }, "ETS: tile (0, 0) of level 32")]
    #[case::x_2_24(F { records: vec![(vec![1 << 24, 0, 0, 0], 0, 8)], ..f() }, "ETS: tile (16777216, 0) of level 0")]
    #[case::y_max(F { records: vec![(vec![0, u32::MAX, 0, 0], 0, 8)], ..f() }, "ETS: tile (0, 4294967295) of level 0")]
    #[case::jpeg_declared_j2k_stored(F { tile_bytes: JP2.to_vec(), ..f() }, "ETS: tiles are not of the declared codec 2")]
    #[case::j2k_declared_jpeg_stored(F { codec: 3, ..f() }, "ETS: tiles are not of the declared codec 3")]
    fn refused(#[case] e: F, #[case] what: &str) {
        let err = e.parse().err().expect("parsed");
        assert!(err.to_string().contains(what), "{err}");
    }

    /// Accepted at the limits: a tile ending the file, the last level and position, 6
    /// dimensions (level last, planes between), an empty table, unknown tile bytes.
    #[test]
    fn accepted_at_the_limits() {
        let e = F {
            records: vec![(vec![0; 4], 0, 8)],
            ..f()
        };
        let b = e.bytes();
        let ets = parse(b.clone()).unwrap();
        assert_eq!(ets.records, vec![(0, 0, 0, TILES, 8)]);
        let e = F {
            ndim: 6,
            records: vec![
                (vec![(1 << 24) - 1, 2, 0, 0, 0, 0], 0, 8),
                (vec![1, 2, 0, 0, 0, 31], 4, 4),
                // another plane: not kept, but in the level-0 grid
                (vec![5, 9, 0, 1, 0, 0], 0, 8),
            ],
            ..f()
        };
        let ets = e.parse().unwrap();
        assert_eq!(
            ets.records,
            vec![(0, (1 << 24) - 1, 2, TILES, 8), (31, 1, 2, TILES + 4, 4)]
        );
        assert_eq!(ets.l0, (1 << 24, 10));
        let ets = F {
            records: vec![],
            ..f()
        }
        .parse()
        .unwrap();
        assert_eq!((ets.records.len(), ets.l0), (0, (0, 0)));
        let ets = F {
            tile_bytes: vec![1; 8],
            codec: 3,
            ..f()
        }
        .parse()
        .unwrap();
        assert_eq!((ets.codec, ets.tile_w, ets.tile_h), (3, 512, 512));
        // other codecs are not sniffed
        let ets = F { codec: 0, ..f() }.parse().unwrap();
        assert_eq!(ets.codec, 0);
    }

    /// The table is read whole at open: one larger than `tile_table_bytes` is refused before
    /// it is read, one of exactly that many bytes is read.
    #[rstest]
    #[case::at_the_limit(36, true)]
    #[case::one_byte_short(35, false)]
    fn tile_tables_are_within_tile_table_bytes(#[case] max: u64, #[case] read: bool) {
        let limits = Limits {
            tile_table_bytes: ByteSize::bytes(max),
            ..Limits::DEFAULT
        };
        let r = parse_with(Arc::new(MemBlob::new(f().bytes())), limits);
        match r {
            Ok(e) => assert!(read && e.records.len() == 1),
            Err(Error::LimitExceeded { limit, value, .. }) => {
                assert!(!read && limit == Limit::TileTableBytes && value == 36);
            }
            Err(e) => panic!("{e}"),
        }
    }

    /// One read of the table: within `read_bytes` too.
    #[test]
    fn tile_tables_are_within_read_bytes() {
        let limits = Limits {
            read_bytes: ByteSize::bytes(35),
            ..Limits::DEFAULT
        };
        let r = parse_with(Arc::new(MemBlob::new(f().bytes())), limits);
        assert!(
            matches!(
                r,
                Err(Error::LimitExceeded {
                    limit: Limit::ReadBytes,
                    value: 36,
                    ..
                })
            ),
            "{:?}",
            r.err()
        );
    }

    #[rstest]
    #[case::grey(1, [10, 10, 10])]
    #[case::two(2, [10, 20, 20])]
    #[case::rgb(3, [10, 20, 30])]
    #[case::rgba(4, [10, 20, 30])]
    fn backgrounds(#[case] channels: u32, #[case] want: [u8; 3]) {
        let ets = F { channels, ..f() }.parse().unwrap();
        assert_eq!(ets.background, want);
    }

    #[rstest]
    #[case("stack1", Some(1))]
    #[case("stack10001", Some(10001))]
    #[case("stack00", Some(0))]
    #[case("s1x2", Some(12))]
    #[case("stack", None)]
    #[case("", None)]
    #[case("stack\u{663}", None)]
    #[case("stack18446744073709551615", Some(u64::MAX))]
    #[case("stack18446744073709551616", None)]
    fn stack_numbers(#[case] dir: &str, #[case] want: Option<u64>) {
        assert_eq!(stack_number(dir), want);
    }
}
