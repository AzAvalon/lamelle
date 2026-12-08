# KFBio KFB

| | |
|---|---|
| Format | One file of framed records: a fixed header, the tile JPEGs, the macro and label images, a tile index (64 bytes a tile), the thumbnail |
| File extensions | `.kfb`, `.kfbf` |
| Writers | KFBio (Konfoong) scanners |
| lamelle | `Container::Kfb`, `Vendor::Kfbio`, flavor `kfbio`; reader in [`crates/lamelle/src/formats/kfb/`](../crates/lamelle/src/formats/kfb/) |
| Support | brightfield, baseline JPEG tiles; sparse levels; macro, label and thumbnail. Refused: fluorescence files (`KFBF`), a tile codec other than JPEG, tiles off a regular grid |

**No real KFB file was used to write this reader.** KFBio publishes no specification and no
public sample. This document puts together what two public readers describe (see References).
Every fact below comes from them; lamelle's tests use files written by its test kit
(`lamelle-testkit/src/kfb.rs`) with this layout.

## Overview

A KFB file holds one image pyramid of JPEG tiles. Each level is the tiles of one
magnification (20x, 10x, 5x, ...). Tiles sit on a regular grid of 256 pixels. Edge tiles are
stored cropped. Background tiles are not stored. A macro image, a label image and a thumbnail
are stored as whole JPEGs.

## Detection

The first 8 bytes are `F1 01 EE EE` (the marker that opens the header record) followed by the
magic `KFB\0`. The magic `KFBF` marks a fluorescence file, which lamelle refuses by name. The
file must hold at least the 0x60 bytes of the fixed header. The extension is not used.

## File structure

Every structure is a record framed by two 4-byte markers:

```
F1 kk EE EE   ... record ...   FF kk EE EE
```

`kk` is the kind: 1 the file header, 2 an image (macro or thumbnail), 3 the label, 4 one tile
of the index. `EE EE` also occurs inside JPEG data, so the file is never scanned for markers:
the header gives the offset of every record the reader needs.

All integers are little-endian.

```
fixed header (record 1)
0x00  F1 01 EE EE
0x04  "KFB\0"            magic ("KFBF": fluorescence)
0x0c  f32                version (1.7)
0x10  u32                tile count: records in the tile index
0x14  u32                height of level 0
0x18  u32                width of level 0
0x1c  u32                objective magnification (20)
0x20  [u8; 8]            tile codec, ASCII ("JPEG")
0x28  u32                scan duration in seconds (one source only)
0x2c  u32                scan time, Unix seconds
0x34  u32                offset of the macro record (kind 2)
0x38  u32                offset of the label record (kind 3)
0x3c  u32                offset of the thumbnail record (kind 2), right after the index
0x44  u32                offset of the tile index
0x4c  f32                microns per pixel, both axes
0x58  u32                nominal tile side (256)
0x5c  FF 01 EE EE        record 1 closes; a block of scanner tags follows (not read)

tile record (kind 4), 64 bytes, `tile count` of them from the index offset
+0    F1 04 EE EE
+4    u32 x              position in the pixels of its level
+8    u32 y
+12   u32 w              the tile's own size: edge tiles are cropped
+16   u32 h
+20   f32                magnification of its level (20.0, 10.0, 5.0, ...)
+32   u32                JPEG length in bytes
+36   i64                JPEG offset minus the index's offset (negative)
+60   FF 04 EE EE

image record (kinds 2 and 3)
+0    F1 kk EE EE
+8    u32 height    +12 u32 width    +16 u32 channels
+20   u32                JPEG length in bytes
+24   u32                record header length (52); the JPEG starts there
```

The tile count at 0x10 reads like a dimension and is not one: the width is at 0x18.

The tile offset field: the tiles come before the index, so the value is negative. One source
reads it as a signed 64-bit number added to the index's offset. The other reads its low 32
bits and adds them to the index's offset modulo 2^32. Both agree when the high 32 bits are the
sign extension.

