//! What a driver returns: the description of a slide.
//!
//! Its format ([`Container`]), the codec interface ([`Codec`], [`Decoders`]), the levels
//! ([`LevelSource`], [`Layout`]) and their indexes, the derived levels ([`Synthesize`]) and the
//! data regions ([`DataRegions`]).

use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    ops::Range,
    sync::Arc,
};

use bytes::Bytes;
use smallvec::SmallVec;

use super::{
    ability::Ability,
    buf::BufPool,
    chunk::{Chunk, ChunkKind},
    error::{ChunkAt, CodecName, Result},
    geom::{Extent, Grid, Point, Rect, Region, Size},
    io::{Access, Blob, ProfileId, Version},
    limits::Limits,
    pixel::SampleLayout,
    plan::{PlanError, Tables},
};

/// The file family of a slide.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Container {
    /// TIFF and BigTIFF, with their vendor flavours (Aperio, NDPI, Philips, ...).
    Tiff,
    /// DICOM whole-slide microscopy.
    Dicom,
    /// 3DHISTECH MIRAX.
    Mirax,
    /// Olympus VSI.
    Vsi,
    /// Zeiss CZI.
    Czi,
    /// Philips iSyntax.
    Isyntax,
    /// Hamamatsu VMS and VMU.
    Vms,
    /// KFBio KFB.
    Kfb,
    /// OME-Zarr: images in Zarr arrays.
    Zarr,
}

impl fmt::Display for Container {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Container::Tiff => "TIFF",
            Container::Dicom => "DICOM",
            Container::Mirax => "MIRAX",
            Container::Vsi => "VSI",
            Container::Czi => "CZI",
            Container::Isyntax => "iSyntax",
            Container::Vms => "VMS",
            Container::Kfb => "KFB",
            Container::Zarr => "Zarr",
        })
    }
}

/// How the bytes of one chunk decode: the codec and its parameters, as data. A level lists its
/// codecs; `Loc::codec` picks one per chunk. [`Decoders`] does the work.
///
/// Every variant whose stream declares its own frame size refuses, before decoding, a frame
/// larger than the decode request expects ([`FrameRule`] says what "larger" means for the
/// format), so a few header bytes cannot make a decoder allocate gigabytes.
#[non_exhaustive]
#[derive(Clone)]
pub enum Codec {
    /// A JPEG stream of 8-bit samples. `tables`: shared tables spliced in before the stream
    /// (TIFF `JPEGTables`). `invert`: samples are inverted after decoding (TIFF photometric 0,
    /// white is zero). `overwritten_absent`: a stream whose first bytes are `11` or `ff 11` (an
    /// Aperio scanner overwrote its marker) is not stored: it decodes as [`Chunk::Absent`],
    /// which a level that derives its missing chunks then derives.
    Jpeg {
        tables: Option<Bytes>,
        color: JpegColor,
        invert: bool,
        frame: FrameRule,
        overwritten_absent: bool,
    },
    /// A JPEG stream of any precision, lossless or 12-bit DCT (DICOM), reduced to 8 bits: a
    /// sample `v` becomes `v >> (bits - 8)`, `bits` the smaller of `stored` and the stream's
    /// precision. 8-bit DCT streams decode as [`Codec::Jpeg`].
    JpegDeep {
        color: JpegColor,
        stored: u8,
        frame: FrameRule,
    },
    /// Restart segments of one JPEG image decoded as one frame (NDPI and VMS blocks): the
    /// parts are segments in decode order, joined behind the header template.
    RestartJpeg(Arc<RestartJpeg>),
    /// A JPEG 2000 codestream or JP2 file.
    J2k { color: J2kColor, frame: FrameRule },
    /// JPEG XR as Zeiss CZI stores it: three colour samples, 8-bit, or 16-bit when `wide`
    /// (reduced to the high byte). The frame must be exactly the expected size.
    JpegXr { wide: bool },
    /// TIFF sample codecs: LZW, deflate, PackBits, Zstandard or none, then predictor, bits,
    /// YCbCr and photometric conversion to RGB.
    Samples(Arc<SampleSpec>),
    /// Red, green and blue stored as separate planes (TIFF planar configuration 2): three
    /// parts, each decoded by the inner codec as a grey image, interleaved into RGB. Not
    /// decoded at a reduced scale.
    Planes(Arc<Codec>),
    /// DICOM RLE Lossless: one PackBits segment per component. Only [`SampleLayout::RGB8`].
    DicomRle(SampleLayout),
    /// Zeiss CZI Zstandard: `czi_header` for compression 6 (a header of its own, with the HiLo
    /// byte packing flag), none for compression 5. The samples are then `layout`.
    Zstd { czi_header: bool, layout: RawLayout },
    /// A PNG of exactly the expected size (MIRAX).
    Png,
    /// An uncompressed 24-bit BMP of exactly the expected size (MIRAX).
    Bmp,
    /// Uncompressed samples.
    Raw(RawLayout),
    /// Olympus VSI: JPEG 2000, JPEG, or raw RGB when `raw`, told by each chunk's first bytes.
    Sniff { raw: bool },
    /// A decoder owned by a format: the iSyntax Hulsken decoder.
    Custom(Arc<dyn ChunkDecoder>),
    /// DICOM encapsulated pixel data: the chunk is items (a header of 8 bytes, then the value
    /// of the length it gives) whose values, joined, are a stream of the inner codec. A frame
    /// located by an offset table is a range of items whose bounds the table does not give.
    Items(Arc<Codec>),
    /// A still WebP image of exactly the expected size, without an alpha channel.
    Webp,
    /// Zarr: samples or an image behind byte codecs.
    Packed(Arc<Packed>),
}

/// A chunk of Zarr: what [`Codec::Packed`] decodes. Each step gives the bytes of a chunk of the
/// expected size and a little more at most.
#[derive(Clone)]
pub struct Packed {
    /// The byte codecs, in the order they are undone.
    pub steps: SmallVec<[ByteStep; 2]>,
    /// What the bytes then are.
    pub inner: Codec,
    /// The colours of the chunk, 3 or 1: an image of others, or of more than 8 bits, is an error.
    pub colors: u8,
    /// The value of every sample of a chunk of no bytes: a colour plane that is not stored, while
    /// others of its pixels are.
    pub fill: u8,
}

/// A byte codec of [`Packed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ByteStep {
    /// Zstandard frames.
    Zstd,
    /// Gzip members.
    Gzip,
    /// A CRC-32C behind the bytes, checked.
    Crc32c,
}

impl Packed {
    /// The bytes a pixel of samples that are stored as the decoded tile holds them, 3 (red, green,
    /// blue) or 1 (one plane): undoing the steps decodes them.
    pub(crate) fn plain_samples(&self) -> Option<u8> {
        match self.inner {
            Codec::Raw(RawLayout::Dicom {
                components,
                allocated: 8,
                planar: false,
                ..
            }) => Some(components),
            _ => None,
        }
    }
}

impl Codec {
    /// Samples of 8 bits stored as they are: uncompressed TIFF samples and the raw layouts of
    /// 8-bit samples (CZI BGR, DICOM), not samples of 16 bits narrowed to 8 (TIFF, wide CZI
    /// BGR, DICOM, NGR: its chunks also fan out, [`Decoders::heavy_pixels`]). Their decode is
    /// a copy.
    pub(crate) fn is_uncompressed(&self) -> bool {
        match self {
            Codec::Samples(spec) => spec.compression == 1 && spec.samples.bits == 8,
            Codec::Raw(RawLayout::Bgr { wide }) => !wide,
            Codec::Raw(RawLayout::Dicom { allocated, .. }) => *allocated == 8,
            _ => false,
        }
    }
}

