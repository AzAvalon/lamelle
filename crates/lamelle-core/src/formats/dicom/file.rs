//! One DICOM file of a series: its image geometry, pixel encoding and frame index (Basic or
//! Extended Offset Table, or a walk over the fragments), built on first use through the read's
//! tables.

use std::{collections::HashMap, ops::Range, sync::Arc};

use bytes::Bytes;
use futures_util::FutureExt;

use crate::{
    core::{
        cursor::{saturating_usize, to_usize, wide},
        error::{CorruptKind, Feature, Limit, Result, bail, corrupt, unsupported},
        io::{Access, Blob, read},
        plan::{PlanError, TableId, Tables},
        source::{self, BlobId, Container, FrameRule, J2kColor, JpegColor, RawLayout},
    },
    formats::{OpenCtx, properties::Properties},
};

use super::{
    part10::{
        Elems, MAX_ELEMS, Rd, UNDEFINED, Val, WSI_SOP_CLASS, check_end, get_seq, get_str, get_uint,
        parse_elems, read_hdr, tags,
    },
    shared::{SHARED_INDEX, decode_index, encode_index},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Codec {
    /// Uncompressed RGB; `true`: planar (all R, then G, then B).
    Native(bool),
    /// RLE Lossless: a PackBits segment per component.
    Rle,
    Jpeg(JpegColor),
    /// JPEG Lossless (Process 14) or JPEG of 16-bit allocated samples (12-bit JPEG Extended):
    /// samples of the given BitsStored, reduced to 8 bits.
    JpegDeep(JpegColor, u32),
    /// JPEG 2000; `true`: photometric YBR_*, so components may still be YCbCr when the
    /// codestream does not apply the colour transform itself.
    J2k(bool),
}

/// Sample layout of uncompressed frames.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Samples {
    pub(super) components: u32,
    pub(super) allocated: u32,
    pub(super) stored: u32,
}

/// Where the frames of a file are.
pub(super) enum PixelData {
    /// Uncompressed: frame `i` at `offset + i * frame_len`, within the element (up to `end`).
    Native {
        offset: u64,
        frame_len: u64,
        end: u64,
    },
    /// Encapsulated: `first` is the first item after the basic offset table.
    Encapsulated {
        first: u64,
        offsets: Option<Vec<u64>>,
        lengths: Option<Vec<u64>>,
    },
}

/// Byte range of each frame (item headers included for encapsulated data).
pub(super) struct FrameIndex {
    pub(super) ranges: Vec<(u64, u64)>,
}

/// Most frames in a file: the real ones hold a few thousand (3 304 for a 1024-pixel tiled
/// level 0).
const MAX_FRAMES: u64 = 1 << 24;

/// Fragments walked for a file of `frames` frames: frames split in a few fragments, a single
/// frame (an associated image) in many. 24 bytes each, from 8 bytes of file: without a cap
/// empty items made a one-frame file's walk hold three times the file.
fn max_fragments(frames: u64) -> usize {
    usize::try_from(frames.saturating_mul(64).max(1 << 16)).unwrap_or(usize::MAX)
}

/// A fragment of encapsulated pixel data: where its item starts and ends, where its value
/// starts, and whether the value starts with a JPEG SOI or a J2K SOC marker (a frame's first
/// fragment).
type Fragment = (u64, u64, u64, bool);

/// Bytes a walk over the items of a file asks for at least when they are not at hand, and the
/// chunks of that size it asks for at once (fewer when `tile_table_bytes` is small: an eighth
/// of it at most). A walk without an offset table reads the whole pixel data: in a few rounds,
/// each one moving forward (scan pieces, not charged against `plan_rounds`).
const WALK_CHUNK: u64 = 4 << 20;
const WALK_ROUND_CHUNKS: u64 = 16;

/// The windows a walk reads the item headers through when the bytes are at hand (a mapped
/// file, a scan piece held): one view of 64 KiB serves every header inside it, as one
/// 64 KiB read would, instead of one view per header and per value start. The windows
/// follow one another without a gap (a header past the end of the last one is reached through
/// the windows before it), so a mapped file sees one reader going forward and reads ahead of
/// it; a header further than [`WALK_THROUGH`] past the last window is jumped to.
const WALK_WINDOW: u64 = 64 << 10;
/// Most bytes a walk reads through, windows it needs nothing of, to reach the next header
/// without a jump: fragments of real files are 3 KiB to 200 KiB, a frame or a part of one; a
/// jump over a longer one (a whole uncompressed frame) leaves its bytes unread.
const WALK_THROUGH: u64 = 4 * WALK_WINDOW;

/// The window of a walk at hand: where it starts, its bytes.
struct Window {
    at: u64,
    bytes: Bytes,
}

impl Window {
    /// `r` from this window, when the window holds all of it.
    fn get(&self, r: &Range<u64>) -> Option<Bytes> {
        let a = r.start.checked_sub(self.at)?;
        let b = r.end.checked_sub(self.at)?;
        if a > b || b > wide(self.bytes.len()) {
            return None;
        }
        Some(self.bytes.slice(saturating_usize(a)..saturating_usize(b)))
    }

    fn end(&self) -> u64 {
        self.at.saturating_add(wide(self.bytes.len()))
    }
}

/// What a walk over the items found between two rounds of a read that had to wait for bytes:
/// from `start`, with `before` items found before it, up to `next`, where it stopped. A walk
/// resumes from these, without the bytes it read before. Each read keeps its own
/// ([`Tables::keep_own`]): another read's stretches end where its scan pieces ended, of other
/// lengths, and would not chain with this read's.
struct WalkPart {
    start: u64,
    before: usize,
    /// The items found, when the walk keeps them; else only their count.
    frags: Vec<Fragment>,
    count: usize,
    next: u64,
}

/// The tables of one file of a level: its frame index, its positions (sparse files), the
/// stretches of its walk.
#[derive(Clone, Copy, Debug)]
pub(super) struct Ids {
    pub(super) image: u16,
    pub(super) level: u16,
    /// The file among the level's parts: at most 4096.
    pub(super) part: u16,
}

/// The kinds of a file's tables.
const INDEX: u32 = 1;
const POSITIONS: u32 = 2;
const WALK: u32 = 3;

impl Ids {
    /// Table `kind` of the file, stretch `n` of its walk: the kind in 4 bits, the part in 12,
    /// the stretch in 16.
    fn table(self, kind: u32, n: usize) -> std::result::Result<TableId, PlanError> {
        let n = u32::try_from(n).ok().filter(|&n| n < 1 << 16);
        match n {
            Some(n) if self.part < 1 << 12 => Ok(TableId {
                image: self.image,
                level: self.level,
                tag: kind << 28 | u32::from(self.part) << 16 | n,
            }),
            _ => Err(PlanError::Fail(corrupt(
                CorruptKind::OutOfRange,
                format!(
                    "DICOM: table {n:?} of file {} of a level of more than 4096 files",
                    self.part
                ),
            ))),
        }
    }
}

/// The blob of a file parsed and not held yet: the open sets the file's own once it holds it
/// ([`OpenCtx::keep`]). A read through it fails: it is no blob of the slide.
pub(super) const UNHELD: BlobId = BlobId(u32::MAX);

