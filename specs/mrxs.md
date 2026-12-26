# 3DHISTECH MIRAX

| | |
|---|---|
| Format | `.mrxs` stub + directory: INI metadata, binary index, data files of concatenated JPEG / PNG / BMP images; overlapping camera photos at measured positions |
| File extensions | `.mrxs` (plus `<name>/Slidedat.ini`, `<name>/Index.dat`, `<name>/Data*.dat`) |
| Vendor / scanners | 3DHISTECH Pannoramic scanners; "Saved 1:N" downscaled exports |
| lamelle | `Container::Mirax` (vendor `Vendor::ThreeDHistech`), reader in [`crates/lamelle-core/src/formats/mrxs/`](../crates/lamelle-core/src/formats/mrxs/) |
| Support | Pyramid (`Slide zoom level` hierarchy) with JPEG, PNG and BMP24 images; camera positions from `VIMSLIDE_POSITION_BUFFER`, `StitchingIntensityLayer` or synthesized; `macro`, `label`, `thumbnail`. Other `IMAGE_FORMAT` values are refused (`Error::Unsupported`). Not read: filter and focus hierarchies, per-position gains. |

## Overview

A MIRAX slide is a small `.mrxs` file (never read) next to a directory with the same name minus
the extension. `Slidedat.ini` in that directory describes the slide: image grid, pyramid levels,
data files, and non-pyramid "layers" (associated images, stitching data). `Index.dat` maps each
pyramid image and each layer record to a byte range of a data file.

The scanner takes one **photo** per stage position. Each photo is cut into `div x div` stored
level-0 **images** that abut exactly; photos overlap each other by `OVERLAP_X/Y` pixels, and
their measured positions are stored in a position buffer. Higher levels are built per stored
image: each level-0 image is halved and 2 x 2 images are concatenated, image by image, not photo
by photo. So from the level where one stored image spans several photos, it holds them side by
side **without** overlap compensation, and a reader cuts it back into one piece per photo and
places each piece at its photo's position.

## Detection

lamelle checks MIRAX right after DICOM directories, before every format that looks at file
content:

1. The file name ends with `.mrxs` (ASCII case-insensitive) and has a non-empty stem.
2. `<path without its last extension>/Slidedat.ini` exists (on object stores too: one request).

The `.mrxs` file content is not used (the open reads the head of every slide file for the other
drivers, MIRAX ignores it). A TIFF named `.mrxs` with a sibling `Slidedat.ini` directory would
be opened as MIRAX.

## File structure

### File set

- Directory `<name>/` = the `.mrxs` path with the extension stripped.
- `Slidedat.ini`: fixed name, at most 1 MiB.
- Index file: named by `[HIERARCHICAL] INDEXFILE` (normally `Index.dat`).
- Data files: `[DATAFILE] FILE_<n>`; index records refer to them by `n`. All names are relative
  to `<name>/`.

### `Slidedat.ini` syntax

- Optional UTF-8 BOM `EF BB BF`.
- `[GROUP]` headers; `key = value` lines, whitespace around `=` and the value trimmed; `#`
  comment lines; keys case-sensitive; duplicate key: the last one wins.
- Files contain lines with an empty key (`= value`): they are ignored.
- Decimals use `.` (e.g. `0.2734375`).

### `[GENERAL]` keys used

| Key | Type | Use |
|---|---|---|
| `SLIDE_ID` | string | must equal the id in the `Index.dat` header |
| `IMAGENUMBER_X`, `IMAGENUMBER_Y` | int > 0 | level-0 image grid (`images_x`, `images_y`) |
| `OBJECTIVE_MAGNIFICATION` | optional string | trailing `x` stripped, then integer; objective power if > 0 |
| `CameraImageDivisionsPerSide` | optional int > 0, default 1 | `div`: a photo = `div x div` stored level-0 images |

### `[HIERARCHICAL]` keys used

