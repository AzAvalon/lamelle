//! DICOM Part-10 parsing: data elements (explicit and implicit VR), sequences, the values the
//! reader needs. Large values are skipped, not read.

use std::{collections::BTreeMap, mem, sync::Arc};

use bytes::Bytes;

use crate::{
    core::{
        error::{Limit, Result, bail},
        io::{Access, Blob, read},
    },
    formats::OpenCtx,
};

pub(super) const WSI_SOP_CLASS: &str = "1.2.840.10008.5.1.4.1.1.77.1.6";
pub(super) const UNDEFINED: u32 = 0xffff_ffff;

pub(super) const fn t(g: u16, e: u16) -> u32 {
    (g as u32) << 16 | e as u32
}

pub(super) mod tags {
    use super::t;
    pub const TRANSFER_SYNTAX: u32 = t(0x0002, 0x0010);
    pub const SOP_CLASS_META: u32 = t(0x0002, 0x0002);
    pub const IMAGE_TYPE: u32 = t(0x0008, 0x0008);
    pub const SOP_INSTANCE: u32 = t(0x0008, 0x0018);
    pub const MANUFACTURER: u32 = t(0x0008, 0x0070);
    pub const MODEL: u32 = t(0x0008, 0x1090);
    pub const DEVICE_SERIAL: u32 = t(0x0018, 0x1000);
    pub const SERIES_UID: u32 = t(0x0020, 0x000e);
    pub const CONCAT_UID: u32 = t(0x0020, 0x9161);
    pub const IN_CONCAT_NUMBER: u32 = t(0x0020, 0x9162);
    pub const IN_CONCAT_TOTAL: u32 = t(0x0020, 0x9163);
    pub const CONCAT_FRAME_OFFSET: u32 = t(0x0020, 0x9228);
    pub const DIM_ORG: u32 = t(0x0020, 0x9311);
    pub const SAMPLES: u32 = t(0x0028, 0x0002);
    pub const PHOTOMETRIC: u32 = t(0x0028, 0x0004);
    pub const PLANAR: u32 = t(0x0028, 0x0006);
    pub const FRAMES: u32 = t(0x0028, 0x0008);
    pub const ROWS: u32 = t(0x0028, 0x0010);
    pub const COLUMNS: u32 = t(0x0028, 0x0011);
    pub const PIXEL_SPACING: u32 = t(0x0028, 0x0030);
    pub const BITS_ALLOCATED: u32 = t(0x0028, 0x0100);
    pub const BITS_STORED: u32 = t(0x0028, 0x0101);
    pub const PIXEL_REPRESENTATION: u32 = t(0x0028, 0x0103);
    pub const ICC: u32 = t(0x0028, 0x2000);
    pub const PIXEL_MEASURES: u32 = t(0x0028, 0x9110);
    pub const TOTAL_COLUMNS: u32 = t(0x0048, 0x0006);
    pub const TOTAL_ROWS: u32 = t(0x0048, 0x0007);
    pub const OPTICAL_PATH: u32 = t(0x0048, 0x0105);
    pub const OBJECTIVE_POWER: u32 = t(0x0048, 0x0112);
    pub const PLANE_POSITION: u32 = t(0x0048, 0x021a);
    pub const COLUMN_POSITION: u32 = t(0x0048, 0x021e);
    pub const ROW_POSITION: u32 = t(0x0048, 0x021f);
    pub const FOCAL_PLANES: u32 = t(0x0048, 0x0303);
    pub const BARCODE: u32 = t(0x2200, 0x0005);
    pub const SHARED_GROUPS: u32 = t(0x5200, 0x9229);
    pub const PER_FRAME_GROUPS: u32 = t(0x5200, 0x9230);
    pub const EXTENDED_OFFSETS: u32 = t(0x7fe0, 0x0001);
    pub const EXTENDED_LENGTHS: u32 = t(0x7fe0, 0x0002);
    pub const PIXEL_DATA: u32 = t(0x7fe0, 0x0010);
    pub const ITEM: u32 = t(0xfffe, 0xe000);
    pub const ITEM_END: u32 = t(0xfffe, 0xe00d);
    pub const SEQ_END: u32 = t(0xfffe, 0xe0dd);
}

/// VRs whose explicit header has a 4-byte length.
pub(super) fn long_vr(vr: [u8; 2]) -> bool {
    matches!(
        &vr,
        b"OB"
            | b"OD"
            | b"OF"
            | b"OL"
            | b"OV"
            | b"OW"
            | b"SQ"
            | b"SV"
            | b"UC"
            | b"UN"
            | b"UR"
            | b"UT"
            | b"UV"
    )
}

/// VR of the few tags decoded from implicit-VR files.
pub(super) fn implicit_vr(tag: u32) -> [u8; 2] {
    use tags::*;
    match tag {
        OPTICAL_PATH | PIXEL_MEASURES | PLANE_POSITION | SHARED_GROUPS | PER_FRAME_GROUPS => *b"SQ",
        SAMPLES | ROWS | COLUMNS | BITS_ALLOCATED | BITS_STORED | PIXEL_REPRESENTATION
        | IN_CONCAT_NUMBER | IN_CONCAT_TOTAL => *b"US",
        TOTAL_COLUMNS | TOTAL_ROWS | CONCAT_FRAME_OFFSET | FOCAL_PLANES => *b"UL",
        COLUMN_POSITION | ROW_POSITION => *b"SL",
        FRAMES => *b"IS",
        ICC => *b"OB",
        _ => *b"UN",
    }
}

/// Elements and sequence items one parse keeps. Real files have a few hundred at the top level,
/// 45 000 with a long Referenced Image Navigation Sequence; each costs a map entry, an item a
/// map of its own (~0.5 KB): unbounded, 8-byte empty items made a file hold ~27 times its size.
pub(super) const MAX_ELEMS: u64 = 1 << 20;

