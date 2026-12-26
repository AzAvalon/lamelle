# Philips TIFF

| | |
|---|---|
| Format | TIFF or BigTIFF; tiled JPEG pyramid levels with sizes padded to the tile grid; DICOM-like XML metadata in the first `ImageDescription`; label and macro as stripped directories or base64 JPEGs in the XML |
| File extensions | `.tiff`, `.tif` |
| Vendor / scanners | Philips IntelliSite Pathology Solution: TIFF export of Ultra Fast Scanner slides |
| lamelle | `Container::Tiff`, `Vendor::Philips`, flavor `philips`; reader in [`crates/lamelle-core/src/formats/philips_tiff/`](../crates/lamelle-core/src/formats/philips_tiff/); container in [tiff.md](tiff.md) |
| Support | all tiled levels with their true sizes; label and macro from directories or from the XML; `philips.*` properties. Refused (`Error::Unsupported`): compressions and sample layouts the TIFF layer refuses. A description naming `DPUfsImport` that does not parse as XML fails the open |

## Overview

A Philips TIFF is a tiled pyramidal TIFF written by the Philips pathology software when it exports
a slide (the native format being [iSyntax](isyntax.md)). Directory 0 is level 0; each following
tiled directory is the next level, largest first. Every level's `ImageWidth`/`ImageLength` is
rounded up to a multiple of the tile size, so the stored sizes of reduced levels are larger than
the image they hold; the true sizes follow from the per-level pixel spacings in the XML.

The `ImageDescription` of directory 0 is an XML document: a tree of `DataObject` elements whose
`Attribute` children carry DICOM-style names (`DICOM_*`, `PIM_DP_*`, `PIIM_*`). The label and
macro images are either stripped directories at the end of the file or base64-encoded JPEGs inside
that XML.

## Detection