/// A file parsed. It holds what the slide needs of the dataset, not its elements: a file of a few
/// MiB may hold 2^20 of them, hundreds of MiB, and a series has a file a level.
pub(super) struct DcmFile {
    /// [`UNHELD`] until the open holds the file.
    pub(super) blob: BlobId,
    pub(super) len: u64,
    pub(super) path: String,
    /// The slide's properties, when the file is the largest level's first.
    pub(super) props: Properties,
    /// The first optical path's ICC profile: inline or left in the file.
    pub(super) icc: Option<Val>,
    /// The per-frame sequence, left in the file.
    pub(super) per_frame: Option<Val>,
    pub(super) codec: Codec,
    /// Samples of uncompressed frames: components (1 grey, 3 RGB), BitsAllocated (8 or 16) and
    /// BitsStored.
    pub(super) samples: Samples,
    pub(super) flavor: String,
    pub(super) series: String,
    pub(super) sop: String,
    pub(super) width: u64,
    pub(super) height: u64,
    pub(super) tile_w: u32,
    pub(super) tile_h: u32,
    pub(super) frames: u64,
    pub(super) frame_offset: u64,
    /// The concatenation this file is a part of: its UID and the part's number.
    pub(super) concat: Option<(String, u64)>,
    /// The number of parts of the concatenation, when the file says it.
    pub(super) concat_total: Option<u64>,
    pub(super) sparse: bool,
    pub(super) pixel: PixelData,
}

/// Reads `n` bytes at `at` of `blob` whole, within `read_bytes`.
async fn read_whole(cx: &OpenCtx<'_>, blob: &dyn Blob, at: u64, n: u64) -> Result<Bytes> {
    cx.limits().within(Limit::ReadBytes, n)?;
    let end = at
        .checked_add(n)
        .ok_or_else(|| corrupt(CorruptKind::OutOfRange, format!("DICOM: {n} bytes at {at}")))?;
    read(blob, at..end, Access::Metadata).await
}

