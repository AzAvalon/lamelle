# Hamamatsu NDPI

| | |
|---|---|
| Format | TIFF dialect (classic TIFF with 64-bit offset extensions); each image is one strip holding one baseline JPEG, virtually tiled by restart markers |
| File extensions | `.ndpi` |
| Vendor / scanners | Hamamatsu NanoZoomer family |
| lamelle | `Container::Tiff`, `Vendor::Hamamatsu`, flavor `hamamatsu`; reader in [`crates/lamelle-core/src/formats/ndpi/`](../crates/lamelle-core/src/formats/ndpi/), container parser in [`crates/lamelle-core/src/formats/tiff/`](../crates/lamelle-core/src/formats/tiff/) |
| Support | Pyramid levels of focal plane 0, with derived 1/2, 1/4, 1/8 levels; associated image `macro`; `hamamatsu.*` properties. Not read: other focal planes, the `map` image, JPEG XR pages. Malformed files fail with `Error::Corrupt` (the reader never returns `Error::Unsupported`). |

## Overview

An NDPI file is a little-endian classic TIFF (version 42) whose offsets are widened to 64 bits by
bytes that classic TIFF does not have: a second header word, 8-byte next-directory pointers and a
block of high words after each directory. Each directory (IFD) is one image: a pyramid level, the
macro photograph, or a "map". An image is stored as a **single strip** that is one complete JPEG
(SOI ... EOI), up to tens of gigapixels.

Large levels are cut by JPEG restart markers into **restart segments** (one restart interval: a
strip of `restart_interval` MCUs, 8 or 16 pixel rows high, e.g. 1920 × 8 at level 0). Each
segment can be decoded on its own from the JPEG header plus its entropy-coded bytes, so a level
is randomly accessible although it is one JPEG. Optional private tags give the file offset of
each segment; without them the strip must be scanned for restart markers.

## Detection

lamelle tries the formats in this order: DICOM series (a directory), MRXS (by path), VSI (by
path), DICOM, VMS key file, iSyntax, CZI, KFB, then TIFF. Inside the TIFF probe, NDPI is decided
first, by content (the extension is never looked at):

1. Bytes 0-1 are `II` (little-endian) and bytes 2-3 are 42. Big-endian files are never NDPI.
2. `first64` = u64 LE at bytes 4..12 (bytes 4-7: classic first-IFD offset = low word; bytes 8-11:
   high word). `first64` must be smaller than the file length.
3. The directory at `first64` is parsed **in NDPI mode** (next section). If the parse succeeds
   and the directory contains tag 65420 with count > 0, the file is NDPI and the whole chain is
   read in NDPI mode.
4. Otherwise the file is reparsed as an ordinary classic TIFF from the low word alone
   (`first64 & 0xFFFF_FFFF`) and the other TIFF readers (Trestle, Leica SCN, Aperio, Huron,
   BIF, Philips, ARGOS, OME-TIFF, generic) get their chance.

The value of tag 65420 is never interpreted; only its presence matters.

## File structure

All integers are in file byte order (little-endian). All offsets are absolute file offsets.

### Header

```
0   2  "II"
2   2  42
4   4  first IFD offset, low 32 bits
8   4  first IFD offset, high 32 bits   (NDPI only; classic TIFF has no such field)
```

### IFD layout in NDPI mode

For an IFD at offset `O` with `N` entries:

| Offset | Size | Content |
|---|---|---|
| `O` | 2 | `N`, u16 (as classic TIFF) |
| `O+2` | `12·N` | classic entries: tag u16, type u16, count u32, value/offset u32 (`low4`) |
| `O+2+12N` | **8** | next IFD offset, u64 (classic TIFF: 4 bytes) |
| `O+2+12N+8` | `4·N` | one u32 per entry, in entry order: the high 32 bits (`ext`) of that entry's value/offset field |

A whole directory is therefore `2 + 16·N + 8` bytes and can be fetched in one read. A classic
parser reads a 4-byte next pointer, lands in the middle of the 8-byte one, and sees a broken
chain.

### Entry rules

Let `value_len = type_size × count` (RATIONAL/SRATIONAL: 8 bytes per value), `low4` the 4 classic
value bytes, `ext` the entry's high word.

