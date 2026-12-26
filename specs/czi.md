# Zeiss CZI

| | |
|---|---|
| Format | ZISRAW container: segments (a 32-byte header, then data), a directory of subblocks (images of one plane at a position and scale), metadata XML, attachments |
| File extensions | `.czi` |
| Vendor / scanners | Carl Zeiss Microscopy: Axio Scan.Z1, Axioscan 7, ZEN software |
| lamelle | `Container::Czi`, `Vendor::Zeiss`, flavor `zeiss`; reader in [`crates/lamelle-core/src/formats/czi/`](../crates/lamelle-core/src/formats/czi/) |
| Support | brightfield BGR24 and BGR48, one plane (channel, focus and time index 0); JPEG XR, uncompressed and Zstandard (v0, v1 with HiLo packing) subblocks; every scene, as OpenSlide shows them; label, macro (slide preview) and thumbnail; `zeiss.*` properties. Not read: JPEG and LZW subblocks, other pixel types (grey, fluorescence channels, float), several planes |

Samples: OpenSlide test data `Zeiss/Zeiss-5-*.czi` (Axioscan 7, mouse kidney, 10x): `Uncompressed`
(two scenes, uncompressed pyramid), `JXR` (same, JPEG XR pyramid), `Flat` (JPEG XR, no pyramid),
`Cropped` (20x, two scenes cropped to different pyramid depths), and `SlidePreview-JXR`,
`-Zstd0`, `-Zstd1-HiLo` (the slide preview, 1260 x 615 BGR48, saved as a CZI of its own).

## Overview

A CZI file is a sequence of segments. The file header points at three of them: the subblock
directory, the metadata and the attachment directory. Each subblock is one tile of one plane:
its directory entry gives its pixel type, compression and position along each dimension (X, Y,
scene S, mosaic index M, channel C, focus Z, time T...). A slide scanner writes the camera fields
of level 0 as overlapping subblocks (2056 x 2464 in the samples) and a pyramid of non-overlapping
subblocks (1024 x 1024) computed from them, each covering `downsample` times its stored size at
level 0. Scenes are separate tissue areas scanned on the same glass slide: their subblocks share
one coordinate space, scenes far apart on the slide are far apart there too.

## Detection

The file starts with the segment identifier `ZISRAWFILE` (16 bytes, NUL-padded), as OpenSlide
checks. lamelle tests it right after iSyntax, before TIFF.

## File structure

All integers little-endian; positions are relative to the start of the CZI (an embedded CZI in an
attachment has its own origin).

Segment header (32 bytes): identifier (16 bytes, NUL-padded), allocated size (i64), used size
(i64) of the data that follows.

| Segment | Data |
|---|---|
| `ZISRAWFILE` (at 0) | major, minor version (i32), 8 reserved bytes, primary file GUID, file GUID (16 each), file part (i32), subblock directory position (i64, at file offset 84), metadata position (i64, 92), update pending (i32), attachment directory position (i64, 104) |
| `ZISRAWDIRECTORY` | entry count (i32), 124 reserved bytes, then the entries |
| `ZISRAWSUBBLOCK` | metadata size (i32), attachment size (i32), data size (i64), its directory entry, padding to `max(256, 16 + entry size)` bytes; then metadata XML, data, attachments |
| `ZISRAWMETADATA` | XML size (i32), attachment size (i32), 248 reserved bytes, the XML (UTF-8) |
| `ZISRAWATTDIR` | entry count (i32), 252 reserved bytes, entries of 128 bytes |
| `ZISRAWATTACH` | data size (i32), 12 reserved bytes, its directory entry (128), 112 reserved bytes, the data |

