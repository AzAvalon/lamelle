# DICOM VL Whole Slide Microscopy Image

| | |
|---|---|
| Format | One series of DICOM Part-10 files; each file is one multi-frame image (a pyramid level, a part of one, or an associated image); frames are tiles, native RGB or encapsulated JPEG / JPEG Lossless / JPEG 2000 / RLE Lossless |
| File extensions | `.dcm` (none required; detection is by content) |
| Vendor / scanners | Vendor-neutral standard (DICOM Supplement 145); written natively by several scanners and by converters |
| lamelle | `Container::Dicom` (no vendor), reader in [`crates/lamelle-core/src/formats/dicom/`](../crates/lamelle-core/src/formats/dicom/) |
| Support | RGB (3 samples) or MONOCHROME2 grey (1 sample, shown as RGB), 8-bit, or 16-bit allocated unsigned reduced to 8 bits (native and JPEG frames); Explicit and Implicit VR Little Endian; native, JPEG Baseline / Extended (8 and 12-bit), JPEG Lossless, JPEG 2000, HTJ2K, RLE Lossless (8-bit RGB) frames; TILED_FULL and TILED_SPARSE; concatenations; label / overview / thumbnail. `Error::Unsupported`: any other transfer syntax, SamplesPerPixel other than 1 / 3, BitsAllocated other than 8 / 16, signed samples of 16 bits, 16-bit RLE / JPEG 2000 |

## Overview

A whole slide image in DICOM is a **series** (one SeriesInstanceUID) of instances of the VL Whole
Slide Microscopy Image IOD (PS3.3 A.32.8), SOP Class UID `1.2.840.10008.5.1.4.1.1.77.1.6`. Each
pyramid level is a separate instance; a level too large for one file can be split into a
**concatenation** of several instances. Label, overview (macro) and thumbnail images are further
instances of the same SOP class, told apart by ImageType.

Each instance is a multi-frame image: the level (the "Total Pixel Matrix") is cut into tiles of
Columns x Rows pixels, and each tile is one frame of Pixel Data. Frames are either stored in a
fixed implicit order covering the whole matrix (TILED_FULL) or listed with explicit positions in
the Per-frame Functional Groups (TILED_SPARSE), which allows holes. Encapsulated frames carry an
offset table (Basic, or Extended for >4 GiB) or none at all.

## Detection

lamelle (`crates/lamelle-core/src/formats/registry.rs`), in order:

1. The path is a directory (local `is_dir`, or on an object store a path that cannot be opened as
   an object but is a prefix): open it as a DICOM series.
2. Otherwise the file is opened. If it is at least 132 bytes long and bytes 128..132 are `DICM`,
   it is DICOM. This check comes after the MRXS and VSI checks (by extension) and **before** the
   VMS, iSyntax, CZI, KFB and TIFF checks, so a dual-personality DICOM/TIFF file (TIFF header in the
   preamble) is read as DICOM whatever its extension (unless it is named `.mrxs` or `.vsi`).
3. The file meta group must carry MediaStorageSOPClassUID (0002,0002) =
   `1.2.840.10008.5.1.4.1.1.77.1.6`. A Part-10 file of another SOP class given as the slide path
   fails with `Error::UnknownFormat`. SOPClassUID (0008,0016) in the dataset is not consulted.

Files without the 128-byte preamble and `DICM` prefix (bare datasets) are not recognised.

## File structure

### Part-10 container (PS3.10 section 7)

```
offset 0     128 bytes  preamble, content unspecified (may hold a TIFF header)
offset 128   4 bytes    "DICM"
offset 132   group 0002 File Meta Information, always Explicit VR Little Endian
             ...        dataset, encoded with the TransferSyntaxUID of (0002,0010)
             (7FE0,0010) Pixel Data
             (FFFC,FFFC) Data Set Trailing Padding (optional)
```

- The first meta element should be (0002,0000) FileMetaInformationGroupLength (UL, length 4),
  giving the byte length of the rest of group 2. Writers sometimes get it wrong: lamelle ignores it
  and ends the meta group at the first element whose group is not 0002.
- UI values are padded to even length with a trailing NUL; CS/LO/SH... with a trailing space.
- Top-level dataset tags are in ascending order (PS3.5 7.1), so all metadata precedes
  (7FE0,0001) and a parser can stop there without touching pixel data.

### Data element encoding (PS3.5 section 7)

Explicit VR Little Endian (`1.2.840.10008.1.2.1`, and always for group 0002):

```
short form (8 bytes):  group u16 | element u16 | VR 2 ASCII | length u16
long form (12 bytes):  group u16 | element u16 | VR 2 ASCII | 00 00 | length u32
```

| Header form | VRs |
|---|---|
| short (u16 length) | AE AS AT CS DA DS DT FL FD IS LO LT PN SH SL SS ST TM UI UL US |
| long (u32 length) | OB OD OF OL OV OW SQ SV UC UN UR UT UV |

Implicit VR Little Endian (`1.2.840.10008.1.2`):

```
8 bytes: group u16 | element u16 | length u32      (VR from the data dictionary)
```

Item and delimiter tags (group FFFE) always have the 8-byte implicit form, in every transfer
syntax:

| Tag | Name | Length field |
|---|---|---|
| (FFFE,E000) | Item | item length, or FFFFFFFF |
| (FFFE,E00D) | Item Delimitation Item | 0 |
| (FFFE,E0DD) | Sequence Delimitation Item | 0 |

- Length `FFFFFFFF` = undefined. Legal only for SQ, for UN holding a sequence, for items, and for
  encapsulated Pixel Data.
- A sequence (SQ) is a list of items, each a nested dataset. A defined-length item ends after its
  length; an undefined-length item ends with (FFFE,E00D). An undefined-length sequence ends with
  (FFFE,E0DD). Whatever an item or a sequence holds ends within it: lamelle refuses an element,
  an item or a sequence that ends past what holds it.