1. **Inline** iff `value_len <= 4` **and the type is not ASCII**. For an ASCII value of 4 bytes or
   less, writers disagree: the field is an offset, or the text itself. In NDPI mode lamelle reads the
   bytes at the offset, keeps them when they are printable text ending in NUL, and else takes the
   field's own bytes. A standard TIFF parser would read short strings inline.
2. The 8-byte field is `low4 || ext` (low word first), decoded as one u64: `low32 | ext << 32`.
3. Inline value with `ext != 0`: a LONG is promoted to LONG8 and an SLONG to SLONG8, the value
   being the full 64-bit `low32 | ext << 32`. Any other inline type with a non-zero `ext` is an
   error. This is how a single inline StripOffsets / StripByteCounts above 4 GiB is stored.
4. Inline value with `ext == 0`: classic inline decode of the first `value_len` bytes.
5. Out-of-line value: offset `low32 | ext << 32`. The array elements keep their declared width
   (LONG elements stay 32-bit); there is no per-element high word in the container itself.
   Per-element high words exist only in dedicated tags (65432 for McuStarts).
6. Next-IFD pointer: always 8 bytes.

Offsets are absolute, never relative to the IFD. The chain ends at a zero next pointer; a
directory seen twice is a loop (error).

### Required tags per image

| Tag | Use |
|---|---|
| ImageWidth (256), ImageLength (257) | Image size; authoritative for restart-tiled levels (see Pixel data) |
| StripOffsets (273), StripByteCounts (279) | Exactly one strip: the JPEG `[offset, offset + count)` |
| 65421 | Source lens; classifies the image |
| XResolution (282), YResolution (283), ResolutionUnit (296) | IFD 0 only: pixel size |

### Hamamatsu private tags