| Key | Use |
|---|---|
| `NONHIER_COUNT` (>= 0) | number of non-hierarchical layers (`HIER_COUNT` is not read) |
| `HIER_<i>_NAME` | the pyramid is the hierarchy named exactly `Slide zoom level`; it must be `HIER_0` |
| `HIER_0_COUNT` | number of pyramid levels (> 0) |
| `HIER_0_VAL_<k>_SECTION` | INI section of level `k` (e.g. `LAYER_0_LEVEL_3_SECTION`) |
| `INDEXFILE` | index file name |
| `NONHIER_<i>_NAME`, `NONHIER_<i>_COUNT` (non-zero), `NONHIER_<i>_VAL_<j>`, `NONHIER_<i>_VAL_<j>_SECTION` | layers: position buffer, associated images |

Other hierarchies (`Slide filter level`, `Microscope focus level`, `Scan info layer`) exist and
are not used.

### `[DATAFILE]`

`FILE_COUNT` (> 0) and `FILE_0` .. `FILE_<FILE_COUNT-1>`.

### Level sections (`HIER_0_VAL_<k>_SECTION`)

All keys required.

| Key | Type | Meaning |
|---|---|---|
| `IMAGE_CONCAT_FACTOR` | int; level 0 >= 0, others > 0 | **exponent** added to the running concat exponent; total <= 30 |
| `OVERLAP_X`, `OVERLAP_Y` | decimal | overlap between adjacent photos, in pixels **of this level** |
| `MICROMETER_PER_PIXEL_X`, `_Y` | decimal | µm per pixel; level 0's is the slide's |
| `IMAGE_FILL_COLOR_BGR` | int | background as `0x00BBGGRR`: R and B swap places when read as RGB; level 0's is the slide's |
| `DIGITIZER_WIDTH`, `DIGITIZER_HEIGHT` | int > 0 | size of **every** stored image of the level (`image_w`, `image_h`) |
| `IMAGE_FORMAT` | `JPEG`, `PNG`, `BMP24` | codec of the stored images (exact strings) |

`Mirax2.2-4-BMP` (OpenSlide test data): `IMAGENUMBER_X=332`, `IMAGENUMBER_Y=996`,
`CameraImageDivisionsPerSide=4`, 10 levels, every level `338 x 254 BMP24`, `IMAGE_CONCAT_FACTOR`
0 then 1 x 9, `OVERLAP_X` 140, 70, 35, 17.5, 8.75, ..., 0.2734375 (halving per level),
`IMAGE_FILL_COLOR_BGR=16777215`.

### Non-hierarchical record numbers

Records are numbered across layers in INI order: layer `i` owns records
`[sum of NONHIER_<i'>_COUNT for i' < i, + NONHIER_<i>_COUNT)`; value `j` of layer `i` is record
`offset(i) + j`.

| Purpose | Lookup |
|---|---|
| Position buffer, preferred | layer `VIMSLIDE_POSITION_BUFFER`, its first record (raw) |
| Position buffer, fallback | only without the above: layer `StitchingIntensityLayer`, first record (zlib) |
| `macro` | layer `Scan data layer`, value `ScanDataLayer_SlideThumbnail`; section key `THUMBNAIL_IMAGE_TYPE` = `JPEG` |
| `label` | value `ScanDataLayer_SlideBarcode`, key `BARCODE_IMAGE_TYPE` |
| `thumbnail` | value `ScanDataLayer_SlidePreview`, key `PREVIEW_IMAGE_TYPE` |