/// Elements and items the skip of the per-frame sequences of one dataset walks, over all their
/// frames: each has 8 bytes at least, so that the default [`Limits::open_requests`] windows of
/// 64 KiB hold no more.
///
/// [`Limits::open_requests`]: crate::Limits::open_requests
const MAX_SKIPPED: u64 = 1 << 25;

/// Where a parse reads from.
pub(super) enum Src<'a> {
    /// A file during the open (`blob`, as the open reads it): each window an awaited read.
    Open {
        cx: &'a OpenCtx<'a>,
        blob: Arc<dyn Blob>,
        len: u64,
    },
    /// Bytes of a file already in memory, from offset `at` of the file: a sequence a read
    /// loaded through its tables. Reads past them find the file truncated there.
    Mem { bytes: Bytes, at: u64 },
}

/// Read window over the file: metadata parsing does many small reads.
pub(super) struct Rd<'a> {
    pub(super) src: Src<'a>,
    pub(super) base: u64,
    pub(super) buf: Bytes,
    pub(super) window: usize,
    /// Elements and items the parse may still keep ([`MAX_ELEMS`] unless set).
    pub(super) left: u64,
    /// Elements and items [`skip_seq`] may still walk.
    skip_left: u64,
}

impl<'a> Rd<'a> {
    /// Over `blob`, a file of the open of `len` bytes.
    pub(super) fn new(cx: &'a OpenCtx<'a>, blob: Arc<dyn Blob>, len: u64) -> Rd<'a> {
        Rd::of(Src::Open { cx, blob, len })
    }

    /// Over `bytes`, the bytes of the file from offset `at`.
    pub(super) fn mem(bytes: Bytes, at: u64) -> Rd<'a> {
        Rd::of(Src::Mem { bytes, at })
    }

    fn of(src: Src<'a>) -> Rd<'a> {
        Rd {
            src,
            base: 0,
            buf: Bytes::new(),
            window: 64 << 10,
            left: MAX_ELEMS,
            skip_left: MAX_SKIPPED,
        }
    }

    /// Counts one element or item kept, an error past the budget.
    pub(super) fn take(&mut self) -> Result<()> {
        match self.left.checked_sub(1) {
            Some(l) => self.left = l,
            None => bail!(OutOfRange, "DICOM: too many elements"),
        }
        Ok(())
    }

    /// Up to `n` bytes at `pos`, fewer at the end of the file (or of the bytes in memory).
    async fn read_upto(&self, pos: u64, n: usize) -> Result<Bytes> {
        match &self.src {
            Src::Open { cx, blob, len } => {
                let end = pos.saturating_add(n as u64).min(*len);
                let start = pos.min(end);
                // one read of the file, checked against `read_bytes`
                cx.limits().within(Limit::ReadBytes, end - start)?;
                read(blob.as_ref(), start..end, Access::Metadata).await
            }
            Src::Mem { bytes, at } => {
                let held = |p: u64| usize::try_from(p.saturating_sub(*at)).unwrap_or(usize::MAX);
                if pos < *at {
                    return Ok(Bytes::new());
                }
                let start = held(pos).min(bytes.len());
                let end = held(pos.saturating_add(n as u64)).min(bytes.len());
                Ok(bytes.slice(start..end))
            }
        }
    }

    pub(super) async fn get(&mut self, pos: u64, n: usize) -> Result<&[u8]> {
        // saturating: a position near `u64::MAX` from the file reads nothing, then is truncated
        if pos < self.base || pos.saturating_add(n as u64) > self.base + self.buf.len() as u64 {
            self.buf = self.read_upto(pos, n.max(self.window)).await?;
            self.base = pos;
            if (self.buf.len() as u64) < n as u64 {
                bail!(Truncated, "DICOM: truncated at {pos}");
            }
        }
        // within the buffer, which starts at `base`: it fits usize
        let i = usize::try_from(pos - self.base).unwrap_or(usize::MAX);
        Ok(&self.buf[i..i + n])
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Hdr {
    pub(super) tag: u32,
    pub(super) vr: [u8; 2],
    pub(super) len: u32,
    /// Offset of the value.
    pub(super) value: u64,
}

pub(super) async fn read_hdr(rd: &mut Rd<'_>, pos: u64, implicit: bool) -> Result<Hdr> {
    let b = rd.get(pos, 8).await?;
    let tag = u32::from(u16::from_le_bytes([b[0], b[1]])) << 16
        | u32::from(u16::from_le_bytes([b[2], b[3]]));
    if implicit || tag >> 16 == 0xfffe {
        let len = u32::from_le_bytes([b[4], b[5], b[6], b[7]]);
        let vr = if tag >> 16 == 0xfffe {
            *b"  "
        } else {
            implicit_vr(tag)
        };
        return Ok(Hdr {
            tag,
            vr,
            len,
            value: pos + 8,
        });
    }
    let vr = [b[4], b[5]];
    if long_vr(vr) || !vr.iter().all(|c| c.is_ascii_uppercase()) {
        let b = rd.get(pos, 12).await?;
        Ok(Hdr {
            tag,
            vr,
            len: u32::from_le_bytes([b[8], b[9], b[10], b[11]]),
            value: pos + 12,
        })
    } else {
        Ok(Hdr {
            tag,
            vr,
            len: u32::from(u16::from_le_bytes([b[6], b[7]])),
            value: pos + 8,
        })
    }
}

#[derive(Debug, Clone)]
pub(super) enum Val {
    Bytes([u8; 2], Vec<u8>),
    Seq(Vec<Elems>),
    /// Value left on disk: offset and length.
    Far(u64, u64),
    /// The per-frame sequence left on disk: where its value is, and whether its items are in
    /// implicit VR.
    FarSeq {
        at: u64,
        len: u64,
        implicit: bool,
    },
}

pub(super) type Elems = BTreeMap<u32, Val>;

pub(super) fn get_str(e: &Elems, tag: u32) -> Option<String> {
    match e.get(&tag)? {
        Val::Bytes(_, b) => Some(
            String::from_utf8_lossy(b)
                .trim_matches(|c: char| c == '\0' || c.is_whitespace())
                .to_string(),
        ),
        _ => None,
    }
}

pub(super) fn get_uint(e: &Elems, tag: u32) -> Option<u64> {
    match e.get(&tag)? {
        Val::Bytes(vr, b) => match vr {
            b"US" if b.len() >= 2 => Some(u64::from(u16::from_le_bytes([b[0], b[1]]))),
            b"UL" if b.len() >= 4 => Some(u64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))),
            b"SL" if b.len() >= 4 => {
                Some(i64::from(i32::from_le_bytes([b[0], b[1], b[2], b[3]])) as u64)
            }
            b"IS" | b"DS" => get_str(e, tag)?.split('\\').next()?.trim().parse().ok(),
            // implicit VR: guess from the length
            _ if b.len() == 2 => Some(u64::from(u16::from_le_bytes([b[0], b[1]]))),
            _ if b.len() == 4 => Some(u64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))),
            _ => None,
        },
        _ => None,
    }
}