/// How the three components of a JPEG stream are coded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JpegColor {
    /// As the stream says (JFIF and Adobe markers; YCbCr when nothing says otherwise).
    Auto,
    /// R, G, B: no colour transform (TIFF photometric RGB, DICOM RGB).
    Rgb,
    /// Y, Cb, Cr whatever the stream's markers say (DICOM YBR_FULL_422).
    YCbCr,
    /// As the stream's JFIF and Adobe markers say; R, G, B when it has neither (the codec `jpeg` of
    /// Zarr arrays, stored as RGB).
    RgbUnlessMarked,
}

/// How the components of a JPEG 2000 codestream are turned into RGB.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum J2kColor {
    /// As decoded: RGB, or the codestream's own colour transform.
    Rgb,
    /// Y, Cb, Cr without a transform in the codestream: always converted (Aperio 33003).
    YCbCr,
    /// Converted from YCbCr only when the codestream applies no colour transform itself (DICOM
    /// YBR_ICT and YBR_RCT, which some writers store untransformed).
    YCbCrUnlessTransformed,
}

/// What a decoder accepts of the frame size a stream declares, against
/// [`DecodeReq::expect`]: the tolerance of the format. At a reduced decode,
/// "at least `expect`" means at least `expect` divided by 2^`reduce`, rounded down.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrameRule {
    /// The stream declares at most `expect` and decodes to at least it: exactly it (DICOM
    /// frames, MIRAX images, associated images).
    Exact,
    /// TIFF tiles and strips: the stream declares at most this size, the nominal tile (a bottom
    /// strip may be stored whole), and decodes to at least `expect`.
    Within(Size),
    /// Olympus VSI: the stream declares at most `expect`; a smaller frame is kept as it is, an
    /// empty one refused.
    AtMost,
}

/// The header of a JPEG image whose restart segments are stored as chunks (NDPI, VMS).
#[derive(Clone, Debug)]
pub struct RestartJpeg {
    /// The image's header, SOI to the end of the SOS segment, copied for every block.
    pub header: Bytes,
    /// Offset in `header` of the SOF marker, whose frame size each block patches.
    pub sof: usize,
    /// Size of one restart segment in pixels.
    pub segment: Size,
    /// Every block must end with a marker, even a block of one segment (VMS). NDPI decodes a
    /// strip of one segment as it is.
    pub ends_marked: bool,
    /// The level's own scale: its blocks decode at 1/2^`shift` in the DCT (NDPI and VMS levels
    /// at 1/2, 1/4 and 1/8 of a stored image), 0 to 3. `Loc::size` is the block's frame before
    /// that scaling. Such levels take no reduced read on top.
    pub shift: u8,
}

/// A TIFF sample codec: the compression tag and the layout of the samples.
#[derive(Clone, Copy, Debug)]
pub struct SampleSpec {
    /// 1 (none), 5 (LZW), 8 and 32946 (deflate), 32773 (PackBits) or 50000 (Zstandard).
    pub compression: u16,
    pub samples: Samples,
}

/// Layout of uncompressed TIFF samples.
#[derive(Clone, Copy, Debug)]
pub struct Samples {
    pub per_pixel: u16,
    pub bits: u16,
    /// TIFF predictor: 1 none, 2 horizontal differencing.
    pub predictor: u16,
    /// Photometric 0 = white is zero, 1 = black is zero, 2 = RGB, 6 = YCbCr.
    pub photometric: u16,
    /// The YCbCr tags, read for photometric 6.
    pub ycbcr: Ycbcr,
    /// Byte order of 16-bit samples: the file's (`MM`).
    pub big_endian: bool,
}

/// TIFF YCbCr samples (TIFF 6.0 section 21): data units of `H x V` luma samples, then one Cb and
/// one Cr, the tile or strip padded to whole units. `YCbCrPositioning` only says where the chroma
/// sample sits: each one covers its `H x V` pixels (libtiff does the same).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ycbcr {
    /// `YCbCrSubsampling`: luma samples per chroma sample across and down (1, 2 or 4).
    pub subsampling: [u16; 2],
    /// `YCbCrCoefficients`: luma weights of R, G, B.
    pub coefficients: [f32; 3],
    /// `ReferenceBlackWhite`: black and white codes of Y, Cb, Cr.
    pub reference: [f32; 6],
}

/// Uncompressed samples of a chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RawLayout {
    /// Zeiss CZI: B, G, R of 8 bits, or of 16 bits little-endian when `wide` (the high byte
    /// kept, as OpenSlide does). The data is exactly the samples.
    Bgr { wide: bool },
    /// DICOM uncompressed: `components` (1 or 3) of `allocated` bits (8, or 16 little-endian,
    /// keeping their `stored` low bits shifted down to 8), interleaved or `planar`. Bytes past
    /// the frame are ignored.
    Dicom {
        components: u8,
        allocated: u8,
        stored: u8,
        planar: bool,
    },
    /// Hamamatsu NGR (VMU): R, G, B of 16 bits little-endian, each kept as its bits 4 to 11
    /// (shifted right by 4, the low byte), as OpenSlide does. The data is exactly the samples.
    Ngr,
}

/// Decodes chunks for the core. Implemented by `codecs::CodecSet`; the core holds it as
/// `Arc<dyn Decoders>`. What a codec can do is its [`Codec::ability`].
pub trait Decoders: Send + Sync {
    /// Size and layout from the stream header. Allocates nothing proportional to the image.
    fn probe(&self, codec: &Codec, parts: &[Bytes]) -> Result<FrameInfo>;
    fn decode(
        &self,
        codec: &Codec,
        parts: &[Bytes],
        req: &DecodeReq,
        cx: &DecodeCx<'_>,
    ) -> Result<Chunk>;
    /// True when the codec decodes at 1/2^shift natively (JPEG DCT scaling, JPEG 2000 levels).
    fn can_reduce(&self, codec: &Codec, shift: u8) -> bool {
        shift <= codec.ability().reduce
    }
    /// Pixel count from which one chunk is worth a pool hand-off.
    fn heavy_pixels(&self, codec: &Codec) -> u64 {
        codec.ability().heavy_pixels
    }
    fn name(&self, codec: &Codec) -> CodecName {
        codec.ability().name
    }
    /// True when the codec decodes a part of a chunk ([`DecodeReq::region`]) with the pixels of
    /// the whole decode. No other codec is given a region.
    fn decodes_regions(&self, codec: &Codec) -> bool {
        codec.ability().regions.is_some()
    }

    /// What [`RegionDecode::Large`](super::tuning::RegionDecode::Large) takes as worth a part
    /// decode of a chunk of `codec` that [`Self::decodes_regions`].
    fn region_worth(&self, codec: &Codec) -> RegionWorth {
        codec.ability().regions.unwrap_or(RegionWorth::LARGE)
    }
}

