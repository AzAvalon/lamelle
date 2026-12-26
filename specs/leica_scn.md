# Leica SCN

| | |
|---|---|
| Format | BigTIFF; a collection of images, each a tiled pyramid of TIFF directories, placed on the slide in nanometres by an XML document in the first `ImageDescription` |
| File extensions | `.scn` |
| Vendor / scanners | Leica Biosystems SCN400 (brightfield), SCN400 F (fluorescence) |
| lamelle | `Container::Tiff`, `Vendor::Leica`, flavor `leica`; reader in [`crates/lamelle-core/src/formats/leica/`](../crates/lamelle-core/src/formats/leica/); container in [tiff.md](tiff.md) |
| Support | brightfield main images, z-plane 0, composed on levels spanning the whole collection; the brightfield macro; `leica.*` properties and regions. Refused: main images with different objectives or level counts (`Error::Unsupported`), inconsistent resolutions, no brightfield main image (open error). Several brightfield macros: the slide opens and the reads of `macro` fail |

## Overview

An SCN file describes a *collection*: the whole glass slide, of `sizeX x sizeY` nanometres. The
collection holds *images*: one macro image covering the whole collection (a photograph of the
slide) and one or more main images, each a scanned area at its own position. Every image has a
*view* (its rectangle in the collection, in nanometres) and *pixels*: a list of *dimensions*, one
per resolution (and per z-plane and channel), each naming the TIFF directory that holds it.

A reader exposes the collection as one slide: each level spans the whole collection; the main
images are painted at their positions; nothing is painted between them.

## Detection

