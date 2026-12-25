//! Lazy TIFF / BigTIFF / NDPI directory parser.
//!
//! Opening reads the directory entries only. Values that do not fit in an entry (tile offset
//! tables, ICC profiles, XML) stay on disk until a reader asks for them, so a slide that stores a
//! 13 MB ICC profile on every directory costs nothing until the profile is requested.

use std::{
    collections::HashSet,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use bytes::Bytes;

use crate::{
    core::{
        cursor::saturating_usize,
        error::{CorruptKind, Error, Limit, Result, corrupt, exceeded},
        io::{Access, Advice, Blob, read},
        limits::Limits,
    },
    formats::main_file_fails_the_open,
};

/// A damaged TIFF structure, described by `detail`.
#[cold]
fn damaged(detail: String) -> Error {
    corrupt(CorruptKind::Other, detail)
}

/// Returns early with [`damaged`].
macro_rules! bail {
    ($($arg:tt)*) => {
        return Err(damaged(format!($($arg)*)))
    };
}

/// Bytes `at..at + n` of `blob`, fewer when the blob ends first.
async fn read_upto(blob: &dyn Blob, at: u64, n: u64) -> Result<Bytes> {
    let end = at.saturating_add(n).min(blob.len());
    if at >= end {
        return Ok(Bytes::new());
    }
    read(blob, at..end, Access::Metadata).await
}

/// Bytes `at..at + n` of `blob`: an error when the blob ends first.
async fn read_exact(blob: &dyn Blob, at: u64, n: usize) -> Result<Bytes> {
    let end = u64::try_from(n).ok().and_then(|n| at.checked_add(n));
    match end {
        Some(end) if end <= blob.len() => read(blob, at..end, Access::Metadata).await,
        _ => Err(corrupt(
            CorruptKind::Truncated,
            format!("{n} bytes at {at} past the end of a file of {}", blob.len()),
        )),
    }
}

/// The text of an ASCII value: without its final NULs, bytes that are not UTF-8 replaced.
fn text_of(mut b: Vec<u8>) -> String {
    while b.last() == Some(&0) {
        b.pop();
    }
    String::from_utf8(b).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// Asks `blob` to fetch `ranges` (offset, length) ahead, clamped to the blob. A local file
/// ignores it; a store fetches them together, and the reads that follow join those requests.
fn prefetch(blob: &dyn Blob, ranges: &[(u64, u64)]) {
    let len = blob.len();
    let r: Vec<Range<u64>> = ranges
        .iter()
        .filter(|&&(at, _)| at < len)
        .map(|&(at, n)| at..at.saturating_add(n).min(len))
        .collect();
    if !r.is_empty() {
        blob.advise(Advice::WillNeed(r));
    }
}

#[allow(dead_code)]
pub(crate) mod tag {
    pub const NEW_SUBFILE_TYPE: u16 = 254;
    pub const IMAGE_WIDTH: u16 = 256;
    pub const IMAGE_LENGTH: u16 = 257;
    pub const BITS_PER_SAMPLE: u16 = 258;
    pub const COMPRESSION: u16 = 259;
    pub const PHOTOMETRIC: u16 = 262;
    pub const IMAGE_DESCRIPTION: u16 = 270;
    pub const MAKE: u16 = 271;
    pub const MODEL: u16 = 272;
    pub const STRIP_OFFSETS: u16 = 273;
    pub const ORIENTATION: u16 = 274;
    pub const SAMPLES_PER_PIXEL: u16 = 277;
    pub const ROWS_PER_STRIP: u16 = 278;
    pub const STRIP_BYTE_COUNTS: u16 = 279;
    pub const X_RESOLUTION: u16 = 282;
    pub const Y_RESOLUTION: u16 = 283;
    pub const PLANAR_CONFIG: u16 = 284;
    pub const RESOLUTION_UNIT: u16 = 296;
    pub const SOFTWARE: u16 = 305;
    pub const DATE_TIME: u16 = 306;
    pub const PREDICTOR: u16 = 317;
    pub const TILE_WIDTH: u16 = 322;
    pub const TILE_LENGTH: u16 = 323;
    pub const TILE_OFFSETS: u16 = 324;
    pub const TILE_BYTE_COUNTS: u16 = 325;
    pub const SUB_IFDS: u16 = 330;
    pub const EXTRA_SAMPLES: u16 = 338;
    pub const SAMPLE_FORMAT: u16 = 339;
    pub const JPEG_TABLES: u16 = 347;
    pub const YCBCR_COEFFICIENTS: u16 = 529;
    pub const YCBCR_SUBSAMPLING: u16 = 530;
    pub const REFERENCE_BLACK_WHITE: u16 = 532;
    pub const XMP: u16 = 700;
    pub const IMAGE_DEPTH: u16 = 32997;
    pub const ICC_PROFILE: u16 = 34675;
}

/// The first `N` bytes of a field: callers pass at least its type's size (one bounds check,
/// where indexing each byte takes `N`).
#[inline]
fn head<const N: usize>(b: &[u8]) -> [u8; N] {
    *b.first_chunk().expect("a TIFF field holds its type's size")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Endian {
    pub little: bool,
}

impl Endian {
    #[inline]
    pub fn u16(self, b: &[u8]) -> u16 {
        let a = head(b);
        if self.little {
            u16::from_le_bytes(a)
        } else {
            u16::from_be_bytes(a)
        }
    }
    #[inline]
    pub fn u32(self, b: &[u8]) -> u32 {
        let a = head(b);
        if self.little {
            u32::from_le_bytes(a)
        } else {
            u32::from_be_bytes(a)
        }
    }
    #[inline]
    pub fn u64(self, b: &[u8]) -> u64 {
        let a = head(b);
        if self.little {
            u64::from_le_bytes(a)
        } else {
            u64::from_be_bytes(a)
        }
    }
}

fn is_int(typ: u16) -> bool {
    matches!(typ, 1 | 3 | 4 | 6 | 7 | 8 | 9 | 13 | 16..=18)
}

impl Endian {
    /// The integers of `b`, values of TIFF type `typ`, appended to `out`.
    pub fn ints_into(self, typ: u16, b: &[u8], out: &mut Vec<u64>) {
        let en = self;
        match typ {
            1 | 7 => out.extend(b.iter().map(|&v| u64::from(v))),
            6 => out.extend(b.iter().map(|&v| i64::from(v as i8) as u64)),
            3 => out.extend(b.as_chunks::<2>().0.iter().map(|c| u64::from(en.u16(c)))),
            8 => out.extend(
                b.as_chunks::<2>()
                    .0
                    .iter()
                    .map(|c| i64::from(en.u16(c) as i16) as u64),
            ),
            4 | 13 => out.extend(b.as_chunks::<4>().0.iter().map(|c| u64::from(en.u32(c)))),
            9 => out.extend(
                b.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| i64::from(en.u32(c) as i32) as u64),
            ),
            16..=18 => out.extend(b.as_chunks::<8>().0.iter().map(|c| en.u64(c))),
            _ => {}
        }
    }

    /// Where values `0..n` of the integer entry `e` are: in the entry, or a byte range of the
    /// file. Checked as [`Tiff::u64s_range`] checks it: an integer type, `n` within the entry, a
    /// size and an end that do not wrap.
    pub fn int_array(self, e: &Entry, n: u64) -> Result<IntArray> {
        let size = type_size(e.typ)
            .filter(|_| is_int(e.typ))
            .ok_or_else(|| damaged(format!("tag {}: not an integer type {}", e.tag, e.typ)))?;
        if n > e.count {
            bail!("tag {}: values 0+{n} of {}", e.tag, e.count);
        }
        let Some(len) = n.checked_mul(size) else {
            bail!("tag {}: values 0+{n} of {size} bytes", e.tag);
        };
        if e.inline {
            let mut v = Vec::new();
            self.ints_into(e.typ, &e.raw[..saturating_usize(len).min(8)], &mut v);
            return Ok(IntArray::Inline(v));
        }
        let at = self.u64(&e.raw);
        let Some(end) = at.checked_add(len) else {
            bail!("tag {}: values 0+{n} past the end of a file", e.tag);
        };
        Ok(IntArray::At {
            range: at..end,
            typ: e.typ,
        })
    }
}

/// `v`, a value of `tag`, as a `T`: an error when it does not fit.
pub fn fits<T: TryFrom<u64>>(tag: u16, v: u64) -> Result<T> {
    T::try_from(v).map_err(|_| damaged(format!("TIFF tag {tag}: {v} out of range")))
}

/// One directory entry.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Entry {
    pub tag: u16,
    pub typ: u16,
    pub count: u64,
    /// The value is stored in `raw` (else `raw` holds its file offset as a u64 in file order).
    inline: bool,
    raw: [u8; 8],
}

const ASCII: u16 = 2;
const LONG: u16 = 4;
const SLONG: u16 = 9;
const LONG8: u16 = 16;
const SLONG8: u16 = 17;

fn type_size(typ: u16) -> Option<u64> {
    Some(match typ {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 | 13 => 4,
        5 | 10 | 12 | 16 | 17 | 18 => 8,
        _ => return None,
    })
}

/// Where the values of an integer array are ([`Tiff::int_array`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IntArray {
    /// Held in the directory entry.
    Inline(Vec<u64>),
    /// Bytes of the file, values of TIFF type `typ`.
    At { range: Range<u64>, typ: u16 },
}

/// Where the bytes of a tag are ([`Tiff::bytes_at`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BytesAt {
    /// Held in the directory entry.
    Inline(Vec<u8>),
    /// A range of the file.
    File(Range<u64>),
}

