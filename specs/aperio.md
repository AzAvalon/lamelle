# Aperio SVS

| | |
|---|---|
| Format | TIFF or BigTIFF; tiled pyramid levels (JPEG or JPEG 2000), stripped thumbnail, label and macro |
| File extensions | `.svs`, also `.tif` |
| Vendor / scanners | Aperio / Leica Biosystems: ScanScope (CS, AT, AT2, XT), GT450, and software writing the same layout |
| lamelle | `Container::Tiff`, `Vendor::Aperio`, flavor `aperio`; reader in [`crates/lamelle-core/src/formats/aperio/`](../crates/lamelle-core/src/formats/aperio/); container in [tiff.md](tiff.md) |
| Support | all tiled levels; thumbnail, label, macro; JPEG (7), JPEG 2000 (33003, 33005) and the sample codecs of [tiff.md](tiff.md); missing and corrupt tiles rebuilt from the finer level. Refused (`Error::Unsupported`): compressions and sample layouts the TIFF layer refuses, in any level |

## Overview

An SVS file is a TIFF whose first `ImageDescription` starts with `Aperio`. The layout (as
documented by Aperio):

1. Directory 0: the full-resolution image, always tiled (usually 240x240 or 256x256 tiles).
2. Directory 1: a stripped thumbnail, about 1024x768.
3. Zero or more tiled reduced-resolution levels, with the same compression and tile size as
   directory 0.
4. Optionally, at the end, a stripped label image and/or a stripped macro image.

Metadata is a `|`-separated list of `key = value` pairs in the `ImageDescription` of directory 0.
JPEG levels are usually Photometric RGB with untransformed RGB components; JPEG 2000 levels use
the Aperio-specific compression codes 33003 (YCbCr) and 33005 (RGB).

## Detection

All must hold:

