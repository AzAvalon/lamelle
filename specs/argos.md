# ARGOS AVS

| | |
|---|---|
| Format | BigTIFF whose first directory is tiled and holds the `Argos.Scan.Metadata` XML in tag 65000; one pyramid per Z plane, then the thumbnail and macro as stripped directories |
| File extensions | `.avs` |
| Writers | ARGOS scanners (Scanner 1, Olympus UPlanXApo 20x objective in the samples) |
| lamelle | `Container::Tiff`, `Vendor::Argos`, flavor `argos`; reader in [`crates/lamelle-core/src/formats/argos/`](../crates/lamelle-core/src/formats/argos/); container in [tiff.md](tiff.md) |
| Support | brightfield, JPEG tiles; the middle Z plane of a stack (the one OpenSlide shows); thumbnail and macro; `argos.*` properties. Refused: metadata without integer `MinZ` / `MaxZ`, `MaxZ` below `MinZ`, a middle plane the file does not hold |

## Overview

An ARGOS slide is an ordinary tiled BigTIFF pyramid (512x512 JPEG tiles, YCbCr) whose first
directory carries the scan metadata as XML in a private tag. A Z-stack scan stores one complete
pyramid per focal plane, one after another in the directory chain; the thumbnail and macro images
follow as stripped JPEG directories. Scans are sparse: tiles outside the scanned tissue are absent
(offset and byte count 0).

## Detection

1. The file is a TIFF ([tiff.md](tiff.md#detection)), not the NDPI dialect, and no earlier TIFF
   format (NDPI, Trestle, Leica SCN, Aperio, Huron, BIF, Philips TIFF) claimed it.
2. Directory 0 is tiled and has tag 65000.
3. The tag's text (up to its first NUL) contains `Argos.Scan.Metadata`, parses as XML, and its
   root element is `Argos.Scan.Metadata`.

Anything else falls through to OME-TIFF and generic TIFF.

## File structure

```
directories 0 .. 8n-1   n pyramids (Z planes MinZ..=MaxZ), each largest first: 130546x57440 ... 1019x448
directory  count - 2    thumbnail (stripped JPEG)
directory  count - 1    macro (stripped JPEG)

Argos.Scan.Metadata (tag 65000 of directory 0)
├── ObjectiveMagnification, ObjectiveName, Scanner, Barcode
├── AcquisitionDate, AcquisitionTime
├── ZRange, MinZ, MaxZ
├── ScanArea  X1 Y1 X2 Y2
├── FocusPoints / Position  X Y Z (attributes)
└── FocusMap / Position  X Y Z (attributes)
```

## Levels and geometry

- Tiled directories are walked in order; a directory no narrower than the one before starts the
  next plane. The slide's levels are the tiled directories of plane `(MaxZ - MinZ) / 2` (integer
  division, counted from 0): the middle plane when the file holds `MaxZ - MinZ + 1` planes
  (Argos-1-Stacked: MinZ -2, MaxZ 2, five planes, directories 16 to 23).
- Downsamples are the mean of the width and height ratios (4.0000306, 8.0000613, ... 128.1631).
- Level sizes are the directories' sizes; edge tiles are clipped.

## Pixel data

JPEG (compression 7, YCbCr, full JFIF streams), through the shared TIFF image code. Absent tiles
read as background; `data_regions` gives the groups of tiles present.

## Associated images

Stripped directories that are the second to last (`thumbnail`) or last (`macro`) of the file,
decoded whole. Other stripped directories are ignored.

## Properties

| Property | From |
|---|---|
| `openslide.vendor` | `argos` |
| `argos.<path>` | every XML element without attributes whose only child is text, keyed by its path below the root (`argos.ScanArea.X1`), as OpenSlide; focus points are left out |
| `openslide.objective-power` | `argos.ObjectiveMagnification`, when an integer |
| `openslide.barcode` | `argos.Barcode` |
| `openslide.comment` | `tiff.ImageDescription`, when present |
| `openslide.mpp-x`, `openslide.mpp-y` | X/YResolution of the plane's level 0 (centimetres in the samples: 0.383 µm) |
| `openslide.bounds-*` | the box of the level-0 tiles present (Argos-1: 25600, 5632, 98816 x 41472) |
| `tiff.ImageDescription`, `tiff.Make`, `tiff.Model`, `tiff.Software`, `tiff.DateTime` | the plane's level-0 directory, when present (none in the samples) |

## ICC profile

Tag 34675 of the level-0 directory (none in the samples).

## Quirks

- The thumbnail (3180x1399) is larger than the macro (1489x508).
- 94 % of the level-0 tiles of the samples are absent; every plane has the same tiles.

## How lamelle reads it

Detection reads tag 65000 only when directory 0 is tiled and has it. The XML is untrusted: it is
bounded by the TIFF tag limit (`Limits::tag_bytes`, 64 MiB by default), cut at its first NUL, checked for nesting (64 levels at
most, counted from the markup, quoted values, comments and CDATA skipped, as every reader's XML)
before roxmltree,
which parses recursively and overflows the stack on deep documents, and parsed with a node limit
of 2^20. A property whose name is over 1024 bytes is left out. Opening reads the level-0 tile table for the bounds. Fetches use the generic TIFF
profile.

## Compatibility

Compared with OpenSlide 4.0.1 on both samples: level count, sizes and downsamples equal; the same
plane (checked against a direct decode of each plane's directories); properties equal except
`tiff.XResolution`, `tiff.YResolution`, `tiff.ResolutionUnit` and `openslide.quickhash-1`, which
lamelle does not set. Pixels, 80 regions per slide (corners, edges, past the edges, centre,
random) and the parity test's 24: byte-identical on levels 0 and 1 and on both associated images.
Below level 1 the downsamples are not integers; OpenSlide maps level-0 coordinates back to the
level and resamples at up to 0.12 pixel off the grid (1 to 6 per byte, and up to 103 at tissue
edges for a region placed before the origin), while lamelle's regions are identical to the stored
tiles on all 160 regions.

| Sample | Levels | MPP |
|---|---|---|
| `Argos-1.avs` (89 MB, one plane) | 130546x57440 ... 1019x448 (8 levels); thumbnail 3180x1399, macro 1489x508 | 0.383, 20x |
| `Argos-1-Stacked.avs` (439 MB, 5 planes MinZ -2 to MaxZ 2) | the same, from the third plane | 0.383, 20x |

## Open items

- The other planes of a Z-stack are not exposed.
- Fluorescence scans: no sample.

## References

- OpenSlide 4.0.1, `src/openslide-vendor-argos.c`.
- Sample data (CC0): <https://openslide.cs.cmu.edu/download/openslide-testdata/Argos/>