#[derive(Clone, Debug)]
pub(crate) struct Ifd {
    /// Sorted by tag.
    pub entries: Vec<Entry>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Dialect {
    Classic,
    Big,
    /// Hamamatsu NDPI: classic entries, 8-byte next pointers, and a block of high words that
    /// extends every value/offset field to 64 bits.
    Ndpi,
}

/// Tail of the file fetched with the first directory on object stores.
const TAIL: u64 = 1 << 20;
/// Out-of-line values up to this size are fetched ahead, those of a directory together.
const SMALL_VALUE: u64 = 64 << 10;
/// SubIFDs followed per directory: a pyramid has a dozen levels at most.
const MAX_SUB_IFDS: u64 = 64;
/// Directories followed through the next pointers: a slide has a few dozen.
const MAX_IFDS: usize = 4096;
/// Whole tag values one open reads, in times the largest single one ([`Limits::tag_bytes`], its
/// default at least): thousands of directories may name the same megabytes of the file, and each
/// reads a copy of them. BIF, the most, reads its XML three times.
const TAG_TOTAL: u64 = 4;

/// Clonable: a driver that adds directories (OME-TIFF's SubIFDs) does it to its own copy, not
/// to the one the probes share.
#[derive(Clone)]
pub(crate) struct Tiff {
    pub endian: Endian,
    /// The limits of the open that parsed it.
    limits: Limits,
    dialect: Dialect,
    pub ifds: Vec<Ifd>,
    /// Entries of `ifds`, against [`Limits::tiff_entries`]: without a total, directories that
    /// overlap (each a few bytes after the last, 65535 entries each) made a 1 MB file hold
    /// gigabytes of entries.
    ///
    /// [`Limits::tiff_entries`]: crate::Limits::tiff_entries
    entries: u64,
    /// Bytes of tag values read so far, against [`TAG_TOTAL`]; one total for the copies.
    tag_bytes: Arc<AtomicU64>,
}

impl Tiff {
    /// Returns `None` when the file is not a TIFF.
    pub async fn open(blob: &dyn Blob, limits: &Limits) -> Result<Option<Tiff>> {
        let head = read_upto(blob, 0, 16).await?;
        if head.len() < 8 {
            return Ok(None);
        }
        let endian = match &head[..2] {
            b"II" => Endian { little: true },
            b"MM" => Endian { little: false },
            _ => return Ok(None),
        };
        let mut tiff = Tiff {
            endian,
            limits: *limits,
            dialect: Dialect::Classic,
            ifds: Vec::new(),
            entries: 0,
            tag_bytes: Arc::new(AtomicU64::new(0)),
        };
        {
            // on an object store each directory costs a round trip, and each directory's
            // address is in the previous one. Writers often put the last directories (small
            // levels, label, macro) at the end of the file: fetch the first directory and the
            // tail together
            let len = blob.len();
            let mut r = vec![(u64::from(endian.u32(&head[4..])), 2048)];
            if head.len() >= 16 {
                r.push((endian.u64(&head[8..]), 2048));
            }
            if head.len() >= 12 {
                r.push((endian.u64(&head[4..]), 2048));
            }
            if len > 4 * TAIL {
                r.push((len - TAIL, TAIL));
            }
            prefetch(blob, &r);
        }
        let first = match endian.u16(&head[2..]) {
            42 => {
                // NDPI keeps the high half of the first offset in bytes 8..12: try that dialect
                // first, it is NDPI when the directory parses and has Hamamatsu tag 65420
                if head.len() >= 12 && endian.little {
                    let first64 = endian.u64(&head[4..]);
                    tiff.dialect = Dialect::Ndpi;
                    let ndpi = if first64 < blob.len() {
                        match tiff.read_ifd(blob, first64).await {
                            Ok((ifd, _)) => {
                                ifd.entries.iter().any(|e| e.tag == 65420 && e.count > 0)
                            }
                            // the storage failed: nothing is known of the dialect
                            Err(e) if main_file_fails_the_open(&e) => return Err(e),
                            Err(_) => false,
                        }
                    } else {
                        false
                    };
                    if ndpi {
                        first64
                    } else {
                        tiff.dialect = Dialect::Classic;
                        u64::from(endian.u32(&head[4..]))
                    }
                } else {
                    u64::from(endian.u32(&head[4..]))
                }
            }
            43 if head.len() >= 16 => {
                tiff.dialect = Dialect::Big;
                endian.u64(&head[8..])
            }
            _ => return Ok(None),
        };
        let mut next = first;
        let mut seen = HashSet::new();
        while next != 0 {
            if !seen.insert(next) {
                bail!("TIFF directory loop");
            }
            if tiff.ifds.len() >= MAX_IFDS {
                bail!("TIFF file with over {MAX_IFDS} directories");
            }
            let (ifd, n) = tiff.read_ifd(blob, next).await?;
            tiff.push(ifd)?;
            // together with the next directory, not a round trip after the last one
            tiff.prefetch_small_values(blob, tiff.ifds.len() - 1);
            next = n;
        }
        Ok(Some(tiff))
    }

    /// Reads the SubIFDs of directory `index` (OME-TIFF reduced levels), appends them to
    /// `ifds` and returns their indices, in the tag's order. One level deep: their own SubIFDs
    /// and next pointers are not followed, so they cannot loop; offsets listed twice are read
    /// once.
    pub async fn load_sub_ifds(&mut self, blob: &dyn Blob, index: usize) -> Result<Vec<usize>> {
        let Some(ifd) = self.ifds.get(index) else {
            bail!("TIFF directory {index} of {}", self.ifds.len());
        };
        let Some(e) = self.entry(ifd, tag::SUB_IFDS) else {
            return Ok(Vec::new());
        };
        if e.count > MAX_SUB_IFDS {
            bail!("TIFF directory {index}: {} SubIFDs", e.count);
        }
        let (mut raw, mut offsets) = (Vec::new(), Vec::new());
        self.u64s_range(blob, &e, 0, e.count, &mut raw, &mut offsets)
            .await?;
        let mut seen = HashSet::new();
        offsets.retain(|&o| o != 0 && seen.insert(o));
        if offsets.iter().any(|&o| o >= blob.len()) {
            bail!("TIFF directory {index}: SubIFD past the end of the file");
        }
        let r: Vec<(u64, u64)> = offsets.iter().map(|&o| (o, 2048)).collect();
        prefetch(blob, &r);
        let first = self.ifds.len();
        for o in offsets {
            let (sub, _) = self.read_ifd(blob, o).await?;
            self.push(sub)?;
        }
        self.prefetch_small_values(blob, first);
        Ok((first..self.ifds.len()).collect())
    }

    /// Asks for every small out-of-line value of the directories from `first` on (JPEG tables,
    /// bits per sample, resolutions, short descriptions, small tile tables): readers ask for
    /// them one directory at a time, a round trip each on an object store. Large values (ICC
    /// profiles, big tile tables, long XML) stay lazy.
    fn prefetch_small_values(&self, blob: &dyn Blob, first: usize) {
        let mut r = Vec::new();
        for ifd in &self.ifds[first..] {
            for e in ifd.entries.iter().filter(|e| !e.inline) {
                let len = type_size(e.typ).and_then(|s| s.checked_mul(e.count));
                if let Some(len) = len.filter(|&l| l > 0 && l <= SMALL_VALUE) {
                    r.push((self.endian.u64(&e.raw), len));
                }
            }
        }
        prefetch(blob, &r);
    }

    /// Keeps a directory read, within `Limits::tiff_entries` entries for the file (counted as
    /// read, duplicates included).
    fn push(&mut self, mut ifd: Ifd) -> Result<()> {
        let max = self.limits.tiff_entries;
        self.entries = self.entries.saturating_add(ifd.entries.len() as u64);
        if self.entries > max {
            bail!("TIFF directories with over {max} entries");
        }
        // a tag written twice: the first one, as libtiff (later duplicates ignored); the sort
        // is stable, so lookups do not depend on how many copies there are
        ifd.entries.dedup_by_key(|e| e.tag);
        self.ifds.push(ifd);
        Ok(())
    }

    pub fn is_ndpi(&self) -> bool {
        self.dialect == Dialect::Ndpi
    }

    /// Counts `n` bytes a directory names and the open reads or keeps, before they are.
    ///
    /// # Errors
    ///
    /// The open passes [`TAG_TOTAL`].
    pub fn charge_tag_bytes(&self, n: u64) -> Result<()> {
        let largest = self.limits.tag_bytes.max(Limits::DEFAULT.tag_bytes);
        let max = largest.as_bytes().saturating_mul(TAG_TOTAL);
        let total = self
            .tag_bytes
            .fetch_add(n, Ordering::Relaxed)
            .saturating_add(n);
        if total > max {
            return Err(exceeded(Limit::TagBytes, total, max));
        }
        Ok(())
    }

    async fn read_ifd(&self, blob: &dyn Blob, offset: u64) -> Result<(Ifd, u64)> {
        let en = self.endian;
        let big = self.dialect == Dialect::Big;
        let (count_len, entry_len) = if big { (8, 20) } else { (2, 12) };
        let next_len = if self.dialect == Dialect::Classic {
            4
        } else {
            8
        };
        // one read for the usual directory size, a second one if it has more entries
        let mut buf = read_upto(blob, offset, 2048).await?;
        if buf.len() < count_len {
            bail!("truncated TIFF directory at {offset}");
        }
        let count = if big {
            en.u64(&buf)
        } else {
            u64::from(en.u16(&buf))
        };
        let Some(count) = usize::try_from(count).ok().filter(|&n| n <= 65535) else {
            bail!("TIFF directory with {count} entries");
        };
        let ext_len = if self.dialect == Dialect::Ndpi {
            4 * count
        } else {
            0
        };
        let total = count_len + count * entry_len + next_len + ext_len;
        if buf.len() < total {
            buf = read_exact(blob, offset, total).await?;
        }
        let body = &buf[count_len..];
        let ext = &body[count * entry_len + next_len..];
        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let b = &body[i * entry_len..];
            let tag = en.u16(b);
            let mut typ = en.u16(&b[2..]);
            let mut raw = [0u8; 8];
            let count = if big {
                en.u64(&b[4..])
            } else {
                u64::from(en.u32(&b[4..]))
            };
            let len = type_size(typ).and_then(|s| s.checked_mul(count));
            let inline = match self.dialect {
                Dialect::Big => {
                    raw.copy_from_slice(&b[12..20]);
                    len.is_some_and(|l| l <= 8)
                }
                Dialect::Classic => {
                    raw[..4].copy_from_slice(&b[8..12]);
                    if len.is_some_and(|l| l > 4) {
                        // keep offsets as u64 in file order
                        let off = u64::from(en.u32(&raw));
                        raw = if en.little {
                            off.to_le_bytes()
                        } else {
                            off.to_be_bytes()
                        };
                    }
                    len.is_some_and(|l| l <= 4)
                }
                Dialect::Ndpi => {
                    raw[..4].copy_from_slice(&b[8..12]);
                    raw[4..].copy_from_slice(&ext[i * 4..i * 4 + 4]);
                    let inline = len.is_some_and(|l| l <= 4) && typ != ASCII;
                    if inline && raw[4..] != [0; 4] {
                        // a LONG above 4 GiB (a strip offset) is carried by the high word
                        match typ {
                            LONG => typ = LONG8,
                            SLONG => typ = SLONG8,
                            _ => bail!("NDPI: high word on tag {tag} of type {typ}"),
                        }
                    }
                    inline
                }
            };
            entries.push(Entry {
                tag,
                typ,
                count,
                inline,
                raw,
            });
        }
        entries.sort_by_key(|e| e.tag);
        let nb = &body[count * entry_len..];
        let next = if next_len == 8 {
            en.u64(nb)
        } else {
            u64::from(en.u32(nb))
        };
        Ok((Ifd { entries }, next))
    }

    pub fn entry(&self, ifd: &Ifd, tag: u16) -> Option<Entry> {
        let i = ifd.entries.binary_search_by_key(&tag, |e| e.tag).ok()?;
        Some(ifd.entries[i])
    }

    pub fn has(&self, ifd: &Ifd, tag: u16) -> bool {
        ifd.entries.binary_search_by_key(&tag, |e| e.tag).is_ok()
    }