Directory entry, schema `DV` (32 bytes + 20 per dimension): `DV`, pixel type (i32, offset 2),
segment position (i64, 6), file part (i32, 14), compression (i32, 18), pyramid type (u8, 22),
5 reserved bytes, dimension count (i32, 28); then per dimension: name (4 bytes, `X`, `Y`, `C`,
`Z`, `T`, `S`, `M`...), start (i32), size (i32), start coordinate (f32), stored size (i32). For X
and Y, `start` is the level-0 position (may be negative), `size` the extent at level 0 and
`stored size` the pixels stored; other dimensions have size 1 and their index in `start`.

File part 0 is this file. A subblock in another file part (a multi-file CZI) is refused as
Unsupported, a negative file part is a damaged entry; an attachment in another file part is left
out.

Attachment entry, schema `A1`: `A1`, 10 reserved bytes, segment position (i64, 12), file part
(i32, 20), content GUID (16, 24), content file type (8 bytes, 40: `JPG`, `CZI`, `ZIP`, `CZEVL`,
`CZTIMS`...), name (80 bytes, 48: `Label`, `SlidePreview`, `Thumbnail`, `EventList`,
`TimeStamps`...).

Pixel types: 0 Gray8, 1 Gray16, 2 Gray32Float, 3 Bgr24, 4 Bgr48, 8 Bgr96Float, 9 Bgra32, 10
Gray64Complex, 11 Bgr192Complex, 12 Gray32, 13 Gray64. Compressions: 0 none, 1 JPEG, 2 LZW, 4
JPEG XR, 5 zstd v0, 6 zstd v1.

Samples: `Zeiss-5-Uncompressed` has 148 subblocks, BGR24 uncompressed: 53 camera fields on level
0 (`M` 0-26 per scene, overlapping by about 200 pixels), 67, 18, 8 and 2 subblocks at
downsamples 2, 4, 8, 16 (no `M`). The directory is at the end of the file (646 MB in).

## Levels and geometry

As OpenSlide:

- **Downsample** of a subblock: `round(size / stored size)` (`(size + stored / 2) / stored`) of its
  longer stored side, X when they are equal. OpenSlide takes X. The two agree but on a subblock a
  few pixels wide, at the edge of a scene, whose X rounds to a downsample no other subblock has.
- **Origin**: the smallest X and Y start of all subblocks (every downsample) is (0, 0).
- **Levels**: one per downsample, up to the largest downsample *every* scene has (Cropped: one
  scene stops at 8, the other at 32, so 32 and 16 are dropped; coarser levels would miss a
  scene), and at most 64. Level size: the metadata's `Information/Image/SizeX`, `SizeY` divided by the downsample,
  truncated.
- **Scenes**: `SizeS` in the metadata (1 when absent, as in the extracted slide previews); a
  subblock of another scene is an error, a scene without subblocks too.
- **Placement**: a subblock of downsample `d` at level-0 start `(x, y)` is at level pixel
  `((x - x0) / d, (y - y0) / d)`. Level-0 starts of the pyramid subblocks are not multiples of
  `d` (Uncompressed: the second scene's level-1 subblocks start at x = 19433.5, all level-3 ones
  at y + 0.5): OpenSlide paints them there, resampled (bilinear) by cairo; lamelle places them at
  the nearest pixel, `(2v + d) div 2d`.
- **Overlaps**: level-0 camera fields overlap. ZEISS draws them by mosaic index, the highest on
  top, and computed the pyramid from that: on `Uncompressed`, level 1 is closer to level 0
  reduced 2 x 2 with the highest index on top (mean difference 3.8 in the overlaps, as low as in
  areas covered by one field, 3.1) than with the lowest (7.2). OpenSlide sorts the subblocks by
  mosaic index, then bottom-right first, but paints with the SATURATE operator, under which the
  first pixel painted stays: in its output the *lowest* index shows. lamelle shows the highest.

## Pixel data

- **Uncompressed**: the data is `w * h * bytes per pixel`, rows top to bottom, no padding; any
  other size is an error (OpenSlide checks the same).