/// Parses `blob`, a file of the open at `path`: `None` when it is no DICOM WSI file. `head`: its
/// first bytes when the open read them already (up to 132), else they are read. The file's
/// blob is [`UNHELD`]: the open sets it.
pub(super) async fn parse_file(
    cx: &OpenCtx<'_>,
    blob: Arc<dyn Blob>,
    head: Option<Bytes>,
    path: &str,
) -> Result<Option<DcmFile>> {
    let len = blob.len();
    let head = match head {
        Some(h) if wide(h.len()) >= len.min(132) => h,
        _ => read(blob.as_ref(), 0..len.min(132), Access::Metadata).await?,
    };
    if head.len() < 132 || &head[128..132] != b"DICM" {
        return Ok(None);
    }
    let mut rd = Rd::new(cx, Arc::clone(&blob), len);
    let (meta, mut pos) = {
        // group 2 is explicit VR little endian; stop at the first other group
        let mut meta = Elems::new();
        let mut pos = 132;
        loop {
            let h = read_hdr(&mut rd, pos, false).await?;
            if h.tag >> 16 != 0x0002 {
                break;
            }
            let v = rd.get(h.value, h.len as usize).await?.to_vec();
            meta.insert(h.tag, Val::Bytes(h.vr, v));
            pos = h.value + u64::from(h.len);
        }
        (meta, pos)
    };
    if get_str(&meta, tags::SOP_CLASS_META).as_deref() != Some(WSI_SOP_CLASS) {
        return Ok(None);
    }
    let ts = get_str(&meta, tags::TRANSFER_SYNTAX).unwrap_or_default();
    let implicit = ts == "1.2.840.10008.1.2";
    let (elems, end) = parse_elems(&mut rd, pos, None, u64::MAX, implicit, 0, true).await?;
    pos = end;
    let mut eot = None;
    let mut eotl = None;
    let pixel_hdr = loop {
        let h = read_hdr(&mut rd, pos, implicit).await?;
        match h.tag {
            tags::EXTENDED_OFFSETS | tags::EXTENDED_LENGTHS => {
                // 8 bytes a frame; read before the frame count is known, and the file's length
                // does not bound it (a sparse file can be any length)
                if u64::from(h.len) > 8 * MAX_FRAMES {
                    bail!(
                        OutOfRange,
                        "{}: extended offset table of {} bytes",
                        path,
                        h.len
                    );
                }
                let b = read_whole(cx, blob.as_ref(), h.value, u64::from(h.len)).await?;
                let v: Vec<u64> = b
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|&c| u64::from_le_bytes(c))
                    .collect();
                if h.tag == tags::EXTENDED_OFFSETS {
                    eot = Some(v)
                } else {
                    eotl = Some(v)
                }
                pos = h.value + u64::from(h.len);
            }
            tags::PIXEL_DATA => break h,
            t if t < tags::PIXEL_DATA => {
                pos = h.value
                    + if h.len == UNDEFINED {
                        0
                    } else {
                        u64::from(h.len)
                    }
            }
            _ => bail!(Other, "{}: no pixel data", path),
        }
    };
    let flavor = get_str(&elems, tags::IMAGE_TYPE)
        .and_then(|s| s.split('\\').nth(2).map(|v| v.trim().to_string()))
        .unwrap_or_default();
    let photometric = get_str(&elems, tags::PHOTOMETRIC).unwrap_or_default();
    // 32-bit values: larger ones (an IS string, a negative SL) are refused, not truncated
    let u32_of = |tag, default| {
        get_uint(&elems, tag).map_or(Ok(default), |v| {
            u32::try_from(v).map_err(|_| {
                corrupt(
                    CorruptKind::OutOfRange,
                    format!("{path}: element {tag:08x} = {v}"),
                )
            })
        })
    };
    let components = u32_of(tags::SAMPLES, 3)?;
    let allocated = u32_of(tags::BITS_ALLOCATED, 8)?;
    let stored = u32_of(tags::BITS_STORED, allocated)?;
    let signed = get_uint(&elems, tags::PIXEL_REPRESENTATION) == Some(1);
    let refuse = |what: &str| {
        unsupported(
            Container::Dicom,
            Feature::Samples(format!("{what} ({path})").into()),
        )
    };
    // 8-bit RGB, or grey (MONOCHROME2), or 16-bit allocated unsigned samples of at most 16
    // stored bits (reduced to 8 when decoded)
    match (components, photometric.as_str()) {
        (3, _) => {}
        (1, "MONOCHROME2") => {}
        _ => return Err(refuse(&format!("{components} samples of {photometric}"))),
    }
    match allocated {
        8 => {}
        16 if !signed && (1..=16).contains(&stored) => {}
        _ => {
            return Err(refuse(&format!(
                "{allocated}-bit samples ({stored} stored{})",
                if signed { ", signed" } else { "" }
            )));
        }
    }
    let samples = Samples {
        components,
        allocated,
        stored: if allocated == 8 { 8 } else { stored },
    };
    // RLE and JPEG 2000 frames are read as 8-bit RGB only
    let rgb8 = || {
        if components == 3 && allocated == 8 {
            Ok(())
        } else {
            Err(refuse(&format!("{components} samples of {allocated} bits")))
        }
    };
    // uncompressed and RLE samples are taken as R, G, B (or grey)
    let rgb = || {
        if photometric.is_empty() || photometric == "RGB" || components == 1 {
            Ok(())
        } else {
            Err(refuse(&format!("uncompressed {photometric} samples")))
        }
    };
    let coding = if photometric == "RGB" {
        JpegColor::Rgb
    } else {
        JpegColor::YCbCr
    };
    let syntax = |what: String| {
        unsupported(
            Container::Dicom,
            Feature::Compression(format!("{what} ({path})").into()),
        )
    };
    let codec = match ts.as_str() {
        "1.2.840.10008.1.2.1" | "1.2.840.10008.1.2" => {
            rgb()?;
            Codec::Native(get_uint(&elems, tags::PLANAR) == Some(1))
        }
        "1.2.840.10008.1.2.5" => {
            rgb8()?;
            rgb()?;
            Codec::Rle
        }
        "1.2.840.10008.1.2.4.50" | "1.2.840.10008.1.2.4.51" if allocated == 8 => {
            Codec::Jpeg(coding)
        }
        // lossless and 12-bit streams: decoded at their precision, then narrowed to 8 bits
        "1.2.840.10008.1.2.4.50"
        | "1.2.840.10008.1.2.4.51"
        | "1.2.840.10008.1.2.4.57"
        | "1.2.840.10008.1.2.4.70" => Codec::JpegDeep(coding, samples.stored),
        "1.2.840.10008.1.2.4.90"
        | "1.2.840.10008.1.2.4.91"
        | "1.2.840.10008.1.2.4.201"
        | "1.2.840.10008.1.2.4.202"
        | "1.2.840.10008.1.2.4.203" => {
            rgb8()?;
            Codec::J2k(photometric.starts_with("YBR"))
        }
        other => return Err(syntax(format!("transfer syntax {other}"))),
    };
    let tile_w = u32_of(tags::COLUMNS, 0)?;
    let tile_h = u32_of(tags::ROWS, 0)?;
    let width = get_uint(&elems, tags::TOTAL_COLUMNS).unwrap_or(u64::from(tile_w));
    let height = get_uint(&elems, tags::TOTAL_ROWS).unwrap_or(u64::from(tile_h));
    if tile_w == 0 || tile_h == 0 || width == 0 || height == 0 {
        bail!(Inconsistent, "{}: empty image", path);
    }
    let frames = get_uint(&elems, tags::FRAMES).unwrap_or(1).max(1);
    // a frame index entry per frame is built on first read: every frame takes at least an item
    // header (8 bytes) of the file, and no image has more than 2^24 of them
    if frames > (len / 8).min(MAX_FRAMES) {
        bail!(OutOfRange, "{}: {frames} frames in {} bytes", path, len);
    }
    // associated images and levels are painted from these: at most 2^31 a side (level checks
    // at open) and 2^28 pixels for an image read whole
    if width > 1 << 31 || height > 1 << 31 {
        bail!(OutOfRange, "{}: {width}x{height} total pixel matrix", path);
    }
    let pixel = if pixel_hdr.len != UNDEFINED {
        // frames past the tile or image limit are refused when read; here the index must not
        // overflow (at most 2^24 frames of 4 GiB, the image limit's ceiling)
        let frame_len =
            (u64::from(tile_w) * u64::from(tile_h)).saturating_mul(samples.frame_bytes());
        let l = cx.limits();
        if frame_len > l.image_bytes.max(l.tile_bytes).as_bytes() {
            bail!(OutOfRange, "{}: {tile_w}x{tile_h} frames", path);
        }
        PixelData::Native {
            offset: pixel_hdr.value,
            frame_len,
            end: pixel_hdr.value.saturating_add(u64::from(pixel_hdr.len)),
        }
    } else {
        let bot = read_hdr(&mut rd, pixel_hdr.value, true).await?;
        if bot.tag != tags::ITEM {
            bail!(Unrecognised, "{}: no basic offset table", path);
        }
        let first = bot.value + u64::from(bot.len);
        // offsets must increase (frames are stored in order): others are ignored, as a missing
        // table is (the frames are then found by their item headers)
        let increasing = |v: &[u64]| v.windows(2).all(|w| w[0] < w[1]);
        // and point inside the file: a 32-bit wrap is assumed at any decrease, so a table out of
        // order would pass as increasing, and so would an entry near u64::MAX
        let inside = |v: &[u64]| {
            v.last()
                .is_none_or(|&o| first.checked_add(o).is_some_and(|p| p < len))
        };
        let usable = |v: &[u64]| increasing(v) && inside(v);
        let offsets = if let Some(e) = eot.filter(|e| e.len() as u64 == frames && usable(e)) {
            Some(e)
        } else if u64::from(bot.len) == 4 * frames && bot.len > 0 {
            let b = read_whole(cx, blob.as_ref(), bot.value, u64::from(bot.len)).await?;
            let mut v: Vec<u64> = b
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&c| u64::from(u32::from_le_bytes(c)))
                .collect();
            // 32-bit offsets wrap past 4 GiB of pixel data
            let mut add = 0;
            for i in 1..v.len() {
                if v[i] + add < v[i - 1] {
                    add += 1 << 32;
                }
                v[i] += add;
            }
            usable(&v).then_some(v)
        } else {
            None
        };
        PixelData::Encapsulated {
            first,
            offsets,
            lengths: eotl.filter(|l| l.len() as u64 == frames),
        }
    };
    let dim = get_str(&elems, tags::DIM_ORG).unwrap_or_default();
    let per_frame = elems.get(&tags::PER_FRAME_GROUPS).cloned();
    let sparse = dim != "TILED_FULL" && per_frame.is_some();
    // the slide's, when the file is its largest level's first
    let mut props = Properties::new();
    if let Some(ps) = get_seq(&elems, tags::SHARED_GROUPS)
        .and_then(|s| s.first())
        .and_then(|i| get_seq(i, tags::PIXEL_MEASURES))
        .and_then(|s| s.first())
        .and_then(|i| get_str(i, tags::PIXEL_SPACING))
    {
        let v: Vec<f64> = ps
            .split('\\')
            .filter_map(|x| x.trim().replace(',', ".").parse().ok())
            .collect();
        if v.len() == 2 && v.iter().all(|s| s.is_finite() && *s > 0.0) {
            props.insert("openslide.mpp-x".into(), format!("{}", v[1] * 1000.0));
            props.insert("openslide.mpp-y".into(), format!("{}", v[0] * 1000.0));
        }
    }
    if let Some(p) = get_seq(&elems, tags::OPTICAL_PATH)
        .and_then(|s| s.first())
        .and_then(|i| get_str(i, tags::OBJECTIVE_POWER))
    {
        props.insert("openslide.objective-power".into(), p);
    }
    for (tag, k) in [
        (tags::BARCODE, "openslide.barcode"),
        (tags::MANUFACTURER, "dicom.Manufacturer"),
        (tags::MODEL, "dicom.ManufacturerModelName"),
        (tags::DEVICE_SERIAL, "dicom.DeviceSerialNumber"),
        (tags::SERIES_UID, "dicom.SeriesInstanceUID"),
    ] {
        if let Some(v) = get_str(&elems, tag) {
            props.insert(k.into(), v);
        }
    }
    let concat = get_str(&elems, tags::CONCAT_UID)
        .map(|u| (u, get_uint(&elems, tags::IN_CONCAT_NUMBER).unwrap_or(1)));
    let concat_total = get_uint(&elems, tags::IN_CONCAT_TOTAL);
    Ok(Some(DcmFile {
        frame_offset: get_uint(&elems, tags::CONCAT_FRAME_OFFSET).unwrap_or(0),
        series: get_str(&elems, tags::SERIES_UID).unwrap_or_default(),
        sop: get_str(&elems, tags::SOP_INSTANCE).unwrap_or_default(),
        blob: UNHELD,
        len,
        path: path.to_string(),
        props,
        icc: get_seq(&elems, tags::OPTICAL_PATH)
            .and_then(|s| s.first())
            .and_then(|i| i.get(&tags::ICC))
            // no profile is a sequence, whose elements would be kept
            .filter(|v| !matches!(v, Val::Seq(_)))
            .cloned(),
        per_frame,
        codec,
        samples,
        flavor,
        width,
        height,
        tile_w,
        tile_h,
        frames,
        concat,
        concat_total,
        sparse,
        pixel,
    }))
}