    /// The value bytes of an entry, inline or read from the file.
    pub async fn entry_bytes(&self, blob: &dyn Blob, e: &Entry) -> Result<Vec<u8>> {
        let len = type_size(e.typ)
            .and_then(|s| s.checked_mul(e.count))
            .ok_or_else(|| damaged(format!("tag {}: bad type {}", e.tag, e.typ)))?;
        if e.inline {
            return Ok(e.raw[..saturating_usize(len).min(8)].to_vec());
        }
        let Some(n) = usize::try_from(len).ok().filter(|&n| n <= 1 << 31) else {
            bail!("tag {}: {len} bytes", e.tag);
        };
        let at = self.endian.u64(&e.raw);
        if self.dialect == Dialect::Ndpi && e.typ == ASCII && len <= 4 {
            // NDPI writers disagree on short strings: an offset (what OpenSlide reads) or the
            // bytes in the entry (`hamamatsu.Reference`, OpenSlide #774). The offset when it
            // holds a text ending in NUL, else the entry's bytes.
            let text = |b: &[u8]| {
                b.split_last().is_some_and(|(&nul, t)| {
                    nul == 0 && t.iter().all(|&c| c == b' ' || c.is_ascii_graphic())
                })
            };
            return Ok(match read_exact(blob, at, n).await {
                Ok(b) if text(&b) => b.to_vec(),
                // the storage failed: the text may well be at the offset
                Err(e) if main_file_fails_the_open(&e) => return Err(e),
                Ok(_) | Err(_) => e.raw[..n].to_vec(),
            });
        }
        Ok(read_exact(blob, at, n).await?.to_vec())
    }

    fn ints(&self, typ: u16, b: &[u8]) -> Vec<u64> {
        let mut v = Vec::new();
        self.endian.ints_into(typ, b, &mut v);
        v
    }

    fn ints_into(&self, typ: u16, b: &[u8], out: &mut Vec<u64>) {
        self.endian.ints_into(typ, b, out);
    }

    fn is_int(typ: u16) -> bool {
        is_int(typ)
    }

    /// First value of an integer tag stored in the entry.
    pub fn u64(&self, ifd: &Ifd, tag: u16) -> Option<u64> {
        let e = self.entry(ifd, tag)?;
        if !e.inline || e.count == 0 || !Self::is_int(e.typ) {
            return None;
        }
        let n = saturating_usize(type_size(e.typ)?);
        self.ints(e.typ, &e.raw[..n]).first().copied()
    }

    /// First value of an integer tag as a `T`, `default` when absent; a value `T` cannot hold
    /// (a SHORT field stored as LONG8, say) is an error, not truncated.
    pub fn int<T: TryFrom<u64>>(&self, ifd: &Ifd, tag: u16, default: T) -> Result<T> {
        self.u64(ifd, tag).map_or(Ok(default), |v| fits(tag, v))
    }

    /// First value of an integer tag, reading the file when the values are out of line (that
    /// value only).
    pub async fn u64_any(&self, blob: &dyn Blob, ifd: &Ifd, tag: u16) -> Result<Option<u64>> {
        if let Some(v) = self.u64(ifd, tag) {
            return Ok(Some(v));
        }
        match self.entry(ifd, tag) {
            Some(e) if Self::is_int(e.typ) && e.count > 0 => {
                let (mut raw, mut out) = (Vec::new(), Vec::new());
                self.u64s_range(blob, &e, 0, 1, &mut raw, &mut out).await?;
                Ok(out.first().copied())
            }
            _ => Ok(None),
        }
    }

    #[allow(dead_code, reason = "NDPI reads signed markers")]
    /// Signed first value (NDPI stores -1 / -2 markers in signed or float tags).
    pub fn i64(&self, ifd: &Ifd, tag: u16) -> Option<i64> {
        let e = self.entry(ifd, tag)?;
        let v = self.u64(ifd, tag)? as i64;
        Some(match e.typ {
            3 => i64::from(v as u16 as i16),
            4 | 13 => i64::from(v as u32 as i32),
            _ => v,
        })
    }

    /// Values `first..first + count` of an integer entry into `out`, reading only those from the
    /// file (into `raw`): no allocation once both buffers have grown.
    pub async fn u64s_range(
        &self,
        blob: &dyn Blob,
        e: &Entry,
        first: u64,
        count: u64,
        raw: &mut Vec<u8>,
        out: &mut Vec<u64>,
    ) -> Result<()> {
        let size = type_size(e.typ)
            .filter(|_| Self::is_int(e.typ))
            .ok_or_else(|| damaged(format!("tag {}: not an integer type {}", e.tag, e.typ)))?;
        if first.checked_add(count).is_none_or(|end| end > e.count) {
            bail!("tag {}: values {first}+{count} of {}", e.tag, e.count);
        }
        out.clear();
        // a crafted count (up to 2^64) times the type's size, and the entry's offset plus that,
        // must not wrap into a small read somewhere else in the file
        let (Some(a), Some(n)) = (
            first.checked_mul(size),
            count
                .checked_mul(size)
                .and_then(|n| usize::try_from(n).ok()),
        ) else {
            bail!("tag {}: values {first}+{count} of {size} bytes", e.tag);
        };
        if e.inline {
            // count * size fits the 8 inline bytes
            let a = saturating_usize(a);
            self.ints_into(e.typ, &e.raw[a..a + n], out);
            return Ok(());
        }
        let Some(at) = self.endian.u64(&e.raw).checked_add(a) else {
            bail!(
                "tag {}: values {first}+{count} past the end of a file",
                e.tag
            );
        };
        let got = read_exact(blob, at, n).await?;
        raw.clear();
        raw.extend_from_slice(&got);
        self.ints_into(e.typ, raw, out);
        Ok(())
    }

    /// Every value of an integer tag, at most `Limits::tag_bytes` of them (tile tables are read
    /// with [`Tiff::u64s_range`], as many as the grid has).
    pub async fn u64s(&self, blob: &dyn Blob, ifd: &Ifd, tag: u16) -> Result<Option<Vec<u64>>> {
        match self.entry(ifd, tag) {
            Some(e) if Self::is_int(e.typ) => {
                let len = self.value_len(&e)?;
                self.charge_tag_bytes(len)?;
                let b = self.entry_bytes(blob, &e).await?;
                Ok(Some(self.ints(e.typ, &b)))
            }
            _ => Ok(None),
        }
    }

    /// The bytes of a tag: text, XML, JPEG tables, ICC profiles, at most `Limits::tag_bytes` (the
    /// tables of tile offsets, larger, are read as integers).
    pub async fn bytes(&self, blob: &dyn Blob, ifd: &Ifd, tag: u16) -> Result<Option<Vec<u8>>> {
        match self.entry(ifd, tag) {
            // a type no reader knows: the tag is ignored, as libtiff does
            Some(e) if type_size(e.typ).is_none() => Ok(None),
            Some(e) => {
                let len = self.value_len(&e)?;
                self.charge_tag_bytes(len)?;
                self.entry_bytes(blob, &e).await.map(Some)
            }
            None => Ok(None),
        }
    }

    /// The bytes the value of `e` takes, at most `Limits::tag_bytes`.
    fn value_len(&self, e: &Entry) -> Result<u64> {
        let len = type_size(e.typ).map_or(0, |s| s.saturating_mul(e.count));
        if len > self.limits.tag_bytes.as_bytes() {
            bail!("tag {}: {len} bytes", e.tag);
        }
        Ok(len)
    }

    /// Where the bytes of a tag are, unread: in the entry, or a range of the file. `None` when
    /// the tag is absent or of a type no reader knows, as [`Tiff::bytes`]. Neither the range
    /// nor its length is checked here: whoever reads it checks it against the file and
    /// `Limits::tag_bytes`, as [`Tiff::bytes`] did when it read.
    pub fn bytes_at(&self, ifd: &Ifd, tag: u16) -> Option<BytesAt> {
        let e = self.entry(ifd, tag)?;
        let len = type_size(e.typ)?.saturating_mul(e.count);
        if e.inline {
            return Some(BytesAt::Inline(
                e.raw[..saturating_usize(len).min(8)].to_vec(),
            ));
        }
        let at = self.endian.u64(&e.raw);
        // a wrapping end is past every file, refused when read
        Some(BytesAt::File(at..at.saturating_add(len)))
    }

    pub async fn string(&self, blob: &dyn Blob, ifd: &Ifd, tag: u16) -> Result<Option<String>> {
        Ok(self.bytes(blob, ifd, tag).await?.map(text_of))
    }

    /// [`Tiff::string`] for a reader of the open slide, which reads the tag again each time it
    /// is asked: the value is at most `Limits::tag_bytes`, and it is not counted in the total of
    /// the open ([`Tiff::charge_tag_bytes`]), which a slide kept open would pass one day.
    pub async fn string_after_open(
        &self,
        blob: &dyn Blob,
        ifd: &Ifd,
        tag: u16,
    ) -> Result<Option<String>> {
        match self.entry(ifd, tag) {
            Some(e) if type_size(e.typ).is_none() => Ok(None),
            Some(e) => {
                self.value_len(&e)?;
                Ok(Some(text_of(self.entry_bytes(blob, &e).await?)))
            }
            None => Ok(None),
        }
    }

    /// First value of a RATIONAL, FLOAT, DOUBLE or integer tag.
    pub async fn f64_any(&self, blob: &dyn Blob, ifd: &Ifd, tag: u16) -> Result<Option<f64>> {
        let Some(e) = self.entry(ifd, tag) else {
            return Ok(None);
        };
        if e.count == 0 || type_size(e.typ).is_none() {
            return Ok(None);
        }
        // the first value's bytes only: the entry may claim 2^31 of them
        let b = self.entry_bytes(blob, &Entry { count: 1, ..e }).await?;
        let en = self.endian;
        Ok(match e.typ {
            5 if b.len() >= 8 => Some(f64::from(en.u32(&b)) / f64::from(en.u32(&b[4..]))),
            10 if b.len() >= 8 => {
                Some(f64::from(en.u32(&b) as i32) / f64::from(en.u32(&b[4..]) as i32))
            }
            11 if b.len() >= 4 => Some(f64::from(f32::from_bits(en.u32(&b)))),
            12 if b.len() >= 8 => Some(f64::from_bits(en.u64(&b))),
            t if Self::is_int(t) => {
                let v = self.ints(t, &b).first().copied().unwrap_or(0);
                Some(match t {
                    6 | 8 | 9 | 17 => v as i64 as f64,
                    _ => v as f64,
                })
            }
            _ => None,
        }
        .filter(|v| v.is_finite()))
    }

