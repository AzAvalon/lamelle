# Roche / Ventana BIF and Ventana TIFF

| | |
|---|---|
| Format | Classic TIFF or BigTIFF; tiled pyramid levels (JPEG); level-0 tiles are overlapping camera fields described by XML stitching data |
| File extensions | `.bif`; `.tif` / `.tiff` (Ventana TIFF) |
| Vendor / scanners | Roche / Ventana: iScan Coreo, iScan HT, VENTANA DP 200 |
| lamelle | `Container::Tiff`, `Vendor::Ventana`, flavor `ventana`; reader in [`crates/lamelle-core/src/formats/bif/`](../crates/lamelle-core/src/formats/bif/) |
| Support | Stitched BIF (scanned areas placed at their stage positions, overlapping tiles), Ventana TIFF (plain grids), `macro` and `thumbnail` associated images, ICC profile. Not read: focal planes other than the first, the DP 200 tissue mask. Compressions the TIFF layer does not decode are refused at open (`Error::Unsupported`). |

## Overview

A BIF is a TIFF whose first directory carries an `<iScan>` XML packet (scanner and scan
metadata) in tag 700 (XMP). Pyramid levels are tiled directories whose `ImageDescription` reads
`level=N mag=M ...`. Level 0 is a mosaic of camera fields: each TIFF tile is one field, and
neighbouring fields overlap by ~100 px. The overlaps are not removed in the stored pixels; the
level-0 directory carries a second XML packet, `<EncodeInfo>`, that lists the scanned areas
(AOIs), where each sits on the stage, and the measured overlap of every pair of adjacent tiles.
A reader must place the tiles closer than on the TIFF tile grid.

Reduced levels are dyadic downsamples of the **raw** level-0 TIFF grid (overlaps included): one
tile of level `k` packs `2^k x 2^k` downsampled level-0 tiles. They are placed as at level 0,
scaled.

A **Ventana TIFF** is the same container without `<EncodeInfo>` on the level-0 directory: no
areas, no overlaps; every level is a plain tile grid.

## Detection

lamelle detects formats by content; the extension is not used. Order, for a file that parses as
TIFF (classic or BigTIFF): NDPI, Trestle, Leica SCN, Aperio, Huron, then **BIF**, then
Philips TIFF, ARGOS, OME-TIFF and generic TIFF.

BIF / Ventana TIFF rule in lamelle: the file is not NDPI, IFD 0 has tag 700 (XMP, of any TIFF
type) and its bytes contain the ASCII substring `iScan`. The XML is not parsed for detection.

What identifies the format exactly: the tag-700 text, read up to the first NUL, parses as XML and
its root element is `<iScan>`, or `<Metadata>` with a direct child `<iScan>`.

## File structure

### Directories

Example: OpenSlide test file `OS-2.bif` (iScan Coreo, `BuildVersion 3.3.1.1`), BigTIFF:

| IFD | Size | Tile | ImageDescription | Tag 700 |
|---|---|---|---|---|
| 0 | 1008 x 3008 | 1008 x 3008 | `Label Image` | 443 B, `<iScan>` |
| 1 | 1024 x 688 | 1024 x 688 | `Thumbnail` | - |
| 2 | 128000 x 82960 | 1024 x 1360 | `level=0 mag=40 quality=90` | 1.4 MB, `<EncodeInfo>` |
| 3..11 | 64000 x 41480 ... 256 x 168 | 1024 x 1360 | `level=N mag=40/2^N quality=90` | - |

Classification of each IFD, in file order:

1. No `ImageDescription`: ignored.
2. Description **contains** `level=`: pyramid level.
   - Tokens are separated by single spaces; each token is split at its first `=`. `level`
     (integer) and `mag` (decimal; `,` accepted as decimal separator) are required, other keys
     (`quality`) are ignored.
   - `downsample = mag(level 0) / mag`, a double.
3. Description exactly `Label Image` or `Label_Image`: associated image **`macro`** (it shows
   the whole slide with its label). There is no `label` associated image.
4. Description exactly `Thumbnail`: associated image `thumbnail`.
5. Anything else: ignored (e.g. the DP 200 tissue-probability mask).

Levels are then ordered by `ImageWidth`, largest first. At least one level is required.

In well-formed files `level` values are 0, 1, 2, ... in file order, `mag` strictly decreases,
every level is tiled and every level has level 0's tile size.

### `<iScan>` (IFD 0, tag 700)