/// A table error of a file, its path named.
fn damaged(path: &str, what: impl std::fmt::Display) -> PlanError {
    PlanError::Fail(corrupt(CorruptKind::Other, format!("{path}: {what}")))
}

impl DcmFile {
    pub(super) fn tiles_across(&self) -> u64 {
        self.width.div_ceil(u64::from(self.tile_w))
    }

    /// How a frame of this file decodes: the inner codec, through its items when the frames
    /// are encapsulated (their ranges hold item headers).
    pub(super) fn decoder(&self) -> source::Codec {
        let inner = match self.codec {
            Codec::Native(planar) => source::Codec::Raw(RawLayout::Dicom {
                // checked at open: 1 or 3 components of 8 or 16 bits
                components: u8::try_from(self.samples.components).unwrap_or(u8::MAX),
                allocated: u8::try_from(self.samples.allocated).unwrap_or(u8::MAX),
                stored: u8::try_from(self.samples.stored).unwrap_or(u8::MAX),
                planar,
            }),
            Codec::Rle => source::Codec::DicomRle(crate::core::pixel::SampleLayout::RGB8),
            // a frame header declaring more than Rows x Columns is refused before decoding
            Codec::Jpeg(color) => source::Codec::Jpeg {
                tables: None,
                color,
                invert: false,
                frame: FrameRule::Exact,
                overwritten_absent: false,
            },
            Codec::JpegDeep(color, stored) => source::Codec::JpegDeep {
                color,
                stored: u8::try_from(stored).unwrap_or(u8::MAX),
                frame: FrameRule::Exact,
            },
            // YBR_ICT/RCT normally mean the codestream holds the transform; some writers store
            // YCbCr samples without it (OpenSlide then shows them unconverted)
            Codec::J2k(ybr) => source::Codec::J2k {
                color: if ybr {
                    J2kColor::YCbCrUnlessTransformed
                } else {
                    J2kColor::Rgb
                },
                frame: FrameRule::Exact,
            },
        };
        match self.pixel {
            PixelData::Native { .. } => inner,
            PixelData::Encapsulated { .. } => source::Codec::Items(Arc::new(inner)),
        }
    }

