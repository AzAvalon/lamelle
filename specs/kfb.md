# KFBio KFB

| | |
|---|---|
| Format | One file of tagged structures: a fixed head, the tile JPEGs, the macro and label images, a tile index (64 bytes a tile), the thumbnail |
| File extensions | `.kfb`, `.kfbf` |
| Writers | KFBio (Konfoong) scanners |
| lamelle | `Container::Kfb`, `Vendor::Kfbio`, flavor `kfbio`; reader in [`crates/lamelle-core/src/formats/kfb/`](../crates/lamelle-core/src/formats/kfb/) |
| Support | brightfield, baseline JPEG tiles; sparse levels; macro, label and thumbnail. Refused: fluorescence files (`KFBF`), a tile codec other than JPEG, tiles off a regular grid, an index offset past 4 GiB |

The KFB layout and reading rules follow petunia-kfbio from petunia 0.1.2 by ymvk
(https://github.com/ymvk/petunia, doi:10.5281/zenodo.24953864), used under MIT OR Apache-2.0
with the author's permission.

KFBio publishes no specification and no public sample. petunia-kfbio was tested by its author
on a variety of real KFBio slides; where the two public readers (see References) disagree,
lamelle follows petunia-kfbio, except where a safety check says otherwise (listed under "How
lamelle reads it"). **lamelle itself was not run on a real KFB file**: its tests use files
written by its test kit (`lamelle-testkit/src/kfb.rs`) with this layout.

## Overview

A KFB file holds one image pyramid of JPEG tiles. Each level is the tiles of one
magnification (20x, 10x, 5x, ...). Tiles sit on a regular grid; its side is the nominal tile
side of the head (256 in the files described). Edge tiles are stored cropped. Background
tiles are not stored. A macro image, a label image and a thumbnail are stored as whole JPEGs.

## Detection

The first 8 bytes are `F1 01 EE EE` (the tag that starts the head) followed by the magic
`KFB\0`. The magic `KFBF` marks a fluorescence file, which lamelle refuses by name. The file
must hold at least the 0x60 bytes of the head. The extension is not used.

## File structure

Every structure sits between two 4-byte tags:

```
F1 kk EE EE   ... structure ...   FF kk EE EE
```

`kk` says what it is: 1 the head, 2 an image (macro or thumbnail), 3 the label, 4 one entry of
the tile index. `EE EE` also occurs inside JPEG data, so the file is never searched for tags:
the head gives the offset of every structure the reader needs.

All integers are little-endian.

```
head (kind 1)
0x00  F1 01 EE EE
0x04  "KFB\0"            magic ("KFBF": fluorescence)
0x0c  f32                version (1.7)
0x10  u32                entries in the tile index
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
0x48  u32                0 (the high half of 0x44, if that field is 64-bit)
0x4c  f32                microns per pixel, both axes
0x58  u32                nominal tile side (256)
0x5c  FF 01 EE EE        the head ends
0x60  u32                scanner tags: a count, then for each an id (u32), a length (u32)
                         and that many bytes; tag 29 is the scanner's serial number

index entry (kind 4), 64 bytes, one a tile, from the index offset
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
+24   u32                length of the record's fields (52); the JPEG starts there
+48   FF kk EE EE
```

## Where the two sources disagree

lamelle follows petunia-kfbio (P), tested on real slides, over kfb2zarr (K):

- **The tile offset.** P adds the low 32 bits of the field to the index's offset, modulo
  2^32, for every entry. K reads the field as a signed 64-bit number and adds it to the
  position of the entry itself; it does this for the first entry only (where the entry's
  position is the index's offset) and places every later tile right after the one before it.
  Both give the same offsets when tiles are stored one after another, in index order, before
  the index. lamelle: P below 4 GiB (see below for larger files).
- **x at +4.** P reads x there. K ignores +4 and gives each tile of a row the next multiple of
  256. lamelle: P.
- **Level sizes.** P sizes every level by the extent of its tiles, and refuses a file whose
  level 0 does not cover exactly the head's size (a field read as another fails there). K
  takes the larger of the head's size and the tiles' extent. lamelle: P.
- **The tile count.** P requires the head's count to equal the index's length, from the index
  offset to the thumbnail offset. K takes the head's count. lamelle: P.
- **Off-grid and repeated tiles.** P holds a level as a grid when its tiles sit on one (cells
  the size of the largest tile), else by position; a cell stated twice shows its last entry.
  lamelle: P (a placed level when off the grid).
- **The images.** P names the kind-2 record at 0x34 the macro and the one at 0x3c the
  thumbnail, from the head's offsets. K searches the file for the first kind-2 and kind-3
  records and calls them thumbnail and label, and finds that the length in an image record
  can be wrong. lamelle: P.
- **0x44.** P reads it as 32 bits; K, for fluorescence files only, as 64. lamelle: 32 bits,
  and a non-zero 0x48 is refused.

## Levels and geometry

- A level is the tiles of one magnification. Levels go from the largest magnification down.
- A level's size is the extent of its tiles; level 0's equals the head's size.
- The pyramid ends with two 1 x 1 levels in at least one file. The second is a repeat.
- Tiles sit on a grid whose cells are the size of the level's largest tile. A tile's position
  divided by the cell size is its grid cell.

## Pixel data

Each tile is a baseline JFIF stream, 8-bit YCbCr. A tile's JPEG frame has the tile's own size,
cropped at the edges. A cell without a tile is background, painted white.

## Associated images

The macro (the whole glass slide), the label and the thumbnail are whole JPEGs at the offsets
of the head.

## Properties

| Property | From |
|---|---|
| `openslide.vendor` | `kfbio` |
| `openslide.mpp-x`, `openslide.mpp-y` | microns per pixel at 0x4c, when positive |
| `openslide.objective-power` | 0x1c, when not 0 |
| `kfbio.version` | 0x0c, when positive |
| `kfbio.codec`, `kfbio.tile_size`, `kfbio.tile_count` | 0x20, 0x58, 0x10 |
| `kfbio.scan_unix_time` | 0x2c, when not 0 |
| `kfbio.scanner_serial` | scanner tag 29, as text |
| `kfbio.tag_<id>` | the other scanner tags: a number when 4 bytes, else printable text |
| `kfbio.levels` | the number of levels |

The names are petunia-kfbio's.

## ICC profile

None known.

## Quirks

- Background tiles are absent from the index rather than stored blank.
- Edge tiles are stored cropped, so a level's tiles do not always reach its edge when its
  last column or row is background.

## How lamelle reads it

- The probe checks the tag and the magic in the first 64 KiB, and parses the head and the
  scanner tags it holds (at most 1024 tags, each of at most 1 MiB, within those bytes). A
  fluorescence file, another codec, a non-zero 0x48 (an index past 4 GiB), or a thumbnail
  offset not after the index offset is refused there.
- The open fetches the whole tile index and the three image records' fields in one batch.
  On object storage an open makes two requests in all in the tests (the head, then the
  batch), the JPEG headers of the images falling in the blocks already fetched; at most one
  more per image.
- The index bytes and the tables built from them are charged against
  `Limits::tile_table_bytes` before they are fetched.
- The thumbnail offset must equal the end of the index: the index offset plus 64 bytes for
  each entry the head counts (P).
- Every entry must have both tags, a tile of non-zero size and bytes, and a positive
  magnification. Its bytes must lie before the index.
- The tile offset: the index starts below 4 GiB, and so do the tiles before it. In a file of
  at most 4 GiB, the offset is the index's offset plus the low 32 bits of the field, modulo
  2^32 (P): exact for both readings above, whatever the high half holds. In a larger file the
  whole field is read as a signed number, where P would wrap: a safety choice, as no such file
  is described. The choice is made once for the file, by its length. An offset that does not
  land before the index fails the open: a wrong offset is never used.
- Levels (P): each level is the extent of its tiles; level 0's must equal the head's size. A
  level the same size as the one before it is left out. lamelle also refuses a level larger
  than the one before it, and more than 40 magnifications (safety limits).
- Cells (P): the size of the level's largest tile. When every tile starts on a cell, the level
  is a `Layout::Grid` with clipped edges and a cell stated twice shows its last entry. Else
  it is a `Layout::Placed` level of its tiles where they say, later entries on top, charged
  against `Limits::tile_table_bytes` as other placed formats are.
- Missing cells are `Missing::Background`. A tile decodes as JPEG with a frame of at most the
  cell size (`FrameRule::Within`), so a JPEG larger than its entry is read and cut. Data
  regions are the groups of stored tiles (the whole level for a placed level).
- An image record is used when both its tags are in place, its width and height are not 0,
  its fields end within the 52 bytes fetched, and its JPEG lies in the file; the stated length
  is used (P). Otherwise the image is left out.
- Downsamples are the mean of the width and height ratios to level 0, as for every lamelle
  format.
- Fetches use the DICOM profile (small JPEG tiles stored one after another).

## Compatibility

OpenSlide 4.0.1 does not read KFB, so there is no pixel reference. Not compared with any other
reader on a real file.

## Open items

- lamelle was not run on a real file: its rules come from petunia-kfbio, which was.
- Fluorescence (`KFBF`) files: a different layout with per-channel tables; refused.
- Files with an index past 4 GiB are refused; whether they exist is not known.
- An image record whose stated length is wrong reads with an error.
- Scanner tags past the first 64 KiB of the file are not read.

## References

- petunia 0.1.2 by ymvk, `crates/petunia-kfbio`: https://github.com/ymvk/petunia,
  doi:10.5281/zenodo.24953864. Used under MIT OR Apache-2.0 with the author's permission.
- kfb2zarr 0.1.3 (MIT OR Apache-2.0): https://docs.rs/crate/kfb2zarr/0.1.3.
- OpenSlide mailing list, "Supports direct operation of .kfb files?" (May 2024): KFBio did not
  publish sample files.