A missing layer or value means "absent", not an error. Naming trap: **SlideThumbnail = macro,
SlidePreview = thumbnail, SlideBarcode = label**. The sections' `*_IMAGE_WIDTH/HEIGHT` keys are
not needed (the image's header has the size).

`Mirax2.2-4-BMP`: `NONHIER_0 = Scan data layer` (10 values: `ScanMap`, `XMLInfoHeader`,
`SlideThumbnail` = record 2, `SlideBarcode` = 3, `SlidePreview` = 4, ...),
`NONHIER_1 = VIMSLIDE_HISTOGRAM_DATA` (record 10), `NONHIER_2 = StitchingLayer` (11),
`NONHIER_3 = StitchingIntensityLayer` (12, the position buffer), `NONHIER_4 = VIM_PREVIEW_LAYER`
(13). No `VIMSLIDE_POSITION_BUFFER`.

### `Index.dat`

All integers are little-endian `i32`; a negative value is invalid.

Header:

```
offset 0                   5 bytes   ASCII "01.02" (no NUL)
offset 5                   n bytes   ASCII SLIDE_ID (no NUL), n = len(SLIDE_ID)
offset hier_root = 5 + n   i32       hier_table_ptr
offset hier_root + 4       i32       nonhier_table_ptr
```

`Mirax2.2-4-BMP`: 32-character `SLIDE_ID`, `hier_root = 37`, `hier_table_ptr = 533`,
`nonhier_table_ptr = 121889`.

Pyramid records:

```
hier_table_ptr + 4*k  : i32 list_head_ptr               (level k of HIER_0; other hierarchies follow)
list_head             : i32 0 (must be 0) ; i32 first_page_ptr
page                  : i32 count ; i32 next_page_ptr ; count x record
record (16 bytes)     : i32 image_index ; i32 offset ; i32 length ; i32 fileno
```

- Pages follow each other: the next page starts right after the previous page's records.
  `next_page_ptr != 0` only means "another page follows". Seeking to `next_page_ptr` gives the
  same result when pages are contiguous, as they are on `Mirax2.2-4-BMP` (the last page's
  `count` is the remainder).
- Per record: `x = image_index % images_x`, `y = image_index / images_x`; valid if all fields
  >= 0, `y < images_y`, `x` and `y` multiples of `image_concat(k)`, `fileno < FILE_COUNT`.
  `image_index` is the level-0 grid index of the top-left level-0 image the stored image covers.
- The image is at `[offset, offset + length)` of `FILE_<fileno>`.
- `Mirax2.2-4-BMP`: level 0 has 4960 records (310 photos x 16), level 1 1456, ..., level 9 2.

Layer records:

```
nonhier_table_ptr + 4*r : i32 list_head_ptr
list_head               : i32 0 (must be 0) ; i32 first_page_ptr
page                    : i32 count (>= 1) ; i32 next_page_ptr (ignored; sometimes non-zero)
item (20 bytes)         : i32 0 ; i32 0 ; i32 offset ; i32 size ; i32 fileno
```

Only the first item of the first page is the record's data: `[offset, offset + size)` of
`FILE_<fileno>`. `Mirax2.2-4-BMP` record 12 (`StitchingIntensityLayer`): one item, `offset 296,
size 1996, fileno 18`, payload starting `78 9C ED` (zlib).

A position record whose page has `count >= 2` is reported to carry a second item: a per-position
`f32` gain array (zlib when it starts with `78 9C`). Not seen on a sample; not used.

### Camera positions

```
positions_x = images_x / div ; positions_y = images_y / div        // integer division
npositions  = positions_x * positions_y
cp(xx, yy)  = (yy / div) * positions_x + (xx / div)                 // photo of level-0 image (xx, yy)
```

Position buffer: `9 * npositions` bytes.

- `VIMSLIDE_POSITION_BUFFER`: raw; `size` must be exactly `9 * npositions`.
- `StitchingIntensityLayer`: a zlib stream (with zlib header) that must inflate to exactly
  `9 * npositions` bytes and end; shorter or longer output is an error.
- Record, 9 bytes packed: `u8 flag ; i32 x ; i32 y` (LE). `flag` is 0 or 1 (any other bit set
  is an error); otherwise unused (1 on the scanned positions of `Mirax2.2-4-BMP`).
- `pos0[cp] = (x * image_concat(0), y * image_concat(0))`: for "Saved 1:N" exports (level-0
  `IMAGE_CONCAT_FACTOR > 0`) this rescales into the original level-0 plane.

Without a position layer, positions are synthesized (not multiplied by `image_concat(0)`):

```
pos0[i].x = (int)((i % positions_x) * (image_w0 * div - OVERLAP_X(0)))     // f64, truncated
pos0[i].y = (int)((i / positions_x) * (image_h0 * div - OVERLAP_Y(0)))
```

`Mirax2.2-4-BMP`: 83 x 249 = 20667 positions; flag 1 on 310 (= `SCANNED_FOV_COUNT`), flag 0 on
20357, all of which are `(0, 0)`; non-zero positions start at `x = 30673, y = 122678`. The
inflated buffer is 186003 bytes.

## Levels and geometry

### Per-level parameters

For level `k`, `div` as above, overlaps from section `k`:

```
concat_exp(k)       = sum of IMAGE_CONCAT_FACTOR(i) for i <= k               // <= 30
image_concat(k)     = 1 << concat_exp(k)        // level-0 images per stored image, per axis
positions_per_image = max(1, image_concat / div)            // photos per stored image, per axis
has_geometry = a position layer exists || OVERLAP_X(0) != 0 || OVERLAP_Y(0) != 0
if has_geometry:                                            // one piece per photo
    tile_count_divisor = min(image_concat, div)
    tiles_per_image    = positions_per_image
    positions_per_tile = 1
else:                                                       // plain grid
    tile_count_divisor = image_concat
    tiles_per_image    = 1
    positions_per_tile = positions_per_image
tile_w = image_w / tiles_per_image ; tile_h = image_h / tiles_per_image      // f64, may be fractional
images_per_position = max(1, div / image_concat)
tile_advance_x = tile_w - OVERLAP_X(k) / images_per_position                 // this level's overlap
tile_advance_y = tile_h - OVERLAP_Y(k) / images_per_position
downsample(k) = (f64)(image_concat(k) / image_concat(0))                     // integer division first
```

`tile_advance` is only a bucketing step for a grid index (OpenSlide's); a tile's position never
depends on it, and lamelle does not compute it.

`Mirax2.2-4-BMP` (div 4, 338 x 254, overlap 140 halving per level):

| k | concat | tiles/image | tile_w x tile_h | advance x | divisor |
|---|---|---|---|---|---|
| 0 | 1 | 1 | 338 x 254 | 338 - 140/4 = 303 | 1 |
| 1 | 2 | 1 | 338 x 254 | 338 - 70/2 = 303 | 2 |
| 2 | 4 | 1 | 338 x 254 | 338 - 35 = 303 | 4 |
| 3 | 8 | 2 | 169 x 127 | 169 - 17.5 = 151.5 | 4 |
| 4 | 16 | 4 | 84.5 x 63.5 | 75.75 | 4 |
| 9 | 512 | 128 | 2.640625 x 1.984375 | 2.3671875 | 4 |

### Position of a level-0 image

```
xp = xx / div ; yp = yy / div ; cp = yp * positions_x + xp
pos0_x = pos0[cp].x + image_w0 * (xx - xp * div)       // images of one photo abut at image_w0
pos0_y = pos0[cp].y + image_h0 * (yy - yp * div)
```

`image_w0/h0` are level 0's `DIGITIZER_WIDTH/HEIGHT`.

### Active positions

- Level 0: an image whose photo position is `(0, 0)` while `(xp, yp) != (0, 0)` is **dropped**
  (only photo `(0, 0)` may sit at pixel `(0, 0)`; unscanned positions are stored as `(0, 0)`).
  Every other level-0 image marks its `cp` active.
- Level `k > 0`: a piece whose top-left level-0 image is `(xx, yy)` is kept iff some position
  `(xpp, ypp)` with `xpp in [xp, xp + positions_per_tile)`, `ypp in [yp, yp + positions_per_tile)`
  is active. With geometry, `positions_per_tile = 1`: a piece is kept iff its own photo had a
  level-0 image. Images stored at higher levels for photos with no level-0 image are never drawn.

### Pieces (tiles) of each level

```
for k in 0..levels:
  for each record (image_index, offset, length, fileno), in page order:
    x = image_index % images_x ; y = image_index / images_x
    for yi in 0..tiles_per_image(k):
      yy = y + yi * div ; if yy >= images_y: break
      for xi in 0..tiles_per_image(k):
        xx = x + xi * div ; if xx >= images_x: break
        skip if xx / div >= positions_x or yy / div >= positions_y      // no whole photo there
        skip unless active (above); (pos0_x, pos0_y) = position of level-0 image (xx, yy)
        col = x / tile_count_divisor(k) + xi ; row = y / tile_count_divisor(k) + yi
        piece = { image, src = (tile_w * xi, tile_h * yi), size = (tile_w, tile_h),
                  dest = (pos0_x / image_concat(k), pos0_y / image_concat(k)) }   // f64
        grid[k][(col, row)] = piece          // a later piece at the same (col, row) replaces it
```

- From `image_concat >= div` on, a piece is one photo's part of a stored image and `(col, row)`
  are photo indices; below that, a piece is a whole stored image, and the images of one photo sit
  at integer multiples of `image_w0` (then divided by `image_concat`).
- Pieces overlap (positions are measured, not a lattice) and may leave gaps. Positions at `k > 0`
  are generally fractional.
- In an overlap the visible piece is the one with the larger `row`, then the larger `col`
  (bottom/right on top).

### Level size

Nominal, independent of the positions:

```
base_w: i64 = 0
for i in 0..images_x:
    if i % div != div - 1 || i == images_x - 1:  base_w += image_w0
    else:                                       base_w = (i64)((f64)base_w + (image_w0 - OVERLAP_X(0)))
(base_h likewise with images_y, image_h0, OVERLAP_Y(0))
level_w(k) = base_w / image_concat(k)        // integer division
level_h(k) = base_h / image_concat(k)
```

- For positive sums the truncation equals subtracting `ceil(OVERLAP)` at each photo boundary.
- Level 0 of a "Saved 1:N" slide is `base / image_concat(0)` (`CMU-1-Saved-1_16`: level 0
  7436 x 15494).
- Pieces can extend beyond these sizes or not reach them.
- `Mirax2.2-4-BMP`: `base = 332 * 338 - 82 * 140 = 100736`, `996 * 254 - 248 * 140 = 218264`;
  levels 100736 x 218264, 50368 x 109132, 25184 x 54566, 12592 x 27283, 6296 x 13641,
  3148 x 6820, 1574 x 3410, 787 x 1705, 393 x 852, 196 x 426.
- Downsamples are exact: 1, 2, 4, ...

### Non-empty bounds

Over level 0's pieces: `left = min(dest_x)`, `top = min(dest_y)`,
`right = max(dest_x + tile_w)`, `bottom = max(dest_y + tile_h)`. Then
`w = min(right - left, level_w - left)`, `h = min(bottom - top, level_h - top)`. If
`left == 0 && top == 0 && w == level_w && h == level_h` there is nothing to report; otherwise
`bounds-x = floor(left)`, `bounds-y = floor(top)`, `bounds-width = ceil(left + w) - floor(left)`,
`bounds-height = ceil(top + h) - floor(top)`. `Mirax2.2-4-BMP`: `30673, 122678, 29438 x 17776`.

## Pixel data

Each stored image must decode to exactly `image_w x image_h` of its level.

- **JPEG**: a complete JPEG stream starting at `offset`.
- **PNG**: 16-bit samples reduced to 8, palette and greyscale expanded to RGB; RGB expected.
- **BMP24**: `BITMAPFILEHEADER` (14 bytes) + `BITMAPINFOHEADER` (40 bytes):

  ```
  0   2  "BM"
  2   4  file_size        >= 54 + row_bytes * h
  10  4  pixel_off        >= 54, pixel_off + row_bytes * h <= file_size
  14  4  header size      40
  18  4  width            = image_w
  22  4  height           = image_h (positive: bottom-up rows)
  26  2  planes           1
  28  2  bit count        24
  30  4  compression      0 (BI_RGB)
  34  4  data_size        0 or row_bytes * h
  46  4  palette colours  0
  ```

  `row_bytes = ceil4(w * 3)`; rows bottom-up from `pixel_off`, bytes B, G, R.
  `Mirax2.2-4-BMP`: record length 258118 = 54 + 1016 * 254 (338 * 3 = 1014 padded to 1016).

## Missing data and background

- Gaps between photos, unscanned positions and everything outside the pieces are background.
- Background colour: level 0's `IMAGE_FILL_COLOR_BGR`, converted to RGB (`16777215` = white).
  lamelle fills unpainted pixels with it (RGB output) or transparent (RGBA output).

## Associated images

| Name | Source | Notes |
|---|---|---|
| `macro` | `Scan data layer` / `ScanDataLayer_SlideThumbnail` | JPEG; `Mirax2.2-4-BMP`: 517 wide |
| `label` | `Scan data layer` / `ScanDataLayer_SlideBarcode` | JPEG; 585 wide |
| `thumbnail` | `Scan data layer` / `ScanDataLayer_SlidePreview` | JPEG; 786 wide |

Each is an image at the item's `offset` in its data file, of the format its section's
`*_IMAGE_TYPE` names, with the values of `IMAGE_FORMAT`: `JPEG`, `PNG` or `BMP24`, decoded by the
levels' codecs. Without a section or a type it is a JPEG (the only type seen). Another type is
listed and fails each of its reads with `Error::Unsupported`, the slide and the other images
unaffected. The size comes from the image's header (JPEG frame, PNG IHDR, BMP info header).

## Properties

| Property | Source |
|---|---|
| `openslide.vendor` | `mirax` |
| `mirax.<GROUP>.<KEY>` | every INI entry, raw string |
| `openslide.mpp-x`, `openslide.mpp-y` | level 0 `MICROMETER_PER_PIXEL_X/_Y` |
| `openslide.objective-power` | `OBJECTIVE_MAGNIFICATION` (trailing `x` stripped, integer > 0) |
| `openslide.background-color` | level 0 `IMAGE_FILL_COLOR_BGR` as RGB, `RRGGBB` upper-case hex |

Vendor prefix: `mirax.`, with the INI group and key.

## ICC profile

None.

## Quirks

- `IMAGE_FILL_COLOR_BGR` is BGR: reading it as RGB swaps red and blue for non-grey fills.
- Unscanned positions are stored as `(0, 0)` with flag 0: the level-0 `(0, 0)` drop is what
  removes them (20357 of 20667 on `Mirax2.2-4-BMP`).
- Per-level `OVERLAP_X/Y` halve per level and become fractional; OpenSlide uses each level's
  own value for the advance, level 0's for positions and sizes (lamelle only uses level 0's).
- `CameraImageDivisionsPerSide = 4` with odd image sizes (`338 x 254`): from level 3 on,
  `tiles_per_image >= 2` and piece sizes, source offsets and positions are fractional
  (84.5 x 63.5 at level 4, 2.640625 x 1.984375 at level 9).
- `Mirax2.2-4-PNG` has the same geometry as the BMP one, with PNG images.
- Layer pages' `next_page_ptr` is sometimes non-zero although only one page is meaningful.

## How lamelle reads it

- `crates/lamelle-core/src/formats/mrxs/ini.rs`: INI parser (BOM stripped, lines trimmed, `#` and `;` comments,
  empty keys ignored, last duplicate wins, a key left out when its name and its section's are over
  1024 bytes). `crates/lamelle-core/src/formats/mrxs/open.rs`: parameters, positions,
  pieces of every level, properties. `crates/lamelle-core/src/formats/mrxs/reader.rs`: the index of the
  stored images, paint order, data regions.
  `crates/lamelle-core/src/codecs/png.rs`, `bmp.rs`: PNG and BMP.
- Pieces are computed at open (charged against `Limits::tile_table_bytes`, as are the records of
  `Index.dat` before they are read), deduplicated by
  `(col, row)` (last wins), sorted by `(row, col)` and held as placed items in the core's
  spatial index (512 px buckets). A read paints the pieces meeting the region in that order;
  later pieces are on top, so bottom/right wins. Each level reports the groups of touching
  pieces as its data regions.
- Whole-pixel placement: `dest = round(pos0 / image_concat)`; the source rectangle is an
  integer partition of the stored image (`sx = round(tile_w * xi)`, width
  `round(tile_w * (xi + 1)) - sx`). Copied, never resampled
  ([ARCHITECTURE, Bands and the canvas](../ARCHITECTURE.md#bands-and-the-canvas)).
- The cache key is the stored image: all its pieces cost one decode
  ([ARCHITECTURE, Formats are data](../ARCHITECTURE.md#formats-are-data)). JPEG images of 256K pixels or
  more are "heavy" (handed to the decode pool); BMP and PNG never are. A JPEG must decode to
  exactly the level's image size.
- Only the data files that some kept piece or associated image names are opened, plus the one
  holding the position buffer, which is read at open (its failure fails the open). On object
  stores a data file is opened on its first read; local files are opened at open. A data file
  that is missing or does not open makes the reads of its images fail, not the open. Stored
  items over `Limits::tile_bytes` (256 MiB by default) are refused.
- Sanity bounds at open (`Error::Corrupt` past them): `Slidedat.ini` at most 1 MiB and
  `Index.dat` at most 256 MiB (read whole); `IMAGENUMBER_X/Y` up to 2^20, divisions up to 256,
  up to 32 pyramid levels, `DIGITIZER_WIDTH/HEIGHT` up to 65536, `|OVERLAP_X/Y|` at most the
  image size, at most 2^24 camera positions, no more non-hierarchical values than
  `Slidedat.ini` has bytes, no more pyramid records than `Index.dat` can hold.
- Lenient where it costs nothing: top-down BMPs (negative height) accepted, BMP header size,
  planes, palette count, `file_size` and `data_size` not checked, nor `pixel_off >= 54`; PNG
  with alpha or grey + alpha accepted (alpha dropped); a missing `*_IMAGE_TYPE` read as `JPEG`;
  the item's two leading zero fields not checked; an associated
  image whose record is unreadable is left out instead of failing the open; associated images
  are sized on their first read.
- `Level::tile_width/height`: `round(tile_w)`, `round(tile_h)`.

## Compatibility

Target: OpenSlide 4.0.1 behaviour.

- **Same**: level sizes and downsamples (`Mirax2.2-4-BMP` matches on all levels), which pieces
  exist, their positions, and which one is visible in an overlap; `openslide.background-color`,
  `openslide.objective-power`, `mirax.*`.
- **Pixels**: level 0 of slides with integer positions is byte-identical (both copy, bottom/right
  wins). Where positions or piece sizes are fractional (reduced levels), OpenSlide resamples
  bilinearly and lamelle copies at the rounded position: a sub-pixel shift of the same data.
- **Background**: OpenSlide leaves unpainted pixels transparent and only reports the fill colour;
  lamelle paints it in RGB output.
- **Properties**: `openslide.mpp-*` is the shortest round-trip decimal (`0.23387573964497`, as in
  the INI); OpenSlide prints 17 significant digits (`0.23387573964496999`).
  `openslide.bounds-*` is set from the box around level 0's pieces at their rounded places,
  clipped to the level, and left out when it is the whole level (the same rectangle as above on
  integer positions). Not set by lamelle: `openslide.level[k].tile-width/-height`
  (OpenSlide sets them only if every level has integer advances equal to its piece size, i.e. no
  overlap; never on normal scans), `openslide.quickhash-1` (OpenSlide: SHA-256 of the whole
  `Slidedat.ini`, then of `[offset, offset + length)` of every record of the last level in index
  order).
- **PNG 16-bit**: lamelle keeps the high byte; OpenSlide scales to 8 bits (rounding). No 16-bit
  MIRAX PNG is known.
- **Refused by OpenSlide, accepted by lamelle**: the lenient cases listed above, PNG with alpha,
  top-down BMP, an associated image whose `*_IMAGE_TYPE` is missing, `PNG` or `BMP24`
  (another type fails only that image's reads; OpenSlide fails the open).

### Reference compositing (OpenSlide output)

OpenSlide's `read_region` output is premultiplied ARGB, 0 where nothing is painted:

```
dest = 0
for each 4096 x 4096 chunk: sx = x0 + chunk_x * ds (exact for power-of-two ds)
    if sx < 0: tx = (i64)(-sx / ds) ; sx = 0 ; chunk_w -= tx          (same for y)
    xl = sx / ds ; yl = sy / ds                                         // level coordinates, f64
    cols: (i64)(xl / tile_advance_x) - margin .. ceil((xl + w) / tile_advance_x) + margin
    rows: likewise                                // margin covers pieces overhanging their cell
    for row descending, for col descending:       // grid indices, not positions
        piece = grid[(col, row)] or continue
        skip unless [dest, dest + size) meets [xl, xl + w) x [yl, yl + h) (strict tests)
        T = dest - xl (accumulated as -margin*adv + ((col - start)*adv - (xl - start*adv)) + offset)
        img = decoded stored image, opaque inside, transparent outside
        if piece is a sub-rectangle: src = ceil(tile_w) x ceil(tile_h) surface, cleared,
             img painted OVER at (-src_x, -src_y)      // includes the neighbour piece's pixels
        else: src = img                                //   in the extra ceil column/row
        paint src with operator SATURATE at T
```

- The translation is quantized to 16.16 fixed point; if it is an integer in 24.8 fixed point
  (within ~1/512 px), the paint is an exact copy (nearest), else bilinear.
- SATURATE, per destination pixel in `[floor(T), ceil(T + size))`: sample at
  `u = (i + 0.5 - T) - 0.5`, `x1 = floor(u)`, weight = 16-bit fraction as float; source outside
  = (0, 0, 0, 0), inside opaque (`a = 1`); `fa = (sa ~ 0) ? 1 : clamp((1 - da) / sa)`,
  `out = min(1, s * fa + d)` per channel, stored as `u = (u32)(clamp(out) * 256); u -= u >> 8`.
  Opaque destination pixels never change: **the first painted piece wins**.
- The sub-rectangle copy (OVER) is 8-bit bilinear with 7-bit weights (`(fixed >> 9) & 0x7F`) when
  `src_x/src_y` are fractional: two resamples at fractional levels.
  Vectorized variants of that path are assumed bit-exact with the scalar one (not verified);
  validate against dumps of real reads.
- Seam pixels next to a gap can have `0 < alpha < 255`.

## Open items

- Per-position gain arrays (second item of the position record): format unverified, ignored.
- JPEG-image slides with `CameraImageDivisionsPerSide = 1` and "Saved 1:N" exports: geometry
  follows the rules above; `CMU-1-Saved-1_16` level 0 size is the only checked number.
- Pixel parity at fractional positions is not a goal (whole-pixel placement).

## References

- OpenSlide format notes: <https://openslide.org/formats/mirax/>
- OpenSlide test data (`Mirax2.2-4-BMP`, `Mirax2.2-4-PNG`, `CMU-1-Saved-1_16`):
  <https://openslide.cs.cmu.edu/download/openslide-testdata/Mirax/>
- zlib (RFC 1950), BMP (`BITMAPINFOHEADER`, Microsoft documentation), PNG (ISO/IEC 15948).