- UN with undefined length holds a sequence encoded in Implicit VR Little Endian (PS3.5 6.2.2).
- Values: binary numbers little endian; strings multi-valued with `\` as separator; IS and DS are
  decimal text with optional leading/trailing spaces.
- Explicit VR Big Endian (`1.2.840.10008.1.2.2`, retired) swaps dataset headers and values (file
  meta stays little endian). Deflated Explicit VR (`1.2.840.10008.1.2.1.99`) deflates the whole
  dataset after the file meta, so it has no random access. lamelle supports neither.

### Transfer syntaxes

| UID | Name | Frames | lamelle |
|---|---|---|---|
| `1.2.840.10008.1.2` | Implicit VR Little Endian | native | read |
| `1.2.840.10008.1.2.1` | Explicit VR Little Endian | native | read |
| `1.2.840.10008.1.2.4.50` | JPEG Baseline (Process 1) | encapsulated | read |
| `1.2.840.10008.1.2.4.51` | JPEG Extended (Process 2 & 4) | encapsulated | read (8-bit; 12-bit, reduced to 8) |
| `1.2.840.10008.1.2.4.57` | JPEG Lossless (Process 14) | encapsulated | read (2 to 16 bits, reduced to 8) |
| `1.2.840.10008.1.2.4.70` | JPEG Lossless (Process 14, SV1) | encapsulated | same |
| `1.2.840.10008.1.2.4.90` | JPEG 2000 Lossless Only | encapsulated | read |
| `1.2.840.10008.1.2.4.91` | JPEG 2000 | encapsulated | read |
| `1.2.840.10008.1.2.4.201` | HTJ2K Lossless Only | encapsulated | read |
| `1.2.840.10008.1.2.4.202` | HTJ2K Lossless RPCL | encapsulated | read |
| `1.2.840.10008.1.2.4.203` | HTJ2K | encapsulated | read |
| `1.2.840.10008.1.2.1.99` | Deflated Explicit VR LE | - | `Unsupported` |
| `1.2.840.10008.1.2.2` | Explicit VR Big Endian (retired) | - | `Unsupported` |
| `.4.80`, `.4.81` | JPEG-LS | encapsulated | `Unsupported` |
| `.4.110` - `.4.112` | JPEG XL | encapsulated | `Unsupported` |
| `1.2.840.10008.1.2.5` | RLE Lossless | encapsulated | read (8-bit RGB) |

All except `1.2.840.10008.1.2`, `.1.2.1`, `.1.2.1.99` and `.1.2.2` use encapsulated Pixel Data.

### Identification attributes

| Tag | Keyword | VR | Use |
|---|---|---|---|
| (0002,0002) | MediaStorageSOPClassUID | UI | WSI detection (file meta copy) |
| (0002,0010) | TransferSyntaxUID | UI | dataset encoding and frame codec |
| (0008,0008) | ImageType | CS, VM 4 | role of the instance, see below |
| (0008,0016) | SOPClassUID | UI | not used |
| (0008,0018) | SOPInstanceUID | UI | duplicate detection |
| (0020,000D) | StudyInstanceUID | UI | not used |
| (0020,000E) | SeriesInstanceUID | UI | groups the files of one slide |
| (0020,0052) | FrameOfReferenceUID | UI | not used; the standard makes it common to all images of a slide |
| (0040,0512) | ContainerIdentifier | LO | not used (slide identifier, specimen module) |
| (2200,0005) | BarcodeValue | LT | `openslide.barcode` |
| (0008,0070) | Manufacturer | LO | property |
| (0008,1090) | ManufacturerModelName | LO | property |
| (0018,1000) | DeviceSerialNumber | LO | property |

**ImageType** for this IOD has four values, `V1\V2\V3\V4`:

| Value | Allowed | Meaning |
|---|---|---|
| 1 | `ORIGINAL`, `DERIVED` | pixel origin |
| 2 | `PRIMARY` | |
| 3 (image flavor) | `VOLUME`, `LABEL`, `OVERVIEW`, `THUMBNAIL` | role of the instance |
| 4 | `NONE`, `RESAMPLED` | `RESAMPLED`: a level made by downsampling another; `NONE`: scanned as is |

Only value 3 decides what a file is: `VOLUME` is a pyramid level, `LABEL` the label, `OVERVIEW`
the macro image, `THUMBNAIL` the thumbnail. Any other value, or fewer than three values, and the
file is ignored. A THUMBNAIL is, by the standard, a small copy of the volume, but readers expose it
as an associated image, not a level. Values are space padded CS: trim each.

### Geometry and tiling attributes

| Tag | Keyword | VR | Notes |
|---|---|---|---|
| (0048,0006) | TotalPixelMatrixColumns | UL | level width |
| (0048,0007) | TotalPixelMatrixRows | UL | level height |
| (0028,0011) | Columns | US | frame (tile) width |
| (0028,0010) | Rows | US | frame (tile) height |
| (0028,0008) | NumberOfFrames | IS (text) | absent = 1 |
| (0020,9311) | DimensionOrganizationType | CS | `TILED_FULL`, `TILED_SPARSE`, `3D`; absent = sparse |
| (0048,0303) | TotalPixelMatrixFocalPlanes | UL | number of z planes |
| (0048,0302) | NumberOfOpticalPaths | UL | number of optical paths (channels) |
| (0048,0001) | ImagedVolumeWidth | FL (mm) | physical width |
| (0048,0002) | ImagedVolumeHeight | FL (mm) | physical height |
| (0048,0008) | TotalPixelMatrixOriginSequence | SQ | slide coordinates of pixel (1,1); not used |
| (0048,0200) | ReferencedImageNavigationSequence | SQ | not used; see Quirks |

NumberOfFrames is a string (IS): a reader with only binary integer getters needs a text fallback.

### Functional groups (PS3.3 C.7.6.16)

| Tag | Keyword | VR | Notes |
|---|---|---|---|
| (5200,9229) | SharedFunctionalGroupsSequence | SQ | one item; macros valid for every frame |
| (5200,9230) | PerFrameFunctionalGroupsSequence | SQ | one item per frame, in frame order |
| (0028,9110) | PixelMeasuresSequence | SQ | in the shared item |
| (0028,0030) | PixelSpacing | DS, VM 2, mm | `[0]` = spacing between rows (y), `[1]` = between columns (x) |
| (0048,021A) | PlanePositionSlideSequence | SQ | per frame |
| (0048,021E) | ColumnPositionInTotalImagePixelMatrix | SL | **1-based** x of the frame's top-left pixel |
| (0048,021F) | RowPositionInTotalImagePixelMatrix | SL | **1-based** y |
| (0040,072A) / (0040,073A) / (0040,074A) | X/Y/ZOffsetInSlideCoordinateSystem | DS (mm) | slide position; Z tells focal planes apart |
| (0048,0207) | OpticalPathIdentificationSequence | SQ | per frame, holds OpticalPathIdentifier |
| (0020,9111) | FrameContentSequence | SQ | |
| (0020,9157) | DimensionIndexValues | UL | not used |

The per-frame sequence is large: on the order of 100+ bytes per frame, megabytes for a big
level. It is only needed for sparse files.

### Dimension organisation (PS3.3 C.7.6.17.3)

- **TILED_FULL**: every tile is present, no overlap, and frames are in a fixed order: along a row
  left to right, rows top to bottom, then focal planes (from the slide towards the coverslip), then
  optical paths in OpticalPathSequence order, then segments. Per-frame position macros may be
  omitted. With `TA = ceil(W / Columns)`, `TD = ceil(H / Rows)`, `Z` planes:

  ```
  frame (0-based, across all concatenation parts) = col + row*TA + z*TA*TD + path*TA*TD*Z
  ```

- **TILED_SPARSE** (also when the attribute is absent): every frame's position comes from its
  PerFrameFunctionalGroupsSequence item. No order, completeness or non-overlap may be assumed.
- **3D**: frames positioned in three dimensions; treated as sparse.
- The standard allows single-frame THUMBNAIL, LABEL and OVERVIEW images to declare TILED_FULL even
  when their frame extent differs from the Total Pixel Matrix.

### Pixel description

| Tag | Keyword | VR | Expected |
|---|---|---|---|
| (0028,0002) | SamplesPerPixel | US | 3 (MONOCHROME / fluorescence images have 1); lamelle reads 1 (MONOCHROME2) and 3 |
| (0028,0004) | PhotometricInterpretation | CS | see Pixel data |
| (0028,0006) | PlanarConfiguration | US | 0 (interleaved); present only when SamplesPerPixel > 1 |
| (0028,0100) | BitsAllocated | US | 8; lamelle also reads 16 (native and JPEG frames) |
| (0028,0101) | BitsStored | US | 8; with BitsAllocated 16, 1 to 16 (picks the reduction to 8 bits) |
| (0028,0102) | HighBit | US | 7; taken as BitsStored - 1 (not read) |
| (0028,0103) | PixelRepresentation | US | 0 (unsigned); 1 is refused with BitsAllocated 16, and ignored with 8: the samples are read as unsigned |
| (0028,2110) | LossyImageCompression | CS | not used |

### Optical path (PS3.3 C.8.12.5)

| Tag | Keyword | VR | Notes |
|---|---|---|---|
| (0048,0105) | OpticalPathSequence | SQ | one item per optical path; item 0 is used |
| (0048,0106) | OpticalPathIdentifier | SH | key referenced from per-frame groups |
| (0028,2000) | ICCProfile | OB | colour profile of the path |
| (0048,0112) | ObjectiveLensPower | DS | `openslide.objective-power` |

### Concatenation (PS3.3 C.7.6.16)

| Tag | Keyword | VR | Notes |
|---|---|---|---|
| (0020,9161) | ConcatenationUID | UI | common to all parts; absent = not a concatenation |
| (0020,9162) | InConcatenationNumber | US | 1-based part number |
| (0020,9163) | InConcatenationTotalNumber | US | number of parts |
| (0020,9228) | ConcatenationFrameOffsetNumber | UL | 0-based index, in the whole image, of this part's first frame |
| (0020,0242) | SOPInstanceUIDOfConcatenationSource | UI | not used |

Each part is a full instance (own SOPInstanceUID, own NumberOfFrames, same TotalPixelMatrix and
tile size). For TILED_FULL, part `p` holds global frames
`[offset_p, offset_p + NumberOfFrames_p)`; for sparse, each part's per-frame groups give the
positions of its own frames.

### Sequences of VR UN

A writer that does not know the tag of a sequence may write it with VR UN. Its value is then in
implicit VR little endian, whatever the transfer syntax of the file (PS3.5 6.2.2). A UN of
undefined length is always a sequence; one of defined length is a sequence when its tag is one of
those named in this document.

### Pixel data elements

| Tag | Keyword | VR | Notes |
|---|---|---|---|
| (7FE0,0001) | ExtendedOffsetTable | OV | u64 per frame |
| (7FE0,0002) | ExtendedOffsetTableLengths | OV | u64 per frame |
| (7FE0,0008) | FloatPixelData | OF | not used by this IOD |
| (7FE0,0009) | DoublePixelData | OD | not used by this IOD |
| (7FE0,0010) | PixelData | OB / OW | the frames |
| (FFFC,FFFC) | DataSetTrailingPadding | OB | ends the dataset |

**Native** Pixel Data has a defined length; frame `i` (0-based) starts at
`value_offset + i * Rows*Columns*SamplesPerPixel*BitsAllocated/8`. The header is 12 bytes in
explicit VR (`7FE0 0010 "OB" 0000 len`) and 8 bytes in implicit VR, so compute the value offset
from the header actually read.

**Encapsulated** Pixel Data (PS3.5 A.4):

```
(7FE0,0010) VR=OB 00 00 FFFFFFFF              12-byte header, undefined length
(FFFE,E000) L0                                Basic Offset Table item, L0 = 0 or 4*N
    L0 bytes: u32 LE offset per frame