- **zstd v0**: one Zstandard frame of the same bytes.
- **zstd v1**: a header, its first byte its length: `1` (nothing more) or `3` (chunk type 1, then
  a flag byte whose bit 0 is HiLo packing), then a Zstandard frame. With HiLo, the low bytes of
  the 16-bit samples come first (half the data), then the high bytes; lamelle interleaves them
  back. The decompressed size must be exactly the pixel bytes.
- **BGR24** is B, G, R; **BGR48** three little-endian 16-bit samples, reduced to 8 bits by their
  high byte, as OpenSlide (the previews use all 16 bits, `ComponentBitCount` 16).
- **JPEG XR** (compression 4): a JPEG XR file (`II\xBC\x01` TIFF-like container) per subblock,
  pixel format 24bpp BGR for BGR24 and 48bpp RGB for BGR48 in the samples (the stream says which
  order). Always decoded (the decoder is built in).
  OpenSlide does not read JPEG XR; fastslide does, with jxrlib.

## Missing data

Areas no subblock covers (between and around scenes, where a scene's mosaic has no field) show
the background, white. `data_regions` gives each scene's box at each level.

## Associated images

From the attachment directory, as OpenSlide: `Label` is `label`, `SlidePreview` is `macro`,
`Thumbnail` is `thumbnail`. A `JPG` attachment is a JPEG file; a `CZI` attachment is a whole CZI
starting at the attachment's data, which must hold one subblock (Uncompressed: label 640 x 515
BGR24, macro 1260 x 615 BGR24, thumbnail 256 x 58 JPEG). OpenSlide fails to open a slide whose
known attachment it cannot read; lamelle leaves that image out (an embedded CZI of another pixel
type or compression, of more than one subblock, or damaged). A damaged JPEG attachment is listed
and its reads fail. Of several attachments of one name, lamelle reads the first only.

## Properties

As OpenSlide: `zeiss.*` from four parts of `/ImageDocument/Metadata` (`AttachmentInfos`,
`DisplaySetting`, `Information`, `Scaling`), named by their path:

- an element's text is `zeiss.<path>`, each attribute `zeiss.<path>.<attribute>`; blank texts
  and attribute values (spaces, tabs, line breaks only) are skipped;
- a member of a list (`Channels/Channel`, any `Xs/X`, and `Items/Distance`) is named by its `Id`
  attribute, else its `Name`; a member with neither is skipped with its subtree;
- elements whose name is shared with a sibling are skipped (they would overwrite each other);
- lamelle leaves out a property whose name is over 1024 bytes.

Then: `openslide.mpp-x` / `-y` from `zeiss.Scaling.Items.X.Value` / `Y` (metres, times 10^6);
`openslide.objective-power` from the `NominalMagnification` of the objective
`Information/Image/ObjectiveSettings/ObjectiveRef/@Id` names; `openslide.barcode` from the first
`AttachmentInfos/AttachmentInfo/Label/Barcodes/Barcode/Content`; `openslide.region[i].x`, `.y`,
`.width`, `.height` per scene from its level-0 subblocks; `openslide.vendor` = `zeiss`. On the
three samples OpenSlide reads, every `zeiss.*` property and value is the same as OpenSlide's
(`mpp` differs in its last digits: lamelle formats the shortest exact decimal, OpenSlide 17
digits).

The XML (350 KB, 19 levels deep in the samples) is checked for nesting depth (64) before
roxmltree parses it, and parsed with a node limit. The names and values of the properties made
from it, and 64 bytes a property, take at most `Limits::tag_bytes` in all.

## ICC profile

None read (the metadata may describe one; no sample has it).

## Quirks

- The subblock directory may be at the end of the file: opening reads the file header (112
  bytes), then the directory, the metadata and the attachment directory, each its 288-byte
  segment header and then its body.
- Subblock segments hold their own metadata XML before the data; its size is only in the
  subblock's header, not in the directory.
- Scenes have their own mosaic indices (0-26 in each).

## How lamelle reads it

