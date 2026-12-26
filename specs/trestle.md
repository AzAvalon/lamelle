# Trestle TIFF

| | |
|---|---|
| Format | classic TIFF, one tiled JPEG (YCbCr) directory per level; tiles overlap their neighbours by per-level amounts given in the description; side files beside the `.tif` |
| File extensions | `.tif` (plus `.Full`, `.Safe`, `.ROI`, `.FocalPlane*`, `.tif-Nb`, ... beside it) |
| Vendor / scanners | Trestle Corporation MedScan (later Clarient), circa 2005-2010 |
| lamelle | `Container::Tiff`, `Vendor::Trestle`, flavor `trestle`; reader in [`crates/lamelle-core/src/formats/trestle/`](../crates/lamelle-core/src/formats/trestle/); container in [tiff.md](tiff.md) |
| Support | every level with its overlaps, placed as OpenSlide places them; the macro image (`.Full`); `trestle.*` and `tiff.*` properties. Not read, as in OpenSlide: the other side files |

Samples: OpenSlide test data `Trestle/CMU-1.zip` and `CMU-3.zip` (MedScan v3.4.2.1, 2010).

## Overview

A Trestle slide is a pyramid TIFF written by the MedScan software. Each directory is a level,
largest first. The scanner's camera fields overlap, and the file keeps them as they are: a tile
of the first levels shares `overlap` pixels with its right and bottom neighbours. Where the tiles
go and which one shows in an overlap is not in the TIFF but follows from the description and
from OpenSlide's paint order.

## Detection

As OpenSlide (checked right after NDPI, before the other TIFF formats):

1. `Software` (305) of directory 0 starts with `MedScan`;
2. directory 0 has an `ImageDescription`;
3. every directory is tiled.

A `MedScan` file failing 2 or 3 falls through to the other TIFF formats (generic TIFF).

## File structure

Directory 0 description (the whole metadata), `;`-separated `key=value` pairs, keys and values
trimmed of ASCII whitespace; an item without `=` is skipped, a later key replaces an earlier one:

```
Background Color=E6E6E6;White Balance=C0AAA1;Objective Power=10;JPEG Quality=75;OverlapsXY= 64 64 32 32 16 16
```

`OverlapsXY` is a space-separated list, an (x, y) pair per directory in order; directories past
the list have no overlap. A run of spaces or tabs separates one value (OpenSlide splits on each
single space, so two spaces in a row shift the later pairs there). CMU-1: 64 x 64 on level 0, 32 x 32 on level 1, 16 x 16 on level 2,
none below. Tiles are 448 x 352, 416 x 320, 400 x 304, then 256 x 256: the overlap is a seventh
of the tile width on level 0 and less below, the advance (`tile - overlap`) 384 x 288 on the three first levels.

Side files (`<name>` = the `.tif` path without its extension):

| File | Holds | Read |
|---|---|---|
| `<name>.Full` | JPEG, the whole glass slide (macro) | `macro` associated image |
| `<name>.Safe`, `.FocalPlane`, `.FocalPlane-N`, `.centerFocusObj`, `.centerScanObj` | JPEGs (scan area, focus maps) | no (OpenSlide neither) |
| `<name>.ROI` | PPM image | no |
| `<name>.hist` | XML histogram | no |
| `<name>.tif-Nb` (CMU-3) | 4 doubles per tile of level N (0, 1, -1, 0.97..: stitching scores, by the look) | no |
| `.sld`, `.slt`, `.slx` | session files; `.slx` says "This file is no longer being used!" | no |

## Levels and geometry

Level `i` is directory `i`. With `(ox, oy)` its overlaps, `tw x th` its tiles and `cols x rows`
its tile grid (from the TIFF size):

- tile `(c, r)` sits at `(c * (tw - ox), r * (th - oy))`;
- the level is `ImageWidth - (cols - 1) * ox` by `ImageLength - (rows - 1) * oy` (OpenSlide does
  not subtract when the image is narrower than a tile; then `cols - 1 = 0` anyway);
- downsamples are OpenSlide's mean of the two axis ratios. CMU-1: 40000 x 27712, then 2, 4 and
  8.0157, 16.031... (the levels without overlap are not exact halvings of those with).

**Which tile shows in an overlap.** OpenSlide paints a region's tiles from the bottom-right one
to the top-left one with the `SATURATE` operator, so a pixel painted first stays: the tile below
or to the right shows. Each tile shows its first `tw - ox` columns and `th - oy` rows, the last
column and row all of theirs. (Reading the grid code alone suggests the opposite; the operator
decides, and the samples confirm it: the other rule gives differences of up to 222 in the overlaps.)

OpenSlide reports no tile size for slides with overlaps; lamelle reports the advance, so reads
aligned on it decode each tile once.

## Pixel data

JPEG tiles with shared `JPEGTables`, YCbCr, through the shared TIFF decoder. Pixels past a
directory's `ImageWidth`/`ImageLength` in the last tiles are outside the level.

## Associated images

`macro`: `<name>.Full`, read through the slide's `Dir` (the same object store for remote slides).
Absent, or not starting with a JPEG SOI: no macro, the slide still opens (OpenSlide ignores a
`.Full` it cannot read too). One that is damaged or over `Limits::tile_bytes` is listed, and its reads
fail. A storage failure or an exceeded limit while looking for it fails the open.

## Properties

| Property | From |
|---|---|
| `trestle.<key>` | every description pair |
| `openslide.objective-power` | `trestle.Objective Power` when an integer; `Metadata::objective_power` only when it is positive |
| `openslide.background-color` | `trestle.Background Color`, hex, low 24 bits |
| `openslide.mpp-x`, `-y` | `tiff.XResolution`, `tiff.YResolution` as they are: MedScan stores micrometres per pixel there (CMU-1: 0.5747), not pixels per unit |
| `tiff.*` | `ImageDescription`, `Make`, `Model`, `Software`, `DateTime`, `Artist`, `HostComputer`, `Copyright`, `DocumentName`, `XResolution`, `YResolution`, `XPosition`, `YPosition`, `ResolutionUnit` of directory 0 |
| `openslide.comment` | the description |

Floats are written in their shortest exact form (`0.574691891670227`) where OpenSlide writes 17
digits (`0.57469189167022705`): the same double.

## Compatibility

Against OpenSlide 4.0.1 on CMU-1 and CMU-3 (every level, the corners and middle seams of each
level, the level corners, large regions): level sizes and downsamples equal; pixels identical on
the three overlapping levels and on every level read from the origin; elsewhere on the levels
with downsamples like 8.0157 OpenSlide resamples the tiles at sub-pixel offsets (differences of
1 to 6). Macro identical. Properties equal but for the float formatting above and the
`openslide.level[*]`, `openslide.associated.*` properties lamelle does not set for any format.

## Open items

- The `.tif-Nb` files: what the four values per tile are; OpenSlide ignores them.
- A slide with an `OverlapsXY` value that does not parse: OpenSlide leaves the overlap
  undefined; lamelle takes 0. An overlap as large as the tile is refused, as are levels whose downsamples
  decrease.

## References

- OpenSlide `src/openslide-vendor-trestle.c`, `src/openslide-grid.c` (tilemap grid, paint order),
  `src/openslide.c` (`CAIRO_OPERATOR_SATURATE`).
- OpenSlide test data: <https://openslide.cs.cmu.edu/download/openslide-testdata/Trestle/>.