(FFFE,E000) L1                                fragment     <- offset origin F
    L1 bytes (even)
(FFFE,E000) L2                                fragment
    ...
(FFFE,E0DD) 00000000                          Sequence Delimitation Item
```

- Basic Offset Table (BOT): may be empty. When filled, entry `i` is the distance from `F` (the
  first byte of the first item tag after the BOT) to the **item tag** of the first fragment of
  frame `i`; the first entry is 0. A single-frame image may store one 0 or nothing.
- A fragment never holds data from two frames; a frame may span several fragments where the
  transfer syntax allows it. Fragments are even-length, at least 2 bytes: a codestream of odd
  length ends with one 0x00 pad byte, which decoders must tolerate.
- BOT entries are u32: past 4 GiB of pixel data they wrap. The Extended Offset Table exists for
  that case.
- Extended Offset Table (PS3.3 C.7.6.3): u64 per frame, same origin `F`, pointing at the item tag;
  first entry 0. Allowed only when the BOT is empty and each frame is exactly one fragment. It is
  never empty. ExtendedOffsetTableLengths is then required: the byte length of each frame's
  codestream, excluding the item header and any trailing pad byte (so it may be odd).

## Levels and geometry

- **Grouping**: all Part-10 WSI files in the same directory (not subdirectories) with the same
  SeriesInstanceUID form one slide.
- **Level key**: `(TotalPixelMatrixColumns, TotalPixelMatrixRows)`. Files with flavor `VOLUME` and
  the same key are the same level: identical copies (same SOPInstanceUID), or parts of one
  concatenation (same ConcatenationUID).
- **Order**: levels sorted by width descending (lamelle: then height descending).
- **Downsample** of level `k`: `(W0/Wk + H0/Hk) / 2`, the mean of the two ratios.
- **Tile grid**: `tiles_across = ceil(W / Columns)`, `tiles_down = ceil(H / Rows)`. Edge frames
  are full `Columns x Rows` frames, padded: the part outside the Total Pixel Matrix is cut off.
- **Tile index**: `idx = row * tiles_across + col`.
- **Sparse position to tile**: `col = (ColumnPosition - 1) / Columns`,
  `row = (RowPosition - 1) / Rows`, valid only when `(position - 1)` is a multiple of the tile
  size. Positions that are not tile-aligned would need free placement (the standard allows any
  position and even overlap).
- **Several focal planes or optical paths**: one (col, row) has several frames. A 2-D reader must
  pick one deterministically (first plane / first path), never the last one written.

## Pixel data

### Codecs and photometric interpretation

| Transfer syntax | Photometric (standard / common) | Decoding |
|---|---|---|
| native `.1.2.1`, `.1.2` | RGB, MONOCHROME2 | samples of BitsAllocated bits (16-bit: little endian), length `Columns*Rows*SamplesPerPixel*BitsAllocated/8` |
| JPEG `.4.50`, `.4.51` | YBR_FULL_422, RGB | YBR_FULL_422: YCbCr (full range, BT.601) to RGB; RGB: no colour transform |
| JPEG Lossless `.4.57`, `.4.70` | RGB, MONOCHROME2 | no colour transform (lossless decoding converts no colours: a stream of YCbCr components is `Unsupported`) |
| JPEG 2000 `.4.91` | YBR_ICT, YBR_RCT, RGB | inverse component transform done by the J2K decoder when the COD marker enables it |
| JPEG 2000 `.4.90` | YBR_RCT, RGB | same; ICT is irreversible, so YBR_ICT is not valid for a lossless-only syntax |
| HTJ2K `.4.201-.203` | as JPEG 2000 | same |

Not supported: MONOCHROME1, MONOCHROME2 with RLE or JPEG 2000, PALETTE COLOR, YBR_FULL and YBR_PARTIAL_420 with native or RLE data.

**JPEG**: the colour transform must come from PhotometricInterpretation, not from the stream.
Without a JFIF or Adobe APP14 marker, a JPEG decoder guesses YCbCr for 3 components, so an RGB
frame without markers would be colour converted wrongly.

**More than 8 bits** (BitsAllocated 16: native frames, JPEG Lossless, 12-bit JPEG Extended):
samples are reduced to 8 bits by a shift, `v >> (bits - 8)`, which maps the full range of
`bits`-bit samples onto 0-255 (brightfield RGB: no window, no VOI LUT). Native frames: `bits` is
BitsStored and the bits above it are masked off first (PS3.5 8.1.1 lets them hold other data).
JPEG frames: `bits` is the smaller of BitsStored and the stream's precision (a 16-bit stream may
hold 12-bit values), the result is capped at 255 (lossy 12-bit streams can overshoot a
BitsStored below their precision). lamelle-jpeg decodes every precision from 2 to 16 bits
(`decode_into_u16`), to the samples libjpeg-turbo gives. OpenSlide 4.0.1 has no rule to
follow: it refuses BitsAllocated / BitsStored other than 8 and these transfer syntaxes.

**JPEG 2000**: YBR_ICT / YBR_RCT state that the codestream applies the multiple-component
transform (MCT flag in the COD marker, `SGcod` byte 4 != 0); the decoder inverts it and returns
RGB. No extra colour conversion is applied after decoding. Frames are raw codestreams (start with
SOC `FF 4F`, then SIZ `FF 51`); some writers wrap them in a JP2 file (box type `jP  ` at bytes
4..8), whose `jp2c` box holds the codestream. A decoded frame should be exactly
`Columns x Rows` with 3 components.

### Frame location

Ways to find frame `i` of an encapsulated file, best first:

1. **Extended Offset Table** (`8*N` bytes): item tag at `F + EOT[i]`; codestream at `+8`, length
   `EOTL[i]` (or the item length when EOTL is absent).
2. **Basic Offset Table** (`L0 == 4*N`): item tag at `F + BOT[i]`; frame `i` spans the items up to
   `F + BOT[i+1]`, the last frame up to the Sequence Delimitation Item, or the end of a file cut
   before it. Repair u32 wrap-around: when
   an entry is smaller than the previous one, add 2^32 to it and all later entries.
3. **No usable table**: walk the item headers from `F` (8 bytes each, skip the value) until the
   delimiter. Then:
   - fragments == N: one fragment per frame;
   - N == 1: all fragments are the one frame;
   - fragments > N > 1: a frame starts at a fragment whose payload begins with a JPEG SOI
     `FF D8` or a J2K SOC `FF 4F` (a heuristic: the standard does not require it); the number of
     starts must equal N;
   - fragments < N: corrupt.

A frame made of several fragments is the concatenation of their values.

## Missing data and background

- TILED_SPARSE files may leave tiles out; a tile with no frame is not an error. Nothing is painted
  there, so the region keeps the slide background: no `openslide.background-color` is set, so
  lamelle uses white for RGB output and transparent black for RGBA
  ([ARCHITECTURE, Bands and the canvas](../ARCHITECTURE.md#bands-and-the-canvas)).
- TILED_FULL files have no holes by definition; a global frame number past the last part's frames
  is treated as missing.
- Associated images are drawn on white; tiles they lack stay white.

## Associated images

| Name | Source | Notes |
|---|---|---|
| `label` | instance with ImageType value 3 = `LABEL` | size = TotalPixelMatrixColumns x Rows |
| `macro` | `OVERVIEW` | same |
| `thumbnail` | `THUMBNAIL` | same |

lamelle builds each associated image on its own tile grid like a level, so multi-frame (tiled)
associated images are stitched. One image per name: the first file found wins (the file given as
the slide path first, then the others in sorted listing order), others are ignored. An
associated image of more than 2^28 pixels is listed but its reads fail.

## Properties

lamelle sets, from **level 0, first part** (lowest InConcatenationNumber / frame offset):

| Property | Source |
|---|---|
| `openslide.vendor` | `dicom` |
| `openslide.mpp-x` | `SharedFunctionalGroupsSequence[0].PixelMeasuresSequence[0].PixelSpacing[1] * 1000` |
| `openslide.mpp-y` | same, `PixelSpacing[0] * 1000` |
| `openslide.objective-power` | `OpticalPathSequence[0].ObjectiveLensPower`, text as stored (trimmed) |
| `openslide.barcode` | BarcodeValue (2200,0005) |
| `dicom.Manufacturer` | (0008,0070) |
| `dicom.ManufacturerModelName` | (0008,1090) |
| `dicom.DeviceSerialNumber` | (0018,1000) |
| `dicom.SeriesInstanceUID` | (0020,000E) |

- PixelSpacing is parsed as DS: split on `\`, each value trimmed, `,` accepted as decimal
  separator; mpp is set only when exactly two values parse, both finite and positive. Units: mm, so x1000 gives um/pixel.
- String values are trimmed of NUL and whitespace at both ends.
- Naming convention for `dicom.*` (OpenSlide's, which lamelle follows for the keys it sets):
  top-level element `dicom.<Keyword>`; item `i` (0-based) of a sequence
  `dicom.<Sequence>[i].<Keyword>`; value `i` of a multi-valued element `dicom.<Keyword>[i]`
  (single values without an index). File meta and dataset share the prefix.
- If PixelSpacing is absent, `ImagedVolumeWidth * 1000 / TotalPixelMatrixColumns` (and height)
  would give the spacing; lamelle does not use this fallback.

## ICC profile

The slide profile is `OpticalPathSequence[0].ICCProfile` of level 0, first part. Profiles up to
64 KiB are read with the metadata; larger ones are left on disk and read on request (a profile
over `Limits::tag_bytes` fails then). Pixels are
never colour-transformed. Associated images have their own ICCProfile in the standard; lamelle's
API exposes only the slide profile.

## Quirks

- **ImageType values 1, 2 and 4** vary between writers (fewer than four values, value 2 other than
  PRIMARY). Only value 3 is reliable.
- **Padding**: CS values space padded, UI values NUL padded, DS/IS may have leading and trailing
  spaces. DS with `,` as decimal separator is tolerated.
- **Odd value lengths** are illegal but occur; do not assume even alignment of elements.
- **Wrong FileMetaInformationGroupLength**: end group 2 at the first non-0002 tag instead.
- **RGB JPEG frames without colour markers**: decoded as YCbCr by any decoder that follows the
  stream; PhotometricInterpretation must decide.
- **YBR JPEG 2000 frames without MCT**: some writers label a frame YBR_ICT/YBR_RCT but store
  YCbCr components with the MCT flag off in COD. The samples then need a YCbCr to RGB conversion
  after decoding.
- **JP2-wrapped frames**: some writers store a JP2 file per frame instead of a raw codestream.
- **Trailing pad byte** at the end of odd-length codestreams.
- **BOT past 4 GiB**: u32 entries wrap; files that should use the Extended Offset Table sometimes
  carry a wrapped BOT.
- **Metadata after (0048,0200)**: ReferencedImageNavigationSequence sorts before
  NumberOfOpticalPaths (0048,0302), TotalPixelMatrixFocalPlanes (0048,0303), BarcodeValue
  (2200,0005) and SharedFunctionalGroupsSequence (5200,9229). A parser that stops metadata
  parsing at (0048,0200) loses mpp and the plane/path counts; it must skip that sequence, not stop
  at it. (Derived from tag order; not seen on a real file.)
- **Equal widths**: two levels with the same width and different heights have no defined order
  unless a tie-break is added.
- **Every directory entry costs a parse**: pointing a reader at a directory holding a whole study
  (many series) parses the headers of all of them.
- **A sparse position sequence without positions**: a per-frame item lacking
  PlanePositionSlideSequence must not shift the frame numbering of later items: frame `i` is item
  `i`.

## How lamelle reads it

- **Parser** (`crates/lamelle-core/src/formats/dicom/part10.rs`): own Part-10 parser, explicit and implicit VR.
  - Explicit header: long form for OB OD OF OL OV OW SQ SV UC UN UR UT UV, and for any VR whose two
    bytes are not uppercase ASCII; short form otherwise. The VR in the stream is trusted; reserved
    bytes are not checked.
  - Implicit VR: a built-in VR table for the decoded tags only (SQ: OpticalPathSequence,
    PixelMeasuresSequence, PlanePositionSlideSequence, Shared/PerFrame groups; US: SamplesPerPixel,
    Rows, Columns, BitsAllocated, BitsStored, PixelRepresentation, InConcatenationNumber,
    InConcatenationTotalNumber; UL:
    TotalPixelMatrix*, ConcatenationFrameOffsetNumber, TotalPixelMatrixFocalPlanes; SL:
    Column/RowPosition; IS: NumberOfFrames; OB: ICCProfile); every other tag is UN, kept as bytes (private tags included). Integers of
    unknown VR are read by length (2 bytes u16, 4 bytes u32).
  - A sequence is VR SQ, or undefined length with VR UN or in implicit VR, or VR UN on one of the
    sequence tags above, whatever its length. UN sequences are parsed as implicit VR. Undefined length
    on anything else is an error.
  - Of the file meta, only the SOP class and the transfer syntax are read; the other values are
    skipped by length. An undefined length there is an error too.
  - Values over 64 KiB are not read: their offset and length are kept. Nesting deeper than 16
    levels is an error, and so is a dataset of more than 2^20 elements and items.
  - Top-level parsing stops at the first tag >= (7FE0,0001); it does not stop at (0048,0200).
    Small reads go through a 64 KiB window.
- **One file** (`crates/lamelle-core/src/formats/dicom/file.rs`), at open: file meta, dataset up to Pixel Data,
  ExtendedOffsetTable / Lengths (used only if each has exactly NumberOfFrames entries), the Pixel
  Data header and the BOT (used only if `L0 == 4*N` and non-zero, wrap-repaired). An offset
  table (EOT or BOT) is used only when its offsets increase and the last points inside the
  file; otherwise the frames are found by walking the items. The
  PerFrameFunctionalGroupsSequence is skipped and only its extent recorded. Validation: Columns,
  Rows, TotalPixelMatrix* > 0 (TotalPixelMatrixColumns/Rows default to Columns/Rows when absent);
  SamplesPerPixel (default 3) must be 3, or 1 with MONOCHROME2; BitsAllocated (default 8) must be
  8, or 16 with PixelRepresentation 0 and BitsStored (default BitsAllocated) 1 to 16; RLE and
  JPEG 2000 need 3 samples of 8 bits; uncompressed and RLE samples need photometric `RGB` (or
  none) or grey; else `Unsupported`. NumberOfFrames defaults to 1, minimum 1, and is at most
  2^24 and one per 8 bytes of the file; the total pixel matrix is at most 2^31 a side; an
  uncompressed frame larger than both `Limits::image_bytes` and `Limits::tile_bytes` is an
  error.
  The transfer syntax picks the codec, an unknown one is `Unsupported`; JPEG `.4.50` / `.4.51`
  with BitsAllocated 16 and `.4.57` / `.4.70` take the deep JPEG path. PlanarConfiguration is
  read for uncompressed frames only; HighBit, focal planes and optical paths are not checked.
- **Sparse or full**: a file is sparse when DimensionOrganizationType is not `TILED_FULL` **and** a
  PerFrameFunctionalGroupsSequence is present. TILED_SPARSE without per-frame groups uses the
  TILED_FULL arithmetic.
- **Frame index**, built on the first read of that file and kept in the slide's metadata
  cache: a byte range per frame (16 bytes per frame, charged against `Limits::tile_table_bytes`),
  item headers included. EOT ranges end at `start + 8 + EOTL[i]` when lengths exist, else at the
  next offset; BOT ranges end at the next offset, the last frame at the delimiter. Without a
  usable table the fragment headers are walked as in "Frame location" (at most `64 x frames`
  fragments, 65536 at least); the walk reads the pixel data forward in 4 MiB pieces, 16 at once
  (fewer when `tile_table_bytes` is small), and a walked index is shared with the other workers
  of a browser page (`Tables::parsed_shared`; an index from another worker is used only if a walk
  of this file could have given it). A
  frame over `Limits::tile_bytes` (`Limits::image_bytes` for an associated image) is an error.
- **Sparse map**, built on the first read and kept in the slide's metadata cache: the per-frame
  sequence is loaded whole and parsed an item at a time (more than `32 × frames + 65,536` elements
  and items in all, or 2^20 in one item, is an error); item `i` is frame `i`; positions from
  `PlanePositionSlideSequence[0]`; negative, non-aligned or out-of-matrix positions are skipped;
  for a tile listed twice the first frame wins (so the first focal plane / optical path in frame
  order). Hash map from tile index to frame.
- **TILED_FULL lookup**: local frame = `idx - ConcatenationFrameOffsetNumber`, valid when in
  `[0, NumberOfFrames)`. Only the first plane / path is reachable (indices below `TA*TD`).
- **Data regions** (`Slide::data_regions`, levels only): the tiles some part holds, from the
  sparse map of sparse parts and the frame range of full ones; the whole level when every tile is
  held.
- **Series** (`crates/lamelle-core/src/formats/dicom/open.rs`): the directory is listed while the
  given file is parsed (a listing of more than 10,000 entries fails the open); the other entries
  are opened and parsed 32 at once, in listing order, and only those starting with the `DICM`
  preamble are parsed. A
  sibling that fails to parse (unsupported syntax, corrupt, not WSI, or a parse that panics) is
  skipped with a debug log; a storage failure or a limit fails the open, and so does an error
  in the given file. The series is the given file's, or, for a directory, that of the first WSI
  file in listing order. Files that cannot be part of the slide are closed at once.
- **Levels**: VOLUME files grouped by (width, height), duplicates by SOPInstanceUID dropped. A
  level is the first instance found without a ConcatenationUID, else the parts of the first
  concatenation found, the file the caller opened being found first and the others in listing
  order: parts of two concatenations are never mixed. Parts are sorted by (InConcatenationNumber,
  default 1; ConcatenationFrameOffsetNumber); the level's tile size is the first part's.
- **Incomplete concatenations** fail the open: a part number missing below the last one, fewer
  parts than InConcatenationTotalNumber, or, when no part is sparse, a frame of the level's grid
  that no part's frame range holds. Sparse parts may lack tiles.
- **Reads** ([ARCHITECTURE, One read, end to end](../ARCHITECTURE.md#one-read-end-to-end)): one planned range per tile (the
  frame's bytes). For each tile the parts are tried in order; the first that has the frame is
  used. Tiles are heavy (handed to the decode pool) from 256K pixels, or 64K pixels for
  JPEG 2000.
  Decoded tiles go to the shared tile cache, keyed (slide, level, tile index).
- **Decode** (`crates/lamelle-core/src/codecs/`): item headers are stripped (fast path when the range is one item). Native:
  the first `Columns*Rows*SamplesPerPixel*BitsAllocated/8` bytes (16-bit and grey samples
  reduced / repeated into 8-bit RGB as in [Pixel data](#pixel-data); planar RGB, PlanarConfiguration
  1, interleaved; 8-bit RGB copied). JPEG: the decoder is told that the components are
  RGB for photometric `RGB` and YCbCr for anything else, over the stream's own JFIF and Adobe
  segments. Deep JPEG (lossless, 12-bit): the SOF of the frame picks the
  path; an 8-bit DCT stream takes the 8-bit one, the others lamelle-jpeg's 16-bit samples,
  narrowed to 8 bits, sizes bounded before decoding (`Limits::decode_pixels`, and half that pixel count above 8
  bits: the 16-bit samples take twice the bytes). JPEG 2000: raw codestream or JP2 (sniffed), 8-bit components
  only; when photometric starts with `YBR` and the COD marker has MCT off, a YCbCr to RGB
  conversion is applied after decoding (if COD cannot be found in the main header, none is). A
  JPEG or JPEG 2000 frame whose header declares more than `Columns x Rows` is refused before
  decoding; a frame that decodes to less is corrupt.

## Compatibility

Observable behaviour of OpenSlide 4.0.x on the same files, and where lamelle differs:

- **Pixels**: levels, geometry and pixels identical to OpenSlide on the DICOM slide of the
  benchmark set, byte for byte: lamelle-jpeg gives libjpeg-turbo's bytes
  ([bench, Pixel parity](../bench/README.md#pixel-parity)).
- **Detection**: OpenSlide gives `.tif`/`.tiff` files that are also valid TIFF to its TIFF
  readers; lamelle reads any file with the DICM prefix as DICOM. Neither checks the extension
  otherwise.
- **Transfer syntaxes**: OpenSlide reads only `.1.2.1`, `.4.50`, `.4.90`, `.4.91`. lamelle also
  reads Implicit VR LE, JPEG Extended (8 and 12-bit), JPEG Lossless, HTJ2K and RLE Lossless (8-bit RGB).
- **Photometric**: OpenSlide accepts native RGB; JPEG YBR_FULL_422 / RGB; `.4.91` YBR_ICT /
  YBR_RCT / RGB; `.4.90` YBR_RCT / RGB; anything else fails the open. lamelle requires MONOCHROME2 with one sample
  (any syntax) and, for uncompressed and RLE data with three samples, `RGB` or none; JPEG: `RGB`,
  anything else taken as YCbCr; J2K: any.
- **YBR JPEG 2000 without MCT**: OpenSlide returns the components unconverted (YCbCr shown as RGB);
  lamelle converts them.
- **Validation**: OpenSlide requires PlanarConfiguration 0, BitsAllocated 8, BitsStored 8, HighBit
  7, PixelRepresentation 0, SamplesPerPixel 3 (all present), TotalPixelMatrixFocalPlanes 1 when
  present, a SOPInstanceUID, and TotalPixelMatrixColumns/Rows. It does not read
  NumberOfOpticalPaths.
- **ImageType**: OpenSlide fails the open when value 3 is missing; lamelle ignores the file.
- **Siblings**: OpenSlide aborts the whole open when any same-series sibling has an error
  (unsupported syntax, bad photometric, multi-plane); lamelle skips that sibling.
- **Concatenations**: OpenSlide fails on same-size instances without a common ConcatenationUID
  ("unexpected image"), on differing ConcatenationUIDs, differing tile sizes, two files in one
  InConcatenationNumber slot, a missing slot, InConcatenationTotalNumber not matching the count,
  or a one-file concatenation. lamelle fails on a missing part only: it reads the whole instance
  or the first concatenation of a size, and parts whose frames overlap.
- **Sparse files**: OpenSlide treats a file declared TILED_FULL as sparse as soon as its per-frame
  groups hold one in-grid position; numbers frames by counting complete position sequences, not
  items; lets the last frame written win for a tile listed twice (so multi-plane / multi-path
  sparse files show the last plane or path); drops out-of-grid positions; and fails the open on a
  non-tile-aligned position. It treats an absent DimensionOrganizationType as sparse. lamelle:
  item index, first wins, unaligned and out-of-grid positions skipped, TILED_FULL always
  arithmetic.
- **Offset tables**: OpenSlide accepts an EOT only when it is exactly `8*N` bytes and assumes an
  empty BOT; it ignores ExtendedOffsetTableLengths; it does not repair a wrapped BOT; with an empty
  BOT and no EOT it requires exactly one fragment per frame (except single-frame images).
- **Associated images**: OpenSlide decodes only the frame at tile (0,0) and requires it to have the
  associated image's full size (tiled labels fail), rejects concatenated associated images, and
  fails the open when two different instances share a name. Each associated image has its own ICC
  profile. lamelle stitches tiles, keeps the first instance per name, and exposes no per-image ICC.
- **Missing tiles**: transparent in OpenSlide (no background colour property); lamelle the same
  in RGBA, white in RGB.
- **Properties**: OpenSlide exposes every non-binary element with a dictionary keyword from the
  file meta and the dataset of level 0, first part, up to the per-frame groups (private tags and
  binary VRs skipped; DS/IS verbatim; numbers in decimal), with the naming rule above. lamelle
  sets only the properties in the table.
- **mpp**: OpenSlide strips only one trailing whitespace character from a DS, so a PixelSpacing
  with more padding gives no mpp; lamelle trims fully. OpenSlide stops metadata parsing at
  ReferencedImageNavigationSequence (0048,0200): when that sequence is present, mpp, barcode and
  the focal-plane check disappear (derived from tag order, not seen on a file).
- **quickhash**: OpenSlide's `openslide.quickhash-1` is SHA-256 of the SeriesInstanceUID bytes
  **including a terminating NUL**. lamelle does not compute it.
- **Level order**: OpenSlide sorts by width only (ties in unspecified order); lamelle breaks ties
  by height.

## Open items

- Focal planes and optical paths: TotalPixelMatrixFocalPlanes and NumberOfOpticalPaths are not
  read; multi-plane or multi-path files show the first plane/path without warning.
- Non-tile-aligned sparse positions (and overlapping tiles) are skipped instead of composited.
- Concatenation parts of unequal tile sizes or overlapping frame ranges are not refused; for
  TILED_FULL the part could be found by binary search on frame ranges instead of probing parts in
  order.
- PhotometricInterpretation is checked only for one sample (MONOCHROME2) and for three-sample
  uncompressed and RLE data (RGB or none); JPEG and JPEG 2000 follow it as described above.
- More than 8 bits: no real whole-slide file with JPEG Lossless, 12-bit JPEG or 16-bit native
  frames was found; the paths are checked on synthetic files and on pydicom / pylibjpeg-data
  single-frame images rewritten as WSI (lossless and native identical to pydicom + pylibjpeg,
  12-bit DCT within 1). Not done: lossless YCbCr streams (refused), signed samples (refused with 16
  bits, read as unsigned with 8), MONOCHROME1,
  16-bit RLE / JPEG 2000, a window other than the full BitsStored range (fluorescence channels
  using a fraction of it come out dark).
- A sibling with an unsupported syntax is skipped with a debug log only; if it was the only file of a level, the
  level disappears.
- Two VOLUME files without SOPInstanceUID compare equal (empty string) and one is dropped as a
  duplicate.
- Single-frame associated images whose frame is smaller than the declared Total Pixel Matrix (the
  standard allows it for TILED_FULL thumbnails, labels, overviews): untested; a frame smaller than
  Columns x Rows is an error.
- Not implemented: `openslide.quickhash-1`, the full `dicom.*` property dump, an mpp fallback from
  ImagedVolumeWidth/Height, per-associated-image ICC profiles.
- Unvalidated cases (no test file): implicit VR with private tags, UN sequences of undefined
  length, multi-fragment frames with and without BOT, EOT with and without lengths, wrapped BOT
  past 4 GiB, sparse files with holes and unaligned positions, multi-z / multi-path, sparse
  concatenations, HTJ2K series,
  ReferencedImageNavigationSequence present.

## References

- DICOM PS3.3, A.32.8 VL Whole Slide Microscopy Image IOD; C.8.12.4 Whole Slide Microscopy Image
  Module; C.8.12.5 Optical Path Module; C.7.6.16 Multi-frame Functional Groups Module
  (concatenation, functional groups); C.7.6.17.3 Dimension Organization Type; C.7.6.3 Image Pixel
  Module (Extended Offset Table):
  <https://dicom.nema.org/medical/dicom/current/output/chtml/part03/sect_C.7.6.17.3.html>,
  <https://dicom.nema.org/medical/dicom/current/output/chtml/part03/sect_C.7.6.3.html>
- DICOM PS3.5, section 6.2 (VRs, UN), section 7 (data element encoding, sequences), section 8.2
  and Annex A.4 (encapsulated pixel data, offset tables), Annex A (transfer syntaxes):
  <https://dicom.nema.org/medical/dicom/current/output/chtml/part05/sect_A.4.html>
- DICOM PS3.6 (data dictionary, UID registry).
- DICOM PS3.10 section 7 (Part-10 file format: preamble, `DICM`, file meta information).
- DICOM Supplement 145, Whole Slide Microscopic Image IOD and SOP Classes.
- OpenSlide DICOM format notes: <https://openslide.org/formats/dicom/>
- OpenSlide DICOM test data: <https://openslide.cs.cmu.edu/download/openslide-testdata/DICOM/>
