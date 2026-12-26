# OME-TIFF

| | |
|---|---|
| Format | TIFF or BigTIFF whose first `ImageDescription` is OME-XML; each image's reduced levels in the `SubIFDs` (330) of its full-resolution directory |
| File extensions | `.ome.tif`, `.ome.tiff`, `.ome.tf2`, `.ome.tf8`, `.ome.btf` |
| Writers | Bio-Formats (`bfconvert -pyramid-resolutions`), QuPath, tifffile, Glencoe `raw2ometiff`; open specification of the Open Microscopy Environment |
| lamelle | `Container::Tiff`, no vendor, flavor `ome-tiff`; reader in [`crates/lamelle-core/src/formats/ome_tiff/`](../crates/lamelle-core/src/formats/ome_tiff/); container in [tiff.md](tiff.md) |
| Support | single-file, one plane of 8-bit RGB (interleaved or separate planes); levels from SubIFDs; label, macro and thumbnail images; `ome.*` properties. Refused (`Error::Unsupported`): other pixel types, Z or T stacks, channels stored as separate grey planes (fluorescence), planes in other files, a slide directory with an `Orientation` other than 1 |

## Overview

OME-TIFF is the microscopy community's TIFF: the pixels are ordinary TIFF directories, and the
OME-XML in the first directory's description says which image, channel, Z and T each directory
holds. Since OME-TIFF 6 (Bio-Formats 6.0, 2019) a pyramid is written as one full-resolution
directory per plane, its reduced resolutions in its `SubIFDs`, largest first. Older or
non-pyramidal files have no SubIFDs and are read as one level.

A file can hold several images (Bio-Formats series): scanned areas, and for slides converted from
a vendor format the label and macro images, named `label`, `macro` (or `label image`,
`macro image`, as Bio-Formats names the series of SVS files).

## Detection