The packet is a NUL-terminated byte string. Root `<iScan>` or `<Metadata><iScan>`. Every
non-empty attribute of `<iScan>` is a property (see Properties). `OS-2.bif`:

```xml
<iScan Magnification="40" ScanRes="0.232500" UnitNumber="..." BuildVersion="3.3.1.1" Z-layers="1" ...>
  <AOI0 Left=".." Top=".." Right=".." Bottom=".."/>   <!-- in macro-image physical coordinates -->
  <AOI1 .../> <AOI2 .../>
</iScan>
```

| Attribute | Meaning |
|---|---|
| `Magnification` | objective power (integer on known files) |
| `ScanRes` | µm per pixel at level 0 (both axes) |
| `Z-layers` | number of focal planes |
| `ScanWhitePoint` | grey level of empty glass (DP 200, per vendor documentation) |
| `AOI<n>` children | scanned areas in macro-image coordinates; not needed for geometry |

### `<EncodeInfo>` (level-0 IFD, tag 700)

Only the level-0 directory's packet is used. Structure:

```xml
<EncodeInfo Ver="2">
  <SlideInfo ...> <iScan .../> <AoiInfo .../> ... </SlideInfo>            <!-- not needed -->
  <SlideStitchInfo ...>
    <ImageInfo AOIScanned="1" [AOIIndex="n"] NumRows=".." NumCols=".." Width=".." Height=".."
               Pos-X=".." Pos-Y=".." ...>
      <TileJointInfo FlagJoined=".." Confidence=".." Direction=".." Tile1=".." Tile2=".."
                     OverlapX=".." OverlapY=".."/>  ...
      [<Frame .../> ...]                                                   <!-- not needed -->
    </ImageInfo>
    ...
  </SlideStitchInfo>
  <AoiOrigin> <AOI0 OriginX=".." OriginY=".."/> <AOI1 .../> ... </AoiOrigin>
</EncodeInfo>
```

**Pairing.** `ImageInfo` elements (children of `SlideStitchInfo`) and the element children of
`AoiOrigin` are paired **by position**: the i-th with the i-th, unscanned areas included. Their
counts must be equal. Neither the `AOI<n>` element names nor the `AOIIndex` attribute are used
(`AOIIndex` is absent on older files such as `OS-2.bif`).

`ImageInfo` attributes:

| Attribute | Type | Meaning |
|---|---|---|
| `AOIScanned` | int | `0`: area not scanned, skipped (its origin is still consumed by the pairing) |
| `NumCols`, `NumRows` | int >= 1 | tiles across / down in the area (`tiles_across`, `tiles_down`) |
| `Width`, `Height` | int | camera field size; equals the level-0 TIFF tile size |
| `Pos-X`, `Pos-Y` | decimal | stage position of the area in level-0 pixels, **Y pointing up**; truncated to integers |
| `AOIIndex` | int, optional | area number (DP 200) |

`AoiOrigin/*` attributes: `OriginX`, `OriginY` (int): top-left of the area's block **inside the
level-0 TIFF tile grid**, in pixels. Both must be multiples of the TIFF tile size:
`start_col = OriginX / tile_w`, `start_row = OriginY / tile_h`. The origin only selects which
TIFF tiles belong to the area; it is **not** where the area is drawn (`Pos-X/Y` is).

`TileJointInfo` attributes:

| Attribute | Meaning |
|---|---|
| `Tile1`, `Tile2` | 1-based tile numbers in the area, in `[1, NumCols*NumRows]` (serpentine order, below) |
| `Direction` | `RIGHT`, `LEFT`, `UP` (see Joints) |
| `OverlapX`, `OverlapY` | measured overlap in pixels (positive = tiles overlap) |
| `Confidence` | integer weight |
| `FlagJoined` | `0` on placeholder joints (which also have `Confidence 0`) |

### Tile numbering (serpentine)

```
t   = Tile - 1
col = t % NumCols ; row = t / NumCols        // row counted from the BOTTOM of the area
if row % 2 == 1: col = NumCols - 1 - col     // odd rows run right to left
row = NumRows - 1 - row                      // to top-down image rows
```

Tile 1 is the bottom-left tile of the area; `(col, row)` are relative to the area.

### Joints