## Levels and geometry

- A level is the tiles of one magnification. Levels go from the largest magnification down.
- Level 0 is the header's width x height. Its tiles must lie within it.
- The pyramid ends with two 1 x 1 levels in at least one file. The second is a repeat.
- Tiles are on a grid whose pitch is the nominal tile side. A tile's position divided by the
  pitch is its grid cell.

## Pixel data

Each tile is a baseline JFIF stream, 8-bit YCbCr. A tile's JPEG frame has the tile's own size,
cropped at the edges. A cell without a tile is background, painted white.

## Associated images

The macro (the whole glass slide), the label and the thumbnail are whole JPEGs at the offsets
of the header. One source finds that the length in an image record may be wrong and looks for
the JPEG's end marker instead; lamelle uses the stated length.

## Properties

| Property | From |
|---|---|
| `openslide.vendor` | `kfbio` |
| `openslide.mpp-x`, `openslide.mpp-y` | microns per pixel at 0x4c, when positive |
| `openslide.objective-power` | 0x1c, when not 0 |
| `kfbio.version`, `kfbio.objective`, `kfbio.mpp`, `kfbio.tile-size`, `kfbio.tile-count` | the header |
| `kfbio.scan-time`, `kfbio.scan-seconds` | 0x2c and 0x28, when not 0 |

## ICC profile

None known.

## Quirks

- Background tiles are absent from the index rather than stored blank.
- Edge tiles are stored cropped, so a level's tiles do not always reach its edge in both
  directions when edge tiles are background.

## How lamelle reads it

- The probe checks the marker and the magic in the first 64 KiB, and parses the header. A
  fluorescence file or another codec is refused there.
- The open reads the whole tile index and the three image record headers in one batch (the
  index sits at the end of the file, so on object storage the open makes one request after
  the head, then one per associated image for its JPEG header).
- The index bytes and the tables built from them are charged against
  `Limits::tile_table_bytes` before they are read.
- Every tile record must be framed, state a tile of non-zero size, a positive magnification,
  and a byte range inside the file. The offset is read as a signed 64-bit value; when that
  does not land in the file and the high 32 bits are zero, as 32 bits wrapped. Anything else
  fails the open.
- A level's size is level 0's size divided by its downsample (the largest magnification over
  its own), rounded down, or the extent of its tiles when they reach further. This keeps the
  size right when the last column or row is background. A level the same size as the one
  before it is left out; one larger than the one before it fails the open. At most 40
  magnifications.
- The grid pitch is the header's tile side when every tile of the level sits on it, else the
  largest tile of the level. Tiles off both grids are refused. A cell stated twice keeps its
  first record.
- Levels use `Layout::Grid` with clipped edges and `Missing::Background`. A tile decodes as
  JPEG with a frame of at most the pitch (`FrameRule::Within`). Data regions are the groups of
  stored tiles.
- Fetches use the DICOM profile (small JPEG tiles stored one after another).

## Compatibility

OpenSlide 4.0.1 does not read KFB, so there is no pixel reference. Not compared with any other
reader on a real file.

## Open items

- No real file tested: the field offsets, the tile offset encoding, level sizes and the
  associated image roles come from the two sources below.
- Fluorescence (`KFBF`) files: a different layout with per-channel tables; refused.
- Files over 4 GiB: the header offsets are 32-bit; whether larger files exist is not known.
- The scanner tag block after the header is not read.

## References

- petunia, `crates/petunia-kfbio` (MPL-2.0): https://github.com/AzHicham/petunia. Only its
  description of the layout was used; no code.
- kfb2zarr 0.1.3 (MIT OR Apache-2.0): https://docs.rs/crate/kfb2zarr/0.1.3.
- OpenSlide mailing list, "Supports direct operation of .kfb files?" (May 2024): KFBio did not
  publish sample files.