/// The chunks a part decode pays for: from `min_pixels`, of which the read paints at most
/// `1 / share` (the part's pixels times `share` at most the chunk's), once `after` reads of the
/// level came before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionWorth {
    pub min_pixels: u64,
    pub share: u64,
    /// 0: the first read of a level may decode a part. More, for a codec whose part costs a good
    /// share of the whole: the first reads of a scan or a viewer, which want the whole chunk
    /// next, then do not decode it twice.
    pub after: usize,
}

impl RegionWorth {
    /// A chunk of at least 1 Mpx (a JPEG XR subblock), a quarter or less of it.
    pub const LARGE: RegionWorth = RegionWorth {
        min_pixels: super::tuning::LARGE_CHUNK_PIXELS,
        share: 4,
        after: 0,
    };
}

/// A decoder owned by a format, for [`Codec::Custom`].
pub trait ChunkDecoder: Send + Sync {
    fn probe(&self, parts: &[Bytes]) -> Result<FrameInfo>;
    fn decode(&self, parts: &[Bytes], req: &DecodeReq, cx: &DecodeCx<'_>) -> Result<Chunk>;
    /// What it can do with its chunks. The executor asks for no reduced decode of them.
    fn ability(&self) -> Ability;
}

/// One decode: at 1/2^`reduce` of the resolution, of a chunk expected to be `expect` pixels at
/// full resolution, which is chunk `at` (for errors).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeReq {
    pub reduce: u8,
    pub expect: Size,
    pub at: ChunkAt,
    /// Only this part of the decoded chunk, in its pixels at 1/2^`reduce`, for a codec that
    /// [`Decoders::decodes_regions`]: the chunk returned holds the region cut to the decoded
    /// picture, the region's corner its pixel (0, 0), each pixel as the whole decode gives it.
    /// `None`: the whole chunk. A part is never cached under the chunk's key.
    pub region: Option<Rect>,
}

/// What a decode borrows from the core: the buffers it fills and the limits it checks.
#[derive(Clone, Copy)]
pub struct DecodeCx<'a> {
    pub bufs: &'a BufPool,
    pub limits: &'a Limits,
}

/// The size and layout a stream declares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameInfo {
    pub size: Size,
    pub layout: SampleLayout,
}

/// Which cache holds a synthesised piece. Composed levels use [`CacheClass::Derived`] so they
/// do not compete with stored tiles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CacheClass {
    Chunks,
    Derived,
}

/// The vendor of a slide, when one is known.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Vendor {
    /// Aperio (Leica Biosystems): SVS.
    Aperio,
    /// Hamamatsu: NDPI, VMS, VMU.
    Hamamatsu,
    /// Philips: TIFF, iSyntax.
    Philips,
    /// Ventana (Roche): BIF.
    Ventana,
    /// Leica: SCN.
    Leica,
    /// Olympus (Evident): VSI.
    Olympus,
    /// Zeiss: CZI.
    Zeiss,
    /// 3DHISTECH: MIRAX.
    ThreeDHistech,
    /// Huron: TIFF.
    Huron,
    /// Trestle: TIFF.
    Trestle,
    /// ARGOS: AVS.
    Argos,
    /// KFBio: KFB.
    Kfbio,
}

impl Vendor {
    /// The vendor's lowercase name, as the Python and JavaScript bindings report it:
    /// `"aperio"`, `"3dhistech"`, ...
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Vendor::Aperio => "aperio",
            Vendor::Hamamatsu => "hamamatsu",
            Vendor::Philips => "philips",
            Vendor::Ventana => "ventana",
            Vendor::Leica => "leica",
            Vendor::Olympus => "olympus",
            Vendor::Zeiss => "zeiss",
            Vendor::ThreeDHistech => "3dhistech",
            Vendor::Huron => "huron",
            Vendor::Trestle => "trestle",
            Vendor::Argos => "argos",
            Vendor::Kfbio => "kfbio",
        }
    }
}

/// Typed metadata beside the OpenSlide property map.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq)]
pub struct Metadata {
    /// The file family.
    pub container: Container,
    /// The scanner's vendor, when known.
    pub vendor: Option<Vendor>,
    /// The name of the reader, as OpenSlide's `openslide.vendor`: `aperio`, `generic-tiff`...
    pub flavor: &'static str,
    /// Microns per level-0 pixel, across and down, when the file gives them.
    pub mpp: Option<(f64, f64)>,
    /// Magnification of the objective (20, 40...), when the file gives it.
    pub objective_power: Option<f64>,
    /// The scanned area in level-0 pixels, when the file gives it.
    pub bounds: Option<Region>,
    /// The colour (red, green, blue) of areas without data in formats without alpha.
    pub background: [u8; 3],
}

/// The place, the driver that opened it, the [`Version`] of every blob, and the slide's own
/// limits. The engine interns it as a [`SlideId`](super::chunk::SlideId).
///
/// These four fields name the slide. The driver is part of it because two drivers may open one file
/// (one tells it by its name): they must never share cached chunks. So are the limits an open
/// tightened: a driver plans and caches by them (Aperio rebuilds a missing tile only within
/// `decode_pixels`, else it paints nothing), so a slide under other limits must not read what one
/// under these cached.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SlideIdentity {
    /// The name of the driver that opened the slide.
    pub driver: &'static str,
    pub location: String,
    pub versions: Vec<Option<Version>>,
    /// The values of the slide's limits (`Limits::values`)
    /// when its open set limits other than the engine's; `None` under the engine's.
    pub limits: Option<[u64; 13]>,
}

/// One scene, Z, channel and time of an image.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Plane {
    /// Scene index.
    pub scene: u16,
    /// Focal plane index.
    pub z: u16,
    /// Channel index.
    pub channel: u16,
    /// Time point index.
    pub time: u16,
}

impl Plane {
    /// The plane of `scene`, `z`, `channel` and `time`.
    #[must_use]
    pub const fn new(scene: u16, z: u16, channel: u16, time: u16) -> Plane {
        Plane {
            scene,
            z,
            channel,
            time,
        }
    }
}

/// Index of [`SlideDesc::blobs`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BlobId(pub u32);

/// Ranges of one chunk, in decode order. One range stays on the stack.
pub type Ranges = SmallVec<[Range<u64>; 1]>;

/// Where a stored chunk's bytes are.
#[derive(Clone, Debug)]
pub struct Loc {
    pub blob: BlobId,
    /// In decode order.
    pub ranges: Ranges,
    /// Index into [`LevelSource::codecs`]: a level holds at most 65,536 codecs.
    pub codec: u16,
    /// Decoded size at reduce 0, checked after decode.
    pub size: Size,
}

/// What a slide is: pure data and a few pure functions. Immutable after open, shared through `Arc`.
pub struct SlideDesc {
    pub identity: SlideIdentity,
    pub meta: Metadata,
    pub properties: BTreeMap<String, String>,
    /// `images[0]` is the main image.
    pub images: Vec<ImageDesc>,
    pub associated: Vec<AssociatedDesc>,
    pub icc: Option<IccSource>,
    pub blobs: Vec<Arc<dyn Blob>>,
    pub profile: ProfileId,
}

/// One image of a slide.
pub struct ImageDesc {
    pub plane: Plane,
    pub layout: SampleLayout,
    /// RGB8 background. Grey and 16-bit backgrounds are revisited with the pixel model.
    pub background: [u8; 3],
    pub levels: Vec<LevelSource>,
}