    /// The frame index, built on the first read that needs it and kept with the slide's
    /// tables.
    pub(super) fn index(
        &self,
        t: &Tables<'_>,
        ids: Ids,
    ) -> std::result::Result<Arc<FrameIndex>, PlanError> {
        // two offsets a frame, against the slide's table bytes before they are allocated
        let weight = self.frames.saturating_mul(16).saturating_add(64);
        let build = |t: &Tables<'_>| {
            t.within(weight)?;
            let i = self.build_index(t, ids)?;
            Ok((i, usize::try_from(weight).unwrap_or(usize::MAX)))
        };
        let id = ids.table(INDEX, 0)?;
        let PixelData::Encapsulated {
            first,
            offsets: None,
            ..
        } = self.pixel
        else {
            return t.parsed::<FrameIndex>(id, build);
        };
        // walked over the whole pixel data: shared with a browser page's other workers
        let (len, frames) = (self.len, self.frames);
        t.parsed_shared::<FrameIndex>(
            id,
            self.blob,
            SHARED_INDEX,
            |t, b| {
                // the table's bytes are checked before another engine's index is allocated
                t.within(weight).ok()?;
                let i = decode_index(b, len, first, frames)?;
                Some((i, usize::try_from(weight).unwrap_or(usize::MAX)))
            },
            |i| encode_index(len, first, i),
            build,
        )
    }

    pub(super) fn build_index(
        &self,
        t: &Tables<'_>,
        ids: Ids,
    ) -> std::result::Result<FrameIndex, PlanError> {
        let n = to_usize(self.frames).map_err(PlanError::Fail)?;
        match &self.pixel {
            PixelData::Native {
                offset,
                frame_len,
                end,
            } => Ok(FrameIndex {
                ranges: (0..n as u64)
                    .map(|i| {
                        // frames past the element are cut or empty (refused when decoded), not
                        // read from what follows it
                        let at = |k: u64| {
                            offset
                                .saturating_add(k.saturating_mul(*frame_len))
                                .min(*end)
                        };
                        (at(i), at(i + 1))
                    })
                    .collect(),
            }),
            PixelData::Encapsulated {
                first,
                offsets: Some(o),
                lengths,
            } => {
                let mut ranges = Vec::with_capacity(n);
                let past = || damaged(&self.path, "frame offsets past the end");
                for i in 0..n {
                    let start = first.checked_add(o[i]).ok_or_else(past)?;
                    let end = match (lengths, o.get(i + 1)) {
                        (Some(l), _) => start
                            .checked_add(8)
                            .and_then(|s| s.checked_add(l[i]))
                            .ok_or_else(past)?,
                        (None, Some(next)) => first.checked_add(*next).ok_or_else(past)?,
                        // last frame: up to the sequence delimiter, or the end of a file cut
                        // before it
                        (None, None) => self.walk(t, ids, start, usize::MAX, false)?.1,
                    };
                    ranges.push((start, end));
                }
                Ok(FrameIndex { ranges })
            }
            PixelData::Encapsulated {
                first,
                offsets: None,
                ..
            } => {
                // no offset table: walk the fragments
                let (frags, _) = self.walk(t, ids, *first, max_fragments(self.frames), true)?;
                let ranges: Vec<(u64, u64)> = if frags.len() == n {
                    frags.iter().map(|f| (f.0, f.1)).collect()
                } else if n == 1 && !frags.is_empty() {
                    vec![(frags[0].0, frags[frags.len() - 1].1)]
                } else if frags.len() > n {
                    // a frame starts at a fragment beginning with a JPEG SOI or J2K SOC marker
                    let starts: Vec<usize> = frags
                        .iter()
                        .enumerate()
                        .filter(|(i, f)| f.3 || *i == 0)
                        .map(|(i, _)| i)
                        .collect();
                    if starts.len() != n {
                        return Err(damaged(
                            &self.path,
                            format!("{} fragments for {n} frames", frags.len()),
                        ));
                    }
                    let last = frags[frags.len() - 1].1;
                    starts
                        .iter()
                        .enumerate()
                        .map(|(k, &s)| {
                            (frags[s].0, starts.get(k + 1).map_or(last, |&e| frags[e].0))
                        })
                        .collect()
                } else {
                    return Err(damaged(
                        &self.path,
                        format!("{} fragments for {n} frames", frags.len()),
                    ));
                };
                Ok(FrameIndex { ranges })
            }
        }
    }

    /// Walks the items of the pixel data from `from` until a header that is not an item's (the
    /// sequence delimiter): the fragments found (when `keep`; at most `max`) and where the walk
    /// ended, which is the end of the last item when the file is cut there and nothing is kept.
    /// Each header is read as a scan ([`Tables::scan_bytes`]): when its bytes are not at
    /// hand, what this call walked is kept (a [`WalkPart`] table) and the next bytes are asked
    /// for as one piece; the next round resumes from the parts kept.
    fn walk(
        &self,
        t: &Tables<'_>,
        ids: Ids,
        from: u64,
        max: usize,
        keep: bool,
    ) -> std::result::Result<(Vec<Fragment>, u64), PlanError> {
        let mut frags: Vec<Fragment> = Vec::new();
        let mut count = 0usize;
        let mut pos = from;
        // the parts kept by earlier rounds
        let mut n = 0usize;
        while let Some(p) = t
            .peek::<WalkPart>(ids.table(WALK, n)?)
            .filter(|p| p.start == pos && p.before == count)
        {
            frags.extend_from_slice(&p.frags);
            count = p.before + p.count;
            pos = p.next;
            n += 1;
        }
        let (start, before) = (pos, count);
        let truncated = |at: u64| damaged(&self.path, format!("DICOM: truncated at {at}"));
        let mut win: Option<Window> = None;
        loop {
            // the item's header, then the first two bytes of its value
            let Some(hdr_end) = pos.checked_add(8).filter(|&e| e <= self.len) else {
                if keep {
                    return Err(truncated(pos));
                }
                // only the end of the last frame is wanted: a file cut there costs no other
                // frame, and the last one fails when it is read if the cut is inside it
                return Ok((frags, pos));
            };
            let head = match self.walk_bytes(t, &mut win, pos..hdr_end) {
                Ok(b) => b,
                Err(PlanError::Need(_)) => {
                    return Err(self.wait(
                        t,
                        ids,
                        n,
                        (start, before),
                        &frags[before.min(frags.len())..],
                        count,
                        pos,
                    ));
                }
                Err(e) => return Err(e),
            };
            if head.len() != 8 {
                return Err(truncated(pos));
            }
            let tag = u32::from(u16::from_le_bytes([head[0], head[1]])) << 16
                | u32::from(u16::from_le_bytes([head[2], head[3]]));
            if tag != tags::ITEM {
                return Ok((frags, pos));
            }
            if count == max {
                return Err(damaged(&self.path, format!("over {max} fragments")));
            }
            let item_len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
            let value = hdr_end;
            let end = value.saturating_add(u64::from(item_len));
            let marker = if keep {
                // the value's first bytes, as many as it has up to two
                let n2 = u64::from(item_len).min(2);
                if value.saturating_add(n2) > self.len {
                    return Err(truncated(value));
                }
                let v = match self.walk_bytes(t, &mut win, value..value + n2) {
                    Ok(b) => b,
                    Err(PlanError::Need(_)) => {
                        return Err(self.wait(
                            t,
                            ids,
                            n,
                            (start, before),
                            &frags[before.min(frags.len())..],
                            count,
                            pos,
                        ));
                    }
                    Err(e) => return Err(e),
                };
                if v.len() as u64 != n2 {
                    return Err(truncated(value));
                }
                v[..] == [0xff, 0xd8] || v[..] == [0xff, 0x4f]
            } else {
                false
            };
            if keep {
                frags.push((pos, end, value, marker));
            }
            count += 1;
            pos = end;
        }
    }

    /// Bytes `r` of the walk (inside the file): from the window at hand, else from the windows
    /// after it when the blob has them at hand ([`Tables::scan_at_hand`]), else as a scan
    /// ([`Tables::scan_bytes`]). A header across the end of a window is copied from it and the
    /// next one (a few bytes), so that the windows never overlap.
    fn walk_bytes(
        &self,
        t: &Tables<'_>,
        win: &mut Option<Window>,
        r: Range<u64>,
    ) -> std::result::Result<Bytes, PlanError> {
        if let Some(got) = win.as_ref().and_then(|w| w.get(&r)) {
            return Ok(got);
        }
        // on from the end of the last window when `r` starts near it or across it, else from
        // `r`; the start of `r` at the end of the window before
        let mut at = r.start;
        let mut head: Option<Bytes> = None;
        if let Some(w) = win.as_ref() {
            let end = w.end();
            if r.start < end {
                head = w.get(&(r.start..end));
                at = if head.is_some() { end } else { r.start };
            } else if r.start - end <= WALK_THROUGH {
                at = end;
            }
        }
        loop {
            let end = at.saturating_add(WALK_WINDOW).max(r.end).min(self.len);
            let got = t
                .scan_at_hand(self.blob, at..end)?
                .filter(|b| end > at && wide(b.len()) == end - at);
            let Some(bytes) = got else {
                *win = None;
                return t.scan_bytes(self.blob, r);
            };
            let w = Window { at, bytes };
            if at > r.start {
                // the window after the one `r` started in: it holds the rest of `r`
                let found = head.take().zip(w.get(&(at..r.end))).map(|(h, rest)| {
                    let mut b = Vec::with_capacity(h.len() + rest.len());
                    b.extend_from_slice(&h);
                    b.extend_from_slice(&rest);
                    Bytes::from(b)
                });
                *win = Some(w);
                return match found {
                    Some(b) => Ok(b),
                    None => t.scan_bytes(self.blob, r),
                };
            }
            if let Some(got) = w.get(&r) {
                *win = Some(w);
                return Ok(got);
            }
            // `r` starts past this window, or across its end
            at = w.end();
            if r.start < at {
                head = w.get(&(r.start..at));
            }
            *win = Some(w);
        }
    }

    /// Keeps what this call of [`DcmFile::walk`] found (part `n`, from `start` with `before`
    /// items found, `found` the items it kept, `count` in all, up to `pos`) and asks for the
    /// bytes from `pos` as a scan piece.
    #[allow(clippy::too_many_arguments)]
    fn wait(
        &self,
        t: &Tables<'_>,
        ids: Ids,
        n: usize,
        (start, before): (u64, usize),
        found: &[Fragment],
        count: usize,
        pos: u64,
    ) -> PlanError {
        if pos > start {
            let frags = found.to_vec();
            let weight = frags.len().saturating_mul(24).saturating_add(64);
            let kept = ids.table(WALK, n).and_then(|id| {
                t.keep_own(
                    id,
                    WalkPart {
                        start,
                        before,
                        frags,
                        count: count - before,
                        next: pos,
                    },
                    weight,
                )
            });
            if let Err(e) = kept {
                return e;
            }
        }
        let missed = pos..pos.saturating_add(1 << 20).min(self.len);
        let chunks = (t.table_bytes_limit() / 8 / WALK_CHUNK).clamp(1, WALK_ROUND_CHUNKS);
        let piece = pos..pos.saturating_add(chunks * WALK_CHUNK).min(self.len);
        t.scan_need(self.blob, missed, piece)
    }

    /// Sparse files: frame of each tile, from the per-frame plane positions.
    pub(super) fn positions(
        &self,
        t: &Tables<'_>,
        ids: Ids,
    ) -> std::result::Result<Arc<HashMap<u64, u32>>, PlanError> {
        t.parsed::<HashMap<u64, u32>>(ids.table(POSITIONS, 0)?, |t| {
            let map = self.build_positions(t)?;
            // a map entry, about 32 bytes, a tile
            let weight = map.len().saturating_mul(32).saturating_add(64);
            Ok((map, weight))
        })
    }

    pub(super) fn build_positions(
        &self,
        t: &Tables<'_>,
    ) -> std::result::Result<HashMap<u64, u32>, PlanError> {
        let Some(Val::FarSeq {
            at: pos,
            len,
            implicit,
        }) = self.per_frame
        else {
            return Ok(HashMap::new());
        };
        // the sequence is loaded whole, one table of the slide
        t.within(len)?;
        let end = pos
            .checked_add(len)
            .ok_or_else(|| damaged(&self.path, "per-frame groups past the end"))?;
        let bytes = t.bytes(self.blob, pos..end)?;
        let mut rd = Rd::mem(bytes, pos);
        // one item a frame of a dozen elements and items (frame content, plane position): twice
        // that, so that a sequence far longer than the frames does not fill memory
        rd.left = self.frames.saturating_mul(32).saturating_add(1 << 16);
        let across = self.tiles_across();
        let parse = async {
            let mut map = HashMap::new();
            let mut at = pos;
            // at most 2^24 frames a file
            let mut frame = 0u32;
            // an item is dropped before the next is parsed: there is one a frame, a KiB or two
            // each in memory
            while at < end {
                let ih = read_hdr(&mut rd, at, true).await?;
                check_end(ih.tag, ih.value, end)?;
                if ih.tag == tags::SEQ_END {
                    break;
                }
                if ih.tag != tags::ITEM {
                    bail!(Unrecognised, "DICOM: tag {:08x} in a sequence", ih.tag);
                }
                rd.take()?;
                let iend =
                    (ih.len != UNDEFINED).then(|| ih.value.saturating_add(u64::from(ih.len)));
                check_end(ih.tag, iend.unwrap_or(ih.value), end)?;
                // no item holds more than a dataset may, whatever is left for the sequence
                let left = rd.left;
                rd.left = left.min(MAX_ELEMS);
                let kept = left - rd.left;
                let (item, after) =
                    parse_elems(&mut rd, ih.value, iend, end, implicit, 1, false).await?;
                rd.left += kept;
                at = iend.unwrap_or(after);
                let this = frame;
                frame = frame.saturating_add(1);
                let Some(pp) = get_seq(&item, tags::PLANE_POSITION).and_then(|s| s.first()) else {
                    continue;
                };
                let (Some(cx), Some(ry)) = (
                    get_uint(pp, tags::COLUMN_POSITION),
                    get_uint(pp, tags::ROW_POSITION),
                ) else {
                    continue;
                };
                // positions count from 1
                let (Some(cx), Some(ry)) = (cx.checked_sub(1), ry.checked_sub(1)) else {
                    continue;
                };
                if cx % u64::from(self.tile_w) != 0 || ry % u64::from(self.tile_h) != 0 {
                    continue;
                }
                // outside the total matrix: no tile of this level (a column past the last one
                // would alias the first tile of the next row)
                if cx >= self.width || ry >= self.height {
                    continue;
                }
                let idx = (ry / u64::from(self.tile_h)) * across + cx / u64::from(self.tile_w);
                map.entry(idx).or_insert(this);
            }
            Ok(map)
        };
        // the bytes are in memory: the parse never waits
        parse
            .now_or_never()
            .unwrap_or_else(|| {
                Err(corrupt(
                    CorruptKind::Other,
                    "DICOM: a parse of bytes in memory waited",
                ))
            })
            .map_err(PlanError::Fail)
    }

    /// The local frame holding tile `idx` of the level, if this file has it.
    pub(super) fn frame_for(
        &self,
        idx: u64,
        t: &Tables<'_>,
        ids: Ids,
    ) -> std::result::Result<Option<u32>, PlanError> {
        if self.sparse {
            return Ok(self.positions(t, ids)?.get(&idx).copied());
        }
        Ok(idx
            .checked_sub(self.frame_offset)
            .filter(|&f| f < self.frames)
            // fewer than 2^24 frames
            .map(|f| f as u32))
    }

    /// File range of a frame (item headers included for encapsulated data), at most `max`
    /// bytes: `Limits::tile_bytes` for a pyramid tile, `Limits::image_bytes` for an associated
    /// image.
    pub(super) fn frame_range(
        &self,
        index: &FrameIndex,
        frame: u32,
        max: u64,
    ) -> std::result::Result<(u64, u64), PlanError> {
        let (a, b) = *usize::try_from(frame)
            .ok()
            .and_then(|f| index.ranges.get(f))
            .ok_or_else(|| {
                PlanError::Fail(corrupt(CorruptKind::OutOfRange, format!("frame {frame}")))
            })?;
        match b.checked_sub(a) {
            Some(n) if n <= max => Ok((a, n)),
            _ => Err(PlanError::Fail(corrupt(
                CorruptKind::OutOfRange,
                format!("DICOM frame from {a} to {b}"),
            ))),
        }
    }
}