pub(super) fn get_seq(e: &Elems, tag: u32) -> Option<&[Elems]> {
    match e.get(&tag)? {
        Val::Seq(items) => Some(items),
        _ => None,
    }
}

/// Values above this size stay on disk.
pub(super) const MAX_INLINE: u32 = 64 << 10;

/// Fails when what `tag` starts ends at `end`, past `within`, the end of what holds it: the
/// parse goes on at the end of the holder, and would read the bytes between again.
pub(super) fn check_end(tag: u32, end: u64, within: u64) -> Result<()> {
    if end > within {
        bail!(
            OutOfRange,
            "DICOM: tag {tag:08x} ends at {end}, past the {within} of what holds it"
        );
    }
    Ok(())
}

/// Parses elements from `pos` until `end` (defined length), an item delimiter (undefined), or a
/// top-level stop tag. Returns the elements and the position after them. `within` is the end of
/// what holds them (`u64::MAX` at the top): neither `end` nor any element is past it.
pub(super) async fn parse_elems(
    rd: &mut Rd<'_>,
    mut pos: u64,
    end: Option<u64>,
    within: u64,
    implicit: bool,
    depth: u32,
    top: bool,
) -> Result<(Elems, u64)> {
    if depth > 16 {
        bail!(OutOfRange, "DICOM: sequences nested too deep");
    }
    let within = end.unwrap_or(within);
    let mut out = Elems::new();
    loop {
        if end.is_some_and(|e| pos >= e) {
            break;
        }
        let h = read_hdr(rd, pos, implicit).await?;
        check_end(h.tag, h.value, within)?;
        if h.tag == tags::ITEM_END {
            pos = h.value;
            break;
        }
        if top && h.tag >= tags::EXTENDED_OFFSETS {
            break;
        }
        rd.take()?;
        // a sequence written as UN (by a writer that does not know its tag) is in implicit VR,
        // whatever its length: of undefined length, any tag; else the tags known as sequences
        let is_seq = &h.vr == b"SQ"
            || (h.len == UNDEFINED && (&h.vr == b"UN" || implicit))
            || (&h.vr == b"UN" && implicit_vr(h.tag) == *b"SQ");
        if is_seq {
            let sq_implicit = implicit || &h.vr == b"UN";
            if h.tag == tags::PER_FRAME_GROUPS && depth == 0 {
                // one item per frame: skip now, parsed on demand for sparse levels
                let after = skip_seq(rd, h, sq_implicit).await?;
                check_end(h.tag, after, within)?;
                out.insert(
                    h.tag,
                    Val::FarSeq {
                        at: h.value,
                        len: after - h.value,
                        implicit: sq_implicit,
                    },
                );
                pos = after;
                continue;
            }
            let (items, after) = parse_seq(rd, h, within, sq_implicit, depth).await?;
            out.insert(h.tag, Val::Seq(items));
            pos = after;
            continue;
        }
        if h.len == UNDEFINED {
            bail!(Unrecognised, "DICOM: undefined length on tag {:08x}", h.tag);
        }
        let after = h.value.saturating_add(u64::from(h.len));
        check_end(h.tag, after, within)?;
        if h.len <= MAX_INLINE {
            let v = rd.get(h.value, h.len as usize).await?.to_vec();
            out.insert(h.tag, Val::Bytes(h.vr, v));
        } else {
            out.insert(h.tag, Val::Far(h.value, u64::from(h.len)));
        }
        pos = after;
    }
    Ok((out, pos))
}

/// The items of the sequence of header `h`, and the position after it; `within` is the end of
/// what holds the sequence, as for [`parse_elems`].
async fn parse_seq(
    rd: &mut Rd<'_>,
    h: Hdr,
    within: u64,
    implicit: bool,
    depth: u32,
) -> Result<(Vec<Elems>, u64)> {
    let mut items = Vec::new();
    let end = (h.len != UNDEFINED).then(|| h.value.saturating_add(u64::from(h.len)));
    let within = match end {
        Some(end) => {
            check_end(h.tag, end, within)?;
            end
        }
        None => within,
    };
    let mut pos = h.value;
    loop {
        if end.is_some_and(|e| pos >= e) {
            break;
        }
        let ih = read_hdr(rd, pos, true).await?;
        check_end(ih.tag, ih.value, within)?;
        match ih.tag {
            tags::SEQ_END => {
                pos = ih.value;
                break;
            }
            tags::ITEM => {
                rd.take()?;
                let iend =
                    (ih.len != UNDEFINED).then(|| ih.value.saturating_add(u64::from(ih.len)));
                check_end(ih.tag, iend.unwrap_or(ih.value), within)?;
                // recursion through a box: a future cannot hold itself
                let (e, after) = Box::pin(parse_elems(
                    rd,
                    ih.value,
                    iend,
                    within,
                    implicit,
                    depth + 1,
                    false,
                ))
                .await?;
                items.push(e);
                pos = iend.unwrap_or(after);
            }
            t => bail!(Unrecognised, "DICOM: tag {t:08x} in a sequence"),
        }
    }
    Ok((items, end.unwrap_or(pos)))
}