1. The file is a TIFF ([tiff.md](tiff.md#detection)) and no earlier TIFF format (NDPI dialect,
   Trestle, Leica SCN, Aperio, Huron, BIF, Philips TIFF, ARGOS) claimed it.
2. The `ImageDescription` of directory 0 contains `<OME`, parses as XML, and its root element is
   `OME` (any namespace; schema 2016-06 in every sample).

A description that mentions `<OME` but does not parse falls through to generic TIFF.

## File structure

```
OME UUID Creator
├── Instrument / Objective  ID  NominalMagnification
└── Image  ID Name
    ├── ObjectiveSettings  ID (an Objective)
    └── Pixels  Type SizeX SizeY SizeC SizeZ SizeT  PhysicalSizeX[Unit] PhysicalSizeY[Unit]
        ├── Channel  SamplesPerPixel (3: RGB in one plane; optional: the directory's tag 277)
        └── TiffData  IFD PlaneCount  [UUID FileName: the file holding the planes]
```

- `TiffData IFD` counts main directories (the next-pointer chain), not SubIFDs. An image without
  `TiffData` takes the directories following the previous image's planes.
- A `TiffData` whose `UUID` differs from the root `UUID` points into another file (multi-file
  OME-TIFF).
- `PhysicalSizeX/YUnit` default to µm; `m`, `cm`, `mm`, `µm` (U+00B5 or U+03BC), `um`, `nm`,
  `pm`, `Å` are converted, other units give no MPP.

## Levels and geometry

- The slide is the largest image (SizeX × SizeY, the first on ties) not named as an associated
  image whose first plane is one directory of 8-bit RGB in this file: `Type="uint8"`, `SizeZ` and
  `SizeT` 1, `SizeC` 3 with a 3-sample channel, and the directory has 3 samples per pixel and the
  XML's size.
- Level 0 is that directory; then its SubIFDs in the tag's order, each kept only when smaller than
  the previous level in both dimensions. A SubIFD the TIFF layer does not read is skipped; a
  level-0 directory it does not read fails the open. Downsamples are the mean of the width and
  height ratios (Leica-1: 1, 4, 16, 63.9989, 255.9956).
- A SubIFD with an `Orientation` other than 1 is left out: its pixels are turned or mirrored
  against the full resolution.
- Levels may be tiled or stripped (Bio-Formats writes the small levels as one-row strips).

## Pixel data

Every TIFF compression the TIFF layer reads. RGB may be interleaved (planar configuration 1,
JPEG YCbCr or RGB) or in separate planes (planar configuration 2, written by Bio-Formats 6 for
the Leica samples): a tile is then three grey tiles at index `i`, `i + n` and `i + 2n` of the
tile table (`n` tiles per plane), decoded apart and interleaved. A tile is read as one plan with
three ranges.

## Associated images

Images named `label`, `macro`, `thumbnail` (case-insensitive, an ` image` suffix dropped;
`overview` is the macro), when they are 8-bit RGB as above: their full-resolution directory,
decoded whole. The first image of each name wins. An image whose directory has an `Orientation`
other than 1 is left out: its pixels would show turned or mirrored.

## Properties

| Property | From |
|---|---|
| `openslide.vendor` | `ome-tiff` |
| `openslide.comment` | the OME-XML |
| `openslide.mpp-x`, `openslide.mpp-y` | `PhysicalSizeX/Y` of the slide image, in µm |
| `openslide.objective-power` | `NominalMagnification` of the image's `ObjectiveSettings`, or of the only objective |
| `ome.Creator`, `ome.UUID` | root attributes |
| `ome.image[i].<attr>`, `ome.image[i].Pixels.<attr>`, `ome.image[i].Pixels.Channel[c].<attr>` | the attributes of the first 64 images, 16 channels each |

The names and values of the `ome.*` properties, and 64 bytes a property, take at most
`Limits::tag_bytes` in all; a name over 1024 bytes is left out.

## ICC profile

Tag 34675 of the level-0 directory.

## Quirks

- Bio-Formats 6.0 wrote the Leica samples with separate planes and JPEG per plane, and the small
  levels as 1-row strips: thousands of strips per level.
- Leica-2 holds four scanned areas; the largest is the slide, the others are not exposed.

## How lamelle reads it

The TIFF parser reads directories lazily and does not follow SubIFDs; the OME reader asks for the
SubIFDs of the chosen directory only (`Tiff::load_sub_ifds`): at most 64, one level deep, offsets
past the end of the file refused, offsets listed twice read once, so a crafted file cannot loop.
On object stores those directories and their small values are fetched in one batch each. XML
sizes are bounded by the TIFF tag limit (`Limits::tag_bytes`, 64 MiB by default), and the XML is
checked for nesting (64 levels at most; the samples nest 6 deep) before roxmltree, which parses
recursively: a deeper description is not OME-XML and falls through to generic TIFF. At most 1024
images are read. Fetches use the generic TIFF profile.

## Compatibility

OpenSlide 4.0.1 has no OME-TIFF reader; its generic TIFF reader does not follow SubIFDs. Pixels were compared with tifffile 2026.10.15 + imagecodecs: identical on
every level of the samples below and on a tifffile-written interleaved JPEG pyramid.

| Sample | Levels | MPP |
|---|---|---|
| `Leica-1.ome.tiff` (Bio-Formats 6.0.0-rc1, 723 MB) | 36832x38432, 9208x9608, 2302x2402, 576x600, 144x150; macro 1616x4668 | 0.5, 20x |
| `Leica-2.ome.tiff` (1.3 GB, 4 areas) | 39168x26048 ... 38x25 (6 levels); macro | 0.25, 40x |
| `retina_large.ome.tiff` (Z stack, palette) | refused: Z 64 | |

## Open items

- Multichannel fluorescence, 16-bit and float, Z/T stacks: refused (no multichannel or deep pixel model yet).
- Multi-file OME-TIFF (planes in other files, `companion.ome`).
- Pre-6 pyramids stored as extra main directories (`NewSubfileType` 1) are not levels.
- Other scanned areas of a multi-image file are not exposed.

## References

- OME-TIFF specification, sub-resolutions:
  <https://ome-model.readthedocs.io/en/stable/ome-tiff/specification.html>
- OME-XML schema 2016-06: <https://www.openmicroscopy.org/Schemas/OME/2016-06/ome.xsd>
- Sample data: <https://downloads.openmicroscopy.org/images/OME-TIFF/2016-06/sub-resolutions/>