| `Direction` | Adjacency | Axis |
|---|---|---|
| `RIGHT` | `col2 == col1 + 1 && row2 == row1` | X |
| `LEFT` | seen on DP 200 files (`Ventana-1.bif`); same adjacency as `RIGHT` (measured: 167 of 178 seams with texture show the joint's overlap, the 11 others within 2 px) | X |
| `UP` | `col2 == col1 && row2 == row1 - 1` (Tile2 above Tile1) | Y |
| `DOWN`, other | no slide shows their geometry: open fails (`Error::Unsupported`) | - |

OpenSlide uses the slide-wide confidence-weighted mean overlap per axis, and nothing else, for
geometry:

```
for every joint of every scanned area:
    c = (int) Confidence
    RIGHT, LEFT: total_x += c * (-OverlapX) ; weight_x += c
    UP:          total_y += c * (-OverlapY) ; weight_y += c
```

It does not use the cross-axis value (`OverlapY` of a horizontal joint, `OverlapX` of an `UP`
joint); lamelle does (Tile placement). Neither uses `FlagJoined`. Placeholder joints weigh 0. `OS-2.bif`: 5904 `RIGHT` and 5876 `UP`
joints, no `LEFT`/`DOWN`; first joints are placeholders (`FlagJoined='0' Confidence='0'
OverlapX='0'`), real ones look like `Confidence='98' Direction='RIGHT' OverlapX='115'
OverlapY='2'`.

The vendor documentation, for the DP 200, states that in an overlap Tile2 replaces Tile1. The paint
order below gives that result left to right. Up and down it would put the upper tile on top, where
lamelle draws the lower one: DP 200 files have no such overlap, and the documentation does not
cover the older scanners, whose files have it.

## Levels and geometry

### Advances

```
adv_x = tile_w + total_x / weight_x      // f64, one value for the whole slide
adv_y = tile_h + total_y / weight_y
```

`OS-2.bif` (1024 x 1360 tiles): `adv_x = 911.109720`, `adv_y = 1249.808565`. An axis with no
weighted joint has no defined advance (lamelle uses the tile size). lamelle uses the mean only
where a boundary has no joint, with the mean of the cross-axis value beside it.

### Area origins in the level-0 plane

`Pos-Y` is the distance from a line below all areas up to the bottom of the area. Flip it:

```
for each area: height = (i64)((tiles_down - 1) * adv_y + tile_h)    // truncation
top = max(0, max over areas of (trunc(Pos-Y) + height))
for each area: y = top - trunc(Pos-Y) - height
               x = trunc(Pos-X)
```

The area's top-left tile is at `(x, y)` in level-0 pixels. This is OpenSlide's flip; lamelle
takes `height` from the area's placed tiles (below), truncated the same way.

### Tile placement, any level

For a level with downsample `ds` (`mag0 / mag`):

```
adv_l  = (adv_x / ds, adv_y / ds)                       // lattice step at this level
size   = (tile_w / ds, tile_h / ds)                     // drawn size of one level-0 tile
for each scanned area, in XML order:
    off_x = (x - start_col * adv_x) / ds
    off_y = (y - start_row * adv_y) / ds
    for row in start_row .. start_row + tiles_down:
        for col in start_col .. start_col + tiles_across:
            tile (col, row) at (col * adv_l.x + off_x, row * adv_l.y + off_y), size `size`
```

- `(col, row)` are **level-0 TIFF tile indices** at every level.
- The lattice above is **OpenSlide's** geometry: every tile of every area on the global mean
  advance. **lamelle gives each boundary between two columns, and between two rows, a step of its
  own**, because that is how the scanner moves. On `OS-2.bif` the joints between two given columns
  agree on every row, and those between two given rows on every column (standard deviation 0.7 px
  along the joint, 0.6 px across it), while the steps of two boundaries differ by up to 35 px
  between columns and 71 px between rows. On `Ventana-1.bif` every joint of a boundary is the same:
  24 px of overlap at every fourth column boundary, 0 at the others.
- One joint gives the step from a tile to its neighbour: a tile at `tile_w - OverlapX` right of the
  tile on its left and `OverlapY` above it; the tile below at `tile_h - OverlapY` below and
  `OverlapX` left. The offset across matters: rows of `OS-2.bif` rise by about 2 px a tile, 160 px
  over the slide.
- Placement per area: the step of a boundary is the median of its joints, each weighed by its
  `Confidence`, along and across taken apart; the median is a value one of the joints has. A
  boundary without a joint of positive confidence takes the slide's mean step, offset across
  included. A tile sits at the sum of the steps of the columns and of the rows before it. The
  columns and rows are then moved so none sits left of or above the area's corner, the area so that
  its first tile keeps its stage position, and all areas right if one starts left of 0.
- A joint alone is not to be trusted, whatever its `Confidence`. On `OS-2.bif` the `UP` joint
  of the TIFF tiles (53, 45) and (53, 44) says 59 px left and 1183 px up, with a confidence of 96;
  the 58 others between those rows say 2 and 1252. The one of (48, 54) and (48, 53) is 17 px off
  the pixels. Tissue is thin around both, and few joints link the tiles there: a least-squares
  fit over all joints follows the wrong one, and moves the tiles beside it by 16 px. In the median
  of its boundary it has no effect. Alone on its boundary, it would move every tile after it.
- Measured from the pixels, as the offset at which the raw tiles match where they overlap (every
  seam with enough texture; `crates/lamelle-core/src/formats/bif/seams.rs`, which prints this for
  any BIF), distance in pixels between that offset and the placed one:

  | Slide, seams | Number | Median | 95 % within | Largest |
  |---|---|---|---|---|
  | `OS-2.bif`, left-right | 2245 | 0.53 | 1.17 | 2.4 |
  | `OS-2.bif`, up-down | 2089 | 0.62 | 1.29 | 3.5 |
  | `Ventana-1.bif`, left-right | 44 | 1.04 | 2.08 | 16.8 |

  Tiles are placed at whole pixels, so half a pixel each way is the best there is. The joints of
  `Ventana-1.bif` hold no offset across (always 0) where the pixels show 1 or 2; its largest
  error is one seam whose joint says no overlap, where there is nothing to match. Its up-down
  joints all say no overlap.
- `Pos-X` of `LEFT` slides (DP 200) counts from the edge of the glass, not of the scan (it put
  a 25,165 px blank margin on `Ventana-1.bif`): the leftmost area starts at x 0 and the others
  keep their distance to it. Measured on a DP 200 slide of two areas (40x, 36864 x 133120 px):
  `Pos-X`/`Pos-Y` differ by 3072 and 101376 px, exactly as the two `AoiOrigin` do, and each
  area matches the macro image (correlation 0.97 and 0.95) 36 and 1196 macro px apart, which are
  3,060 and 101,780 px at its scale. OpenSlide refuses `LEFT` slides.
- Overlaps apply at every level: reduced levels use the level-0 lattice divided by `ds`, not
  their own TIFF tile grid.

### Level size

On OpenSlide's lattice:

```
right  = max over tiles of (col * adv_l.x + off_x + size.x)
bottom = max over tiles of (row * adv_l.y + off_y + size.y)
width  = ceil(right) ; height = ceil(bottom)
```

The size includes the empty margin from 0 to the leftmost area (it is the right edge, not the
width of the bounding box). Y starts at 0 by construction; X starts at `min(Pos-X)`.
`OS-2.bif`: level 0 bounds `left 0, top 0, right 114942.3137, bottom 76348.5139` ->
**114943 x 76349**; level 1 57472 x 38175, level 2 28736 x 19088, ..., level 9 225 x 150.
lamelle takes `right` and `bottom` from the placed tiles instead (the far edges of each area's
tiles, from its corner, over `ds`), so its sizes differ (Compatibility).

`OS-2.bif` areas: 3 `ImageInfo`, the second `AOIScanned=0`. Area 0: 11 x 17 tiles, `Pos-X 0`,
origin `(0, 38080)`. Area 2: 95 x 61 tiles, `Pos-X 28274`, origin `(30720, 0)`. Width:
`28274 + 94 * 911.10972 + 1024 = 114942.31`. Placing areas at their `AoiOrigin` instead of
`Pos-X/Y` would give a different width (about 117,393 with per-boundary pitches); matching
origins by `AOIIndex` (absent here) would leave area 2 without an origin.

### Pixel source of a tile at level k

```
spt   = (i64) ds                           // level-0 tiles per level-k TIFF tile, per axis
phys  = (col / spt, row / spt)             // tile in the level-k TIFF directory
sub_w = tile_w / spt ; sub_h = tile_h / spt          // fractional in general
sub_x = (col % spt) * sub_w ; sub_y = (row % spt) * sub_h
```

`OS-2.bif` at `ds = 512`: `sub = 2 x 2.65625`.

### Ventana TIFF

Each level is its TIFF directory: size `ImageWidth x ImageLength`, tile grid
`ceil(width / tile_w) x ceil(height / tile_h)`, tiles at `col * tile_w`, no overlap, tile size
hint = TIFF tile size.

## Pixel data

- JPEG tiles (`Compression 7`), with `JPEGTables` (tag 347) when present. `quality=90` in the
  level description of the known files. `PhotometricInterpretation 2` (RGB) means the JPEG
  components are RGB, 6 that they are YCbCr, whatever the stream's markers say.
- DP 200 tile sizes, per vendor documentation: 1024 x 1024 or 1280 x 1024. iScan Coreo/HT:
  1024 x 1360.
- Pixels of a level-k tile beyond `ImageWidth/Length` are padding and must be treated as
  absent. In known files the areas never reference them: level 0 is a whole number of tiles
  (`OS-2.bif`: 125 x 61), so every sub-tile of a reduced level lies inside the image.

## Missing data and background

- Tiles with `TileOffsets` or `TileByteCounts` 0 hold no data; lamelle skips them (background
  shows). `OS-2.bif` has none.
- Level-0 TIFF tiles outside every area are never drawn.
- No background colour is stored. lamelle fills unpainted pixels with white (RGB output) or
  transparent (RGBA). DP 200 files carry `ScanWhitePoint`, which lamelle does not use.

## Associated images

| Name | Source | Notes |
|---|---|---|
| `macro` | IFD with description `Label Image` (older iScan) or `Label_Image` (DP 200) | whole slide with label; `OS-2.bif`: 1008 x 3008 |
| `thumbnail` | IFD with description `Thumbnail` | `OS-2.bif`: 1024 x 688 |

There is no `label`. On DP 200, IFD 1 is a tissue-probability mask (LZW, greyscale) instead of a
thumbnail, per vendor documentation; it is not exposed.

## Properties

| Property | Source |
|---|---|
| `openslide.vendor` | `ventana` |
| `ventana.<attr>` | every non-empty attribute of `<iScan>` (IFD 0), raw value |
| `openslide.objective-power` | `Magnification`, only if it parses as an integer (`40` yes, `40.0` no); `Metadata::objective_power` only when it is positive |
| `openslide.mpp-x`, `openslide.mpp-y` | `ScanRes` as a double, both axes, if finite and positive |
| `openslide.comment`, `tiff.ImageDescription` | level-0 `ImageDescription` (`level=0 mag=40 quality=90`) |

Vendor prefix: `ventana.`. No `openslide.background-color`.

## ICC profile

Tag 34675 (`InterColorProfile`) of the level-0 directory, if present.

## Quirks

- Area placement comes from `Pos-X/Y`, tile selection from `AoiOrigin`; the two disagree by
  design.
- `ImageInfo` and `AoiOrigin` pair by position; `AOIIndex` is optional.
- DP 200 files may use `LEFT` joints (`Ventana-1.bif`) where older files use `RIGHT`.
- `Label Image` vs `Label_Image` by scanner generation; the `<iScan>` packet may be wrapped in
  `<Metadata>`.
- Scanner generations differ only through the data; no reader branches on the scanner model:

  | Aspect | iScan Coreo / HT (`OS-2.bif`) | DP 200 (vendor documentation) |
  |---|---|---|
  | IFD 0 description | `Label Image` | `Label_Image` |
  | IFD 1 | `Thumbnail` | tissue-probability mask, LZW grey |
  | Tile size | 1024 x 1360 | 1024 x 1024 or 1280 x 1024 |
  | Joints | `RIGHT` + `UP`, ~100 px overlaps on both axes | `LEFT` + `UP` or `RIGHT` + `UP` |
  | `AOIIndex` | absent | present |
  | XMP root | `<iScan>` | may be `<Metadata><iScan>` |
  | White point | - | `ScanWhitePoint` in `<iScan>` |

- Focal planes: a multi-plane level is an `ImageDepth` directory (tag 32997) with the in-focus
  plane stored first, per vendor documentation; a TIFF reader returning the first plane reads
  that one. Not verified on a sample.

## How lamelle reads it

- `crates/lamelle-core/src/formats/bif/open.rs`: IFD classification, levels (level 0 is the lowest
  `level=`; levels in order of decreasing width), level sizes from the areas, properties.
  `crates/lamelle-core/src/formats/bif/stitching.rs`: `<EncodeInfo>` (pairing, joints, the step of
  each boundary, Y flip). `crates/lamelle-core/src/formats/bif/reader.rs`: the placed tiles of each level.
- Both XMP documents (the `iScan` properties of IFD 0, the level-0 `<EncodeInfo>`) are checked
  for nesting (64 levels at most, the samples nest 5 deep) before roxmltree, which parses
  recursively: a deeper `<EncodeInfo>` fails the open, a deeper `iScan` gives no `ventana.*`
  properties.
- If the level-0 directory has no tag 700, or no area is scanned, levels are plain TIFF grids
  (`crates/lamelle-core/src/formats/tiff/image.rs`).
- Not checked: level numbering and `mag` order, `Width/Height`; a missing `AOIScanned` counts
  as scanned; `Confidence` is read as a decimal and truncated. Errors: a level description
  without a parsable `level=` and `mag=`, a downsample (`mag` of level 0 over `mag`) outside
  1..65536, unpaired areas/origins, an origin off the tile grid, `NumCols/NumRows` outside
  1..2^20, more than 2^22 tiles in all areas, a `Tile1/Tile2` outside its area or a joint
  between tiles that are not neighbours, a mean tile advance outside half to twice the tile
  size, an unparsable `<EncodeInfo>`. Refused as unsupported: a missing, unknown or `DOWN`
  `Direction`.
- Placement: at open, every tile of every area becomes a placed item of each level (its place
  from the steps of its column and row, rounded to the nearest whole pixel with `f64::round`),
  charged against `Limits::tile_table_bytes` and held in a spatial index that reads query. At
  reduced levels the sub-rectangle of the level-k TIFF tile is an integer partition:
  `sx = round(i * tile_w / spt)`, width `round((i + 1) * tile_w / spt) - sx` with
  `i = col % spt` (same for y), clipped to the tile. Items are sorted by `(row, col)` ascending
  and later items are drawn on top, so the bottom-right tile wins overlaps. Tiles are copied,
  never resampled ([ARCHITECTURE, Bands and the canvas](../ARCHITECTURE.md#bands-and-the-canvas)).
- One level-k TIFF tile serves all its sub-tiles: the cache key is the TIFF tile. 1024 x 1360
  JPEG tiles are "heavy", so they are handed to the decode pool
  ([ARCHITECTURE, The decode pool](../ARCHITECTURE.md#the-decode-pool)).
- `Level::tile_width/height`: `round(tile / ds)` (at least 1) when stitched, the TIFF tile size
  otherwise.

## Compatibility

Target: OpenSlide 4.0.1 behaviour.

- **Same**: level count, order and downsamples; which tile is visible in an overlap (bottom
  row, then right column).
- **Geometry differs** (level sizes, tile positions): lamelle places each column and row of tiles
  by its joints, OpenSlide all of them on one mean advance (above; OpenSlide issue #132).
  `OS-2.bif`: 115,047 x 76,556 at level 0 against OpenSlide's 114,943 x 76,349. No pixel parity test for BIF; the sample tests
  in `crates/lamelle-core/src/formats/bif/seams.rs` check the seams.
- Where OpenSlide draws a tile at a fractional position it resamples bilinearly, lamelle copies
  at the rounded position. Seam pixels can be partially transparent in OpenSlide's output.
- **Accepted by lamelle, refused by OpenSlide**: `LEFT` joints (OpenSlide fails to open them);
  tiles with no data (OpenSlide's read fails); and files OpenSlide rejects at open for: XMP root
  not `<iScan>` / `<Metadata><iScan>`, `level` values not 0, 1, 2... in file order, `mag` not
  strictly decreasing, an untiled level or one whose tile size differs from level 0's, an area
  whose `Width/Height` differs from the tile size, a missing `AOIScanned`.
- **Refused by both**: a `Tile1/Tile2` out of range or not adjacent in the joint's direction.
- **Overlap that is not a finite number** on a joint with a positive confidence: the open fails.
- **No weighted joint on an axis**: OpenSlide divides by zero (NaN advance); lamelle uses the
  tile size.
- **Properties**: `openslide.mpp-*` is the shortest round-trip decimal (`0.2325`); OpenSlide
  prints 17 significant digits (`0.23250000000000001`). `openslide.region[i].*`: both set it
  per scanned area. OpenSlide sets `x = (i64)(adv_x * start_col)`,
  `y = (i64)(adv_y * start_row)`, `width = (i64)ceil(adv_x * (tiles_across - 1) + tile_w)`,
  `height = (i64)ceil(adv_y * (tiles_down - 1) + tile_h)`, from the `AoiOrigin` indices, not
  `Pos-X/Y`, so they do not match where the area is drawn (`OS-2.bif`: region 1 `x = 27333`,
  area painted from `x = 28274`); lamelle gives the rectangle where level 0 paints each area.
  Not set by lamelle:
  - `tiff.*` beyond `ImageDescription` (OpenSlide copies `Make`, `Model`, `Software`,
    `DateTime`, `Artist`, `HostComputer`, `Copyright`, `DocumentName`, `XResolution`,
    `YResolution`, `XPosition`, `YPosition`, `ResolutionUnit` (default `inch`) from the level-0
    directory);
  - `openslide.level[k].tile-width/-height` (OpenSlide sets none on stitched levels);
  - `openslide.quickhash-1` (OpenSlide: SHA-256 of every raw tile of the smallest level,
    disabled above 5 MiB, then the level-0 string properties).

### Reference compositing (OpenSlide output)

For byte-level comparison, OpenSlide's `read_region` output is premultiplied ARGB, 0 where
nothing is painted, built as follows:

```
dest = 0
for each 4096 x 4096 chunk of the region:
    ds = level downsample
    sx = x0 + (i64)(chunk_x * ds) ; sy likewise
    if sx < 0: tx = (i64)(-sx / ds) ; sx = 0 ; chunk_w -= tx      (same for y)
    xl = sx / ds ; yl = sy / ds                                     // level coordinates, f64
    candidate cols: (i64)(xl / adv_l.x) - margin .. ceil((xl + w) / adv_l.x) + margin
    candidate rows: likewise; margin large enough to cover tile overhangs
    for row descending, for col descending:                         // bottom-right first
        tile at (px, py) = (col * adv_l.x + off_x, row * adv_l.y + off_y), size `size`
        skip unless it intersects [xl, xl + w) x [yl, yl + h) (strict <= / >= tests)
        src = decoded level-k TIFF tile (col / spt, row / spt), cleared beyond the image edge
        if spt > 1: src = crop of ceil(sub_w) x ceil(sub_h) at (sub_x, sub_y),
                    OVER onto a cleared surface (8-bit bilinear, 7-bit weights, if fractional)
        paint src with operator SATURATE at translation (tx + px - xl, ty + py - yl)
```

- The translation is quantized to 16.16 fixed point. If it is an integer in 24.8 fixed point,
  the paint is an exact copy; otherwise bilinear.
- SATURATE is computed in float: sample at `(i + 0.5 - T) - 0.5` with the full 16-bit fraction,
  source outside its surface = transparent, JPEG pixels alpha 1;
  `fa = (sa == 0) ? 1 : clamp((1 - da) / sa)`, `out = min(1, s * fa + d)`, stored as
  `u = (u32)(clamp(out) * 256); u -= u >> 8`.
- Opaque destination pixels are never overwritten, so the **first painted tile wins**: larger
  `row`, then larger `col`. Partially covered edge pixels are topped up by later tiles.

## Open items

- Focal planes beyond the first: not read; `ImageDepth` handling not verified on a sample.
- Seams were measured on `OS-2.bif` and `Ventana-1.bif` only. There no joint is more than 3 px from
  the median of its boundary, but for the 2 wrong ones of `OS-2.bif`. On a slide whose steps really
  vary along a boundary, a seam would be off by as much as its step differs from the median.
- DP 200 / DP 600 files other than `Ventana-1.bif`: tile sizes, `LEFT` joints and the mask
  directory are from vendor documentation, not validated on scans.
- `DOWN` joints: unknown semantics, refused.
- Duplicate `(col, row)` in two areas: OpenSlide keeps the last area's tile; lamelle paints both
  (the one placed lower, then further right, on top). Not seen in files.
- Pixel parity at fractional positions is not a goal (whole-pixel placement).

## References

- OpenSlide format notes: <https://openslide.org/formats/ventana/>
- OpenSlide test data (`OS-1.bif`, `OS-2.bif`, `Ventana-1.bif`):
  <https://openslide.cs.cmu.edu/download/openslide-testdata/Ventana/>
- Roche, BIF image file format whitepaper for the VENTANA DP 200 scanner (vendor document):
  layout of `<iScan>`, `<EncodeInfo>`, joints and overlap rule.
- TIFF 6.0 specification; BigTIFF: <https://www.awaresystems.be/imaging/tiff/bigtiff.html>