1. The file is a TIFF ([tiff.md](tiff.md#detection)), not NDPI, and no earlier TIFF format
   (Trestle, Leica SCN, Aperio, Huron, BIF) claimed it.
2. The `ImageDescription` of directory 0 contains `DPUfsImport`.
3. `Software` (305) of directory 0 starts with `Philips`.
4. The description parses as XML whose root element is `DataObject` with attribute
   `ObjectType="DPUfsImport"`; another root leaves the file to the next format.

A description that passes 2 and 3 but does not parse as XML fails the open (no fallback to
generic TIFF). OpenSlide also requires directory 0 to be tiled; lamelle does not, and a file
without tiled directory fails with "no tiled level".

## File structure

### Directories

| Directory | Role |
|---|---|
| tiled, in file order | pyramid levels, level 0 first |
| not tiled, `ImageDescription` starts with `Label` | `label` |
| not tiled, `ImageDescription` starts with `Macro` | `macro` |
| other non-tiled | ignored |

### XML description

Shape of the directory-0 description (attributes `Group`, `Element` and `PMSVR` omitted from most
lines; values are examples):

```xml
<?xml version="1.0" encoding="UTF-8" ?>
<DataObject ObjectType="DPUfsImport">
  <Attribute Name="DICOM_MANUFACTURER" Group="0x0008" Element="0x0070" PMSVR="IString">PHILIPS</Attribute>
  <Attribute Name="DICOM_DERIVATION_DESCRIPTION" ...>tiff-useBigTIFF=1-useRgb=0-levels=10003,10002,10000,10001-processing=0-q80-sourceFilename="..."</Attribute>
  ...
  <Attribute Name="PIM_DP_SCANNED_IMAGES" PMSVR="IDataObjectArray">
    <Array>
      <DataObject ObjectType="DPScannedImage">
        <Attribute Name="PIM_DP_IMAGE_TYPE" PMSVR="IString">WSI</Attribute>
        <Attribute Name="DICOM_PIXEL_SPACING" PMSVR="IDoubleArray">"0.000227273" "0.000227273"</Attribute>
        <Attribute Name="PIIM_PIXEL_DATA_REPRESENTATION_SEQUENCE" PMSVR="IDataObjectArray">
          <Array>
            <DataObject ObjectType="PixelDataRepresentation">
              <Attribute Name="DICOM_PIXEL_SPACING" PMSVR="IDoubleArray">"0.000227273" "0.000227273"</Attribute>
              <Attribute Name="PIIM_PIXEL_DATA_REPRESENTATION_NUMBER" PMSVR="IUInt16">0</Attribute>
              ...
            </DataObject>
            <DataObject ObjectType="PixelDataRepresentation"> ... level 1 ... </DataObject>
            ...
          </Array>
        </Attribute>
        ...
      </DataObject>
      <DataObject ObjectType="DPScannedImage">
        <Attribute Name="PIM_DP_IMAGE_TYPE" PMSVR="IString">LABELIMAGE</Attribute>
        <Attribute Name="PIM_DP_IMAGE_DATA" PMSVR="IString">/9j/4AAQSkZJRg...</Attribute>
      </DataObject>
      <DataObject ObjectType="DPScannedImage">
        <Attribute Name="PIM_DP_IMAGE_TYPE" PMSVR="IString">MACROIMAGE</Attribute>
        <Attribute Name="PIM_DP_IMAGE_DATA" PMSVR="IString">...</Attribute>
      </DataObject>
    </Array>
  </Attribute>
</DataObject>
```

Elements used:

| Path | Content |
|---|---|
| root `DataObject` / `Attribute` | slide-wide attributes |
| `PIM_DP_SCANNED_IMAGES` / `Array` / `DataObject` | one scanned image each; its `PIM_DP_IMAGE_TYPE` is `WSI`, `LABELIMAGE` or `MACROIMAGE` |
| `WSI` image / `PIIM_PIXEL_DATA_REPRESENTATION_SEQUENCE` / `Array` / `DataObject` | one per pyramid level, in level order |
| ... / `DICOM_PIXEL_SPACING` | pixel spacing in millimetres: two quoted numbers, row spacing (vertical) then column spacing (horizontal), DICOM order |
| `LABELIMAGE` / `MACROIMAGE` image / `PIM_DP_IMAGE_DATA` | base64 of a complete JPEG file (whitespace may be inserted) |

The description can be megabytes long (base64 images inside); the open reads and parses it
once (a read of an XML label or macro reads it again).

## Levels and geometry

1. Levels: the tiled directories in file order.
2. Pixel spacings: the `DICOM_PIXEL_SPACING` of each item of the `WSI` image's
   `PIIM_PIXEL_DATA_REPRESENTATION_SEQUENCE`, in order, parsed as exactly two finite positive
   numbers (quotes stripped); items without such a spacing are skipped. `(sx, sy)` = (second,
   first).
3. If the number of spacings equals the number of levels, for every level `i > 0`:

```
ds_i = round(((sx_i / sx_0) + (sy_i / sy_0)) / 2)        (an integer, e.g. 2, 4, 8...)
w_i  = floor(w_0 / ds_i)
h_i  = floor(h_0 / ds_i)
```

   with `w_0`, `h_0` the TIFF size of level 0, and the level's downsample is `ds_i`. The
   corrected size is kept only when `ds_i >= 1` and `w_i`, `h_i` are between 1 and the level's
   TIFF size (the spacings clip the padding, never add to it); otherwise that level keeps its
   TIFF size, as below.
4. Otherwise (counts differ, no XML spacing), and for level 0: the TIFF sizes are used and the
   downsample is `((w_0 / w_i) + (h_0 / h_i)) / 2`.

The tile grid of each level is the TIFF grid (`TileWidth x TileLength`); tiles beyond the true
size hold padding and are clipped. The rows of the tile table keep the TIFF's columns: a level
of ImageWidth 2048 in tiles of 512 whose true width is 1408 shows three columns, and its second
row starts at entry 4.

## Pixel data

Tiles go through the TIFF layer ([tiff.md](tiff.md#pixel-data)): JPEG with `JPEGTables`;
Photometric 2 means untransformed RGB components and 6 YCbCr, whatever the JPEG stream says.

## Missing data and background

A tile with offset 0 or byte count 0 is not painted: background (white in RGB reads, transparent
in RGBA). No background colour property.

## Associated images

| Name | Source | Notes |
|---|---|---|
| `label` | non-tiled directory whose `ImageDescription` starts with `Label`; else the `PIM_DP_IMAGE_DATA` of the `LABELIMAGE` scanned image | XML: base64 (whitespace removed) of a JPEG file |
| `macro` | non-tiled directory whose `ImageDescription` starts with `Macro`; else the `PIM_DP_IMAGE_DATA` of the `MACROIMAGE` scanned image | same |

A directory takes precedence over the XML. A damaged associated directory is skipped (a storage
failure, a limit or a cancel fails the open). An XML image is listed when its `PIM_DP_IMAGE_DATA`
element exists: at open its base64 is decoded and the JPEG header read for the size; an image
without text, with bad base64 or without a readable JPEG header is listed with no pixels and its
reads fail with that error. Each read decodes the base64 again.

## Properties

| Property | Source |
|---|---|
| `openslide.vendor` | `philips` |
| `philips.<Name>` | every `Attribute` (with a `Name`) of the root `DataObject` without element children: its text, unchanged (quotes kept, empty when no text) |
| `philips.<Name>` | the attributes of the `WSI` scanned image (from `PIM_DP_SCANNED_IMAGES`), same rule, same prefix; a later attribute overrides an earlier one with the same name |
| `philips.PIIM_PIXEL_DATA_REPRESENTATION_SEQUENCE[i].<Name>` | the attributes of item `i` (0-based) of that sequence |
| `openslide.mpp-x` | `1000 x` the second number of `philips.DICOM_PIXEL_SPACING` |
| `openslide.mpp-y` | `1000 x` the first number |
| `openslide.objective-power` | lamelle only: from `philips.DICOM_DERIVATION_DESCRIPTION`, see below |

Other attributes with element children (arrays other than the two above) are not properties;
the label and macro images' attributes are not either. Nesting is followed as deep as the XML check allows (64 levels).

Objective power (lamelle heuristic): split `DICOM_DERIVATION_DESCRIPTION` on `-`; scan the items
`key=value` in order; stop (no value) at an item whose key is `sourceFilename`; at key `levels`,
take the first comma-separated value as an integer and keep it if it is within 1..=200. Typical
descriptions (`levels=10003,10002,...`) give nothing.

## ICC profile

Tag 34675 of the level-0 directory, when present.

## Quirks

- Level sizes padded to the tile grid (above); level 0 is used as stored.
- Associated images may live in the XML only.
- `DICOM_PIXEL_SPACING` values are quoted strings.
- The XML can be several megabytes.

## How lamelle reads it

- `crates/lamelle-core/src/formats/philips_tiff/open.rs`: detection (above), XML parsed once at open (the
  description read by detection is reused; checked for nesting, 64 levels at most, before
  roxmltree, which parses recursively: real descriptions nest 8 deep, a deeper one fails the
  open), levels with corrected sizes (the corrected size
  replaces the TIFF size in the level's grid, so edge tiles are clipped to the true image),
  associated images from directories, then from the XML.
- `crates/lamelle-core/src/formats/philips_tiff/xml.rs`: attribute lookups, properties, spacing and objective parsing.
- Levels read as generic TIFF levels: missing tiles are background, and each level reports
  the groups of tiles present as its data regions.
- `crates/lamelle-core/src/formats/philips_tiff/reader.rs`: the label and macro held in the XML; each
  read re-reads and re-parses the description, then decodes the base64 JPEG. Each of these reads is
  bounded by `Limits::tag_bytes`, and is not counted in the tag bytes of the open.

## Compatibility

OpenSlide's `philips` vendor is the reference. Level sizes and pixels are byte-identical to
OpenSlide 4.0.1 on the test slide, at every level.

| Topic | OpenSlide | lamelle |
|---|---|---|
| Detection | Software prefix, tiled directory 0, XML root `DataObject` `ObjectType="DPUfsImport"` | the same, without the tiled directory 0 |
| `openslide.mpp-*` formatting | `%.17g` | shortest round-trip |
| `openslide.objective-power` | no derivation known | heuristic above |
| `tiff.*`, `openslide.comment`, `openslide.quickhash-1` | yes | no |

## Open items

- Sparse files (tiles left out of unscanned areas, stored with offset or byte count 0): treated as
  background; no such sample validated.
- Exact OpenSlide rounding of the corrected level sizes is only validated on the available
  samples.
- The objective-power heuristic matches no sample seen so far.
- OpenSlide's tiled-directory-0 check is stated from its documented behaviour; no
  non-conforming file was tried.
- Photometric and JPEG colour coding of all Philips exports not surveyed (the samples decode
  identically to OpenSlide).

## References

- <https://openslide.org/formats/philips/>
- DICOM PS3.3, Pixel Spacing (0028,0030) for the value order.
- Test data: <https://openslide.cs.cmu.edu/download/openslide-testdata/Philips-TIFF/>
- [tiff.md](tiff.md) for the container and decoding; [isyntax.md](isyntax.md) for the native
  Philips format.