/// One level: geometry, where its chunks are, and what is missing.
pub struct LevelSource {
    pub extent: Extent,
    pub downsample: f64,
    /// What the public level reports.
    pub tile_hint: Size,
    pub layout: Layout,
    /// [`Loc::codec`] indexes this.
    pub codecs: SmallVec<[Codec; 1]>,
    pub missing: Missing,
    /// `Tiles`, or `Scan` for a format best read in file order.
    pub access: Access,
    /// `None`: the whole level holds data.
    pub regions: Option<Arc<dyn DataRegions>>,
}

/// How a level's chunks are arranged.
pub enum Layout {
    /// A regular grid.
    Grid {
        grid: Grid,
        index: Arc<dyn ChunkIndex>,
    },
    /// Positioned chunks, possibly overlapping. `items` is in paint order: later is on top.
    Placed {
        items: Arc<[Placed]>,
        spatial: SpatialIndex,
        index: Arc<dyn ChunkIndex>,
    },
    /// Pixels computed from other chunks.
    Derived(Arc<dyn Synthesize>),
}

/// One positioned chunk. `dst` is where it paints; `src` is the chunk pixel at `dst`'s top-left.
#[derive(Clone, Copy, Debug)]
pub struct Placed {
    pub dst: Rect,
    pub src: Point,
    pub chunk: u64,
}

/// Items of a placed level, bucketed by where they paint.
///
/// `query` yields item indices in ascending order, which is paint order. Items are filed in buckets
/// of 512 level pixels, as MIRAX files its tiles: a query looks at the buckets it covers, not at
/// every item of the level. The bucket side is chosen for each axis: an item longer than 8 buckets
/// of 512 along an axis is filed along it in buckets 8 times as long, or the next. So every item
/// sits in at most 8 buckets along each axis (64 in all), and each of its sides is at least 1/8 of
/// its bucket's or the bucket is the finest. Items of 64 pixels or more on both sides that do not
/// overlap one another then share a bucket 100 at most, and a query looks at the items it meets and
/// at most 100 more per bucket on its edge, in each grid in use (one list of large items, copied
/// and scanned by every query, made each read of a crafted slide cost time and memory linear in its
/// tiles; one bucket side for both axes put millions of thin items in one bucket).
#[derive(Clone)]
pub struct SpatialIndex {
    items: Arc<[Placed]>,
    /// One map of buckets per pair of grids of [`SHIFTS`] (x, y), at `x * SHIFTS.len() + y`.
    grids: Arc<[Buckets]>,
}

/// The buckets of one pair of grids: the items filed in each, ascending.
type Buckets = HashMap<(i64, i64), Vec<usize>>;

/// First and last bucket along one axis, both included.
type Span = (i64, i64);

/// The grids along one axis, as the side of their buckets in level pixels, a power of two: 512
/// to 2^30. A side of the largest length (2^32 - 1) sits in at most 5 buckets of the last.
const SHIFTS: [u32; 8] = [9, 12, 15, 18, 21, 24, 27, 30];

/// Pairs of grids, one along each axis.
const PAIRS: usize = SHIFTS.len() * SHIFTS.len();

/// The most buckets one item is filed in along one axis. A longer item goes to the next
/// coarser grid along that axis, so an item from a hostile file cannot make the index allocate
/// per bucket it covers: 64 buckets an item at most.
const AXIS_BUCKETS: u64 = 8;

/// First and last bucket of side `2^shift` along one axis of `len` pixels from `at`. `None`
/// when empty. The far edge stops at `i64::MAX`, as [`Rect::intersect`] stops it: an item and
/// a window that meet past it both end in the last bucket.
fn bucket_span(at: i64, len: u32, shift: u32) -> Option<Span> {
    let last = at.saturating_add(i64::from(len.checked_sub(1)?));
    Some((at >> shift, last >> shift))
}

/// Buckets between `a` and `b`, both included (`a <= b`).
fn buckets_between((a, b): Span) -> u64 {
    b.abs_diff(a).saturating_add(1)
}

/// Where one side of an item is filed: the finest grid of [`SHIFTS`] (its index) in which the
/// side spans at most [`AXIS_BUCKETS`] buckets, and its first and last bucket there. `None`
/// when empty.
fn filed_along(at: i64, len: u32) -> Option<(usize, Span)> {
    SHIFTS.iter().enumerate().find_map(|(g, &shift)| {
        let span = bucket_span(at, len, shift)?;
        (buckets_between(span) <= AXIS_BUCKETS).then_some((g, span))
    })
}

/// Where `item` is filed: its pair of grids (index in [`SpatialIndex::grids`]) and its buckets
/// there as (first, last) along x and y. `None` for an empty item: not filed at all.
fn filed(item: &Placed) -> Option<(usize, Span, Span)> {
    let (gx, xs) = filed_along(item.dst.x, item.dst.w)?;
    let (gy, ys) = filed_along(item.dst.y, item.dst.h)?;
    Some((gx * SHIFTS.len() + gy, xs, ys))
}

/// Bytes of one bucket at most: its map slot (key, list, control byte) in a table at most 8/7
/// full, up to twice the slots it needs (powers of two) and the old table alive while it grows
/// (4 slots in all), and its list's first allocation (4 indices) with the allocator's header.
const BUCKET_BYTES: u64 =
    4 * (size_of::<(i64, i64)>() + size_of::<Vec<usize>>() + 1) as u64 + 4 * 8 + 16;

/// Bytes of one entry of a bucket's list at most: the list grows by doubling, and the old
/// buffer lives while the new one is filled (3 indices).
const ENTRY_BYTES: u64 = 3 * size_of::<usize>() as u64;

/// Bytes of the maps of every index, whatever it holds: [`PAIRS`] empty maps, made in a list
/// and copied to the index's `Arc` (its two counts), both alive during the copy (6 KB
/// at its peak, 3 KB kept).
const MAPS_BYTES: u64 = 2 * (PAIRS * size_of::<Buckets>()) as u64 + 2 * size_of::<usize>() as u64;

impl SpatialIndex {
    /// Bytes [`SpatialIndex::new`] takes at most for `items`, counted with the arithmetic that
    /// files them, and its maps. An item sits in up to 64 buckets, its sides read from the file:
    /// a driver charges this to [`Limits::tile_table_bytes`](super::limits::Limits) before it
    /// builds the index, so a few bytes of a crafted file cannot make it fill memory.
    #[must_use]
    pub(crate) fn bytes_for(items: &[Placed]) -> u64 {
        // per pair of grids: the entries, and the buckets met, from first to last along each axis
        let mut entries = [0u64; PAIRS];
        let mut met: [Option<(Span, Span)>; PAIRS] = [None; PAIRS];
        for (g, xs, ys) in items.iter().filter_map(filed) {
            // `g` is below PAIRS, the length of both arrays
            entries[g] += buckets_between(xs) * buckets_between(ys);
            met[g] = Some(match met[g] {
                None => (xs, ys),
                Some((mx, my)) => (
                    (mx.0.min(xs.0), mx.1.max(xs.1)),
                    (my.0.min(ys.0), my.1.max(ys.1)),
                ),
            });
        }
        entries.iter().zip(met).fold(MAPS_BYTES, |sum, (&n, m)| {
            // a bucket holds one entry at least, and lies between the first and last met
            let buckets = m.map_or(0, |(xs, ys)| {
                n.min(buckets_between(xs).saturating_mul(buckets_between(ys)))
            });
            sum.saturating_add(buckets.saturating_mul(BUCKET_BYTES))
                .saturating_add(n.saturating_mul(ENTRY_BYTES))
        })
    }