impl Samples {
    /// Bytes of a pixel.
    pub(super) fn frame_bytes(self) -> u64 {
        u64::from(self.components) * u64::from(self.allocated) / 8
    }
}

#[cfg(test)]
mod fragment_tests {
    use lamelle_testkit::dicom::{Dcm, RLE};

    use super::*;
    use crate::{
        core::{chunk::SlideId, io::MemDir, limits::Limits, plan::MetaCache, task::block_on},
        formats::test_cx,
    };

    /// The frame ranges (from the first item after the offset table) the walk of a file of
    /// `frames` frames finds when its pixel data holds items of `values` and no offset table,
    /// or the error.
    fn walked(frames: u32, values: &[&[u8]]) -> std::result::Result<Vec<(u64, u64)>, String> {
        let d = Dcm {
            frames: frames as usize,
            total: (4 * frames, 4),
            ..Dcm::new(RLE)
        };
        let mut b = d.bytes();
        // after the pixel data header (12 bytes) and its empty offset table (8)
        let at = b
            .windows(4)
            .rposition(|w| w == [0xe0, 0x7f, 0x10, 0x00])
            .unwrap();
        b.truncate(at + 20);
        let first = b.len() as u64;
        for v in values {
            b.extend_from_slice(&[0xfe, 0xff, 0x00, 0xe0]);
            b.extend_from_slice(&(v.len() as u32).to_le_bytes());
            b.extend_from_slice(v);
        }
        b.extend_from_slice(&[0xfe, 0xff, 0xdd, 0xe0, 0, 0, 0, 0]);
        let dir = MemDir::new().with("a.dcm", b).unwrap();
        let limits = Limits::default();
        let cx = test_cx(&dir, "a.dcm", &limits);
        let id = block_on(cx.open("a.dcm")).unwrap();
        let blob = cx.blob(id).unwrap();
        let mut f = block_on(parse_file(&cx, Arc::clone(&blob), None, "a.dcm"))
            .unwrap()
            .unwrap();
        f.blob = id;
        let blobs = vec![blob];
        let meta = MetaCache::new(1 << 20);
        let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
        let ids = Ids {
            image: 0,
            level: 0,
            part: 0,
        };
        match f.build_index(&t, ids) {
            Ok(i) => Ok(i
                .ranges
                .iter()
                .map(|&(a, b)| (a - first, b - first))
                .collect()),
            Err(PlanError::Fail(e)) => Err(e.to_string()),
            Err(_) => Err("a need or a wait: every byte is at hand".into()),
        }
    }

    /// Without an offset table, the frames of a file of more
    /// fragments than frames start at the first fragment and at those that begin with a JPEG
    /// SOI or a JPEG 2000 SOC marker; more such starts than frames, or fewer fragments than
    /// frames, are refused (items of 12 bytes: a header and 4 bytes).
    #[test]
    fn frames_of_several_fragments_start_at_their_markers() {
        let (soi, soc, rest): (&[u8], &[u8], &[u8]) =
            (&[0xff, 0xd8, 1, 2], &[0xff, 0x4f, 3, 4], &[5, 6, 7, 8]);
        assert_eq!(walked(2, &[soi, rest, soi]), Ok(vec![(0, 24), (24, 36)]));
        assert_eq!(walked(2, &[soc, rest, soc]), Ok(vec![(0, 24), (24, 36)]));
        assert_eq!(walked(2, &[rest, soc, rest]), Ok(vec![(0, 12), (12, 36)]));
        // one fragment a frame, markers or not
        assert_eq!(walked(2, &[rest, rest]), Ok(vec![(0, 12), (12, 24)]));
        let e = walked(2, &[soi, soi, soi]).unwrap_err();
        assert!(e.contains("3 fragments for 2 frames"), "{e}");
        let e = walked(2, &[soi, rest, rest]).unwrap_err();
        assert!(e.contains("3 fragments for 2 frames"), "{e}");
        let e = walked(3, &[soi, soi]).unwrap_err();
        assert!(e.contains("2 fragments for 3 frames"), "{e}");
    }