    /// The values of a RATIONAL, SRATIONAL, FLOAT, DOUBLE or integer tag of `count` values;
    /// `None` when absent, an error for another count (a zero denominator gives a non-finite
    /// value).
    pub async fn f64s(
        &self,
        blob: &dyn Blob,
        ifd: &Ifd,
        tag: u16,
        count: u64,
    ) -> Result<Option<Vec<f64>>> {
        let Some(e) = self.entry(ifd, tag) else {
            return Ok(None);
        };
        if e.count != count {
            bail!("tag {tag}: {} values, not {count}", e.count);
        }
        // count is a small constant: a few bytes
        let b = self.entry_bytes(blob, &e).await?;
        let en = self.endian;
        Ok(Some(match e.typ {
            5 => b
                .as_chunks::<8>()
                .0
                .iter()
                .map(|c| f64::from(en.u32(c)) / f64::from(en.u32(&c[4..])))
                .collect(),
            10 => b
                .as_chunks::<8>()
                .0
                .iter()
                .map(|c| f64::from(en.u32(c) as i32) / f64::from(en.u32(&c[4..]) as i32))
                .collect(),
            11 => b
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f64::from(f32::from_bits(en.u32(c))))
                .collect(),
            12 => b
                .as_chunks::<8>()
                .0
                .iter()
                .map(|c| f64::from_bits(en.u64(c)))
                .collect(),
            t if Self::is_int(t) => {
                let signed = matches!(t, 6 | 8 | 9 | 17);
                let v = self.ints(t, &b);
                v.into_iter()
                    .map(|v| if signed { v as i64 as f64 } else { v as f64 })
                    .collect()
            }
            t => bail!("tag {tag}: type {t}"),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{
        error::Error,
        io::{BoxFut, MemBlob, Version},
        limits::Limits,
        size::ByteSize,
        task::block_on,
    };

    /// The error a damaged structure gives, for comparing messages.
    fn corrupt_msg(detail: impl Into<String>) -> Error {
        damaged(detail.into())
    }

    /// The parse of `f` with the default limits.
    fn open(f: &MemBlob) -> Result<Option<Tiff>> {
        block_on(Tiff::open(f, &Limits::DEFAULT))
    }

    /// One directory: (tag, type, count, inline value or out-of-line bytes).
    enum V {
        Short(u16),
        Long(u32),
        Out(u16, Vec<u8>),
        /// Any type and count, the bytes out of line.
        Raw(u16, u32, Vec<u8>),
    }

    fn classic(entries: &[(u16, V)], big_endian: bool) -> Vec<u8> {
        let u16b = |v: u16| {
            if big_endian {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            }
        };
        let u32b = |v: u32| {
            if big_endian {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            }
        };
        let mut out = Vec::new();
        out.extend_from_slice(if big_endian { b"MM" } else { b"II" });
        out.extend_from_slice(&u16b(42));
        out.extend_from_slice(&u32b(8));
        let data_at = 8 + 2 + 12 * entries.len() as u32 + 4;
        let mut data = Vec::new();
        out.extend_from_slice(&u16b(entries.len() as u16));
        for (tag, v) in entries {
            out.extend_from_slice(&u16b(*tag));
            match v {
                V::Short(x) => {
                    out.extend_from_slice(&u16b(3));
                    out.extend_from_slice(&u32b(1));
                    out.extend_from_slice(&u16b(*x));
                    out.extend_from_slice(&[0, 0]);
                }
                V::Long(x) => {
                    out.extend_from_slice(&u16b(4));
                    out.extend_from_slice(&u32b(1));
                    out.extend_from_slice(&u32b(*x));
                }
                V::Raw(typ, count, bytes) => {
                    out.extend_from_slice(&u16b(*typ));
                    out.extend_from_slice(&u32b(*count));
                    out.extend_from_slice(&u32b(data_at + data.len() as u32));
                    data.extend_from_slice(bytes);
                }
                V::Out(typ, bytes) => {
                    let size = if *typ == 4 { 4 } else { 1 };
                    out.extend_from_slice(&u16b(*typ));
                    out.extend_from_slice(&u32b((bytes.len() / size) as u32));
                    out.extend_from_slice(&u32b(data_at + data.len() as u32));
                    data.extend_from_slice(bytes);
                }
            }
        }
        out.extend_from_slice(&u32b(0));
        out.extend_from_slice(&data);
        out
    }

    fn sample(big_endian: bool) -> Vec<u8> {
        let offsets: Vec<u8> = [100u32, 200, 300]
            .iter()
            .flat_map(|v| {
                if big_endian {
                    v.to_be_bytes()
                } else {
                    v.to_le_bytes()
                }
            })
            .collect();
        classic(
            &[
                (tag::IMAGE_WIDTH, V::Long(1000)),
                (tag::IMAGE_LENGTH, V::Long(500)),
                (
                    tag::IMAGE_DESCRIPTION,
                    V::Out(2, b"Aperio Image Library|x\0".to_vec()),
                ),
                (tag::TILE_WIDTH, V::Short(256)),
                (tag::TILE_OFFSETS, V::Out(4, offsets)),
            ],
            big_endian,
        )
    }

    #[rstest::rstest]
    fn classic_tiff_both_byte_orders(#[values(false, true)] be: bool) {
        let f = MemBlob::new(sample(be));
        let t = open(&f).unwrap().expect("a TIFF");
        assert_eq!(t.ifds.len(), 1);
        let d = &t.ifds[0];
        assert_eq!(t.u64(d, tag::IMAGE_WIDTH), Some(1000));
        assert_eq!(t.u64(d, tag::TILE_WIDTH), Some(256));
        assert!(!t.has(d, tag::TILE_LENGTH));
        assert_eq!(
            block_on(t.u64s(&f, d, tag::TILE_OFFSETS)).unwrap(),
            Some(vec![100, 200, 300])
        );
        assert_eq!(
            block_on(t.string(&f, d, tag::IMAGE_DESCRIPTION))
                .unwrap()
                .as_deref(),
            Some("Aperio Image Library|x")
        );
        assert!(!t.is_ndpi());
    }

    /// The ranges a parse reads (`false`) and asks to fetch ahead (`true`), in order.
    struct Asked(MemBlob, std::sync::Mutex<Vec<(bool, Range<u64>)>>);

    impl Blob for Asked {
        fn len(&self) -> u64 {
            self.0.len()
        }
        fn version(&self) -> Option<Version> {
            None
        }
        fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
            None
        }
        fn get<'a>(
            &'a self,
            ranges: &'a [Range<u64>],
            why: Access,
        ) -> BoxFut<'a, Result<Vec<Bytes>>> {
            let read = ranges.iter().map(|r| (false, r.clone()));
            self.1.lock().unwrap().extend(read);
            self.0.get(ranges, why)
        }
        fn advise(&self, advice: Advice) {
            if let Advice::WillNeed(ranges) = advice {
                let ahead = ranges.into_iter().map(|r| (true, r));
                self.1.lock().unwrap().extend(ahead);
            }
        }
    }

    /// The small values of a directory travel with the directory after it, not a round trip
    /// after the last one.
    #[test]
    fn small_values_are_asked_for_before_the_next_directory() {
        let mut f = sample(false);
        let second = f.len() as u64;
        let next_at = 8 + 2 + 12 * 5;
        f[next_at..next_at + 4].copy_from_slice(&(second as u32).to_le_bytes());
        // no entry, no next directory
        f.extend_from_slice(&[0; 6]);
        let blob = Asked(MemBlob::new(f), std::sync::Mutex::default());
        let t = block_on(Tiff::open(&blob, &Limits::DEFAULT))
            .unwrap()
            .expect("a TIFF");
        assert_eq!(t.ifds.len(), 2);
        let asked = blob.1.into_inner().unwrap();
        // the three tile offsets, the last bytes before the second directory
        let value = asked
            .iter()
            .position(|a| *a == (true, second - 12..second))
            .expect("the tile offsets asked for");
        let directory = asked
            .iter()
            .position(|(ahead, r)| !ahead && r.start == second)
            .expect("the second directory read");
        assert!(value < directory, "{asked:?}");
    }

    #[test]
    fn not_a_tiff_is_none() {
        assert!(
            open(&MemBlob::new(b"\x89PNG\r\n\x1a\n........".to_vec()))
                .unwrap()
                .is_none()
        );
        assert!(open(&MemBlob::new(b"II".to_vec())).unwrap().is_none());
    }

    #[test]
    fn damaged_files_are_errors_not_panics() {
        let mut t = sample(false);
        // the first directory points past the end of the file
        t[4..8].copy_from_slice(&10_000u32.to_le_bytes());
        assert!(open(&MemBlob::new(t)).is_err());
        // a directory chain that loops on itself
        let mut t = sample(false);
        let next_at = 8 + 2 + 12 * 5;
        t[next_at..next_at + 4].copy_from_slice(&8u32.to_le_bytes());
        assert!(open(&MemBlob::new(t)).is_err());
        // truncated in the middle of the directory
        let t = sample(false);
        assert!(open(&MemBlob::new(t[..20].to_vec())).is_err());
    }

    #[test]
    fn value_ranges_that_wrap_are_errors() {
        let f = MemBlob::new(sample(false));
        let t = open(&f).unwrap().unwrap();
        let e = |typ, at: u64| Entry {
            tag: tag::TILE_OFFSETS,
            typ,
            count: u64::MAX,
            inline: false,
            raw: at.to_le_bytes(),
        };
        let (mut raw, mut out) = (Vec::new(), Vec::new());
        // value index times the type's size wraps
        let r = block_on(t.u64s_range(&f, &e(LONG, 8), u64::MAX / 2, 1, &mut raw, &mut out));
        assert!(matches!(r, Err(Error::Corrupt(_))), "{r:?}");
        // the entry's offset plus the values' wraps
        let r = block_on(t.u64s_range(&f, &e(LONG8, u64::MAX - 4), 1, 1, &mut raw, &mut out));
        assert!(matches!(r, Err(Error::Corrupt(_))), "{r:?}");
    }

    #[test]
    fn a_rational_is_read_alone_whatever_its_entry_claims() {
        // X resolution 300/1, its entry claiming 8 values (64 bytes, past the end of the file)
        let mut ratio = 300u32.to_le_bytes().to_vec();
        ratio.extend_from_slice(&1u32.to_le_bytes());
        let t = classic(&[(tag::X_RESOLUTION, V::Out(5, ratio))], false);
        let f = MemBlob::new(t);
        let tiff = open(&f).unwrap().unwrap();
        let d = &tiff.ifds[0];
        assert_eq!(tiff.entry(d, tag::X_RESOLUTION).unwrap().count, 8);
        assert_eq!(
            block_on(tiff.f64_any(&f, d, tag::X_RESOLUTION)).unwrap(),
            Some(300.0)
        );
    }

    #[test]
    fn overlapping_directories_are_refused_within_the_entry_budget() {
        // directories 8 bytes apart, 65534 entries each (the bytes of the ones after): each
        // count at 8 + 8k, each next pointer 2 + 12 x 65534 bytes later points 8 bytes on
        const N: u32 = 64;
        let span = 2 + 12 * 65534;
        let mut t = vec![0u8; 8 + 8 * N as usize + span + 4];
        t[..8].copy_from_slice(b"II*\0\x08\0\0\0");
        for k in 0..N {
            let at = 8 + 8 * k as usize;
            t[at..at + 2].copy_from_slice(&65534u16.to_le_bytes());
            let next = if k + 1 < N { at as u32 + 8 } else { 0 };
            t[at + span..at + span + 4].copy_from_slice(&next.to_le_bytes());
        }
        let e = open(&MemBlob::new(t)).err().expect("refused");
        assert!(e.to_string().contains("entries"), "{e}");
    }

    /// A classic little-endian file of `n` empty directories, each pointing to the next.
    fn empty_directories(n: u32) -> Vec<u8> {
        let mut t = b"II*\0\x08\0\0\0".to_vec();
        for k in 0..n {
            let next = if k + 1 < n { 8 + 6 * (k + 1) } else { 0 };
            t.extend_from_slice(&0u16.to_le_bytes());
            t.extend_from_slice(&next.to_le_bytes());
        }
        t
    }

    /// The directory cap is inclusive: 4096 directories open, the 4097th is refused.
    #[test]
    fn directories_are_capped_at_4096() {
        let t = open(&MemBlob::new(empty_directories(4096)))
            .unwrap()
            .unwrap();
        assert_eq!(t.ifds.len(), MAX_IFDS);
        let e = open(&MemBlob::new(empty_directories(4097)))
            .err()
            .expect("refused");
        assert!(matches!(e, Error::Corrupt(_)), "{e:?}");
        assert!(e.to_string().contains("over 4096 directories"), "{e}");
    }