    /// An index of `items`, in their paint order.
    #[must_use]
    pub fn new(items: Arc<[Placed]>) -> SpatialIndex {
        let mut grids: Vec<Buckets> = (0..PAIRS).map(|_| HashMap::new()).collect();
        for (i, item) in items.iter().enumerate() {
            let Some((g, xs, ys)) = filed(item) else {
                continue;
            };
            for by in ys.0..=ys.1 {
                for bx in xs.0..=xs.1 {
                    grids[g].entry((bx, by)).or_default().push(i);
                }
            }
        }
        SpatialIndex {
            items,
            grids: grids.into(),
        }
    }

    /// Indices of items whose destination meets `rect`, in ascending order. The query looks at
    /// the entries of the buckets `rect` covers, `most` at most: past it, `Err` with how many
    /// it had met, and nothing more is gathered. Items piled in one bucket (positions from a
    /// file) cannot make a small read look at millions of them.
    ///
    /// # Errors
    ///
    /// The buckets `rect` covers hold more than `most` entries.
    pub fn query(&self, rect: Rect, most: u64) -> Result<impl Iterator<Item = usize> + '_, u64> {
        let filed = self.filed_under(rect, most)?;
        Ok(filed.into_iter().filter(move |&i| {
            self.items
                .get(i)
                .is_some_and(|item| item.dst.intersect(&rect).is_some())
        }))
    }

    /// Items filed in the buckets `rect` covers, in every pair of grids: ascending, each once.
    /// A query looks at these and no other item. `Err` with the entries met once they pass
    /// `most`, before they are copied.
    fn filed_under(&self, rect: Rect, most: u64) -> Result<Vec<usize>, u64> {
        let mut hits: Vec<usize> = Vec::new();
        let mut met = 0u64;
        let mut take = |hits: &mut Vec<usize>, list: &[usize]| {
            met = met.saturating_add(list.len() as u64);
            if met > most {
                return Err(met);
            }
            hits.extend_from_slice(list);
            Ok(())
        };
        for (g, grid) in self.grids.iter().enumerate() {
            if grid.is_empty() {
                continue;
            }
            let (Some(&sx), Some(&sy)) =
                (SHIFTS.get(g / SHIFTS.len()), SHIFTS.get(g % SHIFTS.len()))
            else {
                continue;
            };
            let Some((xs, ys)) =
                bucket_span(rect.x, rect.w, sx).zip(bucket_span(rect.y, rect.h, sy))
            else {
                return Ok(Vec::new());
            };
            let covered = buckets_between(xs).saturating_mul(buckets_between(ys));
            if covered > grid.len() as u64 {
                // a window wider than the slide: walk the buckets that exist instead
                for (&(bx, by), list) in grid {
                    if (xs.0..=xs.1).contains(&bx) && (ys.0..=ys.1).contains(&by) {
                        take(&mut hits, list)?;
                    }
                }
            } else {
                for by in ys.0..=ys.1 {
                    for bx in xs.0..=xs.1 {
                        if let Some(list) = grid.get(&(bx, by)) {
                            take(&mut hits, list)?;
                        }
                    }
                }
            }
        }
        hits.sort_unstable();
        hits.dedup();
        Ok(hits)
    }

    /// How many items a query of `rect` looks at (tests: a read costs what it covers).
    #[cfg(test)]
    pub(crate) fn looked_at(&self, rect: Rect) -> usize {
        self.filed_under(rect, u64::MAX).map_or(0, |v| v.len())
    }

    /// How many entries a query of `rect` meets, an item once in each bucket it is filed in
    /// (tests: what [`SpatialIndex::query`] counts against its `most`).
    #[cfg(test)]
    pub(crate) fn entries_under(&self, rect: Rect) -> u64 {
        match self.filed_under(rect, 0) {
            Ok(_) => 0,
            Err(_) => {
                let mut lo = 1u64;
                let mut hi = u64::MAX;
                // the least `most` that passes is the count
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    if self.filed_under(rect, mid).is_ok() {
                        hi = mid;
                    } else {
                        lo = mid + 1;
                    }
                }
                lo
            }
        }
    }
}

/// A chunk the file does not store.
pub enum Missing {
    /// Paint nothing.
    Background,
    /// Paint nothing, and refuse a reduced read of a window holding such a chunk
    /// (`InvalidRequest::Reduce`): the caller reads the window whole, as Aperio's
    /// reduced plans do for its level 0, which has nothing finer to rebuild from.
    BackgroundNoReduce,
    /// Rebuild the chunk from other pixels (Aperio: the next finer level). A reduced read of
    /// a window holding a chunk not stored is refused as for `BackgroundNoReduce`.
    Derive(Arc<dyn Synthesize>),
}

/// Where chunks' bytes are. Pure. Lazy tables are reached through [`Tables`].
pub trait ChunkIndex: Send + Sync {
    /// Locates every chunk of one read, pushing one entry per chunk.
    ///
    /// `None`: the chunk is not stored, and [`LevelSource::missing`] applies. When table bytes
    /// are missing, one [`PlanError::Need`] names all of them.
    ///
    /// # Errors
    ///
    /// Table bytes are missing, or the index cannot describe a chunk.
    fn locate_many(
        &self,
        chunks: &[u64],
        t: &Tables<'_>,
        out: &mut Vec<Option<Loc>>,
    ) -> std::result::Result<(), PlanError>;

    /// Refuses a read of `rect` of a grid level that would ask too much of the storage, before
    /// anything is asked of it. `grid` is the level's at the resolution of `rect`. An index that
    /// refuses does it by arithmetic on the grid: no table, no I/O.
    ///
    /// # Errors
    ///
    /// The read is refused. None is by default.
    fn check_read(&self, grid: &Grid, rect: Rect) -> Result<()> {
        let _ = (grid, rect);
        Ok(())
    }

    /// The codec and the size of `chunk`, those of its [`Loc`], for an index that knows them
    /// without looking for its bytes, which takes long. A read then counts a chunk that another
    /// read makes without looking for it. `None` (the default): the read locates the chunk.
    fn sized(&self, chunk: u64) -> Option<(u16, Size)> {
        let _ = chunk;
        None
    }

    /// Where item `item` of a placed level paints in a read decoded at 1/2^`shift`, in the
    /// pixels of that read, with the rounding of the format's reduced read. Pure, no
    /// tables. `None` (the default): the level takes no reduced read. The answer is the same
    /// for every item of a level (`can_reduce` asks the first item); a read touching an item
    /// answered `None` is refused.
    fn reduced_item(&self, item: &Placed, shift: u8) -> Option<Rect> {
        let _ = (item, shift);
        None
    }
}