    /// A blob with nothing at hand, as on a store.
    struct Cold(Arc<dyn Blob>);

    impl Blob for Cold {
        fn len(&self) -> u64 {
            self.0.len()
        }

        fn version(&self) -> Option<crate::core::io::Version> {
            self.0.version()
        }

        fn try_get(&self, _: Range<u64>) -> Option<Bytes> {
            None
        }

        fn get<'a>(
            &'a self,
            r: &'a [Range<u64>],
            why: Access,
        ) -> crate::core::io::BoxFut<'a, Result<Vec<Bytes>>> {
            self.0.get(r, why)
        }
    }

    /// Builds the frame index of `f` as the executor does, in need rounds over `blob`, its scan
    /// pieces cut to `piece` bytes (never short of the range missed): `Ok(calls)` once built,
    /// in at most `calls` calls.
    fn drive(
        f: &DcmFile,
        t: &Tables<'_>,
        blob: &Arc<dyn Blob>,
        piece: u64,
        calls: usize,
    ) -> std::result::Result<usize, String> {
        let _loop = t.need_loop();
        let ids = Ids {
            image: 0,
            level: 0,
            part: 0,
        };
        for c in 0..calls {
            match f.index(t, ids) {
                Ok(_) => return Ok(c + 1),
                Err(PlanError::Need(n)) => {
                    let mut wants: Vec<(BlobId, Range<u64>)> = n.wants.into_iter().collect();
                    // each scan piece fetched `piece` bytes long, never short of its missed range
                    let fit = |wants: &mut Vec<(BlobId, Range<u64>)>,
                               scans: &mut Vec<Option<Range<u64>>>,
                               _room: u64| {
                        for ((_, r), scan) in wants.iter_mut().zip(scans.iter()) {
                            if let Some(m) = scan {
                                r.end = r.start.saturating_add(piece).max(m.end).min(r.end);
                            }
                        }
                    };
                    let scans = t.begin_round(&mut wants, fit).map_err(|e| match e {
                        PlanError::Fail(e) => format!("round {c}: {e}"),
                        _ => "not a failure".into(),
                    })?;
                    for ((b, r2), scan) in wants.into_iter().zip(scans) {
                        let got = block_on(blob.get(std::slice::from_ref(&r2), Access::Metadata))
                            .unwrap()
                            .remove(0);
                        let kept = if scan.is_some() {
                            t.hold(b, r2, got)
                        } else {
                            t.pin(b, r2, got)
                        };
                        kept.map_err(|_| "over the table bytes".to_string())?;
                    }
                }
                Err(PlanError::Fail(e)) => return Err(format!("call {c}: {e}")),
                Err(PlanError::Wait(_)) => return Err("a wait".into()),
            }
        }
        Err(format!("not built in {calls} calls"))
    }

    /// A walk over 400,000 items without an offset table
    /// (6.4 MB) from a store, in rounds. A read that walked part of it with 2 MiB pieces and
    /// ended leaves nothing another read, with 1.5 MiB pieces, resumes from: the second read
    /// walks on its own, in free rounds, whether or not the metadata cache keeps the index.
    #[test]
    fn a_walk_never_resumes_from_another_reads_stretches() {
        let frames = 400_000u32;
        let d = Dcm {
            frames: frames as usize,
            total: (4 * frames, 4),
            ..Dcm::new(RLE)
        };
        let mut b = d.bytes();
        let at = b
            .windows(4)
            .rposition(|w| w == [0xe0, 0x7f, 0x10, 0x00])
            .unwrap();
        b.truncate(at + 20);
        for _ in 0..frames {
            b.extend_from_slice(&[0xfe, 0xff, 0x00, 0xe0, 8, 0, 0, 0]);
            b.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        }
        b.extend_from_slice(&[0xfe, 0xff, 0xdd, 0xe0, 0, 0, 0, 0]);
        let dir = MemDir::new().with("a.dcm", b).unwrap();
        let limits = Limits::default();
        let cx = test_cx(&dir, "a.dcm", &limits);
        let id = block_on(cx.open("a.dcm")).unwrap();
        let mem = cx.blob(id).unwrap();
        let mut f = block_on(parse_file(&cx, Arc::clone(&mem), None, "a.dcm"))
            .unwrap()
            .unwrap();
        f.blob = BlobId(0);
        let cold: Arc<dyn Blob> = Arc::new(Cold(mem));
        let blobs = vec![Arc::clone(&cold)];
        for (budget, a_piece, b_piece) in [
            (8_000_000u64, 2u64 << 20, 3u64 << 19),
            (8_000_000, 2 << 20, 2 << 20),
            (1 << 30, 2 << 20, 3 << 19),
            (0, 2 << 20, 3 << 19),
        ] {
            let meta = MetaCache::new(budget);
            {
                let ta = Tables::new(&blobs, &meta, SlideId(1), &limits);
                assert!(drive(&f, &ta, &cold, a_piece, 4).is_err(), "{budget}");
            }
            let tb = Tables::new(&blobs, &meta, SlideId(1), &limits);
            let got = drive(&f, &tb, &cold, b_piece, 64);
            assert!(got.is_ok(), "budget {budget}: {got:?}");
            assert_eq!(tb.rounds(), 0, "budget {budget}: rounds charged");
            let tc = Tables::new(&blobs, &meta, SlideId(1), &limits);
            let got = drive(&f, &tc, &cold, a_piece, 64);
            assert!(got.is_ok(), "budget {budget}: {got:?}");
        }
    }

    /// A walk over 100,000 items (pixel data ending its file with
    /// the sequence delimiter) whose first piece ends `k` bytes before the end of the file. At 1
    /// to 3 bytes the next piece fetches again the header it ended in for less moved: one
    /// round charged. From 4 bytes on, every round is free.
    #[test]
    fn a_walk_ending_in_the_delimiter_is_charged_one_round_at_most() {
        let frames = 100_000u32;
        let d = Dcm {
            frames: frames as usize,
            total: (4 * frames, 4),
            ..Dcm::new(RLE)
        };
        let mut b = d.bytes();
        let at = b
            .windows(4)
            .rposition(|w| w == [0xe0, 0x7f, 0x10, 0x00])
            .unwrap();
        b.truncate(at + 20);
        for _ in 0..frames {
            b.extend_from_slice(&[0xfe, 0xff, 0x00, 0xe0, 8, 0, 0, 0]);
            b.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        }
        b.extend_from_slice(&[0xfe, 0xff, 0xdd, 0xe0, 0, 0, 0, 0]);
        let len = b.len() as u64;
        let dir = MemDir::new().with("a.dcm", b).unwrap();
        let limits = Limits::default();
        let cx = test_cx(&dir, "a.dcm", &limits);
        let id = block_on(cx.open("a.dcm")).unwrap();
        let mem = cx.blob(id).unwrap();
        let mut f = block_on(parse_file(&cx, Arc::clone(&mem), None, "a.dcm"))
            .unwrap()
            .unwrap();
        f.blob = BlobId(0);
        let PixelData::Encapsulated { first, .. } = &f.pixel else {
            panic!("not encapsulated")
        };
        let first = *first;
        let cold: Arc<dyn Blob> = Arc::new(Cold(mem));
        let blobs = vec![Arc::clone(&cold)];
        for k in 1..=16u64 {
            let meta = MetaCache::new(8_000_000);
            let t = Tables::new(&blobs, &meta, SlideId(1), &limits);
            let got = drive(&f, &t, &cold, len - k - first, 16);
            assert!(got.is_ok(), "k {k}: {got:?}");
            assert_eq!(t.rounds(), u64::from(k <= 3), "k {k}: rounds charged");
        }
    }

    #[test]
    fn a_fragment_walk_stops_at_its_cap() {
        assert_eq!(max_fragments(0), 1 << 16);
        // frames of up to 64 fragments; a single frame (an associated image) of many
        assert_eq!(max_fragments(1), 1 << 16);
        assert_eq!(max_fragments(4096), 4096 * 64);
    }
}