1. The file is a TIFF ([tiff.md](tiff.md#detection)), not the NDPI dialect.
2. Directory 0's `ImageDescription` contains one of the namespace URIs
   `http://www.leica-microsystems.com/scn/2010/03/10` or
   `http://www.leica-microsystems.com/scn/2010/10/01`, parses as XML, and its root element is in
   one of these namespaces.
3. Directory 0 is tiled.

This test comes after NDPI and Trestle, before Aperio and the other TIFF vendors.

## File structure

### XML

Shape (namespace `http://www.leica-microsystems.com/scn/2010/10/01`; elements and attributes
lamelle does not read are partly omitted):

```xml
<?xml version="1.0"?>
<scn xmlns="http://www.leica-microsystems.com/scn/2010/10/01">
  <collection name="..." uuid="..." sizeX="76000000" sizeY="26000000">
    <barcode>MTIzNDU2</barcode>
    <image name="..." uuid="...">
      <creationDate>2010-10-29T10:37:44.03Z</creationDate>
      <device model="Leica SCN400;Leica SCN" version="..."/>
      <pixels sizeX="..." sizeY="...">
        <dimension sizeX="..." sizeY="..." r="0" ifd="1"/>
        <dimension sizeX="..." sizeY="..." r="1" ifd="2"/>
        ...
      </pixels>
      <view sizeX="76000000" sizeY="26000000" offsetX="0" offsetY="0" spacingZ="..."/>
      <scanSettings>
        <objectiveSettings><objective>20</objective></objectiveSettings>
        <illuminationSettings>
          <numericalAperture>0.4</numericalAperture>
          <illuminationSource>brightfield</illuminationSource>
        </illuminationSettings>
      </scanSettings>
    </image>
    <image> ... a main image ... </image>
  </collection>
</scn>
```

| Element / attribute | Meaning |
|---|---|
| `collection@sizeX`, `@sizeY` | collection size in nm (integers) |
| `collection/barcode` (text) | barcode, base64-encoded |
| `collection@barcode` | barcode, plain (used when there is no `barcode` element) |
| `image` | one image, in document order |
| `image/view@sizeX`, `@sizeY`, `@offsetX`, `@offsetY` | the image's rectangle in the collection, nm (integers) |
| `image/pixels/dimension@sizeX`, `@sizeY` | pixel size of one resolution |
| `dimension@ifd` | main-chain index of the TIFF directory holding it |
| `dimension@z` | z-plane (absent = 0) |
| `dimension@r`, `@c` | resolution index; channel (fluorescence) |
| `image/scanSettings/objectiveSettings/objective` | objective, e.g. `20` |
| `image/scanSettings/illuminationSettings/numericalAperture` | aperture |
| `image/scanSettings/illuminationSettings/illuminationSource` | `brightfield`, or a fluorescence source |
| `image/creationDate` | creation date |
| `image/device@model`, `@version` | device model and version |

Integer attributes may carry surrounding whitespace. A missing or non-integer required attribute
(`collection@sizeX/Y`, `view@*`, `dimension@sizeX/sizeY/ifd`) makes the file invalid; so does an
image with a `view` and no dimension of z-plane 0, or a dimension of width 0 or less. An image
without `view` is left out; if it is brightfield, `macro` is listed and its reads fail.

### Directories

Each dimension's directory is an ordinary tiled TIFF image (see [tiff.md](tiff.md)), usually JPEG.
Its `ImageWidth`/`ImageLength` are the dimension's pixel size.

## Levels and geometry

Classification of images:

- **macro**: view offset `(0, 0)` and view size equal to the collection size.
- **main**: any other image.
- Only images with `illuminationSource` = `brightfield` are used (fluorescence images are ignored).
- With more than one brightfield macro the slide opens and the reads of `macro` fail. No brightfield
  main image is an error.

Per image, keep the dimensions with `z` absent or `0`, sorted by `sizeX` descending, and compute
for each the nanometres per pixel `nm = view@sizeX / dimension@sizeX`.

Main images must agree: same `objective` text and same number of dimensions as the first main
image (else `Unsupported`). For each level `l`, every main image's `nm` must be within 2 % of the
first one's (`1 - |nm - nm_first| / nm_first >= 0.98`, else the file is refused). lamelle also
accepts two `nm` values that agree once each image's width is allowed one pixel of rounding
(small regions at low levels are only a few pixels wide; OpenSlide refuses such slides, its
issue #207). The level's resolution is the smallest `nm` among the main images.

Level `l`, with `nm_l` that resolution:

```
width_l  = ceil(collection@sizeX / nm_l)
height_l = ceil(collection@sizeY / nm_l)
downsample_l = ((width_0 / width_l) + (height_0 / height_l)) / 2
```

Each main image is placed on level `l` at

```
x = trunc(view@offsetX / nm_l)
y = trunc(view@offsetY / nm_l)
```

(integer pixels, truncated toward zero) and covers its directory's `ImageWidth x ImageLength`.
Main images are painted in document order; where they overlap, the later one is on top. Tile
size reported for a level: the tile size of the first main image's directory.

Downsamples are not exact powers of two (e.g. 3.9999, 15.999), because level sizes come from the
collection size divided by fractional nm-per-pixel values.

## Pixel data

Each main image's tiles decode as in [tiff.md](tiff.md#pixel-data) (JPEG with `JPEGTables`, any
compression the TIFF layer accepts). Edge tiles are clipped to the directory's image size.

## Missing data and background

- Between and around the main images nothing is painted: background (white in RGB reads,
  transparent in RGBA).
- A tile with offset 0 or byte count 0 is not painted.

## Associated images

| Name | Source | Notes |
|---|---|---|
| `macro` | the largest z=0 dimension of the brightfield macro image | absent when there is no macro image |

## Properties

| Property | Source |
|---|---|
| `openslide.vendor` | `leica` |
| `leica.barcode` | `collection/barcode` element (trimmed, base64-decoded, lossy UTF-8; the trimmed text itself if the base64 is invalid), else `collection@barcode` |
| `openslide.barcode` | same value (lamelle) |
| `leica.aperture` | first main image: `numericalAperture` |
| `leica.creation-date` | first main image: `creationDate` |
| `leica.device-model` | first main image: `device@model` |
| `leica.device-version` | first main image: `device@version` |
| `leica.illumination-source` | first main image: `illuminationSource` |
| `leica.objective` | first main image: `objective` |
| `openslide.objective-power` | `leica.objective` when it parses as an integer; `Metadata::objective_power` only when it is positive |
| `tiff.Make`, `tiff.Model`, `tiff.Software`, `tiff.DateTime` | level-0 directory of the first main image |
| `openslide.mpp-x`, `openslide.mpp-y` | TIFF resolution of that directory ([tiff.md](tiff.md#properties) rule: inch or centimetre unit) |
| `openslide.region[n].x`, `.y` | position of main image `n` on level 0 |
| `openslide.region[n].width`, `.height` | size of main image `n`'s level-0 directory |
| `openslide.bounds-x`, `-y`, `-width`, `-height` | bounding box of all regions on level 0 |

Absent XML elements give absent properties. "First main image" means the first brightfield main
image in document order.

## ICC profile

Tag 34675 of the level-0 directory of the first main image, when present.

## Quirks

- Two XML namespace versions (2010/03/10 and 2010/10/01); the barcode is an element (base64) or an
  attribute.
- Several main images per slide (several scanned areas), at slightly different resolutions:
  each level uses the finest.
- Fractional downsamples (3.9999, 15.999): Deep Zoom level selection needs a tolerance
  ([design notes](design-notes.md)).
- Fluorescence files (channels in `dimension@c`, non-brightfield illumination) have no brightfield
  main image.

## How lamelle reads it

- `crates/lamelle-core/src/formats/leica/open.rs`: XML parsed with the rules above, after a nesting check (64 levels
  at most, the samples nest 6 deep; roxmltree parses recursively): a deeper description is not
  Leica SCN, detection falls through to generic TIFF; each level is a list of areas (a
  main image's directory and its position).
- `crates/lamelle-core/src/formats/leica/reader.rs`: each level is a list of placed items, every
  tile of each area at the area's position, cut at the area's edges, areas in collection order
  (a later area paints over an earlier one), held in the core's spatial index; nothing is
  painted between areas ([ARCHITECTURE, Formats are data](../ARCHITECTURE.md#formats-are-data)).
  A tile's chunk number is the area number in the high bits and the tile's index in the area's
  grid in the low 32 bits, so cache keys of different areas never meet. At most 65535 main
  images per slide, and an area of 2^32 tiles or more is refused. A reduced read of a level is
  planned only when every area has a reduced grid.

## Compatibility

OpenSlide's `leica` vendor is the reference (OpenSlide 4.0.1, one test slide):

- Level sizes, downsamples, region placement and the macro follow OpenSlide.
- Pixels are byte-identical at level 0 and at levels with an integer downsample. At fractional
  downsamples OpenSlide maps the requested level-0 coordinate to the level by truncating
  `x0 / downsample`, and resamples; differences stay small (mean under 0.1 per byte) but are not
  zero. A comparison must convert level coordinates to level 0 rounding up, so both land on the
  same level pixel.
- Main images whose resolutions differ by more than 2 % only through the rounding of their widths
  open in lamelle; OpenSlide refuses them.
- Properties: lamelle adds `openslide.barcode`; it emits only the four `tiff.*` tags listed above
  and no `openslide.comment` or `openslide.quickhash-1`.

## Open items

- Fluorescence slides: refused (no brightfield main image); no channel composition.
- Z-stacks: only z-plane 0 is read.
- `dimension@r` is ignored (dimensions are ordered by width).
- More than 65535 main images are refused.
- Only one test slide validated.

## References

- <https://openslide.org/formats/leica/>
- Test data: <https://openslide.cs.cmu.edu/download/openslide-testdata/Leica/>
- [tiff.md](tiff.md) for the container and decoding.