    /// The bytes of `values` in little-endian order.
    fn le<const N: usize>(values: &[[u8; N]]) -> Vec<u8> {
        values.concat()
    }

    fn rat(n: i32, d: i32) -> [u8; 8] {
        let mut b = [0u8; 8];
        b[..4].copy_from_slice(&n.to_le_bytes());
        b[4..].copy_from_slice(&d.to_le_bytes());
        b
    }

    /// Every numeric type `f64s` reads, a zero denominator giving a non-finite value; other
    /// counts and types refused.
    #[rstest::rstest]
    #[case::rational(5, 3, le(&[rat(1, 2), rat(3, 4), rat(1, 0)]), Ok(vec![0.5, 0.75, f64::INFINITY]))]
    #[case::srational(10, 3, le(&[rat(-1, 2), rat(3, -4), rat(0, 0)]), Ok(vec![-0.5, -0.75, f64::NAN]))]
    #[case::float(11, 3, le(&[1.5f32.to_le_bytes(), (-2.25f32).to_le_bytes(), 1e30f32.to_le_bytes()]), Ok(vec![1.5, -2.25, f64::from(1e30f32)]))]
    #[case::double(12, 3, le(&[0.1f64.to_le_bytes(), f64::MAX.to_le_bytes(), (-0.0f64).to_le_bytes()]), Ok(vec![0.1, f64::MAX, -0.0]))]
    #[case::sshort(8, 3, le(&[(-3i16).to_le_bytes(), 4i16.to_le_bytes(), i16::MIN.to_le_bytes()]), Ok(vec![-3.0, 4.0, -32768.0]))]
    #[case::long(4, 3, le(&[u32::MAX.to_le_bytes(), 0u32.to_le_bytes(), 7u32.to_le_bytes()]), Ok(vec![4294967295.0, 0.0, 7.0]))]
    #[case::wrong_count(5, 2, le(&[rat(1, 2), rat(3, 4)]), Err("2 values, not 3"))]
    #[case::ascii(2, 3, b"ab\0".to_vec(), Err("type 2"))]
    fn f64s_of_every_type(
        #[case] typ: u16,
        #[case] count: u32,
        #[case] bytes: Vec<u8>,
        #[case] want: std::result::Result<Vec<f64>, &str>,
    ) {
        let t = classic(
            &[(tag::YCBCR_COEFFICIENTS, V::Raw(typ, count, bytes))],
            false,
        );
        let f = MemBlob::new(t);
        let tiff = open(&f).unwrap().unwrap();
        let got = block_on(tiff.f64s(&f, &tiff.ifds[0], tag::YCBCR_COEFFICIENTS, 3));
        match want {
            Ok(want) => {
                let got = got.unwrap().unwrap();
                assert_eq!(got.len(), want.len());
                for (g, w) in got.iter().zip(&want) {
                    assert!(
                        g.to_bits() == w.to_bits() || (g.is_nan() && w.is_nan()),
                        "{got:?}"
                    );
                }
            }
            Err(msg) => {
                let e = got.unwrap_err();
                assert!(e.to_string().contains(msg), "{e}");
            }
        }
        assert_eq!(
            block_on(tiff.f64s(&f, &tiff.ifds[0], tag::REFERENCE_BLACK_WHITE, 6)).unwrap(),
            None
        );
    }

    /// The first value of an integer tag stored out of line (BitsPerSample of three samples),
    /// signed SHORT markers (NDPI -1, -2), and values too wide for the field's type.
    #[test]
    fn integers_in_and_out_of_line() {
        let shorts = le(&[16u16.to_le_bytes(), 8u16.to_le_bytes(), 8u16.to_le_bytes()]);
        let t = classic(
            &[
                (tag::IMAGE_WIDTH, V::Long(70_000)),
                (tag::BITS_PER_SAMPLE, V::Raw(3, 3, shorts)),
                (tag::ORIENTATION, V::Short(0xfffe)),
            ],
            false,
        );
        let f = MemBlob::new(t);
        let tiff = open(&f).unwrap().unwrap();
        let d = &tiff.ifds[0];
        assert_eq!(tiff.u64(d, tag::BITS_PER_SAMPLE), None, "out of line");
        assert_eq!(
            block_on(tiff.u64_any(&f, d, tag::BITS_PER_SAMPLE)).unwrap(),
            Some(16)
        );
        assert_eq!(
            block_on(tiff.u64_any(&f, d, tag::SAMPLE_FORMAT)).unwrap(),
            None
        );
        assert_eq!(
            block_on(tiff.u64s(&f, d, tag::BITS_PER_SAMPLE)).unwrap(),
            Some(vec![16, 8, 8])
        );
        assert_eq!(tiff.i64(d, tag::ORIENTATION), Some(-2));
        assert_eq!(tiff.int::<u32>(d, tag::IMAGE_WIDTH, 0).unwrap(), 70_000);
        let e = tiff.int::<u16>(d, tag::IMAGE_WIDTH, 0).unwrap_err();
        assert!(
            e.to_string().contains("TIFF tag 256: 70000 out of range"),
            "{e}"
        );
        assert_eq!(tiff.int::<u16>(d, tag::TILE_WIDTH, 9).unwrap(), 9);
    }

    /// NDPI: a high word on an inline LONG makes it a LONG8 (offsets past 4 GiB); on another
    /// type the directory is refused, and the file is then read as a classic TIFF.
    #[test]
    fn ndpi_high_words() {
        // header, then one directory at 16: (tag, type, count, low, high)
        let ndpi = |entries: &[(u16, u16, u32, u32, u32)]| {
            let mut f = b"II*\0".to_vec();
            f.extend_from_slice(&16u64.to_le_bytes());
            f.extend_from_slice(&[0; 4]);
            f.extend_from_slice(&(entries.len() as u16).to_le_bytes());
            for &(tag, typ, count, lo, _) in entries {
                f.extend_from_slice(&tag.to_le_bytes());
                f.extend_from_slice(&typ.to_le_bytes());
                f.extend_from_slice(&count.to_le_bytes());
                f.extend_from_slice(&lo.to_le_bytes());
            }
            f.extend_from_slice(&0u64.to_le_bytes());
            for &(.., hi) in entries {
                f.extend_from_slice(&hi.to_le_bytes());
            }
            f
        };
        let f = MemBlob::new(ndpi(&[
            (tag::STRIP_OFFSETS, LONG, 1, 7, 2),
            (65420, LONG, 1, 1, 0),
        ]));
        let t = open(&f).unwrap().unwrap();
        assert!(t.is_ndpi());
        assert_eq!(t.u64(&t.ifds[0], tag::STRIP_OFFSETS), Some(2 << 32 | 7));
        // a SHORT with a high word: not NDPI; as classic, the header's offset is 16 and the
        // directory is read with 4-byte next pointers
        let f = MemBlob::new(ndpi(&[
            (tag::IMAGE_WIDTH, SHORT_T, 1, 7, 1),
            (65420, LONG, 1, 1, 0),
        ]));
        let t = open(&f).unwrap().unwrap();
        assert!(!t.is_ndpi());
        assert_eq!(t.u64(&t.ifds[0], tag::IMAGE_WIDTH), Some(7));
    }

    const SHORT_T: u16 = 3;

    // ---- unit tests of the parser's internals ----

    use super::super::testutil::{self, V as T};
    use rstest::rstest;

    #[rstest]
    #[case::little(true, 0x0201, 0x0403_0201, 0x0807_0605_0403_0201)]
    #[case::big(false, 0x0102, 0x0102_0304, 0x0102_0304_0506_0708)]
    fn endian_reads_each_width(
        #[case] little: bool,
        #[case] w16: u16,
        #[case] w32: u32,
        #[case] w64: u64,
    ) {
        let b = [1u8, 2, 3, 4, 5, 6, 7, 8, 0xff];
        let en = Endian { little };
        assert_eq!(en.u16(&b), w16);
        assert_eq!(en.u32(&b), w32);
        assert_eq!(en.u64(&b), w64);
        // only the first bytes count
        assert_eq!(en.u16(&b[7..]), if little { 0xff08 } else { 0x08ff });
    }

    #[rstest]
    #[case::zero(0, Some(0))]
    #[case::max(255, Some(255))]
    #[case::max_plus_1(256, None)]
    #[case::u64_max(u64::MAX, None)]
    fn fits_a_byte(#[case] v: u64, #[case] want: Option<u8>) {
        match (fits::<u8>(7, v), want) {
            (Ok(got), Some(w)) => assert_eq!(got, w),
            (Err(e), None) => assert_eq!(
                e.to_string(),
                corrupt_msg(format!("TIFF tag 7: {v} out of range")).to_string()
            ),
            (got, _) => panic!("{v}: {got:?}"),
        }
    }

    #[rstest]
    #[case(u64::from(u32::MAX), true)]
    #[case(u64::from(u32::MAX) + 1, false)]
    fn fits_a_u32(#[case] v: u64, #[case] ok: bool) {
        assert_eq!(fits::<u32>(256, v).is_ok(), ok);
        assert_eq!(fits::<u64>(256, v).unwrap(), v);
        assert!(fits::<i64>(256, u64::MAX).is_err());
    }

    #[rstest]
    #[case(0, None)]
    #[case(1, Some(1))]
    #[case(2, Some(1))]
    #[case(3, Some(2))]
    #[case(4, Some(4))]
    #[case(5, Some(8))]
    #[case(6, Some(1))]
    #[case(7, Some(1))]
    #[case(8, Some(2))]
    #[case(9, Some(4))]
    #[case(10, Some(8))]
    #[case(11, Some(4))]
    #[case(12, Some(8))]
    #[case(13, Some(4))]
    #[case(14, None)]
    #[case(15, None)]
    #[case(16, Some(8))]
    #[case(17, Some(8))]
    #[case(18, Some(8))]
    #[case(19, None)]
    #[case(u16::MAX, None)]
    fn type_sizes(#[case] typ: u16, #[case] size: Option<u64>) {
        assert_eq!(type_size(typ), size);
        // the integer types: every sized type but ASCII, the rationals and the floats
        let int = size.is_some() && !matches!(typ, 2 | 5 | 10 | 11 | 12);
        assert_eq!(Tiff::is_int(typ), int, "type {typ}");
    }

    /// Integers of every type, sign-extended for the signed ones; bytes past the last whole
    /// value and non-integer types give nothing.
    #[rstest]
    #[case::byte(1, vec![0, 255], vec![0, 255])]
    #[case::undefined(7, vec![7], vec![7])]
    #[case::sbyte(6, vec![0x80, 0xff, 1], vec![-128i64 as u64, u64::MAX, 1])]
    #[case::short(3, vec![0xff, 0xff, 1, 0, 9], vec![65535, 1])]
    #[case::sshort(8, vec![0, 0x80, 0xff, 0x7f], vec![-32768i64 as u64, 32767])]
    #[case::long(4, vec![0xff; 4], vec![u64::from(u32::MAX)])]
    #[case::ifd(13, vec![1, 0, 0, 0, 2, 0, 0], vec![1])]
    #[case::slong(9, vec![0, 0, 0, 0x80], vec![i64::from(i32::MIN) as u64])]
    #[case::long8(16, vec![0xff; 8], vec![u64::MAX])]
    #[case::slong8(17, (-2i64).to_le_bytes().to_vec(), vec![-2i64 as u64])]
    #[case::ifd8(18, 5u64.to_le_bytes().to_vec(), vec![5])]
    #[case::ascii(2, b"12\0".to_vec(), vec![])]
    #[case::rational(5, vec![1, 0, 0, 0, 1, 0, 0, 0], vec![])]
    #[case::float(11, 1f32.to_le_bytes().to_vec(), vec![])]
    #[case::empty(4, vec![], vec![])]
    fn integers_of_every_type(#[case] typ: u16, #[case] b: Vec<u8>, #[case] want: Vec<u64>) {
        let t = open(&MemBlob::new(sample(false))).unwrap().unwrap();
        assert_eq!(t.ints(typ, &b), want);
        // appended, not replacing
        let mut out = vec![42];
        t.ints_into(typ, &b, &mut out);
        assert_eq!(out[0], 42);
        assert_eq!(&out[1..], &want[..]);
    }