/// Skips a sequence of the top level, returning the position after it.
async fn skip_seq(rd: &mut Rd<'_>, h: Hdr, implicit: bool) -> Result<u64> {
    if h.len != UNDEFINED {
        return Ok(h.value.saturating_add(u64::from(h.len)));
    }
    let mut pos = h.value;
    loop {
        let ih = read_hdr(rd, pos, true).await?;
        match ih.tag {
            tags::SEQ_END => return Ok(ih.value),
            tags::ITEM if ih.len != UNDEFINED => {
                pos = ih.value.saturating_add(u64::from(ih.len));
            }
            tags::ITEM => {
                // parsed to find its end, then dropped: not on the dataset's budget (one item a
                // frame, hundreds of thousands in a sparse file) but on the skips' own, no item
                // holding more than a dataset may
                let budget = rd.skip_left.min(MAX_ELEMS);
                let left = mem::replace(&mut rd.left, budget);
                let r = Box::pin(parse_elems(
                    rd,
                    ih.value,
                    None,
                    u64::MAX,
                    implicit,
                    1,
                    false,
                ))
                .await;
                let walked = budget - mem::replace(&mut rd.left, left);
                rd.skip_left -= walked;
                pos = r?.1;
            }
            t => bail!(Unrecognised, "DICOM: tag {t:08x} in a sequence"),
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::core::task::block_on;

    /// A file in memory.
    struct F(Bytes);

    impl F {
        fn len(&self) -> u64 {
            self.0.len() as u64
        }
    }

    mod mem {
        pub(super) fn file(b: Vec<u8>) -> super::F {
            super::F(b.into())
        }
    }

    /// A reader over the whole file.
    fn reader(f: &F) -> Rd<'static> {
        Rd::mem(f.0.clone(), 0)
    }

    /// An undefined-length sequence (explicit VR) of `items` empty items.
    fn sequence(items: usize) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&[0x08, 0x00, 0x15, 0x11]);
        b.extend_from_slice(b"SQ\0\0");
        b.extend_from_slice(&UNDEFINED.to_le_bytes());
        for _ in 0..items {
            b.extend_from_slice(&[0xfe, 0xff, 0x00, 0xe0, 0, 0, 0, 0]);
        }
        b.extend_from_slice(&[0xfe, 0xff, 0xdd, 0xe0, 0, 0, 0, 0]);
        b
    }

    /// 1000 items and the sequence element itself: 1001 kept, a budget of 1000 is one short.
    #[rstest]
    #[case::exact_budget(1001, Ok(1000))]
    #[case::one_short(1000, Err("DICOM: too many elements"))]
    #[case::default_budget(MAX_ELEMS, Ok(1000))]
    #[case::none_left(0, Err("DICOM: too many elements"))]
    fn a_sequence_of_empty_items_is_refused_past_the_budget(
        #[case] left: u64,
        #[case] want: std::result::Result<usize, &str>,
    ) {
        let f = mem::file(sequence(1000));
        let mut rd = reader(&f);
        rd.left = left;
        let r = block_on(parse_elems(
            &mut rd,
            0,
            Some(f.len()),
            f.len(),
            false,
            0,
            false,
        ));
        match want {
            Ok(n) => {
                let (e, end) = r.unwrap();
                assert_eq!(get_seq(&e, t(0x0008, 0x1115)).map(<[_]>::len), Some(n));
                assert_eq!(end, f.len());
                assert_eq!(rd.left, left - 1001);
            }
            Err(m) => assert_eq!(r.unwrap_err().to_string(), format!("corrupt file: {m}")),
        }
    }

    /// An explicit VR little endian element: a 2-byte length for short VRs, 4 for long ones.
    fn elem(tag: u32, vr: &[u8; 2], val: &[u8]) -> Vec<u8> {
        let mut e = Vec::new();
        e.extend_from_slice(&((tag >> 16) as u16).to_le_bytes());
        e.extend_from_slice(&(tag as u16).to_le_bytes());
        e.extend_from_slice(vr);
        if long_vr(*vr) {
            e.extend_from_slice(&[0, 0]);
            e.extend_from_slice(&(val.len() as u32).to_le_bytes());
        } else {
            e.extend_from_slice(&(val.len() as u16).to_le_bytes());
        }
        e.extend_from_slice(val);
        e
    }

    /// An element header with any 4-byte length (implicit VR, items, delimiters).
    fn raw(tag: u32, len: u32) -> Vec<u8> {
        let mut e = Vec::new();
        e.extend_from_slice(&((tag >> 16) as u16).to_le_bytes());
        e.extend_from_slice(&(tag as u16).to_le_bytes());
        e.extend_from_slice(&len.to_le_bytes());
        e
    }

    /// An explicit long-VR header with any length (undefined included).
    fn long(tag: u32, vr: &[u8; 2], len: u32) -> Vec<u8> {
        let mut e = Vec::new();
        e.extend_from_slice(&((tag >> 16) as u16).to_le_bytes());
        e.extend_from_slice(&(tag as u16).to_le_bytes());
        e.extend_from_slice(vr);
        e.extend_from_slice(&[0, 0]);
        e.extend_from_slice(&len.to_le_bytes());
        e
    }

    fn hdr_of(bytes: Vec<u8>, pos: u64, implicit: bool) -> Result<Hdr> {
        let f = mem::file(bytes);
        let mut rd = reader(&f);
        block_on(read_hdr(&mut rd, pos, implicit))
    }

    #[rstest]
    #[case::short_vr(elem(tags::ROWS, b"US", &[0x34, 0x12]), false, (tags::ROWS, *b"US", 2, 8))]
    #[case::long_vr(elem(tags::ICC, b"OB", &[1, 2, 3, 4]), false, (tags::ICC, *b"OB", 4, 12))]
    #[case::sq_undefined(long(tags::OPTICAL_PATH, b"SQ", UNDEFINED), false, (tags::OPTICAL_PATH, *b"SQ", UNDEFINED, 12))]
    #[case::short_vr_max_len([&elem(tags::BARCODE, b"LO", &[])[..6], &[0xff, 0xff]].concat(), false, (tags::BARCODE, *b"LO", 0xffff, 8))]
    // a VR that is not two capitals: read as a long one
    #[case::lowercase_vr([&elem(tags::BARCODE, b"lo", &[])[..6], &[0, 0, 9, 0, 0, 0]].concat(), false, (tags::BARCODE, *b"lo", 9, 12))]
    #[case::binary_vr([&elem(tags::BARCODE, b"\x01\x02", &[])[..6], &[0, 0, 0, 1, 0, 0]].concat(), false, (tags::BARCODE, [1, 2], 0x100, 12))]
    #[case::implicit_us(raw(tags::COLUMNS, 2), true, (tags::COLUMNS, *b"US", 2, 8))]
    #[case::implicit_sl(raw(tags::ROW_POSITION, 4), true, (tags::ROW_POSITION, *b"SL", 4, 8))]
    #[case::implicit_unknown(raw(tags::MANUFACTURER, 6), true, (tags::MANUFACTURER, *b"UN", 6, 8))]
    #[case::implicit_sq(raw(tags::PER_FRAME_GROUPS, UNDEFINED), true, (tags::PER_FRAME_GROUPS, *b"SQ", UNDEFINED, 8))]
    // items and delimiters have no VR, even in explicit VR data
    #[case::item_explicit(raw(tags::ITEM, 16), false, (tags::ITEM, *b"  ", 16, 8))]
    #[case::seq_end_explicit(raw(tags::SEQ_END, 0), false, (tags::SEQ_END, *b"  ", 0, 8))]
    fn element_headers(
        #[case] bytes: Vec<u8>,
        #[case] implicit: bool,
        #[case] want: (u32, [u8; 2], u32, u64),
    ) {
        let mut b = vec![0xaa; 10];
        b.extend_from_slice(&bytes);
        b.extend_from_slice(&[0; 4]);
        let h = hdr_of(b, 10, implicit).unwrap();
        assert_eq!(
            (h.tag, h.vr, h.len, h.value),
            (want.0, want.1, want.2, want.3 + 10)
        );
    }

    /// Headers cut short: 7 bytes, a long VR without its length, nothing at all.
    #[rstest]
    #[case::seven_bytes(elem(tags::ROWS, b"US", &[])[..7].to_vec(), 0, "DICOM: truncated at 0")]
    #[case::long_vr_cut(long(tags::ICC, b"OB", 4)[..11].to_vec(), 0, "DICOM: truncated at 0")]
    #[case::at_the_end(elem(tags::ROWS, b"US", &[1, 0]), 10, "DICOM: truncated at 10")]
    #[case::past_the_end(elem(tags::ROWS, b"US", &[1, 0]), 1 << 40, "DICOM: truncated at 1099511627776")]
    #[case::empty(Vec::new(), 0, "DICOM: truncated at 0")]
    fn truncated_headers(#[case] bytes: Vec<u8>, #[case] pos: u64, #[case] want: &str) {
        let e = hdr_of(bytes, pos, false).unwrap_err();
        assert_eq!(e.to_string(), format!("corrupt file: {want}"));
    }

    /// Small windows: a read across a window edge refetches from its position.
    #[test]
    fn reads_across_windows() {
        let f = mem::file((0..=255u8).collect());
        let mut rd = reader(&f);
        rd.window = 16;
        assert_eq!(block_on(rd.get(10, 4)).unwrap(), &[10, 11, 12, 13]);
        assert_eq!((rd.base, rd.buf.len()), (10, 16));
        // inside the window: no refetch
        assert_eq!(block_on(rd.get(25, 1)).unwrap(), &[25]);
        assert_eq!(rd.base, 10);
        // across its end, and before its start
        assert_eq!(block_on(rd.get(24, 4)).unwrap(), &[24, 25, 26, 27]);
        assert_eq!(rd.base, 24);
        assert_eq!(block_on(rd.get(3, 2)).unwrap(), &[3, 4]);
        // larger than the window: read whole
        assert_eq!(block_on(rd.get(100, 40)).unwrap().len(), 40);
        // up to the last byte, then one past it
        assert_eq!(
            block_on(rd.get(250, 6)).unwrap(),
            &[250, 251, 252, 253, 254, 255]
        );
        let e = block_on(rd.get(250, 7)).unwrap_err().to_string();
        assert_eq!(e, "corrupt file: DICOM: truncated at 250");
        // nothing, at the end of the file
        assert_eq!(block_on(rd.get(256, 0)).unwrap(), &[] as &[u8]);
        // a position near `u64::MAX` (a crafted length) is an error, not an overflow
        assert!(block_on(rd.get(u64::MAX - 1, 4)).is_err());
    }

    fn bytes_of(vr: &[u8; 2], b: &[u8]) -> Elems {
        Elems::from([(tags::ROWS, Val::Bytes(*vr, b.to_vec()))])
    }

    #[rstest]
    #[case::us(b"US", &[0x34, 0x12], Some(0x1234))]
    #[case::us_extra_bytes(b"US", &[1, 0, 9, 9], Some(1))]
    #[case::us_one_byte(b"US", &[1], None)]
    #[case::us_empty(b"US", &[], None)]
    #[case::ul(b"UL", &[1, 0, 0, 0], Some(1))]
    #[case::ul_max(b"UL", &[0xff; 4], Some(u64::from(u32::MAX)))]
    #[case::sl_positive(b"SL", &7i32.to_le_bytes(), Some(7))]
    // negative positions keep their sign through `as i64`
    #[case::sl_minus_one(b"SL", &(-1i32).to_le_bytes(), Some(u64::MAX))]
    #[case::sl_min(b"SL", &i32::MIN.to_le_bytes(), Some(i64::from(i32::MIN) as u64))]
    #[case::is(b"IS", b"4 ", Some(4))]
    #[case::is_padded(b"IS", b" 12\0", Some(12))]
    #[case::is_multi_valued(b"IS", b"3\\9", Some(3))]
    #[case::is_plus(b"IS", b"+7", Some(7))]
    #[case::is_negative(b"IS", b"-1", None)]
    #[case::is_empty(b"IS", b"", None)]
    #[case::is_blank(b"IS", b"  ", None)]
    #[case::is_exponent(b"IS", b"1e3", None)]
    #[case::is_past_u64(b"IS", b"18446744073709551616", None)]
    #[case::is_u64_max(b"IS", b"18446744073709551615", Some(u64::MAX))]
    #[case::is_fullwidth_digit(b"IS", "\u{ff14}".as_bytes(), None)]
    #[case::ds_integer(b"DS", b"16", Some(16))]
    #[case::ds_fraction(b"DS", b"2.5", None)]
    #[case::ds_nan(b"DS", b"NaN", None)]
    // a VR the reader does not know: guessed from the length
    #[case::un_two(b"UN", &[2, 1], Some(0x102))]
    #[case::un_four(b"UN", &[0, 0, 1, 0], Some(0x10000))]
    #[case::un_three(b"UN", &[1, 2, 3], None)]
    #[case::un_eight(b"UN", &[1; 8], None)]
    fn unsigned_values(#[case] vr: &[u8; 2], #[case] b: &[u8], #[case] want: Option<u64>) {
        assert_eq!(get_uint(&bytes_of(vr, b), tags::ROWS), want);
    }

    #[test]
    fn values_of_other_kinds_and_absent_tags() {
        let e = Elems::from([
            (tags::ROWS, Val::Far(100, 4)),
            (tags::COLUMNS, Val::Seq(vec![Elems::new()])),
        ]);
        assert_eq!(get_uint(&e, tags::ROWS), None);
        assert_eq!(get_uint(&e, tags::COLUMNS), None);
        assert_eq!(get_uint(&e, tags::SAMPLES), None);
        assert_eq!(get_str(&e, tags::ROWS), None);
        assert_eq!(get_str(&e, tags::COLUMNS), None);
        assert!(get_seq(&e, tags::ROWS).is_none());
        assert_eq!(get_seq(&e, tags::COLUMNS).map(<[_]>::len), Some(1));
        assert!(get_seq(&e, tags::SAMPLES).is_none());
    }

    #[rstest]
    #[case::nul_padded(b"1.2.3\0", "1.2.3")]
    #[case::space_padded(b" VS 1  ", "VS 1")]
    #[case::multi_valued(b"A\\B ", "A\\B")]
    #[case::only_padding(b"\0 \0", "")]
    #[case::inner_nul(b"a\0b", "a\0b")]
    #[case::not_utf8(b"\xffa", "\u{fffd}a")]
    #[case::empty(b"", "")]
    fn string_values(#[case] b: &[u8], #[case] want: &str) {
        assert_eq!(
            get_str(&bytes_of(b"LO", b), tags::ROWS).as_deref(),
            Some(want)
        );
    }

    #[rstest]
    #[case(tags::OPTICAL_PATH, *b"SQ")]
    #[case(tags::SHARED_GROUPS, *b"SQ")]
    #[case(tags::IN_CONCAT_NUMBER, *b"US")]
    #[case(tags::BITS_STORED, *b"US")]
    #[case(tags::FOCAL_PLANES, *b"UL")]
    #[case(tags::CONCAT_FRAME_OFFSET, *b"UL")]
    #[case(tags::COLUMN_POSITION, *b"SL")]
    #[case(tags::ICC, *b"OB")]
    #[case(tags::PIXEL_DATA, *b"UN")]
    #[case(tags::SOP_INSTANCE, *b"UN")]
    #[case(0, *b"UN")]
    #[case(u32::MAX, *b"UN")]
    fn implicit_vrs(#[case] tag: u32, #[case] vr: [u8; 2]) {
        assert_eq!(implicit_vr(tag), vr);
    }

    #[rstest]
    #[case(*b"OB", true)]
    #[case(*b"SQ", true)]
    #[case(*b"UT", true)]
    #[case(*b"UV", true)]
    #[case(*b"US", false)]
    #[case(*b"LO", false)]
    #[case(*b"ob", false)]
    #[case(*b"  ", false)]
    fn long_vrs(#[case] vr: [u8; 2], #[case] want: bool) {
        assert_eq!(long_vr(vr), want);
    }

    fn parse(b: Vec<u8>, implicit: bool, top: bool) -> Result<(Elems, u64)> {
        let f = mem::file(b);
        let mut rd = reader(&f);
        let end = if top { None } else { Some(f.len()) };
        block_on(parse_elems(&mut rd, 0, end, u64::MAX, implicit, 0, top))
    }

    /// The nesting limit, checked on entry: 16 levels deep parse, 17 do not.
    #[rstest]
    #[case(0, true)]
    #[case(16, true)]
    #[case(17, false)]
    #[case(u32::MAX, false)]
    fn nesting_depth_limit(#[case] depth: u32, #[case] ok: bool) {
        let f = mem::file(elem(tags::ROWS, b"US", &[1, 0]));
        let mut rd = reader(&f);
        let r = block_on(parse_elems(
            &mut rd,
            0,
            Some(f.len()),
            f.len(),
            false,
            depth,
            false,
        ));
        match ok {
            true => assert_eq!(get_uint(&r.unwrap().0, tags::ROWS), Some(1)),
            false => assert_eq!(
                r.unwrap_err().to_string(),
                "corrupt file: DICOM: sequences nested too deep"
            ),
        }
    }

    #[test]
    fn top_level_stops_at_the_extended_offset_table() {
        let mut b = elem(tags::ROWS, b"US", &[4, 0]);
        let stop = b.len() as u64;
        b.extend_from_slice(&elem(tags::EXTENDED_OFFSETS, b"OV", &[0; 8]));
        b.extend_from_slice(&elem(tags::PIXEL_DATA, b"OB", &[1, 2]));
        let (e, end) = parse(b.clone(), false, true).unwrap();
        assert_eq!((e.len(), end), (1, stop));
        // not at the top: read on, values kept
        let (e, end) = parse(b.clone(), false, false).unwrap();
        assert_eq!((e.len(), end), (3, b.len() as u64));
        assert!(
            matches!(e.get(&tags::PIXEL_DATA), Some(Val::Bytes(vr, v)) if vr == b"OB" && v == &[1, 2])
        );
    }

    /// Values up to 64 KiB are read, larger ones left on disk.
    #[rstest]
    #[case::inline(MAX_INLINE, false)]
    #[case::far(MAX_INLINE + 1, true)]
    fn large_values_stay_on_disk(#[case] n: u32, #[case] far: bool) {
        let mut b = elem(tags::ICC, b"OB", &vec![7; n as usize]);
        b.extend_from_slice(&elem(tags::ROWS, b"US", &[2, 0]));
        let (e, end) = parse(b.clone(), false, false).unwrap();
        assert_eq!(end, b.len() as u64);
        match e.get(&tags::ICC).unwrap() {
            Val::Far(at, len) => assert_eq!((far, *at, *len), (true, 12, u64::from(n))),
            Val::Bytes(_, v) => assert_eq!((far, v.len()), (false, n as usize)),
            Val::Seq(_) | Val::FarSeq { .. } => panic!("a sequence"),
        }
        assert_eq!(get_uint(&e, tags::ROWS), Some(2));
    }

    #[rstest]
    #[case::value_past_the_end(elem(tags::BARCODE, b"LO", b"abcd")[..10].to_vec(), "DICOM: truncated at 8")]
    #[case::undefined_non_sequence(
        long(tags::ICC, b"OB", UNDEFINED),
        "DICOM: undefined length on tag 00282000"
    )]
    #[case::not_an_item_in_a_sequence([long(tags::OPTICAL_PATH, b"SQ", UNDEFINED), raw(tags::ROWS, 0)].concat(), "DICOM: tag 00280010 in a sequence")]
    #[case::sequence_without_end(
        long(tags::OPTICAL_PATH, b"SQ", UNDEFINED),
        "DICOM: truncated at 12"
    )]
    #[case::item_without_end([long(tags::OPTICAL_PATH, b"SQ", UNDEFINED), raw(tags::ITEM, UNDEFINED)].concat(), "DICOM: truncated at 20")]
    fn refused_elements(#[case] b: Vec<u8>, #[case] want: &str) {
        let f = mem::file(b);
        let mut rd = reader(&f);
        let e = block_on(parse_elems(&mut rd, 0, None, u64::MAX, false, 0, false)).unwrap_err();
        assert_eq!(e.to_string(), format!("corrupt file: {want}"));
    }

    /// Sequences: defined and undefined lengths, items of both, an item delimiter, an UN value
    /// of undefined length (an implicit VR sequence).
    #[test]
    fn sequences_of_every_length_kind() {
        let item = elem(tags::ROWS, b"US", &[5, 0]);
        let mut b = long(
            tags::OPTICAL_PATH,
            b"SQ",
            (8 + item.len() + 8 + item.len() + 8) as u32,
        );
        // a defined item, then an undefined one ended by its delimiter
        b.extend_from_slice(&raw(tags::ITEM, item.len() as u32));
        b.extend_from_slice(&item);
        b.extend_from_slice(&raw(tags::ITEM, UNDEFINED));
        b.extend_from_slice(&item);
        b.extend_from_slice(&raw(tags::ITEM_END, 0));
        // UN of undefined length: its items are implicit VR
        b.extend_from_slice(&long(tags::PIXEL_MEASURES, b"UN", UNDEFINED));
        b.extend_from_slice(&raw(tags::ITEM, 12));
        b.extend_from_slice(&raw(tags::COLUMNS, 4));
        b.extend_from_slice(&9u32.to_le_bytes());
        b.extend_from_slice(&raw(tags::SEQ_END, 0));
        b.extend_from_slice(&elem(tags::SAMPLES, b"US", &[3, 0]));
        let (e, end) = parse(b.clone(), false, false).unwrap();
        assert_eq!(end, b.len() as u64);
        let op = get_seq(&e, tags::OPTICAL_PATH).unwrap();
        assert_eq!(op.len(), 2);
        assert!(op.iter().all(|i| get_uint(i, tags::ROWS) == Some(5)));
        let pm = get_seq(&e, tags::PIXEL_MEASURES).unwrap();
        // implicit VR: COLUMNS is US, its 4 bytes read as a u16
        assert_eq!(pm.len(), 1);
        assert_eq!(get_uint(&pm[0], tags::COLUMNS), Some(9));
        assert_eq!(get_uint(&e, tags::SAMPLES), Some(3));
    }

    /// The per-frame sequence is skipped and left on disk; its items get a budget of their own,
    /// the dataset's is restored after.
    #[rstest]
    #[case::defined(false)]
    #[case::undefined(true)]
    fn per_frame_groups_are_skipped(#[case] undefined: bool) {
        let item = elem(tags::ROWS, b"US", &[5, 0]);
        let body = [
            raw(tags::ITEM, item.len() as u32),
            item.clone(),
            raw(tags::ITEM, UNDEFINED),
            item.clone(),
            item.clone(),
            raw(tags::ITEM_END, 0),
        ]
        .concat();
        let mut b = if undefined {
            long(tags::PER_FRAME_GROUPS, b"SQ", UNDEFINED)
        } else {
            long(tags::PER_FRAME_GROUPS, b"SQ", body.len() as u32)
        };
        b.extend_from_slice(&body);
        if undefined {
            b.extend_from_slice(&raw(tags::SEQ_END, 0));
        }
        b.extend_from_slice(&elem(tags::SAMPLES, b"US", &[3, 0]));
        let f = mem::file(b.clone());
        let mut rd = reader(&f);
        rd.left = 2;
        let (e, end) = block_on(parse_elems(
            &mut rd,
            0,
            Some(f.len()),
            f.len(),
            false,
            0,
            false,
        ))
        .unwrap();
        assert_eq!((end, rd.left), (b.len() as u64, 0));
        // the two elements of the item without a length, walked to find its end
        let walked = if undefined { 2 } else { 0 };
        assert_eq!(rd.skip_left, MAX_SKIPPED - walked);
        let seq_len = (b.len() - 12 - 10) as u64;
        assert!(
            matches!(
                e.get(&tags::PER_FRAME_GROUPS),
                Some(&Val::FarSeq { at: 12, len, implicit: false }) if len == seq_len
            ),
            "{:?}",
            e.get(&tags::PER_FRAME_GROUPS)
        );
        assert_eq!(get_uint(&e, tags::SAMPLES), Some(3));
    }

    /// One budget for the skip of every frame, not one each.
    #[test]
    fn the_frames_of_a_skip_share_a_budget() {
        let mut b = long(tags::PER_FRAME_GROUPS, b"SQ", UNDEFINED);
        for _ in 0..10 {
            b.extend_from_slice(&raw(tags::ITEM, UNDEFINED));
            b.extend_from_slice(&elem(tags::ROWS, b"US", &[5, 0]));
            b.extend_from_slice(&raw(tags::ITEM_END, 0));
        }
        b.extend_from_slice(&raw(tags::SEQ_END, 0));
        let f = mem::file(b);
        let walk = |skip_left| {
            let mut rd = reader(&f);
            rd.skip_left = skip_left;
            block_on(parse_elems(
                &mut rd,
                0,
                Some(f.len()),
                f.len(),
                false,
                0,
                false,
            ))
            .map(|_| rd.skip_left)
        };
        assert_eq!(walk(10).unwrap(), 0);
        let e = walk(9).unwrap_err();
        assert_eq!(e.to_string(), "corrupt file: DICOM: too many elements");
    }

    /// Whatever ends past what holds it is refused: an element past its item, an item past its
    /// sequence, a sequence past the item around it, and what has no length and no end before
    /// that of its holder.
    #[rstest]
    #[case::element([
        long(tags::OPTICAL_PATH, b"SQ", 18),
        raw(tags::ITEM, 10),
        elem(tags::BARCODE, b"LO", &[b'a'; 4]),
    ].concat(), "22000005 ends at 32, past the 30")]
    #[case::item([long(tags::OPTICAL_PATH, b"SQ", 18), raw(tags::ITEM, 11)].concat(), "fffee000 ends at 31, past the 30")]
    #[case::sequence([
        long(tags::OPTICAL_PATH, b"SQ", 20),
        raw(tags::ITEM, 12),
        long(tags::PIXEL_MEASURES, b"SQ", 8),
    ].concat(), "00289110 ends at 40, past the 32")]
    #[case::per_frame_groups([
        long(tags::OPTICAL_PATH, b"SQ", 20),
        raw(tags::ITEM, 12),
        long(tags::PER_FRAME_GROUPS, b"SQ", 8),
    ].concat(), "52009230 ends at 40, past the 32")]
    #[case::header([long(tags::OPTICAL_PATH, b"SQ", 12), raw(tags::ITEM, 4)].concat(), "00280010 ends at 28, past the 24")]
    #[case::item_without_length([
        long(tags::OPTICAL_PATH, b"SQ", 8),
        raw(tags::ITEM, UNDEFINED),
    ].concat(), "00280010 ends at 28, past the 20")]
    #[case::sequence_without_length([
        long(tags::OPTICAL_PATH, b"SQ", 20),
        raw(tags::ITEM, 12),
        long(tags::PIXEL_MEASURES, b"SQ", UNDEFINED),
    ].concat(), "00280010 ends at 40, past the 32")]
    fn elements_past_what_holds_them_are_refused(#[case] mut b: Vec<u8>, #[case] want: &str) {
        for _ in 0..4 {
            b.extend_from_slice(&elem(tags::ROWS, b"US", &[]));
        }
        let e = parse(b, false, false).unwrap_err();
        assert!(e.to_string().contains(&format!("DICOM: tag {want}")), "{e}");
    }

    /// A defined-length sequence is skipped without reading it, even past the end of the file.
    #[test]
    fn skipping_a_defined_sequence_reads_nothing() {
        let f = mem::file(vec![0; 4]);
        let mut rd = reader(&f);
        let h = Hdr {
            tag: tags::PER_FRAME_GROUPS,
            vr: *b"SQ",
            len: u32::MAX - 1,
            value: 1 << 40,
        };
        assert_eq!(
            block_on(skip_seq(&mut rd, h, false)).unwrap(),
            (1 << 40) + u64::from(u32::MAX) - 1
        );
        assert!(rd.buf.is_empty());
    }
}
