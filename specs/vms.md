# Hamamatsu VMS / VMU

| | |
|---|---|
| Format | Multi-file: a text key file naming a grid of baseline JPEGs (restart-marker tiled), a lower-resolution map JPEG, an optional row-offset index (`.opt`) and a macro JPEG. VMU: the same key file naming uncompressed NGR images. |
| File extensions | `.vms` (key file), `.jpg`, `.opt`; VMU: `.vmu` (key file) and NGR image files |
| Vendor / scanners | Hamamatsu NanoZoomer |
| lamelle | `Container::Vms`, `Vendor::Hamamatsu`, flavor `hamamatsu` (both, as OpenSlide's vendor `hamamatsu`), reader in [`crates/lamelle/src/formats/vms/`](../crates/lamelle/src/formats/vms/) (VMU: `vmu.rs`, `ngr.rs`) |
| Support | VMS: level 0 (the JPEG grid) and the map, each with derived 1/2, 1/4, 1/8 levels; associated image `macro`; `hamamatsu.*` properties. VMU: the image and the map NGR as two levels, `macro`, the same properties; **validated on synthetic files only** (no VMU sample is public). Focal planes other than 0 are ignored. Malformed files fail with `Error::Corrupt`. |

## Overview

A VMS slide is a directory of files. The key file (`.vms`) is a small INI-style text file that
gives the number of JPEG columns and rows and names each file. Level 0 is a mosaic of
`cols × rows` JPEGs, each within the JPEG 16-bit size limit; the map JPEG is a smaller overview
of the same area and serves as a lower pyramid level. Every JPEG uses restart markers, and, as for
NDPI ([ndpi.md](ndpi.md)), one restart interval (a strip of MCUs, e.g. 4096 × 8 pixels) is the
unit of random access. The `.opt` file records where each MCU row starts in each JPEG, so a reader
does not have to scan the entropy-coded data for restart markers.

VMU is the uncompressed variant: the key file names NGR files holding 12-bit RGB samples.

## Detection

lamelle tries the formats in this order: DICOM (a directory), MRXS (by path), VSI (by path), DICOM
(a file), **VMS**, iSyntax, CZI, TIFF. The file passed to `open` is the key file. It is VMS when:

1. The file is at most 64 KiB and at least 4 bytes long.
2. It does not start with `II` or `MM` (not a TIFF).
3. The whole file is valid UTF-8.
4. Some line, with surrounding whitespace removed, is exactly `[Virtual Microscope Specimen]`
   (VMS) or `[Uncompressed Virtual Microscope Specimen]` (VMU).

The extension is never checked. A file with both groups is VMS (OpenSlide checks the VMS group
first). Opening a VMS then requires `NoJpegColumns >= 1` and `NoJpegRows >= 1`.

## File structure

### File set

| File | Required | Role |
|---|---|---|
| `<name>.vms` | yes | key file, group `[Virtual Microscope Specimen]` |
| `ImageFile*` JPEGs, `cols × rows` of them | yes, all | level-0 mosaic |
| `MapFile` JPEG | yes | lower-resolution overview, a pyramid level |
| `OptimisationFile` (`.opt`) | no (performance only) | MCU-row start offsets |
| `MacroImage` JPEG | no | associated image `macro` |

### Key file syntax

GLib key-file syntax (INI-like, as the Desktop Entry format):

- UTF-8; an optional UTF-8 BOM (`EF BB BF`) at the start.
- Lines end with LF or CRLF (Hamamatsu writes CRLF).
- `[group]` lines; `key=value` lines; lines starting with `#` are comments; blank lines ignored.
- Whitespace around `=` is not part of the key or the value.
- Keys are case-sensitive and may contain `(`, `,`, `)`.
- A key given twice keeps the last value.
- Escapes `\s` (space), `\n`, `\t`, `\r`, `\\` apply to values read as strings (file names).
  Property values are exported raw.
- Integers are decimal; a value that is not an integer counts as 0.

### Keys of `[Virtual Microscope Specimen]`

| Key | Type | Use |
|---|---|---|
| `NoJpegColumns`, `NoJpegRows` | int >= 1 | grid size `cols × rows` |
| `ImageFile`, `ImageFile(x,y)`, `ImageFile(z)`, `ImageFile(z,x,y)` | file name | one JPEG per grid cell (below) |
| `MapFile` | file name, non-empty | map JPEG; required |
| `OptimisationFile` | file name | `.opt`; optional |
| `MacroImage` | file name | `macro` associated image, if non-empty |
| `PhysicalWidth`, `PhysicalHeight` | int, nanometres | size of level 0: pixel size |
| `SourceLens` | decimal | objective magnification |
| `NoLayers` | int | number of focal planes; not needed (a garbage value is harmless) |
| `AuthCode`, `LayerSpacing`, `Reference`, `PhysicalMacroWidth`, `PhysicalMacroHeight`, `XOffsetFromSlideCentre`, `YOffsetFromSlideCentre`, ... | | exported as `hamamatsu.*` only |

### `ImageFile` key grammar

Every key of the group that **starts with** `ImageFile` names one JPEG:

```
suffix = key without the leading "ImageFile"
parts  = suffix split on ','            ("" gives no parts)
if parts is not empty and the last part ends with ')': drop that ')'
match number of parts:
  0 -> layer = 0, col = 0, row = 0                                 "ImageFile"
  1 -> layer = int(parts[0][1..]), col = row = 0                   "ImageFile(z)"
  2 -> col = int(parts[0][1..]), row = int(parts[1]), layer = 0    "ImageFile(x,y)"
  3 -> layer, col, row = int(parts[0][1..]), int(parts[1]), int(parts[2])
  n -> error
```

- `parts[0][1..]` drops the first character (normally `(`) without checking it.
- `int` is a signed decimal 64-bit integer; the whole text must parse. Surrounding whitespace is
  accepted, so `(1, 0)` parses. Any other key with the prefix (e.g. `ImageFileX`, `(1z,0)`) is an
  error.
- `x` is the **column**, `y` the **row**.
- `layer != 0`: the key is ignored (only focal plane 0 is read).
- `col` / `row` outside `[0, cols)` / `[0, rows)`: error.
- Cell index `i = row · cols + col` (row-major). Two keys for one cell (`ImageFile` and
  `ImageFile(0,0)` collide) is an error. After all keys, every cell must have a file.

### File names

Values are relative to the directory of the `.vms`. A leading `/` does not make a path absolute
for a path-joining implementation that collapses separators; `..` is not forbidden by the format.

### JPEG layout

Every image JPEG and the map of the CMU-1 sample (OpenSlide test data) share one 660-byte header:

| Offset | Segment |
|---|---|
| 0 | SOI |
| 2 | APP0 `JFIF` 1.01 (length 16) |
| 20 | COM (length 41): `Hamamatsu NanoZoomer Digital Pathology\0` |
| 63, 132 | DQT ×2 (length 67 each) |
| 201 | DHT (length 418, all four tables) |
| 621 | SOF0 baseline, P = 8, 3 components, sampling **1×1, 1×1, 1×1** (4:4:4), Tq 0/1/1 |
| 640 | DRI, `Ri` = 512 (map: 64) |
| 646 | SOS, 3 components |
| 660 | entropy-coded data, segments separated by `FF D0..D7`, file ends with `FF D9` |

The header is the exact bytes `[0, header_len)` from SOI through the end of the SOS segment;
`header_len` is also the offset of the first entropy byte. Requirements:

- 3 components.
- A DRI segment with `Ri > 0` (the map too).
- MCU: `8·Hmax × 8·Vmax` if the scan has more than one component, else 8 × 8.
- `mcus_per_row = ceil(width / mcu_w)`; `Ri <= mcus_per_row` and `mcus_per_row % Ri == 0`.

SOF and DRI byte layouts are as in [ndpi.md](ndpi.md#jpeg-header).

### The `.opt` file

- A sequence of **40-byte records**, one per **MCU row** of each image JPEG, concatenated for
  JPEG `0, 1, 2, ...` in cell order (row-major). The map has no records.
- Record bytes 0..8: u64 little-endian, absolute offset in that JPEG of the first entropy byte of
  the row's first segment, i.e. `S[row · tiles_across]`. Bytes 8..40: unknown, zero on the
  sample. The high 32 bits are also zero on the sample, so reading a u32 + 36 bytes of padding is
  equivalent there.
- **The last record of the whole file is missing** (the last MCU row of the last JPEG, not of
  each JPEG). Sample: 762,840 bytes = 19,071 records = `7680 + 7680 + 1856 + 1856 − 1`.
- The record of row 0 holds `header_len` (660 on the sample) and is redundant.
- A JPEG's records end where the next JPEG's restart, at a decrease of the offset.
- Nothing in the file says how many rows each JPEG has; the reader takes `tiles_down` records per
  JPEG from the JPEG headers.

### VMU (uncompressed)

No VMU sample is public (not in the OpenSlide test data nor in Bio-Formats'; OpenSlide's own
`misc/make-vmu.py` converts another slide into a "fake VMU good enough to fool OpenSlide"). What
follows is what OpenSlide 4.0.1 reads, and lamelle is validated against OpenSlide on synthetic
files built that way only.

Group `[Uncompressed Virtual Microscope Specimen]`. Same `ImageFile`, `MapFile`, `MacroImage`
keys; the grid is always 1 × 1 (no `NoJpegColumns`/`NoJpegRows`: `ImageFile(x,y)` with `x` or
`y` > 0 is out of the grid), no `.opt`. Requires `BitsPerPixel = 36` and `PixelOrder = RGB`
(OpenSlide 4.0.1 sets an error for other values but goes on and crashes reading level 0 of a
slide without levels; lamelle refuses them).

| File | Required | Role |
|---|---|---|
| `<name>.vmu` | yes | key file |
| `ImageFile` NGR | yes | level 0 |
| `MapFile` NGR | yes | level 1 |
| `MacroImage` JPEG | no | associated image `macro` |

Each image is an NGR file, little-endian:

```
0   2  "GN"
2   2  ignored
4   4  width,  i32 > 0
8   4  height, i32 > 0
12  4  column_width, i32 > 0, width % column_width == 0
16  8  ignored
24  4  data_offset, i32 > 0
```

`make-vmu.py` writes a 32-byte header (4 zero bytes after the offset) and `data_offset = 32`.

Pixel data: `width / column_width` vertical columns, each stored top to bottom for the full
height, `column_width` pixels per row, 6 bytes per pixel: R, G, B as u16 LE. Column `c`, row `y`
starts at `data_offset + (c · height + y) · column_width · 6`. OpenSlide's tile is one column
wide and 64 rows high (`NGR_TILE_HEIGHT`; the last tile row is `height mod 64` high when not 0):
tile `(tx, ty)` is the `min(64, height − 64·ty) · column_width · 6` bytes at
`data_offset + ty·64·cw·6 + tx·height·cw·6`. The 8-bit value is `(i16_le(v) >> 4)` truncated to
u8, i.e. **bits 4 to 11** of the sample: the low 4 bits and anything above bit 11 are dropped
(the samples hold 12-bit values; a value with bits above 11 set does not saturate).

Levels: `[ImageFile, MapFile]` in that order, no derived levels, tile size `column_width × 64`
each. The map's downsample is `(h0 / h1 + w0 / w1) / 2`; a map larger than the image (downsample
below 1) fails the open ("Downsampled images not correctly ordered"), one as large is accepted.
Properties are those of VMS below, from the VMU group, without `openslide.comment` (no JPEG).

## Levels and geometry

### Per JPEG

```
seg_w = mcu_w · Ri        seg_h = mcu_h          (one segment = one MCU row of Ri MCUs)
tiles_across = width  / seg_w                    (floor)
tiles_down   = height / seg_h                    (floor)
```

Segment `i = row · tiles_across + col` in file order. Segment boundaries: see Pixel data.

### Grid consistency

For each image JPEG `i` (map excluded), against JPEG 0:

- `seg_w`, `seg_h` equal.
- If `i` is not in the last column: `tiles_across` equal. If not in the last row: `tiles_down`
  equal.

These are the only constraints the format is known to rely on. Not implied: equal pixel sizes,
last-column JPEGs of different rows agreeing with each other, last-column/row JPEGs being no
larger than JPEG 0, any relation between the map and the grid.

### Level 0: the stitched grid

```
width      = sum of the widths of row-0 JPEGs
height     = sum of the heights of column-0 JPEGs
tiles      = (sum of row-0 tiles_across) × (sum of column-0 tiles_down)
tile size  = JPEG 0's seg_w × seg_h
```

Level tile `(col, row)` is in JPEG `(jc, jr) = (col / tiles_across0, row / tiles_down0)`, local
tile `(col % tiles_across0, row % tiles_down0)`, segment `lr · tiles_across(jpeg) + lc`, and is
painted at `(col · seg_w, row · seg_h)`. The grid is contiguous in **tiles**, not in JPEG pixel
sizes: if a JPEG has a pixel remainder (width or height not a multiple of the segment size), the
level size counts those pixels but no tile covers them (see Missing data).

### The map level

The map JPEG is a level of its own: one JPEG, its own `Ri` and segment size, no consistency check
against the grid. Its segment offsets are not in the `.opt`.

### Derived levels and order

For each family, level 0 first, then the map: the family's base level, then for `denom` in 2, 4,
8 with `seg_w % denom == 0` and `seg_h % denom == 0`, a level of `width / denom × height / denom`
(floor) decoded with DCT scaling at `1/denom`, tiles `seg_w/denom × seg_h/denom`.

Levels are keyed by **width**; a later level of an existing width **replaces** the earlier one.
The map family comes after level 0's, so a map-derived level replaces a grid-derived level of the
same width (on the sample the map replaces grid/8). Levels are sorted by width, descending.
Downsample `ds_k = (h0 / h_k + w0 / w_k) / 2` in f64; a downsample smaller than the previous
level's is an error.

### Worked example: CMU-1 (OpenSlide test data)

Key file (CRLF; one key per line in the file, condensed here; file names shortened to `<base>`):

```
[Virtual Microscope Specimen]
NoLayers=1  NoJpegColumns=2  NoJpegRows=2
ImageFile=<base>.jpg  ImageFile(1,0)=<base>(1,0).jpg  ImageFile(0,1)=<base>(0,1).jpg  ImageFile(1,1)=<base>(1,1).jpg
MapFile=<base>_map2.jpg  OptimisationFile=<base>.opt  MacroImage=<base>_macro.jpg
AuthCode=635108335  SourceLens=40.000000  PhysicalWidth=23367500  PhysicalHeight=17357904
LayerSpacing=2032236150  PhysicalMacroWidth=76000000  PhysicalMacroHeight=26000000
XOffsetFromSlideCentre=4876667  YOffsetFromSlideCentre=-2340000  Reference=CMU-1-40x
```

| idx | cell | bytes | W × H | Ri | MCU | segment | tiles a × d | segments | `.opt` records |
|---|---|---|---|---|---|---|---|---|---|
| 0 | (0,0) | 307,324,888 | 61440 × 61440 | 512 | 8×8 | 4096×8 | 15 × 7680 | 115,200 | 7680 (#0-7679) |
| 1 | (1,0) | 247,708,652 | 40960 × 61440 | 512 | 8×8 | 4096×8 | 10 × 7680 | 76,800 | 7680 (#7680-15359) |
| 2 | (0,1) | 55,761,574 | 61440 × 14848 | 512 | 8×8 | 4096×8 | 15 × 1856 | 27,840 | 1856 (#15360-17215) |
| 3 | (1,1) | 22,798,062 | 40960 × 14848 | 512 | 8×8 | 4096×8 | 10 × 1856 | 18,560 | **1855** (#17216-19070) |
| map | | 12,448,223 | 12800 × 9536 | 64 | 8×8 | 512×8 | 25 × 1192 | 29,800 | 0 |
| macro | | 44,802 | 1191 × 408 | none | 4:2:0 | | | | |

Each JPEG has exactly `segments − 1` restart markers (counted on JPEG 3 and the map), every
`.opt` entry for rows >= 1 follows `FF Dm` with `m = (row · tiles_across − 1) mod 8`, offsets are
strictly increasing, and every JPEG ends with `FF D9`.

| k | source | W × H | segment | denom | downsample |
|---|---|---|---|---|---|
| 0 | grid | 102400 × 76288 | 4096 × 8 | 1 | 1 |
| 1 | grid | 51200 × 38144 | 2048 × 4 | 2 | 2 |
| 2 | grid | 25600 × 19072 | 1024 × 2 | 4 | 4 |
| 3 | **map** (replaces grid/8: same width 12800) | 12800 × 9536 | 512 × 8 | 1 | 8 |
| 4 | map | 6400 × 4768 | 256 × 4 | 2 | 16 |
| 5 | map | 3200 × 2384 | 128 × 2 | 4 | 32 |
| 6 | map | 1600 × 1192 | 64 × 1 | 8 | 64 |

Lookup of level-0 pixel (70000, 65000): tile (17, 8125) → JPEG (1, 1) (index 3), local tile
(2, 445), segment `445 · 10 + 2 = 4452`. The row start is `.opt` record
`7680 + 7680 + 1856 + 445 = 17661` (file bytes 706440..706448) = **5,451,326**, preceded by
`FF D1` (`4449 mod 8 = 1`); the next row's record is 5,463,585. Scanning that row gives segment
starts 5,451,326, 5,452,554, 5,453,794, 5,454,996, ...; segment 4452 is bytes
**[5,453,794, 5,454,996)** (1202 bytes, ending `FF D4`). Its JPEG: the 660-byte header with SOF
set to 4096 × 8, then those 1202 bytes with the last byte set to `D9`.

## Pixel data

### Segment byte ranges

Per JPEG, `S[i]` = absolute offset of the first entropy byte of segment `i`:

- `S[0] = header_len`.
- `S[i]`, `i > 0` = the byte right **after** the `FF Dm` that ends segment `i−1`, `m = (i−1) mod 8`.
- Segment `i` is `[S[i], S[i+1])`; the last segment ends at the end of the file. Each range ends
  with its closing marker: `FF Dm`, or the file's final `FF D9`.

`S[row · tiles_across]` comes from the `.opt` when present; the other boundaries come from
scanning the entropy data for restart markers: after an `FF`, a byte `D0..D7` ends a segment;
`FF 00` (stuffing) and other markers are ignored; `FF FF` (fill) keeps the "after `FF`" state;
an `FF` at the end of a read carries over to the next read. Restart markers are self-delimiting,
so a byte range can be scanned without context. A `.opt` entry can be checked cheaply: the two
bytes before it must be `FF D0..D7`.

### Decoding

One segment decodes as the JPEG header with SOF X/Y set to `seg_w × seg_h`, followed by the
segment's bytes with the last byte (the closing marker's second byte) set to `D9`. The data
holds exactly `Ri` MCUs, one MCU row of a `seg_w`-wide image, so the decoder stops at the injected
EOI and never processes a restart; marker numbering does not matter.

Several segments of one column, stacked vertically (same column, consecutive MCU rows) decode as
one JPEG `seg_w` wide and `k · seg_h` high: the header with SOF patched to that size, the
segments' bytes in order, each closing marker renumbered `RST(j mod 8)` for the `j`-th segment of
the block and the last set to EOI. Each segment is then one MCU row of a one-segment-wide image.

With every component sampled 1×1, each MCU decodes independently (IDCT and colour conversion are
per block and per pixel), so a stacked decode gives the same pixels as per-segment decodes. With
2×1 or 2×2 luma sampling, fancy (smooth) chroma upsampling reads chroma across segment edges in a
stacked decode, while a per-segment decode replicates its edges: stacked decodes would change
pixels, so such JPEGs must be decoded one segment per call.

## Missing data and background

The painted area of level 0 is the tile grid (`tiles × segment size`). Pixels of the level in
`[tiles_across · seg_w, width)` or `[tiles_down · seg_h, height)` are never painted and stay
transparent. A pixel remainder in a JPEG that is not in the last column or row would shift every
JPEG to its right or below by that remainder relative to its true position. A width that is not a
multiple of `mcu_w` makes the true number of segments per row `mcus_per_row / Ri` while
`tiles_across` (a floor) counts one less, so every row after the first would index the wrong
segment. None of this happens on the sample (all sizes are multiples of 4096 × 8).

## Associated images

| Name | Source | Notes |
|---|---|---|
| `macro` | `MacroImage` | A standalone JPEG (whole file). Absent when the key is missing or empty. |

There is no `label` or `thumbnail`. The map is a pyramid level, not an associated image.

## Properties

| Property | Source |
|---|---|
| `openslide.vendor` | `hamamatsu` |
| `hamamatsu.<key>` | raw value of **every** key of the group, including the `ImageFile(...)` keys |
| `openslide.objective-power` | `SourceLens` with `,` replaced by `.`, parsed as a decimal (`40.000000` → `40`), only when finite and > 0 |
| `openslide.mpp-x`, `openslide.mpp-y` | `PhysicalWidth / (1000 · level0_width)`, `PhysicalHeight / (1000 · level0_height)`, only when the integer value is > 0 |
| `openslide.comment` | the first COM segment of JPEG 0 (header only), up to its first NUL |

Sample: `mpp-x = 23367500 / (1000 · 102400) = 0.2281982421875`, `mpp-y = 17357904 / (1000 ·
76288) = 0.22753125`, `objective-power = 40`, `comment = Hamamatsu NanoZoomer Digital Pathology`.

No bounds, background colour or ICC properties.

## ICC profile

None.

## Quirks

- **Restart markers are mandatory**, the map included; a JPEG without DRI cannot be read.
- **The `.opt` is incomplete by one record** (last row of the last JPEG) and may be missing,
  truncated, or empty; it is only an optimisation.
- **Row 0 of each JPEG** is `header_len` in the `.opt`; redundant.
- **Map geometry is independent** of the grid: its own restart interval and segment size; it may
  replace a derived grid level of the same width.
- **Z-stacks**: `ImageFile(z,...)` keys with `z != 0` are additional focal planes; ignored.
- **Last-column / last-row JPEGs** are smaller (the sample: 40960 wide and 14848 high).
- **`ImageFile` and `ImageFile(0,0)`** name the same cell.

## How lamelle reads it

- **Key file** ([`crates/lamelle/src/formats/vms/keyfile.rs`](../crates/lamelle/src/formats/vms/keyfile.rs)): at most 64 KiB
  (a larger file is not detected as VMS or VMU); BOM skipped, lines
  trimmed, `#` comments, group sections, `key=value` with key and value trimmed (lines without
  `=` are ignored), last duplicate wins. Integers parse strictly (anything else is 0).
  `cols · rows` above 2^20 is an error. File names are unescaped (`\s`, `\n`, `\t`, `\r`; any other
  `\x` gives `x`) and resolved in the slide's directory (`Dir`), relative to the `.vms`. A name
  must be a plain file name: one holding `/` or `\`, or `.` or `..`, fails the open
  (`CorruptKind::PathOutside`), for the images, the map, the `.opt` and the macro alike.
- **Open** ([`crates/lamelle/src/formats/vms/open.rs`](../crates/lamelle/src/formats/vms/open.rs)): every image JPEG and the map
  are opened and their headers parsed (8 KiB, growing ×8 until SOS; no SOS in a 4 MiB read fails), with the
  requirements above plus `width % mcu_w == 0` (so that `tiles_across` is the true segment
  count). Grid checks are stricter than the format's: every JPEG must have JPEG 0's segment
  size, a last-column/row JPEG may not have more tiles than JPEG 0, and every JPEG must have the
  `tiles_across` of its column's row-0 JPEG and the `tiles_down` of its row's column-0 JPEG. The
  macro file, when named and present, is opened and its JPEG header read for its size; a missing
  one gives no macro, and one over 64 MiB (or `Limits::image_bytes`) or damaged is listed but
  fails when read.
- **`.opt`**: read if the key is non-empty and the file opens (otherwise ignored), only the
  records the JPEGs take (40 bytes per MCU row). Complete
  40-byte records are dealt out in cell order, `tiles_down` per JPEG; a JPEG that gets no record
  stops the deal (later JPEGs get none). An offset of 0 means "not given".
- **Segment offsets** ([`crates/lamelle/src/formats/vms/segments.rs`](../crates/lamelle/src/formats/vms/segments.rs)): kept per MCU
  row (`tiles_across + 1` offsets) in the slide's metadata cache. To read rows `r0..r1`, start
  from the nearest known row start at or before the first unknown row (row 0: `header_len`; the
  end of a scanned row; a `.opt` entry, which must be in `[header_len + 2, file_len)` and follow
  `FF D0..D7`, else `Error::Corrupt`; an entry whose marker number is not the row's is ignored),
  then scan forward: in one read (at most 64 MiB) up to the `.opt` start of row `r1` when known,
  else in 1 MiB reads. The scan fails once more bytes than a segment can hold pass without a
  marker. `FF D9` also closes a segment; the last segment of a file may end at the file end.
- **Blocks** ([`crates/lamelle/src/formats/vms/reader.rs`](../crates/lamelle/src/formats/vms/reader.rs)): with all components
  1×1, up to 32 segments of one column stacked (4096 × 256 on the sample), aligned to multiples of
  32 MCU rows within a JPEG and never crossing JPEGs; otherwise one segment per block. When every
  JPEG of the level has the same block height and the JPEGs above the last row hold whole
  blocks, the blocks form a grid; else they are placed items in the core's spatial index. The
  level's reported tile size is `seg_w/denom × 32·seg_h/denom` (or one segment). A block's markers are
  found again in the fetched data, must number exactly `k` with the last at the end, and are
  renumbered; then one JPEG call at `1/denom`
  ([`crates/lamelle/src/codecs/jpeg/restart.rs`](../crates/lamelle/src/codecs/jpeg/restart.rs)).
  Blocks of 256K pixels or more are handed to the decode pool
  ([ARCHITECTURE, One read, end to end](../ARCHITECTURE.md#one-read-end-to-end)).
- **Decoders**: zune-jpeg (the default) decodes fully and box-averages, so its derived levels
  differ from DCT scaling; libjpeg-turbo (`JpegChoice::Turbo`, feature `turbojpeg`) scales in
  the IDCT.
- **VMU** ([`crates/lamelle/src/formats/vms/vmu.rs`](../crates/lamelle/src/formats/vms/vmu.rs),
  [`ngr.rs`](../crates/lamelle/src/formats/vms/ngr.rs)): the key file as above; `BitsPerPixel` and `PixelOrder`
  checked first, then both NGR headers read (28 bytes, in parallel on object stores) and
  checked: magic, positive sizes and offset, `width % column_width == 0`, a 64-row tile of at most
  64 MiB (columns up to 174,762 pixels) and `Limits::tile_bytes`, and the samples inside the file
  (`data_offset + width · height · 6 <= file length`, overflow-checked). Tiles are OpenSlide's
  (`column_width × 64`, one byte range each, consecutive in a column so a plan's fetches merge
  down a column); a tile of 8K pixels or more is handed to the decode pool (a window of a VMU
  level is tens of tiles). A map larger than the image is an error. Files are fetched with the
  VMS profile (`ProfileId::VMS`).
- Design notes: [ARCHITECTURE, Formats are data](../ARCHITECTURE.md#formats-are-data).

## Compatibility

Levels, geometry and pixels follow OpenSlide 4.0.1: with libjpeg-turbo (`JpegChoice::Turbo`),
byte-identical on all 7 levels of CMU-1, with and without the `.opt`; read from an object store,
the pixels are those of the local files
([ARCHITECTURE, Formats are data](../ARCHITECTURE.md#formats-are-data)). `bench/tests/parity.rs`
(`make parity`) checks all three, three regions per level. OpenSlide decodes one segment per call
with libjpeg defaults (accurate integer IDCT, fancy upsampling). zune-jpeg, the default, rounds
differently and its derived levels are box-averaged: on those regions bytes are at most 2 apart, at least 84 % of them equal, mean
difference 0.16 at most.

| Aspect | OpenSlide | lamelle |
|---|---|---|
| Detection | Not a TIFF, key file ≤ 64 KiB, VMS group with cols/rows ≥ 1, or VMU group | Not a TIFF, key file ≤ 64 KiB, VMS or VMU group line |
| Tile size hint | One segment (`seg_w × seg_h` / denom) | One block (up to 32 segments high) |
| Malformed grids | Accepted when the checks of "Grid consistency" pass; out-of-grid tiles then fail or index wrong data | Rejected at open (stricter checks) |
| Width not a multiple of `mcu_w` | Accepted (misindexed rows) | Rejected at open |
| Bad `.opt` entry | Read error ("restart marker not found at recorded position") | Same (`Error::Corrupt`) |
| Truncated `.opt` | Used for the leading JPEGs, dropped after the first JPEG with no record | Same |
| Macro | Dimensions read at open; a bad macro fails the open | Header read at open for its size; a missing file gives no macro; a damaged or too large one (over 64 MiB) is listed and fails when read |
| Escapes in file names | An invalid escape fails | Kept as the escaped character |
| `openslide.quickhash-1` | SHA-256 over the whole `.vms` bytes (BOM included) followed by the whole map file, lowercase hex | Not produced |
| VMU `BitsPerPixel` ≠ 36 or `PixelOrder` ≠ `RGB` | Error set, then a crash (no levels) | Rejected at open |
| VMU samples past the end of the NGR | Opens; reads touching them fail | Rejected at open |
| VMU column of 64 rows over 64 MiB | Accepted | Rejected at open |
| Number formatting | 17 significant digits (`mpp-x = 0.22819824218750001`) | Rust shortest round-trip (`0.2281982421875`) |

OpenSlide outcomes on malformed input, for reference: missing/blank `MapFile`, a missing JPEG,
too many columns × rows, duplicate or out-of-range cells, bad coordinates, JPEG header errors
(bad marker or length, no SOF, not 3 components, no restart markers, bad restart interval) and
inconsistent tile sizes or counts fail the open; a missing or unreadable `.opt` opens with a
performance warning; trailing bytes after EOI, corrupt entropy data or a truncated JPEG open but
fail the read that touches them; layers other than 0 and a bad `NoLayers` are accepted.

VMU, against OpenSlide 4.0.1 on the synthetic slides under `vmu/` of the test data (samples
with random bits outside bits 4..11, so the conversion is checked): 2400 × 2000 in 6 columns of
400 with a map at 1/4 in 3 columns and a macro; 1001 × 777 in 7 columns of 143 (tile rows of 9
at the bottom) with a one-column map at 1/7; 2048 × 1600 with a map at 1/3.0002. Level sizes,
downsamples, properties and the macro equal; pixels byte-identical on every level but the
fractional map, where OpenSlide maps level-0 coordinates back to fractions of a pixel and
resamples (97 to 99.7 % of bytes equal, mean difference ≤ 0.05; identical from the origin). Width
1000 with columns of 400 is refused by both.

## Open items

- **Chroma subsampling**: JPEGs with 2×1 or 2×2 sampling (MCU 16 × 8 or 16 × 16) are untested
  (no sample); lamelle decodes them one segment per call. Check pixels against OpenSlide, and
  whether stacked blocks could stay exact for them.
- **`.opt` record contents**: are bytes 8..40 or the high 32 bits ever non-zero? Only CMU-1 was
  checked.
- **Map scale**: is the map always an exact power-of-two fraction of level 0? If not, its
  downsample is fractional and reads of its levels go through resampling in OpenSlide.
- **Key-file details**: trailing whitespace in values, integers with surrounding spaces, and
  invalid escapes are not verified against the reference key-file parser; test with crafted
  `.vms` files.
- **BOM and detection**: the detection check looks for the group line as is; a BOM directly
  before `[Virtual Microscope Specimen]` on the first line defeats it, although the key-file
  parser skips the BOM.
- **VMU on real files**: only synthetic slides were read. Unknown: the header bytes OpenSlide
  ignores (2..4, 16..24), whether real scanners write samples above 12 bits, real column widths
  and map ratios, and whether real VMU slides have focal planes (`ImageFile(z)`).

## References

- OpenSlide format notes: <https://openslide.org/formats/hamamatsu/>
- OpenSlide test data (VMS, CMU-1): <https://openslide.cs.cmu.edu/download/openslide-testdata/Hamamatsu-vms/>
- OpenSlide `misc/make-vmu.py` (synthetic VMU writer): <https://github.com/openslide/openslide/blob/main/misc/make-vmu.py>
- GLib key-file format: <https://docs.gtk.org/glib/struct.KeyFile.html>
- ITU-T T.81 / ISO/IEC 10918-1, JPEG baseline: restart intervals, byte stuffing, fill bytes.