/// Computes pixels from other chunks. One trait for iSyntax regions, composed levels and
/// rebuilt tiles.
pub trait Synthesize: Send + Sync {
    /// Cuts `rect` into the pieces produced one at a time.
    fn pieces(&self, rect: Rect, out: &mut Vec<Rect>);
    /// How a piece is cached.
    fn key(&self, piece: Rect) -> DerivedKey;
    /// Separates cache entries of different option sets. 0 unless options change pixels.
    fn variant(&self) -> u32 {
        0
    }
    /// Which cache holds the pieces.
    fn cache(&self) -> CacheClass {
        CacheClass::Chunks
    }
    /// What a piece is made from. Pure. Called only for pieces this read must produce.
    ///
    /// # Errors
    ///
    /// Table bytes are missing, or the piece has no description.
    fn inputs(&self, piece: Rect, t: &Tables<'_>) -> std::result::Result<Vec<Input>, PlanError>;
    /// Pure CPU. `got[i]` is the decoded form of `inputs()[i]`.
    ///
    /// # Errors
    ///
    /// The piece cannot be composed from `got`.
    fn compose(&self, piece: Rect, got: &[Arc<Chunk>], cx: &DecodeCx<'_>) -> Result<Chunk>;
}

/// How a synthesised piece is cached.
pub enum DerivedKey {
    /// A grid cell: `ChunkKind::Derived`, index = this value.
    Chunk(u64),
    /// The rectangle itself: `ChunkKind::Region`, packed by the core.
    Region,
    /// Not cached.
    Uncached,
}

/// One input of a synthesised piece.
pub enum Input {
    /// A stored chunk of `level` of the same image.
    Stored {
        level: u16,
        kind: ChunkKind,
        index: u64,
        loc: Loc,
    },
    /// A rectangle of another level, produced by a nested read. With `alpha`, an RGB8 level is
    /// read as RGBA: alpha 0 (colour 0) where that level has no data, 255 elsewhere, so a
    /// compose can leave out what is not there.
    ///
    /// With `reduce` above 0, `rect` is in the level's pixels divided by 2^`reduce` and its
    /// chunks are decoded at that scale, as `ReadRequest::with_reduce` reads. A level that refuses
    /// such a read (its codecs do not decode reduced, or a chunk of the rectangle is missing
    /// and rebuilt) gives [`Chunk::Absent`] instead of failing the piece.
    ///
    /// With `fallback`, the input is read only when the input just before it is a reduced read
    /// that was refused; otherwise it is [`Chunk::Absent`] and nothing is read. A piece that
    /// prefers a reduced read lists it, then the same pixels read whole with `fallback`.
    Read {
        level: u16,
        rect: Rect,
        alpha: bool,
        reduce: u8,
        fallback: bool,
    },
}

/// The rectangles of a level that hold data. Pure.
pub trait DataRegions: Send + Sync {
    /// Level pixels, unclipped.
    ///
    /// # Errors
    ///
    /// Table bytes are missing, or the regions cannot be described.
    fn regions(&self, t: &Tables<'_>) -> std::result::Result<Vec<Region>, PlanError>;
}

/// An associated image: one level, read whole, not cached.
pub struct AssociatedDesc {
    pub name: String,
    pub source: LevelSource,
}

/// Where an ICC profile's bytes are.
pub enum IccSource {
    Range { blob: BlobId, range: Range<u64> },
    Bytes(Bytes),
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use std::collections::HashMap;

    use super::{BUCKET_BYTES, ENTRY_BYTES, MAPS_BYTES, Placed, SpatialIndex};
    use crate::core::{
        geom::{Point, Rect},
        test_rng::Rng,
    };

    /// The bucketed query returns what a scan of every item returns, in the same order:
    /// negative and huge coordinates, items over many buckets, empty items and windows.
    #[test]
    fn spatial_query_matches_a_scan() {
        let mut rng = Rng::new(11);
        let mut items = Vec::new();
        for i in 0..600u64 {
            let far = i % 50 == 0;
            let x = if far {
                i64::MAX - rng.below(4000) as i64
            } else {
                rng.range_i64(-3000, 9000)
            };
            let y = rng.range_i64(-3000, 9000);
            let (w, h) = if i % 37 == 0 {
                (40_000, 30_000)
            } else if i % 53 == 0 {
                (u32::MAX, 3)
            } else {
                (rng.below(700) as u32, rng.below(700) as u32)
            };
            items.push(Placed {
                dst: Rect { x, y, w, h },
                src: Point::default(),
                chunk: i,
            });
        }
        let items: Arc<[Placed]> = items.into();
        let index = SpatialIndex::new(Arc::clone(&items));
        for _ in 0..400 {
            let rect = Rect {
                x: rng.range_i64(-5000, 12_000),
                y: rng.range_i64(-5000, 12_000),
                w: rng.below(5000) as u32,
                h: rng.below(5000) as u32,
            };
            let scan: Vec<usize> = items
                .iter()
                .enumerate()
                .filter(|(_, it)| !it.dst.is_empty() && it.dst.intersect(&rect).is_some())
                .map(|(i, _)| i)
                .collect();
            let got: Vec<usize> = index.query(rect, u64::MAX).unwrap().collect();
            assert_eq!(got, scan, "{rect:?}");
        }
        let whole = Rect {
            x: i64::MIN / 2,
            y: i64::MIN / 2,
            w: u32::MAX,
            h: u32::MAX,
        };
        let scan = items
            .iter()
            .filter(|it| !it.dst.is_empty() && it.dst.intersect(&whole).is_some())
            .count();
        assert_eq!(index.query(whole, u64::MAX).unwrap().count(), scan);
    }

    /// A window over more buckets than the index has walks the buckets that exist. It still
    /// finds the items of its first and last bucket column and row, and none past them.
    #[test]
    fn a_window_over_more_buckets_than_exist_keeps_its_edges() {
        let item = |x: i64, y: i64, chunk: u64| Placed {
            dst: Rect { x, y, w: 8, h: 8 },
            src: Point::default(),
            chunk,
        };
        let items: Arc<[Placed]> = Arc::from([
            item(-10, -10, 0),   // bucket (-1, -1): first column and row
            item(1100, 20, 1),   // bucket (2, 0): last column
            item(20, 1100, 2),   // bucket (0, 2): last row
            item(1100, 1100, 3), // bucket (2, 2): last column and row
            item(1600, 20, 4),   // bucket (3, 0): past the window
            item(20, -600, 5),   // bucket (0, -2): above the window
        ]);
        let index = SpatialIndex::new(Arc::clone(&items));
        // both windows cover buckets -1..=2 on each axis: 16, more than exist
        assert!(index.grids[0].len() < 16);
        // the second ends inside the items of its last column and row
        for rect in [Rect::new(-5, -5, 1150, 1150), Rect::new(-3, -3, 1105, 1105)] {
            let scan: Vec<usize> = items
                .iter()
                .enumerate()
                .filter(|(_, it)| it.dst.intersect(&rect).is_some())
                .map(|(i, _)| i)
                .collect();
            assert_eq!(scan, [0, 1, 2, 3], "{rect:?}");
            assert_eq!(
                index.query(rect, u64::MAX).unwrap().collect::<Vec<_>>(),
                scan,
                "{rect:?}"
            );
        }
    }

    /// `bytes_for` counts what `new` files, from the same arithmetic: every bucket made and
    /// every entry of it, and the items over too many buckets. Items of 256 to 4,097 pixels,
    /// on and off the bucket grid, far, empty: an item of 4,096 pixels on the grid sits in 64
    /// buckets, one of 1,024 off it in 9.
    #[test]
    fn index_bytes_count_its_buckets_and_entries() {
        let mut rng = Rng::new(5);
        for side in [256u32, 512, 1024, 4096, 4097] {
            let mut items = Vec::new();
            for i in 0..300u64 {
                let x = if i % 97 == 0 {
                    i64::MAX - 10
                } else {
                    rng.range_i64(-20_000, 20_000)
                };
                let (w, h) = if i % 41 == 0 { (0, side) } else { (side, side) };
                items.push(Placed {
                    dst: Rect::new(x, rng.range_i64(-20_000, 20_000), w, h),
                    src: Point::default(),
                    chunk: i,
                });
            }
            let counted = SpatialIndex::bytes_for(&items);
            let index = SpatialIndex::new(items.into());
            let buckets: usize = index.grids.iter().map(HashMap::len).sum();
            let entries: usize = index
                .grids
                .iter()
                .flat_map(HashMap::values)
                .map(Vec::len)
                .sum();
            let floor = MAPS_BYTES + buckets as u64 * BUCKET_BYTES + entries as u64 * ENTRY_BYTES;
            assert!(counted >= floor, "side {side}: {counted} < {floor}");
            // bounded by the entries: never more than one bucket an entry
            let roof = MAPS_BYTES + entries as u64 * (BUCKET_BYTES + ENTRY_BYTES);
            assert!(counted <= roof, "side {side}: {counted} > {roof}");
        }
        let one = |at: i64, side: u32| {
            SpatialIndex::bytes_for(&[Placed {
                dst: Rect::new(at, at, side, side),
                src: Point::default(),
                chunk: 0,
            }])
        };
        assert_eq!(one(0, 4096), MAPS_BYTES + 64 * (BUCKET_BYTES + ENTRY_BYTES));
        assert_eq!(
            one(100, 1024),
            MAPS_BYTES + 9 * (BUCKET_BYTES + ENTRY_BYTES)
        );
        // over 64 buckets: in 2 x 2 buckets of 4,096 pixels; the largest in 4 x 4 of 2^30
        assert_eq!(
            one(100, 4096),
            MAPS_BYTES + 4 * (BUCKET_BYTES + ENTRY_BYTES)
        );
        assert_eq!(one(0, 8192), MAPS_BYTES + 4 * (BUCKET_BYTES + ENTRY_BYTES));
        assert_eq!(
            one(0, u32::MAX),
            MAPS_BYTES + 16 * (BUCKET_BYTES + ENTRY_BYTES)
        );
        assert_eq!(
            one(i64::MAX - 10, u32::MAX),
            MAPS_BYTES + BUCKET_BYTES + ENTRY_BYTES
        );
    }

    /// Every index holds its maps, whatever its items: an index of none is charged them, the list
    /// they are made in and the `Arc` they are copied to, both alive during the copy (6 KB at its
    /// peak, 3 KB kept). Items with no pixels are filed nowhere and charged nothing more.
    #[test]
    fn an_index_is_charged_its_maps() {
        let kept = size_of_val(&*SpatialIndex::new(Arc::from([])).grids) as u64;
        assert_eq!(kept, 64 * size_of::<super::Buckets>() as u64);
        // the list and the `Arc`, with its two counts
        assert!(
            MAPS_BYTES >= 2 * kept + 2 * size_of::<usize>() as u64,
            "{MAPS_BYTES}"
        );
        assert_eq!(SpatialIndex::bytes_for(&[]), MAPS_BYTES);
        let empty: Vec<Placed> = (0..1000u64)
            .map(|i| Placed {
                dst: Rect::new(0, 0, 0, 7),
                src: Point::default(),
                chunk: i,
            })
            .collect();
        assert_eq!(SpatialIndex::bytes_for(&empty), MAPS_BYTES);
        let held = held_bytes(&SpatialIndex::new(empty.into()));
        assert!(held <= MAPS_BYTES, "{held}");
    }

    /// A query stops once it has met `most` entries, before it copies them: 300,000 items
    /// piled in one bucket (positions from a file) and a small window beside them, meeting none.
    /// Under a `most` below the pile the query fails at once, at its first bucket; with room it
    /// looks at all of them and finds none.
    #[test]
    fn a_query_beside_a_pile_stops_at_its_bound() {
        let n = 300_000u64;
        let items: Arc<[Placed]> = (0..n)
            .map(|i| Placed {
                dst: Rect::new(0, 0, 16, 16),
                src: Point::default(),
                chunk: i,
            })
            .chain(std::iter::once(Placed {
                dst: Rect::new(4096, 0, 16, 16),
                src: Point::default(),
                chunk: n,
            }))
            .collect();
        let index = SpatialIndex::new(Arc::clone(&items));
        let beside = Rect::new(100, 100, 64, 64);
        assert_eq!(index.entries_under(beside), n);
        assert_eq!(index.query(beside, 1 << 16).err(), Some(n));
        assert_eq!(index.query(beside, n - 1).err(), Some(n));
        assert_eq!(index.query(beside, n).unwrap().count(), 0);
        // away from the pile: one entry, under any bound
        let far = Rect::new(4100, 0, 8, 8);
        assert_eq!(
            index.query(far, 1).unwrap().collect::<Vec<_>>(),
            [n as usize]
        );
        assert_eq!(index.query(far, 0).err(), Some(1));
        // an empty window meets nothing
        assert_eq!(index.query(Rect::new(0, 0, 0, 5), 0).unwrap().count(), 0);
    }

    /// Items over 64 buckets of 512 pixels sit in a coarser grid, so a small window looks at
    /// the few items over it, not at all of them: 200 x 200 tiles of 8,192 pixels (the
    /// a probe: each 256-pixel read of 2,000 x 2,000 such tiles
    /// copied and tested all 4 M of them, 112 ms and 32 MB a read).
    #[test]
    fn a_window_looks_only_at_the_items_over_it() {
        let (n, side) = (200i64, 8192u32);
        let items: Arc<[Placed]> = (0..n * n)
            .map(|i| Placed {
                dst: Rect::new(i % n * i64::from(side), i / n * i64::from(side), side, side),
                src: Point::default(),
                chunk: i as u64,
            })
            .collect();
        let index = SpatialIndex::new(Arc::clone(&items));
        let mut rng = Rng::new(3);
        let far = n * i64::from(side);
        for _ in 0..200 {
            let rect = Rect::new(rng.range_i64(-300, far), rng.range_i64(-300, far), 256, 256);
            // a tile of 8,192 pixels fills 2 x 2 buckets of 4,096, and a window of 256 meets
            // at most 2 x 2 of them
            assert!(
                index.looked_at(rect) <= 4,
                "{rect:?}: {}",
                index.looked_at(rect)
            );
            let scan: Vec<usize> = items
                .iter()
                .enumerate()
                .filter(|(_, it)| it.dst.intersect(&rect).is_some())
                .map(|(i, _)| i)
                .collect();
            assert_eq!(
                index.query(rect, u64::MAX).unwrap().collect::<Vec<_>>(),
                scan,
                "{rect:?}"
            );
        }
    }

    /// Thin items sit in buckets near their size along each axis, so a small window looks at a
    /// few rows, not at the level: rows of (2^30 + 16) x 16 pixels
    /// (with one bucket side for both axes they sat in buckets 2^27 pixels high, and a 256-pixel
    /// window looked at all 100,000; a 218-byte Trestle held 2.9 M of them).
    #[test]
    fn thin_items_stay_in_small_buckets() {
        let rows = 100_000i64;
        let thin: Arc<[Placed]> = (0..rows)
            .map(|r| Placed {
                dst: Rect::new(0, r * 16, (1 << 30) + 16, 16),
                src: Point::default(),
                chunk: r as u64,
            })
            .collect();
        let index = SpatialIndex::new(Arc::clone(&thin));
        let mut rng = Rng::new(17);
        for _ in 0..200 {
            let rect = Rect::new(
                rng.range_i64(-300, 1 << 31),
                rng.range_i64(-300, rows * 16),
                256,
                256,
            );
            // 32 rows a bucket of 512 high; a window of 256 meets 2 buckets along y, and the
            // rows sit in the same 2 buckets of 2^30 along x
            assert!(
                index.looked_at(rect) <= 2 * 32,
                "{rect:?}: {}",
                index.looked_at(rect)
            );
            let scan: Vec<usize> = thin
                .iter()
                .enumerate()
                .filter(|(_, it)| it.dst.intersect(&rect).is_some())
                .map(|(i, _)| i)
                .collect();
            assert_eq!(
                index.query(rect, u64::MAX).unwrap().collect::<Vec<_>>(),
                scan,
                "{rect:?}"
            );
        }
    }

    /// A coordinate for the brute-force test: near the ends of `i64`, random, near multiples
    /// of bucket sides, or small.
    fn any_coord(rng: &mut Rng) -> i64 {
        match rng.below(8) {
            0 => i64::MIN + rng.below(1 << 33) as i64,
            1 => i64::MAX - rng.below(1 << 33) as i64,
            2 => rng.next_u64() as i64,
            3 | 4 => rng.range_i64(-8, 8) * (1i64 << 30) + rng.range_i64(-1000, 1000),
            5 => rng.range_i64(-8, 8) * (1i64 << rng.below(31)) + rng.range_i64(-3, 3),
            _ => rng.range_i64(-3000, 9000),
        }
    }

    /// A side for the brute-force test: empty, bucket edges, the largest, powers of two, random.
    fn any_len(rng: &mut Rng) -> u32 {
        match rng.below(10) {
            0 => 0,
            1 => [1, 7, 8, 63, 64, 511, 512, 513, 4095, 4096, 4097][rng.below(11) as usize],
            2 => u32::MAX - rng.below(3) as u32,
            3 => {
                let k = rng.below(32) as u32;
                (1u32 << k)
                    .wrapping_add(rng.below(3) as u32)
                    .wrapping_sub(1)
                    .max(1)
            }
            4 => rng.next_u64() as u32,
            5 => rng.below(70_000) as u32,
            _ => rng.below(700) as u32,
        }
    }

    /// Bytes the index really holds: table slots (hashbrown: a power of two of cap * 8/7, key,
    /// list and control byte) and list buffers.
    fn held_bytes(index: &SpatialIndex) -> u64 {
        let maps = size_of_val(&*index.grids) as u64 + 16;
        maps + index
            .grids
            .iter()
            .map(|g| {
                let slots = if g.capacity() == 0 {
                    0
                } else {
                    (g.capacity() as u64 * 8).div_ceil(7).next_power_of_two()
                };
                let table = slots * (size_of::<((i64, i64), Vec<usize>)>() as u64 + 1);
                let lists: u64 = g.values().map(|v| v.capacity() as u64 * 8).sum();
                table + lists
            })
            .sum::<u64>()
    }

    /// `query` equals a scan of every item, in the same order, over hostile coordinates and
    /// sides (both independent, so thin items too), a third of the seeds with rows of thin
    /// items; every non-empty item is filed in at most 8 buckets along each axis, each side at
    /// least 1/8 of its bucket's or in the finest; the charge covers what the index holds (with
    /// thin rows and the per-axis bounds).
    #[test]
    fn query_matches_brute_force_on_hostile_items() {
        for seed in 0..400u64 {
            let mut rng = Rng::new(1000 + seed);
            let n = 1 + rng.below(300) as usize;
            let rows_at = any_coord(&mut rng);
            let items: Arc<[Placed]> = (0..n)
                .map(|i| {
                    let dst = if seed % 3 == 0 && i % 2 == 0 {
                        let r = i as i64 / 2;
                        Rect::new(
                            rows_at,
                            (r * 16).saturating_add(rows_at),
                            (1 << 30) + 16,
                            16,
                        )
                    } else {
                        Rect {
                            x: any_coord(&mut rng),
                            y: any_coord(&mut rng),
                            w: any_len(&mut rng),
                            h: any_len(&mut rng),
                        }
                    };
                    Placed {
                        dst,
                        src: Point::default(),
                        chunk: i as u64,
                    }
                })
                .collect();
            let index = SpatialIndex::new(Arc::clone(&items));
            for (i, it) in items.iter().enumerate() {
                let along = [
                    super::filed_along(it.dst.x, it.dst.w),
                    super::filed_along(it.dst.y, it.dst.h),
                ];
                assert_eq!(super::filed(it).is_some(), !it.dst.is_empty(), "{seed} {i}");
                for (side, f) in [it.dst.w, it.dst.h].into_iter().zip(along) {
                    let Some((g, span)) = f else {
                        assert_eq!(side, 0, "{seed} {i} {:?}", it.dst);
                        continue;
                    };
                    assert!(super::buckets_between(span) <= 8, "{seed} {i} {:?}", it.dst);
                    assert!(
                        g == 0 || u64::from(side) * 8 >= 1u64 << super::SHIFTS[g],
                        "{seed} {i} {:?}",
                        it.dst
                    );
                }
            }
            let counted = SpatialIndex::bytes_for(&items);
            let held = held_bytes(&index);
            assert!(
                counted >= held,
                "seed {seed}: counted {counted} < held {held}"
            );
            for w in 0..300 {
                // near an item half the time
                let rect = if w % 2 == 0 {
                    let it = items[rng.below(n as u64) as usize].dst;
                    Rect {
                        x: it.x.saturating_add(rng.range_i64(-600, 600)),
                        y: it.y.saturating_add(rng.range_i64(-600, 600)),
                        w: any_len(&mut rng),
                        h: any_len(&mut rng),
                    }
                } else {
                    Rect {
                        x: any_coord(&mut rng),
                        y: any_coord(&mut rng),
                        w: any_len(&mut rng),
                        h: any_len(&mut rng),
                    }
                };
                let scan: Vec<usize> = items
                    .iter()
                    .enumerate()
                    .filter(|(_, it)| it.dst.intersect(&rect).is_some())
                    .map(|(i, _)| i)
                    .collect();
                let got: Vec<usize> = index.query(rect, u64::MAX).unwrap().collect();
                assert_eq!(got, scan, "seed {seed} window {rect:?}");
            }
        }
    }

    #[test]
    fn vendor_names_are_lowercase_and_3dhistech_keeps_its_digit() {
        use super::Vendor;
        let all = [
            Vendor::Aperio,
            Vendor::Hamamatsu,
            Vendor::Philips,
            Vendor::Ventana,
            Vendor::Leica,
            Vendor::Olympus,
            Vendor::Zeiss,
            Vendor::ThreeDHistech,
            Vendor::Huron,
            Vendor::Trestle,
            Vendor::Argos,
            Vendor::Kfbio,
        ];
        for v in all {
            let want = match v {
                Vendor::ThreeDHistech => "3dhistech".to_owned(),
                other => format!("{other:?}").to_lowercase(),
            };
            assert_eq!(v.name(), want);
        }
    }
}