1. The file is a TIFF ([tiff.md](tiff.md#detection)), not the NDPI dialect, and not Leica SCN.
2. `ImageDescription` of directory 0 exists and starts with the exact, case-sensitive bytes
   `Aperio`.
3. (OpenSlide) directory 0 is tiled. lamelle does not check it at detection, but fails the open
   when no directory is tiled.

There is no extension check: an Aperio `.tif` is Aperio. A description that cannot be read (for
example a value offset past the end of the file) means the file is not Aperio; OpenSlide then
tries the next formats and ends with generic TIFF. In lamelle the read error fails the open
(`Error::Corrupt`).

## File structure

### ImageDescription (directory 0)

Shape (abbreviated; the header and the first pair are usually separated by CR LF, sometimes by
`|`):

```
Aperio Image Library v10.0.51\r\n
46920x33014 [0,100 46000x32914] (256x256) JPEG/RGB Q=30|AppMag = 20|StripeWidth = 2040|
ScanScope ID = CPAPERIOCS|MPP = 0.4990|Left = 25.681381|Top = 23.449873|
LineCameraSkew = -0.000424|LineAreaXOffset = 0.019265|LineAreaYOffset = -0.000313|
Focus Offset = 0.000000|DSR ID = AP_26_500
```

(one line in the file; wrapped here). The first element (before the first `|`) is a header: the
writer and version, then the scan size, the stored region within it in brackets, the tile size
in parentheses, compression/colour and quality. The header is free text and is not a key/value
pair; readers do not need its fields.

Parsing:

1. Split the whole description on every `|`.
2. Discard element 0 (the header).
3. For each other element: split at the first `=` only (values may contain `=`). An element
   without `=` (including empty elements from `||`) is dropped.
4. Trim leading and trailing whitespace (space, tab, CR, LF, VT, FF) from key and value. Keys may
   contain spaces (`ScanScope ID`, `Focus Offset`, `ICC Profile`). A value may be empty.
5. Duplicate keys: the later value wins.
6. Each pair becomes property `aperio.<key>` = `<value>`. The names and values, and 64 bytes a
   property, take at most `Limits::tag_bytes` in all; a name over 1024 bytes is left out. The same
   holds for the descriptions of Huron and Trestle and the property map of NDPI.

Keys seen include `AppMag`, `MPP`, `StripeWidth`, `ScanScope ID`, `Filename`, `Date`, `Time`,
`Time Zone`, `Left`, `Top`, `LineCameraSkew`, `LineAreaXOffset`, `LineAreaYOffset`,
`Focus Offset`, `DSR ID`, `ImageID`, `ICC Profile`.
Decimal values may use a comma (locale leak: `MPP = 0,4990`).

Other directories' descriptions: the thumbnail's has the same form (header then pairs, including
`ICC Profile`); a label's looks like `Aperio Image Library v10.0.50\r\nlabel 415x422`, a macro's
`...\r\nmacro 1280x431`.

### Directories

For each directory of the main chain, in file order:

| Condition | Role |
|---|---|
| `ImageDepth` (32997) present and not 1 | invalid file (OpenSlide refuses it) |
| tiled | pyramid level, appended in file order |
| not tiled, directory index 1 | `thumbnail` |
| not tiled, `NewSubfileType` = 1 | `label` |
| not tiled, `NewSubfileType` = 9 | `macro` |
| not tiled, other or absent `NewSubfileType` | ignored |

A tiled directory 1 is a level, not a thumbnail. The words `label`/`macro` in a directory's
description are not used to name it (they agree with `NewSubfileType` in normal files and could
serve as a fallback when it is wrong).

Compression must be one the reader decodes, in every directory including associated ones;
OpenSlide refuses the slide otherwise (a stripped JPEG 2000 associated image would fail there,
since its associated-image path has no JPEG 2000 codec; no such file is known).

## Levels and geometry

- Levels are the tiled directories in file order. Level 0 is directory 0.
- Downsample of level `i`: `((w0 / wi) + (h0 / hi)) / 2`.
- Downsamples must not decrease; OpenSlide refuses a file where they do. lamelle keeps file order
  and does not check.
- Tile grid: `ceil(w / tw) x ceil(h / th)` per level; edge tiles padded (see
  [tiff.md](tiff.md#edge-tiles)).

## Pixel data

- JPEG (7), Photometric 2 (RGB): the components are R, G, B; do not apply YCbCr -> RGB whatever
  the stream markers say. Photometric 6: YCbCr. Abbreviated tiles with `JPEGTables`. See
  [tiff.md](tiff.md#jpeg-7).
- JPEG 2000: 33003 = YCbCr components (usually 4:2:2), converted with the integer formula of
  [tiff.md](tiff.md#jpeg-2000-33003-33005-34712); 33005 = RGB or codestream MCT. Raw J2K
  codestreams (SOC `FF 4F`). OpenSlide checks: decoded size equal to the tile size and exactly
  3 components of 8-bit unsigned samples. lamelle refuses a codestream that declares more than
  the tile or decodes to less, and accepts 1 to 4 components.
- Other compressions through the TIFF sample codecs.

## Missing data and background

### Missing tiles

A tile whose `TileByteCounts` entry is 0 is missing (an encoder bug; `TileOffsets` is not
consulted). Tiles of smaller levels computed from a missing tile are often corrupt, so the
missing set is propagated to every smaller level. For level `i` with a missing tile at
`(col, row)`, the covering tile of level `i + 1` is missing too:

```
concat_x = round(tiles_across[i] / tiles_across[i+1])
concat_y = round(tiles_down[i]   / tiles_down[i+1])
parent   = (row / concat_y) * tiles_across[i+1] + (col / concat_x)     (integer division)
```

Levels are processed from the largest down, so the marking cascades to all smaller levels.
Concat factors other than 2 occur.

### Corrupt tiles

In large SVS files a tile (typically 0,0) in one or more levels is partly overwritten, including
its JPEG SOI marker. Rule: for JPEG levels only, a tile of at least 2 bytes whose data starts
with `11` or with `FF 11` is corrupt and is treated as missing. (OpenSlide applies the test to
every non-JPEG-2000 compression and without a length check; for uncompressed or LZW levels a
legitimate first byte `0x11` would then be misdetected.) A stricter alternative is "first two
bytes are not `FF D8`".

A tile whose data cannot be read (offset past the end of the file) is an error, not a missing
tile.

### Rendering a missing tile

- Level 0: nothing is painted (transparent in OpenSlide; background in lamelle).
- Other levels: the tile is rebuilt by downscaling the area it covers in the next larger level
  (`i - 1`), whose tiles may themselves be missing and rebuilt in turn (recursion ends at level 0).
  - OpenSlide: relative downsample `r = ds[i-1] / ds[i]` (< 1); paint the larger level translated
    by (-1, -1) then scaled by `r`, from `((col * tw - 1) / r, (row * th - 1) / r)` in larger-level
    pixels, size `ceil((tw + 2) / r) x ceil((th + 2) / r)`, with a saturating operator and the
    graphics library's default filter. The one-pixel border avoids seams at non-integer
    downsamples. Exact pixel parity is not achievable without the same rasteriser.
  - lamelle: per axis `rx = w[i-1] / w[i]`, `ry = h[i-1] / h[i]`. Read the larger level into an RGBA
    window starting at `(floor(tx * rx), floor(ty * ry))` with size
    `(ceil(tw * rx) + 2) x (ceil(th * ry) + 2)`, `tx = col * tw`, `ty = row * th`. Output pixel
    `(x, y)` is the rounded mean of the opaque source pixels in
    `[floor((tx + x) * rx), floor((tx + x + 1) * rx))` x `[floor((ty + y) * ry), floor((ty + y + 1) * ry))`
    (at least one pixel wide); white when none is opaque.
- The rebuilt tile is cached and clipped like a decoded tile.

### Background

Aperio defines no background colour. Areas without data are white in RGB reads and transparent
in RGBA reads.

## Associated images

| Name | Source | Notes |
|---|---|---|
| `thumbnail` | directory 1 when not tiled | stripped; about 1024x768 |
| `label` | non-tiled directory with `NewSubfileType` 1 | stripped |
| `macro` | non-tiled directory with `NewSubfileType` 9 | stripped |

Any TIFF compression and photometric may occur; the whole image is decoded. lamelle skips an
associated directory it cannot read (it is then not listed) instead of failing the open.

## Properties

| Property | Source |
|---|---|
| `openslide.vendor` | `aperio` |
| `aperio.<key>` | every pair of the directory-0 description |
| `openslide.mpp-x`, `openslide.mpp-y` | `aperio.MPP` (both) |
| `openslide.objective-power` | `aperio.AppMag` |
| `openslide.comment`, `tiff.ImageDescription` | full directory-0 description |

The header (element 0) is not a property; it is visible only in the full description. No mpp
from TIFF resolution tags, no bounds, no background colour. Keys such as `Date`, `Time`,
`Time Zone`, `ScanScope ID`, `Filename`, `ImageID`, `Left`, `Top`, `ICC Profile` are only
`aperio.*`.

OpenSlide converts `MPP` and `AppMag` as numbers: every `,` replaced by `.`, then the whole string
parsed as a C-locale double (trailing garbage, overflow or underflow: no property), output with
`%.17g` (`0.499` -> `0.499`, `0.2527` -> `0.25269999999999998`, `20.0` -> `20`). lamelle copies the
trimmed strings unchanged (see Compatibility). `Metadata::mpp`, a number, reads the property with a
point or a comma as its decimal separator.

## ICC profile

- Slide profile: tag 34675 of directory 0 (the level-0 directory).
- Thumbnail: OpenSlide reports the directory-0 profile for the thumbnail only when the thumbnail
  description parses like the main one and its `ICC Profile` value equals the main
  `aperio.ICC Profile`; otherwise (mismatch, empty or missing description) the thumbnail has no
  profile. Label and macro never have one.
- GT450 scans store a profile of about 13 MB in each of their (typically 7) directories: read
  only the directory-0 profile, and only when asked.

## Quirks

- Corrupt tile starting with `11` / `FF 11` (above).
- Zero-length tiles in some levels, with corrupt tiles in the levels derived from them.
- Decimal comma in `MPP`, `AppMag` and other numeric values.
- Header separated from the pairs by CR LF or by `|`.
- An `ImageDescription` without NUL terminator.
- `Aperio` files named `.tif`.

## How lamelle reads it

- `crates/lamelle-core/src/formats/aperio/open.rs`: levels = tiled directories in file order (a level the TIFF layer
  refuses fails the open); associated images by the rules above; description parsed into
  `aperio.*` (Rust `trim`, later duplicates win).
- `crates/lamelle-core/src/formats/aperio/reader.rs`: the missing-tile set of a level (zero byte
  counts plus the propagation from the next finer level) is built on first use and kept in the
  slide's metadata cache with the tile tables (`Chain::missing`). The level's index
  (`AperioIndex`) reports those tiles as not stored. The propagation maps by pixels, not by
  the concat factors above: with `r` the rounded side ratio of the two levels, a finer tile
  covers the coarser pixels `[col * tw / r, ceil(min((col + 1) * tw, w) / r))` (and the same
  down), and the coarser tiles holding them are marked; a finer tile that would mark more than
  two coarser tiles a side marks none. A tile with offset 0 but a non-zero byte
  count, and a JPEG tile whose marker the scanner overwrote (it decodes as absent), are rebuilt
  too, without propagation.
- Missing tiles are drawn from the next finer level (`Rebuild`, the level's `Missing::Derive`):
  each pixel is the mean of the finer pixels it covers that hold data, white where none does.
  A level more than 64 times smaller than the finer one, or a tile or window past
  `Limits::decode_pixels`, is not rebuilt. Missing tiles of level 0 are background, and a
  read over one does not use reduced decoding.
- Rebuilt tiles go through the tile cache under the tile's own key.

## Compatibility

OpenSlide's `aperio` vendor is the reference. Levels are identical to OpenSlide 4.0.1. Pixels are
byte-identical at level 0, and at other levels for windows whose level-0 origin is a multiple
of an integer downsample. Otherwise OpenSlide maps the level-0 origin to a fractional position of
the level and resamples there, while lamelle truncates it to a whole level pixel: the windows are
a fraction of a pixel apart. On background the difference is under 0.1 per byte; on tissue it is
larger (means of 1 to 20 per byte, single bytes up to about 190, on CMU-1 levels 1 and 2). Rebuilt
missing tiles differ (different resampling filter).

| Topic | OpenSlide | lamelle |
|---|---|---|
| `openslide.mpp-*`, `openslide.objective-power` | parsed (comma -> dot) and reformatted `%.17g`; absent when not a number | raw trimmed string of `MPP` / `AppMag`; `Metadata::mpp` parsed (comma -> dot) |
| `ImageDepth` != 1 | open fails | not checked |
| Non-monotonic level downsamples | open fails | accepted, file order |
| Unreadable associated directory | open fails | skipped |
| Missing tile at level 0 | transparent | background |
| Missing tile at level > 0 | scaled paint of the larger level with a 1-px border | box mean of the opaque pixels of the larger level |
| Corrupt-tile test | any non-JPEG-2000 compression, no length check | JPEG only, length >= 2 |
| Thumbnail ICC profile | directory-0 profile when `ICC Profile` values match | not exposed |
| `tiff.*` | full set (see [tiff.md](tiff.md#compatibility)) | `tiff.ImageDescription` |
| `openslide.quickhash-1` | last tiled directory in file order plus directory-0 tags ([tiff.md](tiff.md#quickhash)) | not computed |

## Open items

- Thumbnail ICC profile not exposed.
- JPEG 2000 stripped associated images: real-world occurrence unknown.
- The `11` / `FF 11` corrupt-tile pattern is known only from that symptom; its exact cause and
  other variants are unknown.
- Level order is trusted; a file with non-monotonic levels opens with its levels in file order,
  their downsamples not increasing, instead of an error.

## References

- <https://openslide.org/formats/aperio/>
- Test data: <https://openslide.cs.cmu.edu/download/openslide-testdata/Aperio/> (`CMU-1.svs`,
  `CMU-1-Small-Region.svs`, `CMU-1-JP2K-33005.svs`, `JP2K-33003-1.svs`).
- [tiff.md](tiff.md) for the container, JPEG tables, JPEG 2000 and quickhash.