    /// Headers: a TIFF with no directory, and the files that are not TIFFs at all.
    #[rstest]
    #[case::classic_no_directory(b"II*\0\0\0\0\0".to_vec(), Some(0))]
    #[case::big_endian_no_directory(b"MM\0*\0\0\0\0".to_vec(), Some(0))]
    #[case::bigtiff_no_directory(b"II+\0\x08\0\0\0\0\0\0\0\0\0\0\0".to_vec(), Some(0))]
    #[case::bigtiff_header_short_by_1(b"II+\0\x08\0\0\0\0\0\0\0\0\0\0".to_vec(), None)]
    #[case::seven_bytes(b"II*\0\0\0\0".to_vec(), None)]
    #[case::magic_44(b"II,\0\0\0\0\0".to_vec(), None)]
    #[case::magic_0(b"II\0\0\0\0\0\0".to_vec(), None)]
    #[case::mixed_order(b"IM*\0\0\0\0\0".to_vec(), None)]
    #[case::magic_in_the_other_order(b"MM*\0\0\0\0\0".to_vec(), None)]
    #[case::empty(Vec::new(), None)]
    fn headers(#[case] head: Vec<u8>, #[case] dirs: Option<usize>) {
        let t = open(&MemBlob::new(head)).unwrap();
        assert_eq!(t.map(|t| t.ifds.len()), dirs);
    }