/// The walked index shared between engines (a browser page's workers), as a browser test
/// probes it: keyed by the file's place, so two files with one entity tag do not share.
#[cfg(test)]
mod shared_between_engines {
    use std::{collections::HashMap, ops::Range, sync::Mutex};

    use lamelle_testkit::dicom::{Dcm, RLE};

    use super::*;
    use crate::{
        core::{
            chunk::SlideId,
            error::Error,
            io::{BoxFut, MemBlob, MemDir, Version},
            limits::Limits,
            plan::{MetaCache, SharedTables},
            size::ByteSize,
            task::block_on,
        },
        formats::test_cx,
    };

    #[derive(Default)]
    struct Page(Mutex<HashMap<String, Bytes>>, Mutex<usize>);

    impl SharedTables for Page {
        fn get(&self, key: &str) -> Option<Bytes> {
            self.0.lock().unwrap().get(key).cloned()
        }

        fn give(&self, key: &str, bytes: Bytes) {
            *self.1.lock().unwrap() += 1;
            self.0.lock().unwrap().insert(key.to_string(), bytes);
        }
    }

    /// A memory blob at a URL.
    struct Placed(MemBlob, &'static str);

    impl Blob for Placed {
        fn len(&self) -> u64 {
            self.0.len()
        }

        fn version(&self) -> Option<Version> {
            self.0.version()
        }

        fn try_get(&self, range: Range<u64>) -> Option<Bytes> {
            self.0.try_get(range)
        }

        fn get<'a>(
            &'a self,
            ranges: &'a [Range<u64>],
            why: Access,
        ) -> BoxFut<'a, Result<Vec<Bytes>>> {
            self.0.get(ranges, why)
        }

        fn place(&self) -> Option<String> {
            Some(self.1.into())
        }
    }

    /// A 2-frame file without an offset table whose items hold `values`, and where its pixel
    /// data starts.
    fn file(values: &[&[u8]]) -> (Vec<u8>, u64) {
        let d = Dcm {
            frames: 2,
            total: (8, 4),
            ..Dcm::new(RLE)
        };
        let mut b = d.bytes();
        let at = b
            .windows(4)
            .rposition(|w| w == [0xe0, 0x7f, 0x10, 0x00])
            .unwrap();
        b.truncate(at + 20);
        let first = b.len() as u64;
        for v in values {
            b.extend_from_slice(&[0xfe, 0xff, 0x00, 0xe0]);
            b.extend_from_slice(&u32::try_from(v.len()).unwrap().to_le_bytes());
            b.extend_from_slice(v);
        }
        b.extend_from_slice(&[0xfe, 0xff, 0xdd, 0xe0, 0, 0, 0, 0]);
        (b, first)
    }

    /// The frame index of `bytes`, served at `place` with `version`, by an engine on `page`.
    fn index_via(
        page: &Arc<Page>,
        bytes: Vec<u8>,
        place: &'static str,
        version: &Version,
    ) -> Vec<(u64, u64)> {
        index_within(page, bytes, place, version, &Limits::default())
            .map(|i| i.ranges.clone())
            .unwrap_or_default()
    }

    /// The frame index of `bytes` as [`index_via`], its tables within `limits`.
    fn index_within(
        page: &Arc<Page>,
        bytes: Vec<u8>,
        place: &'static str,
        version: &Version,
        limits: &Limits,
    ) -> std::result::Result<Arc<FrameIndex>, PlanError> {
        let dir = MemDir::new().with("a.dcm", bytes.clone()).unwrap();
        let open_limits = Limits::default();
        let cx = test_cx(&dir, "a.dcm", &open_limits);
        let id = block_on(cx.open("a.dcm")).unwrap();
        let blob = cx.blob(id).unwrap();
        let mut f = block_on(parse_file(&cx, Arc::clone(&blob), None, "a.dcm"))
            .unwrap()
            .unwrap();
        f.blob = id;
        let mem = MemBlob::new(bytes).with_version(version.clone());
        let blobs: Vec<Arc<dyn Blob>> = vec![Arc::new(Placed(mem, place))];
        let shared: Arc<dyn SharedTables> = page.clone();
        let meta = MetaCache::new(1 << 20).with_shared(Some(shared));
        let t = Tables::new(&blobs, &meta, SlideId(1), limits);
        let ids = Ids {
            image: 0,
            level: 0,
            part: 0,
        };
        f.index(&t, ids)
    }

    /// An index another engine gave is held to this engine's table limit before it is decoded:
    /// below the index's weight (two offsets a frame), it fails here as a built one would.
    #[test]
    fn a_shared_index_past_the_table_limit_is_refused() {
        let (a, _) = file(&[&[1; 4], &[2; 12]]);
        let v = Version::Object {
            etag: Arc::from("\"5f3a-1234\""),
            len: a.len() as u64,
        };
        let page = Arc::new(Page::default());
        assert!(!index_via(&page, a.clone(), "http://h/a.dcm", &v).is_empty());
        assert_eq!(*page.1.lock().unwrap(), 1, "given to the page");
        // 2 frames: 2 * 16 + 64 bytes of index
        let tight = Limits {
            tile_table_bytes: ByteSize::bytes(64),
            ..Limits::default()
        };
        match index_within(&page, a, "http://h/a.dcm", &v, &tight) {
            Err(PlanError::Fail(Error::LimitExceeded { .. })) => {}
            Err(PlanError::Fail(e)) => panic!("{e}"),
            Err(_) => panic!("not a failure"),
            Ok(_) => panic!("the page's index was decoded past the table limit"),
        }
    }

    /// Two files of one length, frame count and pixel data start, served with one entity tag
    /// (two URLs of one nginx): each keeps its own index; the same URL again takes it.
    #[test]
    fn same_etag_other_file_keeps_its_own_index() {
        let (a, fa) = file(&[&[1; 4], &[2; 12]]);
        let (b, fb) = file(&[&[3; 12], &[4; 4]]);
        assert_eq!((a.len(), fa), (b.len(), fb));
        let v = Version::Object {
            etag: Arc::from("\"5f3a-1234\""),
            len: a.len() as u64,
        };
        let alone = index_via(&Arc::new(Page::default()), b.clone(), "http://h/b.dcm", &v);
        let page = Arc::new(Page::default());
        let ia = index_via(&page, a.clone(), "http://h/a.dcm", &v);
        let ib = index_via(&page, b, "http://h/b.dcm", &v);
        assert_eq!(ib, alone, "B took A's frame index");
        assert_ne!(ia, ib);
        // a second engine reading A at its URL takes A's index without walking
        assert_eq!(index_via(&page, a, "http://h/a.dcm", &v), ia);
        assert_eq!(*page.1.lock().unwrap(), 2, "A and B given once each");
    }
}