- **Open**: the file header, the directory (entries checked one by one against the bytes read:
  dimension counts, sizes, positions inside the file), the metadata XML, the attachments; every
  subblock of the kept levels must be of a pixel type and compression lamelle reads, checked once
  (`Unsupported` otherwise).
- **Plans**: each level keeps its subblocks as placed items in paint order, in the core's
  spatial index (buckets of 512 level pixels, longer for long items). A region's plan lists the
  subblocks touching it, one range each: the segment from its start to the next segment the
  file lists (subblocks, directories, metadata, attachments), capped at what its header, 64 KiB
  of metadata and its largest possible data take. The data offset is read from the fetched
  header; data that ends past the bytes read is an error. Tiles are cached decoded, keyed by
  subblock.
- **Object stores**: one range per subblock, often megabytes (15 MB uncompressed camera fields):
  the VSI fetch profile (exact ranges, default readahead) rather than block reads.
- **JPEG XR decoder**: lamelle-jxr (MIT/Apache-2.0, from the jxr 0.5.3 crates), jxrlib's pixels
  at full size; `unsafe` only in its SIMD kernels. Its headers are read first (`read_header`):
  size, channel count and sample type must be the subblock's, and the decode's pixel limit is the
  subblock's size. One decoder a thread keeps its working memory between tiles. Rejected: `jpegxr`
  (jxrlib in C through bindgen; its `ImageDecode::copy` fails on CZI tiles, as it never sets
  jxrlib's region of interest), `jpegxr-pure-rs` (a machine translation of jxrlib, hundreds of
  `unsafe` blocks).
- **Robustness**: subblock sizes are checked against the decode limit at open; a read meeting
  subblocks piled far deeper than overlapping camera fields is refused (`Limits::decode_pixels`); zstd output is
  capped at the subblock's pixel bytes; JPEG XR as above; a damaged file is an error, never a
  panic (synthetic and sample-head mutation tests, and the JPEG XR slide preview damaged
  anywhere).

## Compatibility

OpenSlide 4.0.1, `Zeiss-5-Uncompressed`: level count, sizes and downsamples identical; level 0
byte-identical everywhere a single camera field shows, including the scene edges, the gap between
the scenes and the level's corners (painted in OpenSlide's order instead, every level-0 region
tested is identical, overlaps included); levels 1 and 2 identical where the subblocks lie on whole
pixels (the first scene), a sub-pixel shift elsewhere. Slide previews (zstd v0, zstd v1 HiLo,
BGR48): identical. Associated images identical.

JPEG XR (OpenSlide does not read it): every distinct subblock of `Zeiss-5-JXR` (fields, pyramid
tiles of each size and downsample) and the BGR48 slide preview decode bit-identical to jxrlib
(imagecodecs 2026.10.10, which returns RGB). Against fastslide (jxrlib; each scene its own image,
origin at the scene's first subblock): regions inside one camera field identical (41 of 41 on
`JXR`, `Flat` and `Cropped`, every scene); overlaps differ (fastslide ignores the mosaic index);
on pyramid levels, each subblock's pixels are where lamelle places them, exactly, while fastslide
resamples the scenes whose subblocks start on half pixels (identical where they start on whole
pixels); label and macro identical; the JPEG thumbnail within 6 (fastslide's faster IDCT). On
`SlidePreview-JXR` fastslide returns a blank image; lamelle's is within the codec's loss of the
zstd preview (max 2, mean 0.5).

## Open items

- Fluorescence: several channels (`C`), 16-bit grey, Z-stacks and time series; one plane today.
- JPEG and LZW subblocks; no sample.
- Multi-file CZI (file part > 0): refused today.

## References

- OpenSlide 4.0.1, `src/openslide-vendor-zeiss.c`, `src/openslide-grid.c` (range grids),
  `src/openslide.c` (SATURATE).
- ZEISS libCZI documentation, "CZI file format" (segments, schemas, zstd payloads).
- OpenSlide test data, `Zeiss/` (CC0).