    /// A directory that starts at or past the end, or whose entry count is cut.
    #[rstest]
    #[case::at_the_end(8, 8, "truncated TIFF directory at 8")]
    #[case::count_cut_by_1(8, 9, "truncated TIFF directory at 8")]
    #[case::entries_cut_by_1(8, 8 + 2 + 12 + 4 - 1, "past the end")]
    fn truncated_directories(#[case] first: u32, #[case] len: usize, #[case] msg: &str) {
        let mut f = b"II*\0".to_vec();
        f.extend_from_slice(&first.to_le_bytes());
        // one entry, IMAGE_WIDTH = 5, next 0
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&256u16.to_le_bytes());
        f.extend_from_slice(&4u16.to_le_bytes());
        f.extend_from_slice(&1u32.to_le_bytes());
        f.extend_from_slice(&5u32.to_le_bytes());
        f.extend_from_slice(&0u32.to_le_bytes());
        f.truncate(len);
        let e = open(&MemBlob::new(f)).err().expect("refused");
        assert!(e.to_string().contains(msg), "{e}");
    }

    /// The builder's layout: header, one 18-byte directory, nothing else.
    #[test]
    fn a_one_entry_directory() {
        let (bytes, extra_at) = testutil::build(&[vec![(tag::IMAGE_WIDTH, T::Long(vec![5]))]], &[]);
        assert_eq!((bytes.len(), extra_at), (26, 26));
        let t = open(&MemBlob::new(bytes)).unwrap().unwrap();
        assert_eq!(t.u64(&t.ifds[0], tag::IMAGE_WIDTH), Some(5));
    }

    /// Tags written out of order are found (the entries are sorted).
    #[test]
    fn entries_out_of_order_are_found() {
        let (_, t) = testutil::open(
            &[vec![
                (tag::TILE_LENGTH, T::Short(vec![3])),
                (tag::IMAGE_WIDTH, T::Long(vec![1])),
                (tag::COMPRESSION, T::Short(vec![7])),
                (tag::IMAGE_LENGTH, T::Long(vec![2])),
            ]],
            &[],
        );
        let d = &t.ifds[0];
        let tags: Vec<u16> = d.entries.iter().map(|e| e.tag).collect();
        assert_eq!(tags, [256, 257, 259, 323]);
        assert_eq!(
            [256, 257, 259, 323].map(|g| t.u64(d, g)),
            [Some(1), Some(2), Some(7), Some(3)]
        );
        assert!(!t.has(d, tag::TILE_WIDTH));
        assert!(t.entry(d, tag::TILE_WIDTH).is_none());
    }

    /// A tag written twice: libtiff keeps the first and ignores the others (tif_dirread.c,
    /// "Mark duplicates of any tag to be ignored").
    #[rstest]
    #[case::two(vec![100, 200])]
    #[case::three(vec![100, 200, 300])]
    #[case::four(vec![100, 200, 300, 400])]
    fn a_duplicated_tag_keeps_its_first_value(#[case] widths: Vec<u32>) {
        let dir = widths
            .iter()
            .map(|&w| (tag::IMAGE_WIDTH, T::Long(vec![w])))
            .collect();
        let (_, t) = testutil::open(&[dir], &[]);
        assert_eq!(t.u64(&t.ifds[0], tag::IMAGE_WIDTH), Some(100));
    }

    /// Integer getters on entries they cannot read: no value, no count, other types.
    #[test]
    fn integer_getters_without_an_integer() {
        let (f, t) = testutil::open(
            &[vec![
                (tag::IMAGE_WIDTH, T::Raw(3, 0, vec![])),
                (tag::IMAGE_LENGTH, T::Ascii("12".into())),
                (tag::COMPRESSION, T::Raw(99, 1, vec![7, 0, 0, 0])),
                (tag::PHOTOMETRIC, T::Short(vec![0xffff])),
                (tag::PLANAR_CONFIG, T::Raw(6, 1, vec![0xff])),
                (tag::ORIENTATION, T::Long(vec![u32::MAX])),
                (tag::PREDICTOR, T::Raw(1, 1, vec![200])),
            ]],
            &[],
        );
        let d = &t.ifds[0];
        assert_eq!(t.u64(d, tag::IMAGE_WIDTH), None, "count 0");
        assert_eq!(block_on(t.u64_any(&f, d, tag::IMAGE_WIDTH)).unwrap(), None);
        assert_eq!(t.u64(d, tag::IMAGE_LENGTH), None, "text");
        assert_eq!(block_on(t.u64_any(&f, d, tag::IMAGE_LENGTH)).unwrap(), None);
        assert_eq!(t.u64(d, tag::COMPRESSION), None, "unknown type");
        assert_eq!(t.int::<u16>(d, tag::COMPRESSION, 1).unwrap(), 1);
        assert_eq!(t.u64(d, tag::TILE_WIDTH), None, "absent");
        assert_eq!(t.i64(d, tag::TILE_WIDTH), None);
        // signed views: SHORT and LONG markers, SBYTE sign-extended, BYTE not
        assert_eq!(t.i64(d, tag::PHOTOMETRIC), Some(-1));
        assert_eq!(t.i64(d, tag::ORIENTATION), Some(-1));
        assert_eq!(t.i64(d, tag::PLANAR_CONFIG), Some(-1));
        assert_eq!(t.u64(d, tag::PLANAR_CONFIG), Some(u64::MAX));
        assert_eq!(t.i64(d, tag::PREDICTOR), Some(200));
        // a value too wide for the field
        let e = t.int::<u16>(d, tag::ORIENTATION, 1).unwrap_err();
        assert!(
            e.to_string()
                .contains("TIFF tag 274: 4294967295 out of range"),
            "{e}"
        );
        assert_eq!(t.int::<u32>(d, tag::ORIENTATION, 1).unwrap(), u32::MAX);
    }

    /// A text or number tag of a type no TIFF reader knows: libtiff ignores the field (with a
    /// warning), so the slide opens as if it were absent.
    #[test]
    fn a_tag_of_an_unknown_type_reads_as_absent() {
        let (f, t) = testutil::open(
            &[vec![
                (
                    tag::IMAGE_DESCRIPTION,
                    T::Raw(99, 8, b"Aperio\0\0".to_vec()),
                ),
                (tag::X_RESOLUTION, T::Raw(14, 1, vec![1, 0, 0, 0])),
            ]],
            &[],
        );
        let d = &t.ifds[0];
        // not "tag 270: bad type 99", which detect() would propagate (the open would fail)
        let r = block_on(t.string(&f, d, tag::IMAGE_DESCRIPTION));
        assert!(matches!(r, Ok(None)), "{r:?}");
        // the same through tiff_resolution_mpp
        let r = block_on(t.f64_any(&f, d, tag::X_RESOLUTION));
        assert!(matches!(r, Ok(None)), "{r:?}");
    }

    /// Value ranges of an integer entry: exact sub-ranges, empty ones, and those past the
    /// entry's count or of a non-integer type refused with their numbers.
    #[rstest]
    #[case::inline_second(tag::TILE_WIDTH, 1, 1, Ok(vec![9]))]
    #[case::inline_both(tag::TILE_WIDTH, 0, 2, Ok(vec![7, 9]))]
    #[case::inline_none(tag::TILE_WIDTH, 2, 0, Ok(vec![]))]
    #[case::out_of_line_tail(tag::TILE_OFFSETS, 1, 2, Ok(vec![200, 300]))]
    #[case::out_of_line_none(tag::TILE_OFFSETS, 3, 0, Ok(vec![]))]
    #[case::past_count_by_1(tag::TILE_OFFSETS, 2, 2, Err("tag 324: values 2+2 of 3"))]
    #[case::first_past_count(tag::TILE_OFFSETS, 4, 0, Err("tag 324: values 4+0 of 3"))]
    #[case::wrapping(
        tag::TILE_OFFSETS,
        u64::MAX,
        1,
        Err("tag 324: values 18446744073709551615+1 of 3")
    )]
    #[case::text(tag::IMAGE_DESCRIPTION, 0, 1, Err("tag 270: not an integer type 2"))]
    #[case::rational(tag::X_RESOLUTION, 0, 1, Err("tag 282: not an integer type 5"))]
    fn value_ranges(
        #[case] g: u16,
        #[case] first: u64,
        #[case] count: u64,
        #[case] want: std::result::Result<Vec<u64>, &str>,
    ) {
        let (f, t) = testutil::open(
            &[vec![
                (tag::TILE_WIDTH, T::Short(vec![7, 9])),
                (tag::TILE_OFFSETS, T::Long(vec![100, 200, 300])),
                (tag::IMAGE_DESCRIPTION, T::Ascii("x".into())),
                (tag::X_RESOLUTION, T::Rational(vec![(1, 2)])),
            ]],
            &[],
        );
        let e = t.entry(&t.ifds[0], g).unwrap();
        let (mut raw, mut out) = (Vec::new(), vec![5, 5, 5]);
        let got = block_on(t.u64s_range(&f, &e, first, count, &mut raw, &mut out));
        match want {
            Ok(w) => {
                got.unwrap();
                assert_eq!(out, w);
            }
            Err(msg) => assert_eq!(got.unwrap_err().to_string(), corrupt_msg(msg).to_string()),
        }
    }

    /// Tags over `Limits::tag_bytes` are refused before any read, as integers or as bytes.
    #[rstest]
    #[case::longs(4, (64 << 20) / 4 + 1, "tag 324: 67108868 bytes")]
    #[case::text(2, (64 << 20) + 1, "tag 324: 67108865 bytes")]
    #[case::rationals(5, u32::MAX, "tag 324: 34359738360 bytes")]
    fn tags_over_the_byte_limit(#[case] typ: u16, #[case] count: u32, #[case] msg: &str) {
        let (f, t) = testutil::open(
            &[vec![(tag::TILE_OFFSETS, T::Raw(typ, count, vec![0; 8]))]],
            &[],
        );
        let d = &t.ifds[0];
        let e = block_on(t.bytes(&f, d, tag::TILE_OFFSETS)).unwrap_err();
        assert_eq!(e.to_string(), corrupt_msg(msg).to_string());
        if typ == 4 {
            let e = block_on(t.u64s(&f, d, tag::TILE_OFFSETS)).unwrap_err();
            assert_eq!(e.to_string(), corrupt_msg(msg).to_string());
        } else {
            assert_eq!(block_on(t.u64s(&f, d, tag::TILE_OFFSETS)).unwrap(), None);
        }
        // the limit itself is read
        let at_limit = (64u32 << 20) / type_size(typ).unwrap() as u32;
        let (f, t) = testutil::open(
            &[vec![(tag::TILE_OFFSETS, T::Raw(typ, at_limit, vec![0; 8]))]],
            &[],
        );
        let e = block_on(t.bytes(&f, &t.ifds[0], tag::TILE_OFFSETS)).unwrap_err();
        assert!(e.to_string().contains("past the end"), "{e}");
    }

    /// Text: trailing NULs dropped, inner ones kept, invalid UTF-8 replaced.
    #[rstest]
    #[case::plain(b"Aperio\0".to_vec(), "Aperio")]
    #[case::many_nuls(b"ab\0\0\0\0".to_vec(), "ab")]
    #[case::inner_nul(b"ab\0cd\0".to_vec(), "ab\0cd")]
    #[case::only_nuls(b"\0\0\0\0\0".to_vec(), "")]
    #[case::no_nul(b"abcdef".to_vec(), "abcdef")]
    #[case::invalid_utf8(vec![0xff, b'a', 0xc3, 0], "\u{fffd}a\u{fffd}")]
    #[case::utf8(" µm é\0".as_bytes().to_vec(), " µm é")]
    #[case::inline_short(b"ab\0".to_vec(), "ab")]
    fn strings(#[case] b: Vec<u8>, #[case] want: &str) {
        let n = b.len() as u32;
        let (f, t) = testutil::open(&[vec![(tag::SOFTWARE, T::Raw(2, n, b))]], &[]);
        let d = &t.ifds[0];
        assert_eq!(
            block_on(t.string(&f, d, tag::SOFTWARE)).unwrap().as_deref(),
            Some(want)
        );
        assert_eq!(block_on(t.string(&f, d, tag::MAKE)).unwrap(), None);
    }

    fn rat_le(n: u32, d: u32) -> Vec<u8> {
        [n.to_le_bytes(), d.to_le_bytes()].concat()
    }

    /// The first value of a number tag as f64; non-finite values (a zero denominator, NaN,
    /// infinities) are no value.
    #[rstest]
    #[case::rational(5, 1, rat_le(300, 1), Some(300.0))]
    #[case::rational_zero(5, 1, rat_le(0, 5), Some(0.0))]
    #[case::rational_by_zero(5, 1, rat_le(1, 0), None)]
    #[case::rational_zero_by_zero(5, 1, rat_le(0, 0), None)]
    #[case::rational_max(5, 1, rat_le(u32::MAX, 1), Some(4294967295.0))]
    #[case::srational(10, 1, rat_le((-3i32) as u32, 2), Some(-1.5))]
    #[case::srational_min_by_minus_1(10, 1, rat_le(i32::MIN as u32, u32::MAX), Some(2147483648.0))]
    #[case::float(11, 1, 2.5f32.to_le_bytes().to_vec(), Some(2.5))]
    #[case::float_nan(11, 1, f32::NAN.to_le_bytes().to_vec(), None)]
    #[case::float_inf(11, 1, f32::NEG_INFINITY.to_le_bytes().to_vec(), None)]
    #[case::float_subnormal(11, 1, f32::from_bits(1).to_le_bytes().to_vec(), Some(f64::from(f32::from_bits(1))))]
    #[case::double(12, 1, 0.25f64.to_le_bytes().to_vec(), Some(0.25))]
    #[case::double_inf(12, 1, f64::INFINITY.to_le_bytes().to_vec(), None)]
    #[case::sshort(8, 1, (-5i16).to_le_bytes().to_vec(), Some(-5.0))]
    #[case::short(3, 1, 65535u16.to_le_bytes().to_vec(), Some(65535.0))]
    #[case::sbyte(6, 1, vec![0xff], Some(-1.0))]
    #[case::byte(1, 1, vec![0xff], Some(255.0))]
    #[case::slong(9, 1, (-7i32).to_le_bytes().to_vec(), Some(-7.0))]
    #[case::slong8(17, 1, (-7i64).to_le_bytes().to_vec(), Some(-7.0))]
    #[case::long8(16, 1, u64::MAX.to_le_bytes().to_vec(), Some(u64::MAX as f64))]
    #[case::first_of_two(5, 2, [rat_le(1, 4), rat_le(9, 1)].concat(), Some(0.25))]
    #[case::count_0(5, 0, vec![], None)]
    #[case::text(2, 4, b"300\0".to_vec(), None)]
    #[case::undefined(7, 1, vec![9], Some(9.0))]
    fn first_numbers(
        #[case] typ: u16,
        #[case] count: u32,
        #[case] b: Vec<u8>,
        #[case] want: Option<f64>,
    ) {
        let (f, t) = testutil::open(&[vec![(tag::X_RESOLUTION, T::Raw(typ, count, b))]], &[]);
        let d = &t.ifds[0];
        assert_eq!(block_on(t.f64_any(&f, d, tag::X_RESOLUTION)).unwrap(), want);
        assert_eq!(block_on(t.f64_any(&f, d, tag::Y_RESOLUTION)).unwrap(), None);
    }

    /// A directory holding a single IMAGE_WIDTH = `w`, its next pointer 0: 18 bytes.
    fn sub_dir(w: u32) -> Vec<u8> {
        let mut b = 1u16.to_le_bytes().to_vec();
        b.extend_from_slice(&256u16.to_le_bytes());
        b.extend_from_slice(&4u16.to_le_bytes());
        b.extend_from_slice(&1u32.to_le_bytes());
        b.extend_from_slice(&w.to_le_bytes());
        b.extend_from_slice(&0u32.to_le_bytes());
        b
    }

    /// SubIFDs: read once each in the tag's order, zero offsets dropped; too many SubIFDs or
    /// one past the end refused. `None`: an offset of 0; `Some(o)`: offset `o` of the extra
    /// bytes, which hold a directory of width 11 at 0 and one of width 12 at 18.
    #[rstest]
    #[case::two(vec![Some(0), Some(18)], Ok(vec![(1, 11), (2, 12)]))]
    #[case::reversed(vec![Some(18), Some(0)], Ok(vec![(1, 12), (2, 11)]))]
    #[case::duplicates_and_zeros(vec![Some(18), Some(18), None, Some(0)], Ok(vec![(1, 12), (2, 11)]))]
    #[case::only_zeros(vec![None, None], Ok(vec![]))]
    #[case::sixty_four(vec![Some(0); 64], Ok(vec![(1, 11)]))]
    #[case::sixty_five(vec![Some(0); 65], Err("TIFF directory 0: 65 SubIFDs"))]
    #[case::past_the_end(vec![Some(0), Some(36)], Err("TIFF directory 0: SubIFD past the end of the file"))]
    fn sub_ifds(
        #[case] at: Vec<Option<u32>>,
        #[case] want: std::result::Result<Vec<(usize, u64)>, &str>,
    ) {
        let mut extra = sub_dir(11);
        extra.extend_from_slice(&sub_dir(12));
        let (f, mut t) = testutil::open(
            &[vec![
                (tag::IMAGE_WIDTH, T::Long(vec![1])),
                (tag::SUB_IFDS, T::AtOr0(at)),
            ]],
            &extra,
        );
        let got = block_on(t.load_sub_ifds(&f, 0));
        match want {
            Ok(w) => {
                let got = got.unwrap();
                let widths: Vec<(usize, u64)> = got
                    .iter()
                    .map(|&i| (i, t.u64(&t.ifds[i], tag::IMAGE_WIDTH).unwrap()))
                    .collect();
                assert_eq!(widths, w);
                assert_eq!(t.ifds.len(), 1 + w.len());
            }
            Err(msg) => assert_eq!(got.unwrap_err().to_string(), corrupt_msg(msg).to_string()),
        }
    }

    #[test]
    fn sub_ifds_of_a_directory_without_them_or_out_of_range() {
        let (f, mut t) = testutil::open(&[vec![(tag::IMAGE_WIDTH, T::Long(vec![1]))]], &[]);
        assert_eq!(
            block_on(t.load_sub_ifds(&f, 0)).unwrap(),
            Vec::<usize>::new()
        );
        let e = block_on(t.load_sub_ifds(&f, 1)).unwrap_err();
        assert_eq!(
            e.to_string(),
            corrupt_msg("TIFF directory 1 of 1").to_string()
        );
        let e = block_on(t.load_sub_ifds(&f, usize::MAX)).unwrap_err();
        assert!(
            e.to_string()
                .contains(&format!("directory {} of 1", usize::MAX)),
            "{e}"
        );
    }

    /// The NDPI dialect needs Hamamatsu tag 65420 with values: without it, or with a count of
    /// 0, the same bytes read as a classic TIFF.
    #[rstest]
    #[case::ndpi_tag(1, true)]
    #[case::ndpi_tag_without_values(0, false)]
    fn ndpi_needs_its_tag(#[case] count: u32, #[case] ndpi: bool) {
        let mut f = b"II*\0".to_vec();
        f.extend_from_slice(&16u64.to_le_bytes());
        f.extend_from_slice(&[0; 4]);
        f.extend_from_slice(&2u16.to_le_bytes());
        for (tag, typ, count, v) in [(256u16, 4u16, 1u32, 9u32), (65420, 4, count, 1)] {
            f.extend_from_slice(&tag.to_le_bytes());
            f.extend_from_slice(&typ.to_le_bytes());
            f.extend_from_slice(&count.to_le_bytes());
            f.extend_from_slice(&v.to_le_bytes());
        }
        f.extend_from_slice(&0u64.to_le_bytes());
        f.extend_from_slice(&[0; 8]);
        let t = open(&MemBlob::new(f)).unwrap().unwrap();
        assert_eq!(t.is_ndpi(), ndpi);
        assert_eq!(t.ifds.len(), 1);
        assert_eq!(t.u64(&t.ifds[0], tag::IMAGE_WIDTH), Some(9));
    }

    /// One directory of each kind of entry `int_array` and `bytes_at` see: inline SHORTs,
    /// out-of-line LONGs, text, a rational, an unknown type.
    fn arrays() -> (MemBlob, Tiff) {
        testutil::open(
            &[vec![
                (tag::TILE_WIDTH, T::Short(vec![7, 9])),
                (tag::TILE_OFFSETS, T::Long(vec![100, 200, 300])),
                (tag::IMAGE_DESCRIPTION, T::Ascii("abcdefg".into())),
                (tag::SOFTWARE, T::Ascii("ab".into())),
                (tag::X_RESOLUTION, T::Rational(vec![(1, 2)])),
                (tag::MAKE, T::Raw(99, 2, vec![1, 2, 3, 4])),
            ]],
            &[],
        )
    }

    /// Where values `0..n` of an entry are: inline values decoded, an out-of-line array as its
    /// range (the values read there are the entry's), and every refusal with its numbers.
    #[rstest]
    #[case::inline_both(tag::TILE_WIDTH, 2, Ok(vec![7, 9]))]
    #[case::inline_first(tag::TILE_WIDTH, 1, Ok(vec![7]))]
    #[case::inline_none(tag::TILE_WIDTH, 0, Ok(vec![]))]
    #[case::inline_past_count(tag::TILE_WIDTH, 3, Err("tag 322: values 0+3 of 2"))]
    #[case::out_of_line_all(tag::TILE_OFFSETS, 3, Ok(vec![100, 200, 300]))]
    #[case::out_of_line_head(tag::TILE_OFFSETS, 2, Ok(vec![100, 200]))]
    #[case::out_of_line_none(tag::TILE_OFFSETS, 0, Ok(vec![]))]
    #[case::out_of_line_past_count(tag::TILE_OFFSETS, 4, Err("tag 324: values 0+4 of 3"))]
    #[case::far_past_count(
        tag::TILE_OFFSETS,
        u64::MAX,
        Err("tag 324: values 0+18446744073709551615 of 3")
    )]
    #[case::text(tag::IMAGE_DESCRIPTION, 1, Err("tag 270: not an integer type 2"))]
    #[case::rational(tag::X_RESOLUTION, 1, Err("tag 282: not an integer type 5"))]
    #[case::unknown_type(tag::MAKE, 1, Err("tag 271: not an integer type 99"))]
    fn int_arrays(
        #[case] g: u16,
        #[case] n: u64,
        #[case] want: std::result::Result<Vec<u64>, &str>,
    ) {
        let (f, t) = arrays();
        let e = t.entry(&t.ifds[0], g).unwrap();
        let got = t.endian.int_array(&e, n);
        match want {
            Ok(w) => {
                let values = match got.unwrap() {
                    IntArray::Inline(v) => {
                        assert!(e.inline, "inline");
                        v
                    }
                    IntArray::At { range, typ } => {
                        assert!(!e.inline, "out of line");
                        assert_eq!((typ, range.end - range.start), (LONG, 4 * n));
                        let b = f.try_get(range).expect("within the file");
                        let mut v = Vec::new();
                        t.endian.ints_into(typ, &b, &mut v);
                        v
                    }
                };
                assert_eq!(values, w);
            }
            Err(msg) => assert_eq!(got.unwrap_err().to_string(), corrupt_msg(msg).to_string()),
        }
    }

    /// An out-of-line entry at `at` of `count` values of type `typ`.
    fn out_of_line(typ: u16, count: u64, at: u64, little: bool) -> Entry {
        Entry {
            tag: tag::TILE_OFFSETS,
            typ,
            count,
            inline: false,
            raw: if little {
                at.to_le_bytes()
            } else {
                at.to_be_bytes()
            },
        }
    }

    /// Arrays whose size or end would wrap are refused; one ending at the top of the range is
    /// not (the fetch refuses it past the file's end).
    #[rstest]
    #[case::size_wraps(LONG8, u64::MAX, 1 << 61, 0, Err("tag 324: values 0+2305843009213693952 of 8 bytes"))]
    #[case::size_just_fits(LONG8, u64::MAX, (1 << 61) - 1, 0, Ok(0..u64::MAX - 7))]
    #[case::end_wraps(LONG, 4, 2, u64::MAX - 4, Err("tag 324: values 0+2 past the end of a file"))]
    #[case::end_at_the_top(LONG, 4, 2, u64::MAX - 8, Ok(u64::MAX - 8..u64::MAX))]
    #[case::shorts(SHORT_T, 9, 9, 40, Ok(40..58))]
    #[case::bytes(1, 9, 9, 40, Ok(40..49))]
    fn int_array_ranges(
        #[case] typ: u16,
        #[case] count: u64,
        #[case] n: u64,
        #[case] at: u64,
        #[case] want: std::result::Result<Range<u64>, &str>,
        #[values(true, false)] little: bool,
    ) {
        let got = Endian { little }.int_array(&out_of_line(typ, count, at, little), n);
        match want {
            Ok(r) => assert_eq!(got.unwrap(), IntArray::At { range: r, typ }),
            Err(msg) => assert_eq!(got.unwrap_err().to_string(), corrupt_msg(msg).to_string()),
        }
    }

    /// Inline values in a big-endian file are read in its byte order.
    #[test]
    fn int_array_of_a_big_endian_file() {
        let f = MemBlob::new(sample(true));
        let t = open(&f).unwrap().unwrap();
        let d = &t.ifds[0];
        let e = t.entry(d, tag::TILE_WIDTH).unwrap();
        assert_eq!(
            t.endian.int_array(&e, 1).unwrap(),
            IntArray::Inline(vec![256])
        );
        let e = t.entry(d, tag::TILE_OFFSETS).unwrap();
        let IntArray::At { range, typ } = t.endian.int_array(&e, 3).unwrap() else {
            panic!("out of line");
        };
        let mut v = Vec::new();
        t.endian.ints_into(typ, &f.try_get(range).unwrap(), &mut v);
        assert_eq!(v, [100, 200, 300]);
    }

    /// Where the bytes of a tag are: inline bytes cut to the value's size, an out-of-line value
    /// as its range (the text read there), absent and unknown-type tags as `None`.
    #[test]
    fn bytes_at_inline_and_out_of_line() {
        let (f, t) = arrays();
        let d = &t.ifds[0];
        assert_eq!(
            t.bytes_at(d, tag::SOFTWARE),
            Some(BytesAt::Inline(b"ab\0".to_vec()))
        );
        assert_eq!(
            t.bytes_at(d, tag::TILE_WIDTH),
            Some(BytesAt::Inline(vec![7, 0, 9, 0]))
        );
        let Some(BytesAt::File(r)) = t.bytes_at(d, tag::IMAGE_DESCRIPTION) else {
            panic!("out of line");
        };
        assert_eq!(&f.try_get(r).unwrap()[..], b"abcdefg\0");
        let Some(BytesAt::File(r)) = t.bytes_at(d, tag::X_RESOLUTION) else {
            panic!("out of line");
        };
        assert_eq!(r.end - r.start, 8);
        // the same bytes `bytes` reads
        assert_eq!(
            f.try_get(r).unwrap().to_vec(),
            block_on(t.bytes(&f, d, tag::X_RESOLUTION))
                .unwrap()
                .unwrap()
        );
        assert_eq!(t.bytes_at(d, tag::MAKE), None, "unknown type");
        assert_eq!(t.bytes_at(d, 315), None, "absent");
    }

    /// Directories that name one large value read a copy each: the open's total is bounded,
    /// for the copies of its directories too.
    #[test]
    fn the_tag_bytes_of_an_open_are_bounded() {
        let (f, t) = testutil::open(
            &[vec![
                (
                    tag::IMAGE_DESCRIPTION,
                    testutil::V::Raw(2, 1 << 16, vec![b'a'; 1 << 16]),
                ),
                (tag::STRIP_OFFSETS, testutil::V::Long(vec![1; 1 << 14])),
            ]],
            &[],
        );
        let max = 4 * Limits::DEFAULT.tag_bytes.as_bytes();
        t.charge_tag_bytes(max - 3 * (1 << 16)).unwrap();
        let read = |t: &Tiff| block_on(t.bytes(&f, &t.ifds[0], tag::IMAGE_DESCRIPTION));
        assert_eq!(read(&t).unwrap().unwrap().len(), 1 << 16);
        assert_eq!(
            block_on(t.u64s(&f, &t.ifds[0], tag::STRIP_OFFSETS))
                .unwrap()
                .unwrap()
                .len(),
            1 << 14
        );
        assert_eq!(read(&t.clone()).unwrap().unwrap().len(), 1 << 16);
        let e = read(&t).unwrap_err();
        assert!(
            matches!(e, Error::LimitExceeded { limit: Limit::TagBytes, max: m, .. } if m == max),
            "{e:?}"
        );
    }

    /// A tag read again after the open is not counted in the total of the open, passed or not;
    /// the size of one value stays bounded.
    #[test]
    fn a_tag_read_after_the_open_is_not_counted() {
        let (f, mut t) = testutil::open(
            &[vec![(
                tag::IMAGE_DESCRIPTION,
                testutil::V::Raw(2, 1 << 16, vec![b'a'; 1 << 16]),
            )]],
            &[],
        );
        let max = 4 * Limits::DEFAULT.tag_bytes.as_bytes();
        t.charge_tag_bytes(max).unwrap();
        let again =
            |t: &Tiff| block_on(t.string_after_open(&f, &t.ifds[0], tag::IMAGE_DESCRIPTION));
        for _ in 0..2 {
            assert_eq!(again(&t).unwrap().unwrap().len(), 1 << 16);
        }
        assert!(
            block_on(t.string(&f, &t.ifds[0], tag::IMAGE_DESCRIPTION)).is_err(),
            "the total is passed"
        );
        t.limits.tag_bytes = ByteSize::bytes((1 << 16) - 1);
        let e = again(&t).unwrap_err();
        assert!(e.to_string().contains("tag 270: 65536 bytes"), "{e}");
    }

    /// `bytes_at` leaves the checks to the reader: a size past `tag_bytes` or an end past the
    /// file is given as it is, and an end that would wrap stops at `u64::MAX`.
    #[rstest]
    #[case::rationals_of_u32_max(5, u32::MAX.into(), 64, Some(BytesAt::File(64..64 + 8 * u64::from(u32::MAX))))]
    #[case::past_the_tag_limit(2, (64 << 20) + 1, 64, Some(BytesAt::File(64..64 + (64 << 20) + 1)))]
    #[case::end_wraps(16, 4, u64::MAX - 8, Some(BytesAt::File(u64::MAX - 8..u64::MAX)))]
    #[case::size_wraps(16, u64::MAX, 8, Some(BytesAt::File(8..u64::MAX)))]
    #[case::empty(2, 0, 8, Some(BytesAt::File(8..8)))]
    #[case::unknown_type(0, 4, 8, None)]
    fn bytes_at_unchecked(
        #[case] typ: u16,
        #[case] count: u64,
        #[case] at: u64,
        #[case] want: Option<BytesAt>,
        #[values(true, false)] little: bool,
    ) {
        let (_, mut t) = arrays();
        t.endian = Endian { little };
        let ifd = Ifd {
            entries: vec![out_of_line(typ, count, at, little)],
        };
        assert_eq!(t.bytes_at(&ifd, tag::TILE_OFFSETS), want);
    }
}
