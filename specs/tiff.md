# TIFF and BigTIFF (container) and generic TIFF

| | |
|---|---|
| Format | TIFF 6.0 or BigTIFF container; images stored as tiles or strips; JPEG, JPEG 2000, LZW, Deflate, PackBits, Zstandard or uncompressed samples |
| File extensions | `.tif`, `.tiff` (generic); the same container carries `.svs`, `.scn`, `.bif`, `.ndpi`, Philips `.tiff` and the `.vsi` index file |
| Vendor / scanners | any writer of pyramidal tiled TIFF (converters, pyramid generators, some scanners); any TIFF writer for stripped images |
| lamelle | flavor `generic-tiff` (`Container::Tiff`, no vendor), reader in [`crates/lamelle-core/src/formats/generic_tiff/`](../crates/lamelle-core/src/formats/generic_tiff/); container parser and tiled image shared by every TIFF-based reader in [`crates/lamelle-core/src/formats/tiff/`](../crates/lamelle-core/src/formats/tiff/) |
| Support | classic TIFF and BigTIFF, both byte orders; tiled and stripped images; compressions 1, 5, 7, 8, 32773, 32946, 33003, 33005, 34712, 50000; 8-bit unsigned samples (16-bit with the sample codecs, reduced to 8), 1, 3 or 4+ samples per pixel, contiguous planes. Refused at open (`Error::Unsupported`): other compressions, bits per sample other than 8 or 16 (sample codecs; 8 for YCbCr), `BitsPerSample` differing between samples, predictor 3, 0, 2 or more than 64 samples per pixel (sample codecs), `SampleFormat` other than 1, photometric other than 0, 1, 2, 6 (sample codecs and JPEG), generic TIFF `Orientation` other than 1; for YCbCr sample codecs also: samples per pixel other than 3, `YCbCrSubsampling` values other than 1, 2, 4, predictor 2 with subsampling, non-finite `YCbCrCoefficients` (or a green weight that is not positive), non-finite `ReferenceBlackWhite` (or a value beyond ±65535); generic TIFF compressed strips of more than `Limits::decode_pixels` (2²⁷ by default) pixels; `PlanarConfiguration` 2 with more than one sample (OME-TIFF levels, and the associated images of every TIFF format, read 8-bit RGB planes) |

This document has two parts: the container, which every TIFF-based format in `specs/` builds on
([Aperio](aperio.md), [Huron](huron.md), [Philips TIFF](philips_tiff.md), [Leica SCN](leica_scn.md),
[NDPI](ndpi.md), [BIF](bif.md), [VSI](vsi.md)), and the generic TIFF format, the fallback
for any TIFF no vendor reader claims.

## Overview

A TIFF file is a header followed by a singly linked chain of Image File Directories (IFDs). Each
IFD describes one image with a sorted list of tagged fields; pixel data lives elsewhere in the
file, addressed by offset tables. Whole-slide formats use one IFD per pyramid level plus a few
for associated images (thumbnail, label, macro), and put vendor metadata in `ImageDescription`
(270) or XMP (700). BigTIFF is the same structure with 64-bit offsets and counts, needed for
files over 4 GiB.

A generic tiled TIFF is a pyramid with no vendor metadata: every tiled IFD is a level, the
largest first after sorting. A TIFF without tiles is read from its largest stripped image and that
image's reduced copies. It has no associated images; the only metadata is the TIFF tags
themselves (resolution, description, ICC profile).

## Detection

Container: the first 2 bytes are `II` (little-endian) or `MM` (big-endian) and the version at
offset 2 is 42 (classic) or 43 (BigTIFF). Anything else is not a TIFF. A file shorter than 8
bytes is not a TIFF.

NDPI dialect: a little-endian classic TIFF whose first IFD, parsed with NDPI rules (a 64-bit
first-IFD offset at bytes 4..12, see [ndpi.md](ndpi.md)), lies inside the file, parses, and
contains tag 65420 with a non-zero count. Otherwise the file is a plain classic TIFF with a 32-bit
first-IFD offset. The probe must not fire on ordinary TIFFs: bytes 8..12 of a classic TIFF are
usually the start of the first IFD or image data, so the 64-bit offset is out of range or does
not lead to a directory with tag 65420.

Format, among TIFF files, in this order (first match wins):

1. NDPI dialect -> [NDPI](ndpi.md).
2. Directory 0 `Software` starts with `MedScan`, directory 0 has an `ImageDescription` and every
   directory is tiled -> [Trestle](trestle.md).
3. Directory 0 `ImageDescription` is Leica XML and directory 0 is tiled -> [Leica SCN](leica_scn.md).
4. Directory 0 `ImageDescription` starts with `Aperio` -> [Aperio](aperio.md).
5. Directory 0 tiled and its `Make` starts with `Huron` -> [Huron](huron.md).
6. Directory 0 `XMP` contains `iScan` (BIF / Ventana) -> [BIF](bif.md).
7. Directory 0 `Software` starts with `Philips` and its `ImageDescription` is a Philips
   `DPUfsImport` XML -> [Philips TIFF](philips_tiff.md).