| Tag | Name | Type | Meaning |
|---|---|---|---|
| 65324 | OffsetHighBytes | LONG array | High 32 bits of each element of an offset array. Not needed for single-strip images (the `ext` word carries the strip offset's high bits); not read by lamelle. |
| 65420 | format flag | any | Presence (count > 0) identifies NDPI. Value not interpreted. |
| 65421 | SourceLens | FLOAT | Objective magnification of this image. `> 0`: pyramid level; `-1`: macro; `-2`: map. |
| 65422 | XOffsetFromSlideCentre | signed int | X offset of the image from the slide centre (nanometres, unverified). |
| 65423 | YOffsetFromSlideCentre | signed int | Y offset, same. |
| 65424 | focal plane | signed int | Z offset of the focal plane (nanometres, unverified). 0 = the nominal plane. |
| 65426 | McuStarts | LONG array, one per segment | Offset of each restart segment's first entropy byte, relative to the strip start, low 32 bits. |
| 65427 | Reference | ASCII | Slide reference string. |
| 65432 | McuStartsHighBytes | LONG array, one per segment, optional | High 32 bits of each McuStarts element. |
| 65449 | property map | ASCII | `key=value` records separated by CRLF (scanner settings). |

Other private tags appear in public tag lists and are not read: 65325 (ByteCountHighBytes),
65425, 65428 (AuthCode), 65434-65436 (fluorescence, wavelengths), 65439-65442 (65442: scanner
serial number), 65458 (sampling). Their meanings are unverified.

## Levels and geometry

### Classifying images

For each directory in file order, `lens = 65421` read as a number (FLOAT, DOUBLE, RATIONAL or any
integer type, signed types sign-extended; missing = 0):

| `lens` | Image |
|---|---|
| `> 0` | pyramid level candidate |
| `-1` | `macro` associated image |
| `-2` | `map` (a low-resolution overview); not exposed |
| anything else | ignored |

A level candidate whose focal plane (65424, missing = 0) is not 0 is skipped: only the nominal
focal plane is exposed. Files with several focal planes repeat the whole pyramid per plane. No
pyramid level at all is an error.

Native levels are sorted by width, descending. Files are expected to store them largest first;
lamelle does not require it.

### Restart geometry of one level

From the JPEG header of the level (SOI ... SOS, see Pixel data):

- `Ri` = restart interval from DRI (0 if no DRI segment).
- MCU size: if the scan (SOS) has more than one component, `mcu_w = 8·Hmax`, `mcu_h = 8·Vmax`
  (largest sampling factors of the SOF components); a single-component scan has 8 × 8 MCUs.
  Typical: 4:4:4 → 8 × 8, 4:2:2 → 16 × 8, 4:2:0 → 16 × 16.
- `mcus_per_row = ceil(width / mcu_w)`.
- Constraints: `Ri <= mcus_per_row` and `mcus_per_row % Ri == 0`. Restart intervals never
  straddle MCU rows.
- Segment: `seg_w = mcu_w · Ri`, `seg_h = mcu_h` (one MCU row of `Ri` MCUs).
- Grid: `segs_x = mcus_per_row / Ri` segments per row, `segs_y = ceil(height / mcu_h)` rows,
  `n = segs_x · segs_y`. Segment number `i = row · segs_x + col` is the order of segments in the
  file.
- The right column and bottom row may be partial: the last segment of a row covers
  `width - (segs_x - 1)·seg_w` real pixels, the last segment row `height - (segs_y - 1)·seg_h`.

Without restart markers (`Ri == 0`) the whole JPEG is one tile of `width × height`.

### Derived levels

Every native level also yields levels at 1/2, 1/4 and 1/8, decoded by JPEG DCT-domain scaling,
for each `denom` in 2, 4, 8 such that `seg_w % denom == 0` and `seg_h % denom == 0` (for a
non-restart level, `seg` = the whole image). A derived level has `width / denom` × `height / denom`
(floor) pixels and the same segments.

Levels are keyed by width: native levels are visited largest first, each followed by its derived
levels, and a later level of the same width **replaces** the earlier one (the smaller source
decodes less). Two widths that differ only by rounding (e.g. 50001 and 50000) stay two separate
levels. The result is sorted by width, descending.

Downsample of level `k` = `(w0 / w_k + h0 / h_k) / 2`, in f64.

## Pixel data

### One JPEG per strip

The strip `[StripOffsets, StripOffsets + StripByteCounts)` is one baseline JPEG: SOI, APPn/COM,
DQT, DHT, SOF, optional DRI, SOS, entropy-coded data divided by `RSTm` markers, EOI. Each level
has its own tables; do not assume one header for the whole file.

SOF stores 16-bit dimensions. Levels wider or taller than 65535 do not fit; such JPEGs carry 0 or
a meaningless value in SOF X/Y. **TIFF ImageWidth/ImageLength are authoritative** whenever the
JPEG has restart markers. For a JPEG without restart markers with non-zero SOF dimensions, the SOF
dimensions are used instead of the TIFF ones.

### JPEG header

The header is the exact bytes `[strip_start, strip_start + header_len)`, from SOI through the end
of the SOS segment. Parsing: markers are `FF xx`; any number of `FF` fill bytes may precede a
marker; SOI, RSTm and TEM (`FF 01`) have no length; every other segment has a big-endian u16
length (>= 2) that includes itself. SOFn is `FF C0..CF` except C4, C8, CC. The entropy-coded data
starts at `scan_start = strip_start + header_len`.

SOF layout, relative to the `FF` of the marker:

```
+0  2  FF Cn
+2  2  Lf (BE)
+4  1  P, sample precision
+5  2  Y, height (BE)        <- patched per decode
+7  2  X, width (BE)         <- patched per decode
+9  1  Nf, components
+10 3·Nf  { C, H<<4 | V, Tq }
```

DRI layout: `FF DD 00 04 Ri_hi Ri_lo`.

### Segment byte ranges

`S[i]` = absolute offset of the first entropy byte of segment `i`:

- `S[0] = scan_start`.
- `S[i]`, `i > 0` = the byte right **after** the `FF Dm` marker that ends segment `i-1`, where
  `m = (i-1) mod 8`.
- `S[n] = strip_end = strip_start + StripByteCounts`.

Segment `i` occupies `[S[i], S[i+1])`. The range ends with the 2-byte marker that closes it:
`FF Dm` for every segment but the last, the strip's `FF D9` (EOI) for the last.

### Segment offsets from tags

When `n > 1`, 65426 has count `n` and 65432 is absent or also has count `n`:

```
S[i] = strip_start + (McuStarts[i] | McuStartsHigh[i] << 32)     i in 1..n
```

(high word 0 when 65432 is absent). Entry 0 is never needed: `S[0]` comes from the header length;
it is expected to equal `header_len` (unverified). A strip over 4 GiB without 65432 has wrapped
low words; offsets could be rebuilt by assuming they increase monotonically and adding `2^32` at
each decrease, but lamelle does not do this: it scans instead (below), because such a table fails
the monotonicity check.

The tag values are not guaranteed correct. A tag-derived `S[i]` can be checked for free: the two
bytes before it must be `FF D0..D7`.

### Segment offsets by scanning

Without usable tags, the segment boundaries are found by scanning `[scan_start, strip_end)` for
restart markers:

```
after_ff = false
for each byte b at offset p:
    if after_ff and b in D0..D7: record p + 1 as the next S[i]
    after_ff = (b == FF)
stop when n starts are known; fewer before strip_end is an error
```

- `FF 00` (byte stuffing in entropy data) is skipped because `00` is not a restart code.
- `FF FF Dm` (fill bytes before a marker) is handled because the second `FF` keeps `after_ff`.
- An `FF` at the end of a read chunk carries over to the next chunk.

### Decoding one segment, or a block of segments

A single segment `i` decodes as:

```
header (SOF Y/X patched to the segment's size)  ++  file[S[i] .. S[i+1])
with the last byte (the m of FF Dm, or D9) set to D9
```

The JPEG then contains exactly one restart interval and ends with EOI; the decoder never sees a
restart marker, so their numbering does not matter. Keeping the DRI segment in the header is
harmless. The SOF must be patched to the decoded size: a decoder that trusts the original SOF
would compute MCUs per row from the full width.

Several segments decode in one call: for a block of `kx × ky` segments (columns `c0..c0+kx`,
rows `r0..r0+ky`), the `kx` horizontally adjacent segments of one row are contiguous in the file
(`[S[r·segs_x + c0], S[r·segs_x + c0 + kx])`); the rows are concatenated in order. The JPEG is
the header with SOF X = `kx·seg_w`, Y = `min(ky·seg_h, height - r0·seg_h)`, followed by the
block's segments, each segment's closing marker rewritten to `RST(j mod 8)` for the `j`-th
segment of the block (0-based, block order) and the last one to EOI. With `Ri` unchanged, the
decoder sees a valid restart-coded image of the block's size.

### Colour

JPEG components are YCbCr (JFIF). The TIFF Photometric value of NDPI images is unverified and
lamelle does not use it.

## Missing data and background

None: every pixel of a level is inside a segment. Pixels of the last segment column beyond the
image width (MCU padding) are decoded and cropped.

## Associated images

| Name | Source | Notes |
|---|---|---|
| `macro` | The image with 65421 == -1 | A complete JPEG in its strip; size from its SOF. If several images have -1, the last one in file order is used. |

The `map` image (65421 == -2) is not exposed. No `label` or `thumbnail` exists.

## Properties

All read from IFD 0.

| Property | Source |
|---|---|
| `openslide.vendor` | `hamamatsu` |
| `tiff.ImageDescription`, `tiff.Make`, `tiff.Model`, `tiff.Software`, `tiff.DateTime` | ASCII tags 270, 271, 272, 305, 306 (trailing NULs removed) |
| `openslide.comment` | `tiff.ImageDescription` |
| `openslide.mpp-x`, `openslide.mpp-y` | `um_per_unit / XResolution`, `/ YResolution`; `um_per_unit` = 25400 for inch (also when ResolutionUnit is absent), 10000 for centimeter; other units, missing, zero or non-finite resolution: not set. NDPI files are expected to use centimeters (unverified). |
| `hamamatsu.SourceLens`, `openslide.objective-power` | 65421 as a number |
| `hamamatsu.XOffsetFromSlideCentre`, `hamamatsu.YOffsetFromSlideCentre` | 65422, 65423 as integers |
| `hamamatsu.Reference` | 65427 |
| `hamamatsu.<key>` | each CRLF-separated record of 65449, split on the first `=`; records with an empty key or value are skipped |

Records of 65449 are inserted after the fixed properties, so a record named `SourceLens` would
overwrite `hamamatsu.SourceLens`.

## ICC profile

None.

## Quirks

- **64-bit fields in a classic TIFF**: the header high word, 8-byte next pointers and the `ext`
  block apply only in NDPI mode. A file whose first directory is damaged in the trial parse is read
  as a classic TIFF with 32-bit offsets; a failure of the storage in the trial fails the open.
- **Short ASCII values** are out of line in some files and inline in others (entry rule 1).
- **SOF dimensions** are 0 or wrong on levels above 65535 pixels a side.
- **McuStarts may be absent, short, or wrong**; the format has no checksum. Scanning is always
  possible because restart markers are self-delimiting (`FF` in entropy data is stuffed as
  `FF 00`).
- **McuStarts count vs partial rows**: the expected count is `segs_x · ceil(height / mcu_h)`. If
  a file counts only whole segment rows (`floor`), the tag count differs and the table is not
  used. Which convention real files follow when `height % mcu_h != 0` is unverified.
- **Width not a multiple of the segment width**: `mcus_per_row` is a ceiling, so the real number
  of segments per row is `mcus_per_row / Ri`, not `floor(width / seg_w)`; using the floor would
  shift every row after the first. Whether such files exist is unverified.
- **Huge non-restart JPEGs**: a level without DRI must be decoded in one piece (`width × height ×
  3` bytes); such levels are normally small.
- **Focal planes**: a z-stack scan stores one pyramid per focal plane, distinguished only by
  65424.

## How lamelle reads it

- **Container** ([`crates/lamelle-core/src/formats/tiff/parser.rs`](../crates/lamelle-core/src/formats/tiff/parser.rs)): one read per
  directory (`2 + 16N + 8` bytes, a second read if more than 2 KiB); entry rules above;
  out-of-line values loaded lazily. Directory chains are capped at 4096 directories.
- **Open** ([`crates/lamelle-core/src/formats/ndpi/open.rs`](../crates/lamelle-core/src/formats/ndpi/open.rs)): per level, StripOffsets and
  StripByteCounts must each have exactly one value; the JPEG header is read from the strip start
  (64 KiB, growing ×4 up to 16 MiB until SOS is reached). Sizes: SOF size if `Ri == 0` and both
  are non-zero, else TIFF size. `Ri == 0` with more than `Limits::decode_pixels` pixels (2^27 by
  default) is an error; `Ri > 0` must satisfy the restart constraints. More segments than
  `strip length / 2 + 1`, or than 2^26, is an error. Directories with a non-zero focal plane
  (65424) are skipped.
- **Segment offsets** ([`crates/lamelle-core/src/formats/ndpi/strip.rs`](../crates/lamelle-core/src/formats/ndpi/strip.rs)): with usable
  tags, each block reads only the McuStarts / McuStartsHigh entries of its own segments (one small
  read; one a segment row when more than 1024 entries lie between two of its rows), so no read
  waits for a table of millions of entries. The resulting offsets must be
  strictly increasing and inside `[scan_start, strip_end]`; otherwise the strip is scanned. The
  scan runs once per strip (shared by every level decoded from it), in 4 MiB pieces, up to 16
  per round; it gives up once more bytes than a segment can hold pass without a marker. It keeps
  `n + 1` offsets in the slide's metadata cache, charged against `Limits::tile_table_bytes`.
- **Blocks**: a level is exposed as a grid of blocks of whole segments: `kx = ceil(128·denom /
  seg_w)` (clamped to `1..segs_x`), `ky = round(256²·denom² / (kx·seg_w·seg_h))` (clamped to
  `1..segs_y`), i.e. about 256 × 256 output pixels; the level's reported tile size is the block
  size `kx·seg_w/denom × ky·seg_h/denom`. Per block: one byte range per segment row, adjacent rows
  merged; the plan carries these ranges ([ARCHITECTURE, One read, end to end](../ARCHITECTURE.md#one-read-end-to-end)). A
  range over `Limits::tile_bytes` is an error. Decode: header + segments, markers rewritten as
  above (a block of `k > 1` segments must hold exactly `k` segment-end markers, the last at its
  end, else `Error::Corrupt`; a block of one segment is decoded as stored), then one JPEG call at `1/denom`
  ([`crates/lamelle-core/src/codecs/jpeg/restart.rs`](../crates/lamelle-core/src/codecs/jpeg/restart.rs)).
- **Decoder**: lamelle-jpeg scales in the IDCT for 1/2..1/8, to libjpeg-turbo's bytes.
- **Macro**: read of its strip (at most 256 MiB), decoded as a whole JPEG. A damaged macro
  (no strip, an unreadable table of strips, too large, a bad JPEG header) does not fail the open:
  it is listed and each read of it fails.
- See also: [ARCHITECTURE, Formats are data](../ARCHITECTURE.md#formats-are-data).

## Compatibility

Levels, geometry and pixels follow OpenSlide 4.0.1. Pixels are byte-identical to OpenSlide on the
NDPI test slides ([ARCHITECTURE, Tests](../ARCHITECTURE.md#tests)): lamelle-jpeg gives
libjpeg-turbo's bytes.

| Aspect | OpenSlide | lamelle |
|---|---|---|
| Detection | Trial NDPI parse of IFD 0 + tag 65420 | Same; little-endian only |
| Level order | Native levels must be strictly narrower than all previous ones, else open fails | Sorted by width |
| 65424 missing | Open fails | Treated as 0 |
| 65421 type | Must be float-typed, else open fails | Any numeric type |
| Strip count | Exactly one strip in every directory | Exactly one strip in level directories |
| JPEG components | Must be 3 | Not checked |
| SOF vs TIFF size | For restart levels up to 65500 px, SOF size must equal TIFF size | TIFF size used, SOF ignored |
| Restart grid | `floor(width / seg_w) × floor(height / seg_h)` segments: a partial right column or bottom row is not decoded | `segs_x × ceil(height / mcu_h)`: partial bottom row decoded |
| Bad McuStarts entry | Checked against the 2 preceding bytes; a mismatch is a read error | Range/monotonicity check, fallback to scanning |
| Derived levels | 1/2, 1/4, 1/8 by width, later wins | Same |
| Macro bytes | Read from the strip offset until EOI (StripByteCounts ignored) | Bounded by StripByteCounts, at most 256 MiB |
| Tile size hint | One segment (`seg_w × seg_h` / denom) | One block (about 256²) |
| Properties not produced by lamelle | `tiff.Artist`, `tiff.HostComputer`, `tiff.Copyright`, `tiff.DocumentName`, `tiff.XResolution`, `tiff.YResolution`, `tiff.XPosition`, `tiff.YPosition`, `tiff.ResolutionUnit` | |
| `openslide.quickhash-1` | SHA-256 over the IFD-0 TIFF strings and the narrowest level's strip bytes; not set when that strip exceeds 5 MiB | Not produced |
| Corrupt entropy data | The read fails (decoder warnings are treated as errors) | Decoder errors fail the read; decoder warnings unverified |
| Number formatting | Locale-independent formatter (exact form unverified) | Rust shortest round-trip (`20` for 20.0) |

## Open items

- **Block decodes with chroma subsampling**: blocks stack several segment rows in one decode. With
  2×1 or 2×2 sampling, fancy upsampling may read chroma across the segment edges inside a block,
  where a per-segment decode replicates edges. Parity is measured on the test slides; their
  sampling factors and the 4:2:0 case are not separately validated (the VMS reader decodes one
  segment per call in that case, see [vms.md](vms.md)).
- Other focal planes (65424 != 0) and the `map` image are not exposed.
- JPEG XR pages (TIFF compression 22610) are reported in some NDPI files; lamelle expects JPEG
  and fails on them (open fails if a level is JPEG XR).
- McuStarts with 32-bit wrap and no 65432 (strips > 4 GiB) cost a full scan; rebuilding by
  wrap detection is possible but unvalidated.
- Units of 65422/65423/65424 and the meaning of McuStarts entry 0 are unverified.
- Big-endian NDPI is not known to exist and is not accepted.

## References

- OpenSlide format notes: <https://openslide.org/formats/hamamatsu/>
- OpenSlide test data (NDPI): <https://openslide.cs.cmu.edu/download/openslide-testdata/Hamamatsu/>
- TIFF 6.0 specification (Adobe, 1992).
- ITU-T T.81 / ISO/IEC 10918-1, JPEG baseline: restart intervals (DRI, RSTm), byte stuffing, fill
  bytes.
