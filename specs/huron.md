# Huron TissueScope TIFF

| | |
|---|---|
| Format | BigTIFF (or TIFF) laid out like an Aperio SVS: tiled pyramid levels, a stripped thumbnail as the second directory, stripped label and macro images |
| File extensions | `.tif` |
| Vendor / scanners | Huron Digital Pathology TissueScope (LE120, LE176...), software MACROscan |
| lamelle | `Container::Tiff`, `Vendor::Huron`, flavor `huron`; reader in [`crates/lamelle-core/src/formats/huron/`](../crates/lamelle-core/src/formats/huron/); container in [tiff.md](tiff.md) |
| Support | all tiled levels; thumbnail, label, macro; JPEG (7), uncompressed and the other codecs of [tiff.md](tiff.md); `huron.*` properties, MPP. Refused (`Error::Unsupported`): `ImageDepth` other than 1 in any directory, and what the TIFF layer refuses in a level |

## Overview

OpenSlide 4.0.1 added a Huron reader, a copy of its Aperio reader with another detection rule and
another description syntax. The samples are OpenSlide's test data (`Huron-1*.tif`, H&E,
brightfield, scanned on a TissueScope LE176).

## Detection

1. The file is a TIFF ([tiff.md](tiff.md#detection)), not the NDPI dialect, and no earlier TIFF
   format (NDPI, Trestle, Leica SCN, Aperio) claimed it.
2. Directory 0 is tiled and its `Make` (271) starts with `Huron` (`Huron Digital Pathology` in
   the samples).

## File structure

Huron-1.tif (BigTIFF, little-endian):

| Directory | NewSubfileType | Size | Tiles / strips | Role |
|---|---|---|---|---|
| 0 | 2 | 6022 x 10503 | 256 x 256, JPEG YCbCr with `JPEGTables` | level 0 |
| 1 | 0 | 377 x 657 | 1-row strips, uncompressed RGB | thumbnail |
| 2 | 0 | 1506 x 2626 | 256 x 256 | level 1 |
| 3 | 0 | 377 x 657 | 256 x 256 | level 2 |
| 4 | 1 | 250 x 230 | 1-row strips, uncompressed, `ImageDepth` 1 | label |
| 5 | 9 | 273 x 530 | 1-row strips, uncompressed, `ImageDepth` 1 | macro |

`Huron-1-Uncompressed.tif` has the same layout with uncompressed RGB tiles; `Huron-1-40x.tif`
has twice the sizes (12040 x 21006, 0.2 µm).

## Levels and geometry

Every tiled directory, in file order. Downsamples are the mean of the width and height ratios to
level 0, as OpenSlide's: 1, 3.99915, 15.97989 on Huron-1 (not integers: the levels are rounded
quarter sizes). Partial edge tiles are clipped to the level size.

## Pixel data

Ordinary TIFF tiles ([tiff.md](tiff.md#pixel-data)): abbreviated JPEG streams joined to the
directory's `JPEGTables`, photometric 6 (YCbCr); or raw RGB.

## Missing data

None in the samples. OpenSlide's Huron reader does not rebuild missing tiles (its Aperio reader
does); lamelle reads a missing tile as background and reports the tiles present as data regions,
as for generic TIFF.

## Associated images

As Aperio: directory 1, when not tiled, is the `thumbnail`; a stripped directory with
`NewSubfileType` 1 is the `label`, 9 the `macro`. Decoded whole.

## Properties

| Property | From |
|---|---|
| `openslide.vendor` | `huron` |
| `huron.<key>` | each `key = value` line of the directory 0 description, both sides trimmed (`huron.Resolution` = `0.40 um`, `huron.Scan Size`, `huron.DeviceID`...) |
| `openslide.mpp-x`, `openslide.mpp-y` | `XResolution` / `YResolution` of directory 0 with `ResolutionUnit` (centimetre: 25000 → 0.4 µm) |
| `tiff.Make`, `tiff.Model`, `tiff.Software`, `tiff.DateTime` | directory 0 |

The description is kept out of `openslide.comment` and `tiff.ImageDescription`, as OpenSlide
does. No `openslide.objective-power`: the files state no magnification (OpenSlide sets none).

## ICC profile

Tag 34675 of the level-0 directory (absent in the samples).

## Quirks

- Level 0 has `NewSubfileType` 2 (page of a multi-page image), the other levels 0: the subfile
  type does not tell levels apart, tiling does.
- The second directory, the thumbnail, sits between levels 0 and 1.

## How lamelle reads it

As generic TIFF levels (`TiffImage`): missing tiles read as background, and each level reports
the groups of tiles present as its data regions. The associated images are chosen as Aperio's;
one whose directory does not parse is left out. Fetches use the generic TIFF profile on object
stores.

## Compatibility

Against OpenSlide 4.0.1 on the three samples: levels, downsamples, MPP, `huron.*` and `tiff.*`
properties and associated image sizes equal; pixels identical on level 0 (corners, edges, centre,
odd windows), on levels 1 and 2 read whole from (0, 0), and on the thumbnail, label and macro.
Windows of levels 1 and 2 at other origins differ by sub-pixel shifts: OpenSlide maps the
level-0 origin back through the non-integer downsample and resamples (`bench/tests/parity.rs`).

OpenSlide fails to open a Huron file without a description; lamelle opens it without `huron.*`
properties.

| Sample | Levels | MPP |
|---|---|---|
| `Huron-1.tif` (36 MB, JPEG) | 6022x10503, 1506x2626, 377x657; thumbnail, label, macro | 0.4 |
| `Huron-1-40x.tif` (116 MB, JPEG) | 12040x21006, 3010x5252, 753x1313; thumbnail, label, macro | 0.2 |
| `Huron-1-Uncompressed.tif` (214 MB) | 6022x10503, 1506x2626, 377x657; thumbnail, label, macro | 0.4 |

## Open items

- No sample with missing tiles, an ICC profile or another scanner model.

## References

- OpenSlide 4.0.1 `src/openslide-vendor-huron.c` (detection, levels, associated images,
  properties) and `src/openslide-decode-tifflike.c` (MPP, `tiff.*` properties).
- Samples: OpenSlide test data, `Huron/` (`Huron-1.tif`, `Huron-1-40x.tif`,
  `Huron-1-Uncompressed.tif`).