8. Directory 0 tiled with an ARGOS metadata tag 65000 -> [ARGOS](argos.md).
9. Directory 0 `ImageDescription` is OME-XML -> [OME-TIFF](ome-tiff.md).
10. Anything else -> generic TIFF.

Before trying TIFF, lamelle checks for a directory (DICOM series), `.mrxs`, `.vsi` (by
extension), the DICOM preamble, a VMS key file, the iSyntax header, the CZI header and the KFB header.

A generic TIFF with at least one tiled IFD (`TileWidth` present) reads its tiled IFDs only.
Without one it reads its stripped IFDs (`StripOffsets` present); with neither the open fails
("no image").

## File structure

### Header

```
offset  size  classic TIFF                       BigTIFF
0       2     "II" or "MM"                       same
2       2     42                                 43
4       2     first IFD offset (u32, bytes 4..8)  offset byte size, must be 8
6       2                                        padding, must be 0
8       8     (NDPI: high word of the first      first IFD offset (u64)
               IFD offset at bytes 8..12)
```

All multi-byte integers in the file (header, IFDs, values) use the byte order of bytes 0..2.

### IFD layout

```
classic                                    BigTIFF
u16  entry count N                         u64  entry count N
N x 12-byte entries                        N x 20-byte entries
u32  next IFD offset (0 = end of chain)    u64  next IFD offset (0 = end)

entry (classic, 12 bytes)                  entry (BigTIFF, 20 bytes)
u16  tag                                   u16  tag
u16  field type                            u16  field type
u32  count (number of values)              u64  count
4    value, or offset of the value         8    value, or offset of the value
```

Entries are sorted by tag in a valid file; a reader should not rely on it (lamelle sorts them
after reading).

### Field types

| Type | Name | Size (bytes per value) |
|---|---|---|
| 1 | BYTE | 1 |
| 2 | ASCII | 1 |
| 3 | SHORT | 2 |
| 4 | LONG | 4 |
| 5 | RATIONAL (two LONGs: numerator, denominator) | 8 |
| 6 | SBYTE | 1 |
| 7 | UNDEFINED | 1 |
| 8 | SSHORT | 2 |
| 9 | SLONG | 4 |
| 10 | SRATIONAL | 8 |
| 11 | FLOAT | 4 |
| 12 | DOUBLE | 8 |
| 13 | IFD (offset) | 4 |
| 16 | LONG8 (BigTIFF) | 8 |
| 17 | SLONG8 (BigTIFF) | 8 |
| 18 | IFD8 (BigTIFF) | 8 |

Any other type is unknown; its size cannot be computed. The byte length of a value is
`size x count`, computed with an overflow check.

### Inline and out-of-line values

A value is stored in the entry itself when its byte length is at most 4 (classic) or 8 (BigTIFF);
otherwise the entry holds the file offset of the value (u32 classic, u64 BigTIFF). Inline values
are left-justified in the 4 or 8 bytes and must be decoded with the file byte order, for every
type including ASCII and LONG8 (a one-tile BigTIFF level stores its single LONG8 tile offset
inline: masking it to 32 bits reads the wrong place in files over 4 GiB).

- ASCII: NUL-terminated strings; `count` includes the terminator. Writers do omit it: accept a
  value without trailing NUL (cut at `count`). A value can hold several NUL-separated strings.
- RATIONAL with denominator 0 is invalid; treat the tag as absent.

### Directory chain

- Follow next-IFD offsets from the header until 0. Remember visited offsets: a repeated offset is
  a loop and the file is invalid (not silently truncated). Cap the number of directories (lamelle:
  more than 4096 is treated as a loop).
- Directories may name the same bytes of the file: bound what an open reads for all of them, not
  only each value (lamelle: tag values of 256 MiB in all by default, four times
  `Limits::tag_bytes`; at most 64 levels).
- A first-IFD offset of 0 means no directories: the file is not a usable TIFF.
- An IFD whose offset is past the end of the file, or truncated, makes the open fail.
- SubIFDs (tag 330) are not part of the main chain. None of the formats in `specs/` that follow
  OpenSlide treat SubIFD images as levels; only [OME-TIFF](ome-tiff.md) reads them, appended
  after the main chain when asked for. Directory indices below always mean main-chain positions.
- BigTIFF entry counts above 65535 are rejected by lamelle as implausible.

### NDPI dialect

Classic 12-byte entries, but 8-byte next-IFD pointers and, after each IFD, a block of `4 x N`
bytes holding the high 32 bits of every entry's value/offset field. See [ndpi.md](ndpi.md).

### Tags

| Tag | Name | Type | Use |
|---|---|---|---|
| 254 | NewSubfileType | LONG | bit 0: reduced-resolution image; Aperio label (1) / macro (9) |
| 256, 257 | ImageWidth, ImageLength | SHORT/LONG | image size (padded size in Philips TIFF) |
| 258 | BitsPerSample | SHORT, one per sample | 8, or 16 for sample codecs, the same for every sample (JPEG and JPEG 2000: not checked) |
| 259 | Compression | SHORT | codec, see [Pixel data](#pixel-data) |
| 262 | PhotometricInterpretation | SHORT | 0 WhiteIsZero, 1 BlackIsZero, 2 RGB, 6 YCbCr; selects the JPEG colour transform and the conversion of sample codecs |
| 269 | DocumentName | ASCII | `tiff.DocumentName` |
| 270 | ImageDescription | ASCII | vendor metadata (Aperio text, Philips / Leica XML), `tiff.ImageDescription`, `openslide.comment` |
| 271, 272 | Make, Model | ASCII | `tiff.*` |
| 273, 279 | StripOffsets, StripByteCounts | SHORT/LONG/LONG8 | strip locations |
| 277 | SamplesPerPixel | SHORT | 1, 3 or 4+ |
| 278 | RowsPerStrip | SHORT/LONG | strip height; default: the whole image |
| 282, 283 | XResolution, YResolution | RATIONAL | pixels per resolution unit; mpp |
| 284 | PlanarConfiguration | SHORT | 1 contiguous, 2 separate planes (read for 8-bit RGB in OME-TIFF and in associated images) |
| 286, 287 | XPosition, YPosition | RATIONAL | `tiff.XPosition`, `tiff.YPosition` |
| 296 | ResolutionUnit | SHORT | 1 none, 2 inch (default), 3 centimetre |
| 305 | Software | ASCII | `tiff.Software`; Philips detection |
| 306 | DateTime | ASCII | `tiff.DateTime` |
| 315, 316 | Artist, HostComputer | ASCII | `tiff.*` |
| 317 | Predictor | SHORT | 1 none, 2 horizontal differencing, 3 floating point |
| 322, 323 | TileWidth, TileLength | SHORT/LONG | tile size; presence of TileWidth = tiled |
| 324, 325 | TileOffsets, TileByteCounts | LONG/LONG8 | tile locations, `tiles_across x tiles_down` entries (per plane) |
| 330 | SubIFDs | IFD/LONG | followed for OME-TIFF only |
| 338 | ExtraSamples | SHORT | 0 unspecified, 1 associated alpha, 2 unassociated alpha |
| 339 | SampleFormat | SHORT | 1 unsigned integer (required), 2 signed, 3 float |
| 347 | JPEGTables | UNDEFINED | shared JPEG tables of abbreviated tile streams |
| 529 | YCbCrCoefficients | RATIONAL x3 | non-JPEG YCbCr luma weights; default 0.299, 0.587, 0.114 |
| 530 | YCbCrSubsampling | SHORT x2 | non-JPEG YCbCr data units, across then down, each 1, 2 or 4; default 2, 2; ignored for JPEG (the SOF decides) |
| 531 | YCbCrPositioning | SHORT | non-JPEG YCbCr: 1 centred, 2 co-sited chroma; ignored (as libtiff) |
| 532 | ReferenceBlackWhite | RATIONAL x6 | non-JPEG YCbCr black and white codes of Y, Cb, Cr; default 0, 255, 128, 255, 128, 255 (libtiff's) |
| 700 | XMP | BYTE/UNDEFINED | BIF metadata |
| 32997 | ImageDepth (SGI) | LONG | Aperio: must be 1 when present |
| 33432 | Copyright | ASCII | `tiff.Copyright` |
| 34675 | ICCProfile | UNDEFINED | ICC profile of the image |
| 65420 | (Hamamatsu) | | NDPI marker |

### Tiles and strips

A directory is tiled when `TileWidth` and `TileLength` are present (with a non-zero count);
otherwise it is stripped.

Tiled:

```
tiles_across = ceil(ImageWidth  / TileWidth)
tiles_down   = ceil(ImageLength / TileLength)
index(col, row) = row * tiles_across + col                (PlanarConfiguration 1)
index(plane, col, row) = plane * tiles_across * tiles_down
                         + row * tiles_across + col       (PlanarConfiguration 2)
```

Tile size should be a multiple of 16. Every tile is stored at full `TileWidth x TileLength`:
tiles on the right and bottom edges are padded, and the padding is not image content (it must
never be shown).

Stripped: each strip is `RowsPerStrip` full-width rows (default: the whole image, so one strip);
the last strip holds the remaining `ImageLength - k * RowsPerStrip` rows and is not padded.
`StripOffsets` / `StripByteCounts` have `ceil(ImageLength / RowsPerStrip)` entries.

TileOffsets and TileByteCounts must have at least `tiles_across x tiles_down` entries (per
plane). Tiled files written before TIFF 6.0 (libtiff's `cramps-tile.tif`, `quad-tile.tif`) keep
the tile table in StripOffsets and StripByteCounts: libtiff reads both pairs as one field, so a
tiled directory without the tile tags reads the strip tags instead, with the same count check. An entry with byte count 0 (or offset 0) means the tile is absent: plain TIFF does not
allow it, but slides converted from WSI formats have them (see
[Missing data](#missing-data-and-background)).

### JPEGTables

`JPEGTables` (347, UNDEFINED, count = byte length) is an abbreviated tables-only JPEG stream:

```
FF D8                 SOI
FF DB ...             one or more DQT and/or
FF C4 ...             DHT segments
FF D9                 EOI
```

Tiles and strips are then abbreviated image streams: `FF D8`, optional DRI/APPn/DQT/DHT, a
baseline or extended sequential SOF (`FF C0`/`FF C1`; progressive is not allowed in TIFF), SOS,
entropy-coded data, `FF D9`. A table in the tile overrides the table with the same slot id from
`JPEGTables`. All the tables a stream may define take under 3 KiB; lamelle refuses a directory
whose `JPEGTables` is over 64 KiB.

## Levels and geometry

Generic TIFF:

1. Every tiled IFD is a candidate level. The first tiled IFD must be usable; a later IFD that
   lamelle cannot read (unsupported compression or sample layout) is skipped. An `Orientation`
   other than 1 on any tiled IFD fails the open.
2. Levels are sorted by `ImageWidth`, descending, stable (equal widths keep file order; heights
   are not compared; duplicates are kept).
3. Downsample of level `i`: `((w0 / wi) + (h0 / hi)) / 2`.
4. Tile grid: the TIFF tile grid of each level; `Level::tile_width/height` = `TileWidth/TileLength`.

No placement, overlaps or offsets: each level covers the whole image.

Generic TIFF without tiled IFDs (OpenSlide refuses these):

1. Level 0 is the stripped IFD of largest `ImageWidth x ImageLength` (the first on ties); it must
   be usable.
2. Another stripped IFD is a level when it is marked as a reduced image (`NewSubfileType` bit 0),
   is smaller on both sides, and has the same shape: `|h * w0 - w * h0| <= w0 + h0` (each side
   rounded either way). Thumbnails of another shape, label and macro pages (bit 0 clear) and
   unreadable IFDs are left out. Then sorted and sized as above.
3. Tile grid: one tile per strip, `ImageWidth x RowsPerStrip` (`Level::tile_width/height`).
   Uncompressed strips (not YCbCr) of more than 2²⁰ pixels are read in parts of `max(1, 2²⁰ / ImageWidth)`
   rows (lowered to a divisor of `RowsPerStrip` when there are several strips, so that no part
   crosses a strip end); the parts are the tiles. An image stored as one strip is then not read
   whole for every region. A part past the end of a short strip is absent (background); within a
   part, rows past the end are zeros, as for a strip read whole.
4. Compressed strips are decoded whole: an IFD whose strips hold more than
   `Limits::decode_pixels` pixels (2²⁷ by default) is refused (`Error::Unsupported`) at open for
   level 0, left out otherwise. Decoded strips too heavy for the shards of the cache (over about
   6 MiB with the default 256 MiB tile cache) are kept in a separate segment: 4 of them within a
   quarter of the cache, and up to half of it (128 MiB by default) in bytes that the other chunks
   leave unused or that the segment has earned. A strip decoded again soon after it was dropped
   earns its bytes, a chunk decoded for the rest of the cache takes its bytes back. So when the tiles
   of slides read before fill the cache, large strips are decoded twice, then stay; a scan, which
   reads each strip once, takes no room. The price: the slide that gave the room, read again later,
   has some of its tiles decoded again, once. Read at the same time in a cache too small for both,
   each slide has some decoded again. A strip that does not fit in the segment is not kept, so each
   region decodes it again.

## Pixel data

### Compressions

| Code | Name | lamelle |
|---|---|---|
| 1 | none | yes |
| 2, 3, 4 | CCITT (1-bit) | no |
| 5 | LZW | yes |
| 6 | old-style JPEG | no |
| 7 | JPEG (TIFF Technote 2) | yes |
| 8, 32946 | Deflate (zlib) | yes |
| 32773 | PackBits | yes |
| 33003 | Aperio JPEG 2000, YCbCr samples | yes |
| 33005 | Aperio JPEG 2000, RGB samples (or codestream MCT) | yes |
| 34712 | JPEG 2000 | yes (as 33005) |
| 34887 | LERC | no |
| 34925 | LZMA | no |
| 50000 | ZSTD | yes |
| 50001 | WebP | no |
| 50002 | JPEG XL | no |

The decision is made per directory at open: a slide whose tiles could not be decoded fails once,
at open, with `Unsupported`, rather than on every tile.

### JPEG (7)

Build one complete stream per tile:

```
out  = FF D8
out += JPEGTables without its leading FF D8, up to its FF D9 (when present)
out += tile without its leading FF D8
```

The tables must come before the SOF (DQT must precede the frame that uses it); right after SOI is
always legal. Tables without a trailing EOI, and tiles without SOI or without EOI, occur in real
files: trim only what is there. The tables end at their EOI marker, found by walking the segments:
a byte after it (a writer that pads the tables to an even length) is dropped, as libtiff ignores
it. Tiles may carry their own tables; later tables with the same id
replace earlier ones.

Colour: the TIFF `PhotometricInterpretation` says what the three components are; the JPEG
stream's markers (JFIF APP0, Adobe APP14 transform flag, component ids 1/2/3 or `R`/`G`/`B`) can
disagree and must not override it:

| Photometric | Stream markers say | Correct output |
|---|---|---|
| 2 RGB | YCbCr (JFIF, Adobe transform 1, ids 1,2,3, or nothing) | components are R, G, B: no transform |
| 2 RGB | RGB (Adobe transform 0, ids R,G,B) | no transform |
| 6 YCbCr | YCbCr | YCbCr -> RGB (JFIF / BT.601 full range) |
| 6 YCbCr | RGB (Adobe transform 0, ids R,G,B) | YCbCr -> RGB |
| 1 BlackIsZero, 1 sample | greyscale | grey replicated to R, G, B |

A directory without the tag says nothing: the stream's markers decide, as in a JPEG file.

Aperio writes `JPEG/RGB` slides as Photometric 2 with untransformed RGB components and no marker
saying so: a decoder that trusts the stream default (YCbCr) gets wrong colours.

Chroma subsampling comes from the SOF component sampling factors; `YCbCrSubsampling` (530) is
ignored for JPEG. Edge tiles are padded to the full tile size; the decoded frame must be at least
the tile size.

### JPEG 2000 (33003, 33005, 34712)

- Tile data is a raw J2K codestream starting with SOC `FF 4F` (Aperio). A JP2 file (box signature
  `00 00 00 0C 6A 50 20 20 0D 0A 87 0A`, `jP  ` at bytes 4..8) may be met under 34712; the
  codestream is in its `jp2c` box.
- The colour space comes from the TIFF compression code, never from the codestream: 33003 = the
  three components are Y, Cb, Cr, convert; 33005 = RGB, where "RGB" includes a codestream
  multiple-component transform, which the J2K decoder undoes itself; 34712 is read as 33005.
- Expect 3 components of 8-bit unsigned precision. The decoded image must cover the tile size.
- Chroma of 33003 is usually subsampled 2:1 horizontally (Y full, Cb/Cr half width, full height).
  Take the subsampling of each component from its `XRsiz`/`YRsiz` (dx, dy) in the SIZ marker,
  not from width ratios (they break on odd sizes); an odd last column shares the last chroma
  sample. Other subsamplings: nearest-neighbour chroma (`x / dx`, `y / dy`).
- YCbCr -> RGB for 33003, integer form (clamp each result to 0..255):

```
R = Y + round(1.402 * (Cr - 128))
G = Y + ((round(65536 * (0.5 - 0.34414 * (Cb - 128))) + round(65536 * (-0.71414 * (Cr - 128)))) >> 16)
B = Y + round(1.772 * (Cb - 128))
```

  (`>>` is an arithmetic shift; the `0.5` inside the Cb term performs the rounding.) The three
  terms depend on one 8-bit value each, so they are four 256-entry tables.

### Sample codecs (1, 5, 8, 32946, 32773, 50000)

After decompression the data is `width x height x SamplesPerPixel` samples (strips: the strip's
rows), row-major, interleaved, of 8 or 16 bits (`BitsPerSample`; the first value is used); YCbCr
samples are in data units (below). 16-bit samples are in the file's byte order (`II` or `MM`). A
tile or strip of more samples than `Limits::decode_pixels` pixels of 16-bit RGB (768 MiB by
default) fails to decode before anything is allocated.

- LZW (5): TIFF LZW, codes MSB-first, 9 to 12 bits, with the "early change" (code width grows one
  code early). Some writers omit the end-of-information code: accept the data when enough bytes
  were decoded. Old-style LZW (libtiff before 5.0, libtiff's `quad-lzw.tif`) has LSB-first codes
  and no early change, as GIF; libtiff tells it from its first code, the clear code 256 LSB-first:
  a stream whose first byte is `00` and second byte odd. lamelle does the same, per tile or strip.
- Deflate (8 and 32946): a zlib stream (2-byte header, deflate data, Adler-32).
- PackBits (32773): header byte `n` as signed: `0..=127` copy the next `n + 1` bytes; `-1..=-127`
  repeat the next byte `1 - n` times; `-128` is a no-op.
- Zstandard (50000): one Zstandard frame.
- Short data (a strip or tile that decodes to fewer bytes than its size) is padded with zeros,
  unless a tile or strip of more than 1 MiB of samples decodes to less than 1/16 of them: that
  fails to decode. A Deflate stream is short this way only when it is complete: one cut before its
  end, which has not yet given the whole tile, fails to decode and is not padded.
- Predictor 2: per row and per sample, `s[i] += s[i - SamplesPerPixel]`, wrapping at the sample
  size (8 or 16 bits; 16-bit samples are put in native order first). Predictor 3 (floating point,
  byte-plane shuffle, TIFF Technote 3) only applies to float samples: refused at open, as libtiff
  refuses it on integer samples.
- 16-bit to 8-bit, as libtiff's `TIFFReadRGBATile` (`tif_getimage.c`), which OpenSlide reads every
  non-JPEG generic TIFF with: RGB (Photometric 2) rounds, `(v + 128) / 257`
  (`BuildMapBitdepth16To8`); grey (Photometric 0 and 1) keeps the high byte, `v >> 8`
  (`put16bitbwtile`), then inverts for Photometric 0. 0x00ff is 1 as RGB, 0 as grey.
- Samples to RGB: 3 samples as R, G, B; 1 sample as grey (Photometric 0 inverted: `255 - v`);
  4 or more: the first three, extra samples (alpha) dropped; Photometric 6: YCbCr, below.

YCbCr samples (Photometric 6, TIFF 6.0 section 21), 8-bit, 3 samples per pixel, contiguous:

- With `YCbCrSubsampling` H, V (default 2, 2) the data is a sequence of data units, row-major
  over the tile or strip: H x V luma samples (row-major inside the unit), then one Cb and one Cr.
  A tile or strip whose width or height is not a multiple of H or V is padded to whole units:
  `ceil(w / H) * ceil(h / V)` units of `H * V + 2` bytes. The padding is decoded and dropped.
- Each chroma pair applies to the H x V pixels of its unit (no interpolation);
  `YCbCrPositioning` is ignored, as in libtiff's `TIFFRGBAImage`.
- To RGB, libtiff's `TIFFYCbCrToRGBInit` (what OpenSlide reads these images with), single
  precision, `FIX(x) = (int)(x * 65536 + 0.5)`, `Code2V(c, B, W, R) = (c - (int)B) * R / (W - B)`
  (`W - B` of 0 taken as 1), clamped to -4096..4096 and truncated; Lr, Lg, Lb from
  `YCbCrCoefficients`, Bx, Wx from `ReferenceBlackWhite`:

```
D1 = FIX(2 - 2 Lr)   D2 = -FIX(Lr (2 - 2 Lr) / Lg)   D3 = FIX(2 - 2 Lb)   D4 = -FIX(Lb (2 - 2 Lb) / Lg)
y  = Code2V(Y, By, Wy, 255)
cr = Code2V(Cr - 128, BCr - 128, WCr - 128, 127)      cb = the same with Cb
R  = y + ((D1 cr + 32768) >> 16)
G  = y + ((D2 cr + D4 cb + 32768) >> 16)
B  = y + ((D3 cb + 32768) >> 16)
```

  each clamped to 0..255 (the factors are clamped to 0..2 first). With the default tags this
  differs from the JPEG 2000 formula below by one level of G for 35 of the 65536 (Cb, Cr) pairs.
- Predictor 2 is undone before the conversion when there is no subsampling (1, 1: the units are
  pixels, laid out as RGB). With subsampling it is refused: libtiff differences tiles in rows of
  `TileWidth x 3` bytes and strips in rows of a unit row / V bytes, and fails on some
  subsamplings, so no layout is common to the files that exist.
- Checked byte for byte against libtiff 4.5.1 `TIFFReadRGBAImage`: `dscf0013.tif` (uncompressed,
  2x1, strips of 15 rows) and `ycbcr-cat.tif` (LZW, 2x2, Lr 0.2989, a last strip of 5 rows) of the
  libtiff test images (`pics-3.8.0.tar.gz`), and 500x300 images written by libtiff in 128x64 tiles
  for subsamplings 1x1 (predictor 2), 1x2, 2x1, 2x2, 4x1, 4x2, 4x4, every sample codec, studio
  `ReferenceBlackWhite` and BT.709 coefficients.

The full TIFF model has more (Palette, CMYK, 1/2/4-bit, 32-bit and float samples, separate planes, associated alpha
kept and unassociated alpha premultiplied for premultiplied output); lamelle implements the subset
above and refuses the rest where it can tell (see Support, Open items).

### Edge tiles

Decode the full padded tile and copy only the part inside the image (`ImageWidth - col * tw` by
`ImageLength - row * th`). Never expose padding rows or columns.

## Missing data and background

- Generic TIFF: a tile with TileByteCounts 0 or TileOffsets 0 is not painted. The output keeps
  the background: white for RGB reads, transparent for RGBA. No other level is used to fill it.
- A tile entry larger than `Limits::tile_bytes` (256 MiB by default) fails the read that needs
  it (`Error::LimitExceeded`); `Slide::data_regions` counts it as absent.
- `Slide::data_regions` lists the groups of tiles present (offset and byte count non-zero).
- Regions outside the level are background.

## Associated images

None for generic TIFF.

## Properties

| Property | Source |
|---|---|
| `openslide.vendor` | `generic-tiff` |
| `openslide.comment`, `tiff.ImageDescription` | `ImageDescription` of the level-0 directory |
| `openslide.mpp-x`, `openslide.mpp-y` | `XResolution`, `YResolution` of the level-0 directory, see below |

mpp from resolution tags:

- `ResolutionUnit` absent -> inch.
- inch (2): `mpp = 25400 / res`; centimetre (3): `mpp = 10000 / res`; none (1) or other: no mpp.
- A resolution that is absent, zero, negative, non-finite or a rational with denominator 0 gives
  no value.

No objective power, bounds or background colour for generic TIFF.

## ICC profile

Tag 34675 (UNDEFINED) of the directory, a full ICC profile. The slide's profile is the one of the
level-0 directory; other directories' profiles are ignored. Profiles can be large (13 MB on some
scanners, repeated in every directory): store `(offset, length)` at open and read the bytes only
when asked.

## Quirks

- Inline ASCII and LONG8 values in big-endian files must be read in big-endian order like any
  other inline value.
- Missing NUL terminator on ASCII values.
- TileByteCounts 0 in otherwise valid files (WSI-derived TIFFs).
- JPEG tables without EOI; tiles without SOI or EOI.
- An Adobe APP14 marker with an unknown transform value: strict decoders that promote warnings to
  errors fail the tile.
- Classic TIFF files over 4 GiB cannot address their data with 32-bit offsets; NDPI works around
  it with its dialect, everyone else must use BigTIFF.

## How lamelle reads it

- **Lazy directories** (`crates/lamelle-core/src/formats/tiff/parser.rs`): open reads the IFD entries only (one read of
  2 KiB per IFD, a second when it has more entries). Out-of-line values (tile tables, ICC, XML,
  JPEG tables) stay on disk until a reader asks. On object stores the first IFD and, for files
  over 4 MiB, the last 1 MiB of the file are fetched together (writers often put small levels
  and associated directories at the end), and after the chain is walked every out-of-line value of 64 KiB or
  less is fetched in one batch.
- **Tile tables** (`crates/lamelle-core/src/formats/tiff/image.rs`, `TiffImage`): `TileOffsets`/`TileByteCounts` (or
  the strip tables, of stripped directories and of tiled ones without the tile tags) are loaded
  together on the first read of a level and kept in the slide's metadata cache (16 bytes per
  tile: a 100k-tile level costs 1.6 MB). Positional reads, no lock.
- **Defaults** when a tag is absent: Compression 1, Photometric 2, SamplesPerPixel 1,
  BitsPerSample 8, Predictor 1, PlanarConfiguration 1, SampleFormat 1, RowsPerStrip = image height;
  for YCbCr sample codecs YCbCrSubsampling 2, 2, YCbCrCoefficients 0.299, 0.587, 0.114,
  ReferenceBlackWhite 0, 255, 128, 255, 128, 255.
  Zero image or tile size is an error.
- **Plans**: a region's tiles with their byte ranges become a plan
  ([ARCHITECTURE, One read, end to end](../ARCHITECTURE.md#one-read-end-to-end)); absent tiles are left out. A tile of 256K pixels or
  more (64K for JPEG 2000, 16K for LZW and Deflate) is handed to the decode pool.
- **JPEG**: tables and tile spliced in a thread-local buffer, decoded in one call by lamelle-jpeg. Photometric 2 and 6 give the decoder its colour
  transform (none, YCbCr -> RGB), over the stream's markers; other photometrics, and a directory
  without one, follow the stream. See [ARCHITECTURE, Formats are data](../ARCHITECTURE.md#formats-are-data)
  and [Codecs](../ARCHITECTURE.md#codecs).
- **JPEG 2000**: lamelle-j2k; JP2 vs J2K by signature; 33003 converted with
  the table form of the formula above.
- **Associated images** of the vendor readers decode the whole directory onto a white RGB canvas;
  absent tiles or strips stay white.

## Compatibility

OpenSlide's `generic-tiff` vendor is the reference. Generic TIFF levels decode through the same
tile path as Philips TIFF and Aperio levels, which are byte-identical to OpenSlide 4.0.1 on their
test slides (see [philips_tiff.md](philips_tiff.md#compatibility), [aperio.md](aperio.md#compatibility)).
Differences in behaviour:

| Topic | OpenSlide | lamelle |
|---|---|---|
| Detection order (TIFF vendors lamelle reads) | NDPI, Aperio, Leica, Philips, Ventana/BIF, then generic (first match wins) | NDPI, Trestle, Leica, Aperio, Huron, BIF, Philips, ARGOS, OME-TIFF, generic |
| Output pixels | premultiplied ARGB, transparent outside data | RGB on a background colour, or straight RGBA |
| JPEG decoding | accurate integer IDCT, fancy (triangle) chroma upsampling | the same as OpenSlide (lamelle-jpeg gives libjpeg-turbo's bytes) |
| Level selection | directory 0 plus tiled directories with NewSubfileType bit 0 set | every tiled directory |
| TIFF without tiled directories | refused ("TIFF is not tiled") | largest stripped image and its same-shape reduced copies |
| Unsupported compression in a level | open fails | first tiled directory: open fails; later directories skipped |
| JPEG 2000 33003/33005 in generic TIFF | open fails | decoded |
| Bit depth other than 8 (or 16 with the sample codecs) | open succeeds, reads fail | open fails (`Unsupported`) |
| Non-monotonic downsamples after sort | open fails | accepted |
| JPEG decode warnings (extraneous bytes, premature end) | fatal for the tile | fatal for the tile (lamelle-jpeg in strict mode), except a stream that only lacks its EOI, which decodes |
| JPEG frame larger than the tile | error | refused before decoding; a bottom strip or edge tile stored at the full tile size is accepted and clipped |
| Errors | sticky: the handle fails every later call | per call; the handle stays usable |
| ASCII with embedded NUL | cut at the first NUL | trailing NULs removed only |
| Source directory of comment/mpp | directory 0 | directory of the widest level (the same in practice) |
| mpp with only one valid resolution | neither `mpp-x` nor `mpp-y` | the valid one only |
| Number formatting | C `%.17g` (0.2527 -> `0.25269999999999998`) | shortest round-trip (`0.2527`) |
| Missing tiles | transparent; `openslide.bounds-*` from the non-missing tiles of the largest level (`0,0,0,0` when all are missing; absent when none is missing) | background (white RGB / transparent RGBA); no bounds |
| `tiff.*` properties | `ImageDescription`, `Make`, `Model`, `Software`, `DateTime`, `Artist`, `HostComputer`, `Copyright`, `DocumentName`, `XResolution`, `YResolution` (`%.17g`), `XPosition`, `YPosition`, `ResolutionUnit` (`none`/`inch`/`centimeter`/`unknown`, `inch` when absent) | `tiff.ImageDescription` only |
| Level, associated and ICC size properties (`openslide.level[N].*`, `openslide.icc-size`...) | yes | not as properties (API) |
| `openslide.quickhash-1` | yes | no |

OpenSlide reads the missing-tile table of plane 0 only for PlanarConfiguration 2; lamelle reads
separate planes only in OME-TIFF and in associated images.

Non-JPEG YCbCr levels match libtiff's `TIFFReadRGBAImage` byte for byte (the files listed in
[Sample codecs](#sample-codecs-1-5-8-32946-32773-50000)), except for 4x4 subsampling
where the image's right edge cuts a tile: libtiff's `putcontig8bitYCbCr44tile` steps over the cut
part with 10 bytes per unit instead of 18, so the pixels of that tile column below its first unit
row come out wrong; lamelle follows the specification there.

### Quickhash

`openslide.quickhash-1`, for slides compared against OpenSlide output: SHA-256, lower-case hex,
over:

1. The raw on-disk bytes of every tile (or strip, when the directory has no TileOffsets) of the
   lowest-resolution level directory, in index order, `bytecount` bytes at `offset` (zero-length
   entries contribute nothing). Offsets and byte counts must have the same non-zero count. If the
   sum of byte counts exceeds 5 MiB (`5 << 20`), no hash is computed and the property is absent
   (the open still succeeds). A short read fails the open. Lowest level: the smallest width
   after the sort (generic TIFF), the last tiled directory in file order (Aperio).
2. For each of `tiff.ImageDescription`, `tiff.Make`, `tiff.Model`, `tiff.Software`,
   `tiff.DateTime`, `tiff.Artist`, `tiff.HostComputer`, `tiff.Copyright`, `tiff.DocumentName`, in
   this order, read from directory 0: the property name bytes, `\0`, the value bytes (up to the
   first NUL; empty when the tag is absent), `\0`.

Reference digests (OpenSlide test data): `CMU-1-JP2K-33005.svs` `6a3d9c6e...a922fd`,
`JP2K-33003-1.svs` `3380de13...1453ac`, `CMU-1-Small-Region.svs` `6335ea0e...21d5c`, Generic-TIFF
`CMU-1.tiff` `428aa6ab...29f1a9f`.

## Open items

- Palette (Photometric 3), CMYK (5) and CIELab (8) samples are refused.
- Non-JPEG YCbCr: predictor 2 with subsampling is refused (no common layout, see Sample codecs);
  `YCbCrPositioning` is ignored (chroma replicated over its unit, no interpolation).
- Extra samples are dropped whatever `ExtraSamples` says; associated/unassociated alpha is not
  honoured.
- WebP, LERC, LZMA, JPEG XL, CCITT and old-style JPEG are refused.
- Float, signed and 32-bit samples are refused. 12-bit JPEG tiles (compression 7 with
  `BitsPerSample` 12) are not checked at open and fail at decode; OpenSlide cannot read them either
  (`TIFFRGBAImageOK` takes 1, 2, 4, 8 and 16 bits only).
- Predictor 2 is undone for every sample codec; libtiff ignores the `Predictor` tag on uncompressed
  and PackBits data.
- OpenSlide 4.0.1 opens no big-endian classic TIFF (it reads the first IFD offset as 8 bytes and
  masks the high ones, which is right only for `II`): the 16-bit `MM` path is checked against
  tifffile values, not OpenSlide.
- BigTIFF header fields at bytes 4..8 (offset size 8, padding 0) are not checked.
- Unknown field types are only rejected when the value is read.
- No plain generic TIFF is in the automated pixel-parity set yet.
- Stripped generic TIFF: compressed strips are decoded whole (a large JPEG strip with restart
  markers could be cut like NDPI levels); uncompressed parts span the full width, so a narrow
  region of a very wide image reads whole rows. Associated images of stripped files (label pages,
  thumbnails) are not exposed.

## References

- TIFF Revision 6.0 (Adobe, 1992).
- BigTIFF design: <https://www.awaresystems.be/imaging/tiff/bigtiff.html>, <https://libtiff.gitlab.io/libtiff/specification/bigtiff.html>.
- TIFF Technical Note 2, JPEG compression in TIFF (1995 draft).
- Adobe Photoshop TIFF Technical Note 3 (floating-point predictor).
- ITU-T T.81 / ISO/IEC 10918-1 (JPEG); JFIF 1.02; Adobe Technical Note 5116 (APP14).
- ITU-T T.800 / ISO/IEC 15444-1 (JPEG 2000 codestream and JP2).
- ICC.1 (ICC profile format).
- <https://openslide.org/formats/generic-tiff/>
- Test data: <https://openslide.cs.cmu.edu/download/openslide-testdata/Generic-TIFF/>
