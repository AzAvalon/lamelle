# Philips iSyntax

| | |
|---|---|
| Format | XML header + binary codeblock stream; wavelet pyramid (LeGall 5/3, one level per scale) of 128x128 codeblocks, Hulsken entropy coding (Huffman-coded bitplanes with zero runs), YCoCg-R colour; 256x256 tiles |
| File extensions | `.isyntax` (iSyntax v1), `.i2syntax` (iSyntax v2) |
| Vendor / scanners | Philips IntelliSite Ultra Fast Scanner (UFS) and its successors |
| lamelle | `Container::Isyntax` (vendor `Vendor::Philips`), reader in [`crates/lamelle-core/src/formats/isyntax/`](../crates/lamelle-core/src/formats/isyntax/) |
| Support | v1 (block header table, partial and full forms, with seektable) and v2 (cluster table); Hulsken v1 (compressor 16) and v2 (compressor 19); all scales as levels; label and macro JPEGs; valid-data envelopes as data regions. Refused with `Error::Unsupported`: codeblock size other than 128, compressor other than 16/19. Not read: ICC profile |

## Overview

An iSyntax file is a large UTF-8 XML document (the header) followed, after a single `0x04`
byte, by binary data. The header describes the scanned images (the whole-slide image, and in v1
usually a label and a macro image stored inline as base64 JPEG), the image geometry, templates
describing codeblocks, and a base64 table locating every codeblock in the file. The binary part is
a sequence of DICOM-style tagged items, one per codeblock.

The whole-slide image is not stored as pixels but as a wavelet decomposition in the YCoCg-R
colour space. For each scale `s` (0 = full resolution, `max_scale` = coarsest) the file stores,
per tile and colour, one codeblock holding the three high-pass sub-bands (HL, LH, HH) of
128x128 coefficients each; at the top scale it also stores one codeblock holding the low-pass
(LL) sub-band. The samples of scale `s` are one inverse 5/3 lifting step from the LL of scale `s`
(the samples of scale `s+1`, or the stored LL at the top) and the H sub-bands of scale `s`. Each
codeblock is compressed with the Hulsken codec: the coefficients, in sign-magnitude form, are
split into bitplanes, the bitplanes are serialised and the byte stream is Huffman-coded with an
escape for zero runs.

Conventions used below:

- All integers in binary structures are little-endian.
- Bitstreams inside codeblocks are **LSB-first**: the byte buffer is one large little-endian
  integer; bit `k` of the stream is bit `k % 8` of byte `k / 8`.
- **Scale** `s` and **level** `s` are the same thing (0 = full resolution). A **tile** at scale
  `s` covers 256x256 samples of level `s`; a **codeblock** holds 128x128 coefficients per
  sub-band.
- `div_trunc` is integer division truncating toward zero; `>>` on signed values is an arithmetic
  shift (floor division by a power of two); `floor`/`ceil` are written explicitly.
- A *tag* `(GGGG,EEEE,len)` is 8 bytes: `u16 group, u16 element, u32 length`.
- "v1 sample A" (472 MB, 8 levels), "v1 sample B" (1.1 GB, 9 levels) and "v2 sample" (1.9 GB,
  9 levels) are the three real scans the numbers below were measured on.

## Detection

lamelle tries the readers in this order: a directory (DICOM series), MIRAX by its `.mrxs`, VSI by
its name, DICOM by its preamble, VMS, then iSyntax, then CZI, then KFB, then the TIFF family.

iSyntax: the first 256 bytes, decoded as (lossy) UTF-8, contain the string
`<DataObject ObjectType="DPUfsImport"`. The extension is not checked.

- v1 files start with `<?xml ...?>` followed by a newline and `<DataObject ObjectType="DPUfsImport">`.
- v2 files start directly with `<DataObject ObjectType="DPUfsImport">`.

Whether a file is v1 or v2 is decided after parsing, from `PIM_DP_UFS_INTERFACE_VERSION`
(see [Data model version](#data-model-version-and-compressor)), not from the extension.

## File structure

### Layout

```
+-------------------------------+  offset 0
| XML header (UTF-8 text)       |
+-------------------------------+
| 0x04 (end-of-header marker)   |  the FIRST 0x04 byte of the file, usually preceded by "\r\n"
+-------------------------------+  data_offset = eot_pos + 1
| v1: seektable item            |  tag (301D,2015,size) + size bytes
| v1: (FFFE,E0DD,0) (FFFE,E000,0)
| v2: (7FE0,0010,0xFFFFFFFF) (FFFE,E000,0)
| codeblock items               |  each: tag (FFFE,E000,len) + len payload bytes
+-------------------------------+
```

- The XML header ends at the first `0x04` byte (usually after CR LF); then come the seektable
  (when present) and the codeblocks. Readers should search only for the byte `0x04`: the XML
  text never contains it (it is ASCII plus base64), so the first `0x04` is the marker.
- Bytes before the marker: v1 `...</DataObject>\n\r\n\x04`, v2 `...</DataObject>\n\n\r\n\x04`.
  Some files have NUL bytes between the end of the XML and the marker; a parser should stop at
  the end of the root element and ignore anything up to `0x04`.
- XML header sizes: 11.5 MB (v1 sample A), 14.1 MB (v1 sample B), 5.0 MB (v2 sample).
- After the marker:
  - v1: `(301D,2015, 15729120)` = seektable (v1 sample A), then `(FFFE,E0DD,0)`, `(FFFE,E000,0)`,
    then per-codeblock items. The first codeblock payload is at `seektable_end + 24`.
  - v2: `(7FE0,0010,0xFFFFFFFF)` (DICOM Pixel Data, undefined length), `(FFFE,E000,0)`, then
    per-codeblock items. The item before a cluster's first block has `len` = that block's size
    (first cluster of the v2 sample: block sizes 606, 6, ...; item lengths 606, 6, ...).
- Every codeblock offset in the tables points at the **payload**, never at the item tag. The item
  stream does not need to be walked: all offsets come from the tables.

### XML grammar

Three element kinds:

- `<DataObject ObjectType="T"> ... </DataObject>`: a typed object (branch). A DataObject has no
  group/element of its own: it is identified by the Attribute that holds it.
- `<Attribute Name="N" Group="0xGGGG" Element="0xEEEE" PMSVR="VR">value</Attribute>`: a
  DICOM-like leaf. Attributes are always written in the order Name, Group, Element, PMSVR.
  Group/Element are hexadecimal with a `0x` prefix; v1 uses upper-case hex digits (`0x301D`),
  v2 lower-case (`0x301d`).
- If `PMSVR="IDataObjectArray"` the Attribute has children: one `<Array>` holding several
  `<DataObject>`.

Values are plain text. VRs seen:

| VR | Value |
|---|---|
| `IString` | text |
| `IStringArray` | space-separated double-quoted strings, e.g. `"1.8.6824" "20180906_R51"`; v2 escapes the quotes as `&quot;` (decode XML entities) |
| `IUInt16`, `IUInt32` | integer |
| `IUInt16Array`, `IInt32Array`, `IUInt32Array` | space-separated integers |
| `IDouble`, `IDoubleArray` | decimal number(s) |
| `IDataObjectArray` | `<Array>` of `<DataObject>` |

Large base64 values (block header table, cluster header table, JPEG images, ICC profile) are
megabytes long. A reader may decode the codeblock tables eagerly and remember only the byte range
of the JPEG/ICC text, decoding them on demand.

The meaning of an attribute is given by its name (equivalently its group/element) **and** by the
DataObject types that enclose it; dimension attributes are positional inside their arrays (see
below). Building a small DOM and querying it by path is enough.

### Object tree

Compact tree (only what matters; `[v1]` / `[v2]` mark version-specific nodes):

```
DataObject DPUfsImport                                        (root)
  PIM_DP_UFS_INTERFACE_VERSION (301D,1001) = "5.0" [v1] | "100.5" [v2]
  DICOM_MANUFACTURER (0008,0070), DICOM_MANUFACTURERS_MODEL_NAME (0008,1090),
  DICOM_DEVICE_SERIAL_NUMBER (0018,1000), DICOM_SOFTWARE_VERSIONS (0018,1020),
  DICOM_DATE_OF_LAST_CALIBRATION (0018,1200), DICOM_TIME_OF_LAST_CALIBRATION (0018,1201),
  DICOM_ACQUISITION_DATETIME (0008,002A), PIM_DP_UFS_BARCODE (301D,1002) [base64],
  PIIM_DP_SCANNER_RACK_NUMBER (101D,1007), ..._SLOT_NUMBER (101D,1008), ..._OPERATOR_ID (101D,1009),
  ..._CALIBRATION_STATUS (101D,100A), PIM_DP_SCANNER_RACK_PRIORITY (301D,1010)
  PIM_DP_SCANNED_IMAGES (301D,1003) IDataObjectArray
    Array
      DataObject DPScannedImage                               (one per image: WSI, LABELIMAGE, MACROIMAGE)
        PIM_DP_IMAGE_TYPE (301D,1004) = WSI | LABELIMAGE | MACROIMAGE
        PIM_DP_IMAGE_DATA (301D,1005) = base64 JPEG           (label/macro only)
        DICOM_DERIVATION_DESCRIPTION (0008,2111)              e.g. "PHILIPS UFS V1.8.6824 | Quality=2 | DWT=1 | Compressor=16"
        DICOM_LOSSY_IMAGE_COMPRESSION (0028,2110) = "01"
        DICOM_LOSSY_IMAGE_COMPRESSION_RATIO (0028,2112), ..._METHOD (0028,2114) = "PHILIPS_DP_1_0"
        UFS_IMAGE_PIXEL_TRANSFORMATION_METHOD (301D,2013) = "1"          [v1]
        UFS_IMAGE_BLOCK_HEADER_TABLE (301D,2014) = base64                [v1]
        UFS_IMAGE_BLOCK_HEADER_TEMPLATES (301D,2009) IDataObjectArray
          DataObject UFSImageBlockHeaderTemplate   (x N: 27 in v1 sample A, 30 in the v2 sample)
            UFS_IMAGE_DIMENSION_IN_BLOCK (301D,200C) "1 0 4" [v1] | UFS_IMAGE_DIMENSIONS_IN_BLOCK (301D,200C) "0 1 4" [v2]
            UFS_IMAGE_BLOCK_COMPRESSION_METHOD (301D,200F) = 16 [v1] | 19 [v2]
            UFS_IMAGE_DIMENSION_RANGES (301D,200A) -> 5 x UFSImageDimensionRange
              UFS_IMAGE_DIMENSION_RANGE (301D,200B) = "start step end"   (x, y, colour, scale, waveletcoef)
        UFS_IMAGE_GENERAL_HEADERS (301D,2000) IDataObjectArray
          DataObject UFSImageGeneralHeader
            UFS_IMAGE_NUMBER_OF_BLOCKS (301D,2001)
            UFS_IMAGE_DIMENSIONS_OVER_BLOCK (301D,2002)
            UFS_IMAGE_DIMENSIONS (301D,2003) -> 5 x UFSImageDimension
              UFS_IMAGE_DIMENSION_NAME (301D,2004) x | y | component | scale | waveletcoef
              UFS_IMAGE_DIMENSION_TYPE (301D,2005), UFS_IMAGE_DIMENSION_UNIT (301D,2006) = MicroMeter
              UFS_IMAGE_DIMENSION_SCALE_FACTOR (301D,2007) = mpp (x, y)
              UFS_IMAGE_DIMENSION_DISCRETE_VALUES_STRING (301D,2008)
                 component: "Y" "Co" "Cg";  waveletcoef: [v1] "LL" "LH" "HL" "HH", [v2] "HL" "LH" "HH" "LL"
              UFS_IMAGE_DIMENSION_ORIGIN (301D,2027)                     [v2]
            UFS_IMAGE_DIMENSION_RANGES (301D,200A) -> 5 x range (x, y, component, scale, waveletcoef)
            UFS_IMAGE_DIMENSIONS_OVER_CLUSTER (301D,2017)                [v2]
            UFS_IMAGE_PIXEL_TRANSFORM_METHOD (301D,2029) = "legall53"    [v2]
        UFS_IMAGE_CLUSTER_HEADER_TEMPLATES (301D,2016)                   [v2] -> UFSImageClusterHeaderTemplate x 3
            UFS_IMAGE_DIMENSION_RANGES -> 5 ranges (base values)
            UFS_IMAGE_BLOCK_HEADERS (301D,200D) -> UFSImageBlockHeader x (63 | 66 = 21*3 | 22*3)
              UFS_IMAGE_BLOCK_COORDINATE (301D,200E) = "dx dy d2 d3 [d4]"
              UFS_IMAGE_BLOCK_HEADER_TEMPLATE_ID (301D,2012)
            UFS_IMAGE_DIMENSIONS_IN_CLUSTER (301D,2021) = "0 1 3 2" | "0 1 3 4 2"
        UFS_IMAGE_CLUSTER_HEADER_TABLE (301D,201F) = base64              [v2]
        UFS_IMAGE_VALID_DATA_ENVELOPES (301D,2023)                       [v2] -> UFSImageValidDataEnvelope
            UFS_IMAGE_OPP_EXTREME_VERTICES (301D,2024) -> UFSImageOppExtremeVertex
              UFS_IMAGE_OPP_EXTREME_VERTEX (301D,2025) = "a b"
            UFS_IMAGE_VALID_ENVELOPE_DIMENSIONS (301D,2026) = "0 1"
        DP_COLOR_MANAGEMENT (301D,1013) -> DPColorManagement
            DICOM_ICCPROFILE (0028,2000) = base64 ICC
        DP_IMAGE_POST_PROCESSING (301D,1014) -> DPImagePostProcessing (sharpness, CLAHE: informational)
        DP_WAVELET_QUANTIZER_SETTINGS_PER_COLOR (301D,1019) / ..._PER_LEVEL (301D,101A)
            DP_WAVELET_QUANTIZER (301D,101B), DP_WAVELET_DEADZONE (301D,101C)
```

Notes:

- `DICOM_DERIVATION_DESCRIPTION`, the lossy compression fields and the image data are per image.
- The quantizer settings are informational: the codeblocks hold the coefficients as they enter
  the inverse transform, and no dequantisation step exists. Decoding without them is
  Philips-SDK-exact.

### Images

Each `DataObject ObjectType="DPScannedImage"` in `PIM_DP_SCANNED_IMAGES` is one image (index =
order of appearance). `PIM_DP_IMAGE_TYPE` is `WSI`, `LABELIMAGE` or `MACROIMAGE`. The v1 samples
have image 0 = WSI, 1 = LABELIMAGE, 2 = MACROIMAGE; the v2 sample has only a WSI image (no label,
macro, barcode or ICC profile). Readers must look the WSI up by type, not assume index 0.

### Dimension ranges

`UFS_IMAGE_DIMENSION_RANGE` = `start step end` (three integers):

```
numsteps = div_trunc((end + step) - start, step != 0 ? step : 1)
```

The ranges of a `UFS_IMAGE_DIMENSION_RANGES` array are positional: index 0 = x, 1 = y,
2 = colour/component, 3 = scale, 4 = waveletcoef.

Inside a **UFSImageBlockHeaderTemplate**:

| idx | dimension | value used |
|---|---|---|
| 0 | x | `block_width = numsteps` |
| 1 | y | `block_height = numsteps` |
| 2 | colour | `color = start` (0 = Y, 1 = Co, 2 = Cg) |
| 3 | scale | `scale = start` |
| 4 | waveletcoef | `start == 0` -> LL (1 plane), else H (3 planes: HL, LH, HH) |

v1: `x = "0 8 1016"` for a scale-2 template (step `2^(scale+1)`, 128 steps), `"0 4 508"` at
scale 1, `"0 2 254"` at scale 0; waveletcoef `"1 1 3"` = H, `"0 0 0"` = LL. v2 uses `"0 2 254"`,
`"0 16 2032"`, `"0 32 4064"`, ... (also 128 steps). The codeblock size is **128 x 128** in every
known file; it is taken from template 0. Tile size = 2 x codeblock = **256 x 256**. Template
count = 3 colours x levels + 3 LL templates (27 = 3 x 8 + 3 in v1 sample A; 30 = 3 x 9 + 3 in the
v2 sample).

Inside the **UFSImageGeneralHeader** of the WSI image:

| idx | dimension | value used |
|---|---|---|
| 0 | x | `offset_x = start`, `width_including_padding = numsteps` |
| 1 | y | `offset_y = start`, `height_including_padding = numsteps` |
| 2 | component | always `"0 1 2"` (3 channels) |
| 3 | scale | `level_count = numsteps`, `max_scale = level_count - 1` |
| 4 | waveletcoef | always 4 values |

```
level0_padding = (3 << level_count) - 3          // = 3 * (2^n - 1); 3 samples of padding per level
width  = width_including_padding  - 2 * level0_padding
height = height_including_padding - 2 * level0_padding
```

| Sample | x range | y range | scale range | offset | padded size | levels | padding | image |
|---|---|---|---|---|---|---|---|---|
| v1 sample A | `13531 1 52442` | `22053 1 96804` | `0 1 7` | (13531, 22053) | 38912 x 74752 | 8 | 765 | 37382 x 73222 |
| v1 sample B | `4502 1 166293` | `4848 1 99055` | `0 1 8` | (4502, 4848) | | 9 | 1533 | |
| v2 sample | `0 1 175063` | `0 1 74176` | `0 1 8` | (0, 0) | 175064 x 74177 | 9 | 1533 | 171998 x 71111 |

**mpp**: `UFS_IMAGE_DIMENSION_SCALE_FACTOR` of dimensions 0 (x) and 1 (y) of the general
header's `UFS_IMAGE_DIMENSIONS`, unit `UFS_IMAGE_DIMENSION_UNIT` = `MicroMeter`. A value `<= 0`
means unknown. Seen: 0.25 (v1 samples), 0.248192 (v2 sample).

**Number of blocks**: `UFS_IMAGE_NUMBER_OF_BLOCKS`. v1: exactly the number of codeblocks present
(173421 in v1 sample A = entries of the block header table = non-empty seektable entries). v2: the
size of the full padded grid (1572876 = 3 x (all tiles of all levels + top LL tiles)), far more
than present (385764). Do not allocate per `NUMBER_OF_BLOCKS` in v2.

### Data model version and compressor

- `PIM_DP_UFS_INTERFACE_VERSION` is `"major.minor"`: `major < 100` (5 in practice) = iSyntax v1
  (`.isyntax`), `major >= 100` = iSyntax v2 (`.i2syntax`). v1 locates codeblocks with the block
  header table and seektable, v2 with the cluster table.
- `UFS_IMAGE_BLOCK_COMPRESSION_METHOD` (per template; all equal): `16` = Hulsken **version 1**,
  `19` = Hulsken **version 2**. Any other value is not decodable with this spec.

### Codeblock coordinates (v1 and v2)

Every codeblock has `(x, y, color, scale, coefficient)`:

- `x, y`: position in **level-0 pixels of the padded image, plus `offset_x / offset_y`** (the
  offset is 0 in v2). `x_adjusted = x - offset_x`, `y_adjusted = y - offset_y`.
- `color`: 0 = Y, 1 = Co, 2 = Cg.
- `scale`: `0..=max_scale`.
- `coefficient`: **0 = LL** (one 128x128 plane), **1 = H** (three planes HL, LH, HH).

Codeblock -> tile:

```
first_valid_coef_pixel(s) = (3 << s) - 2          // 1, 4, 10, 22, 46, 94, 190, 382, 766, ...
first_valid_ll_pixel(s)   = first_valid_coef_pixel(s) + (1 << s)
origin  = coefficient == 0 ? first_valid_ll_pixel(scale) : first_valid_coef_pixel(scale)
block_x = div_trunc(x_adjusted - origin, 256 << scale)
block_y = div_trunc(y_adjusted - origin, 256 << scale)
```

`(scale, block_x, block_y)` is the tile index ([Levels and geometry](#levels-and-geometry)).
Example, first table entry of v1 sample A: `x=13541, y=22063, color 0, scale 2, coef 1` ->
`x_adjusted = 10 = first_valid_coef_pixel(2)` -> tile (2, 0, 0).

v2 coordinates (cluster origin + template offset) come out **one pixel larger** than this formula
expects (cluster `x = 1025`, block offset `+10` -> `1035 - 10 = 1025 = 1024 + 1`); the truncating
division absorbs it. Use the same truncating division and do not assert divisibility.

Interpretation (consistent with the transform below): at scale `s` the H coefficient `n` sits on
padded level-0 position `first_valid_coef_pixel(s) + n * 2^(s+1)` and the LL coefficient `n` (a
sample of level `s+1`) on `first_valid_ll_pixel(s) + n * 2^(s+1)`, one level-`s` sample later (the
odd phase of the 5/3 lifting).

### v1: block header table `UFS_IMAGE_BLOCK_HEADER_TABLE (301D,2014)`

Base64 text (standard alphabet, `=` padding; characters outside the alphabet are skipped; a
trailing `/` artefact may follow the data and is dropped). Decoded:

```
u32 table_size                               // = decoded_len - 4 (8324208 in v1 sample A)
repeat table_size / entry_size:
  tag (FFFE,E000, seq_size)                  // 8 bytes
  tag (301D,200E, 20)  u32 x, y, color, scale, coefficient      // UFS_IMAGE_BLOCK_COORDINATE
  [full form only]
  tag (301D,2010, 8)   u64 block_data_offset                    // absolute file offset of the payload
  tag (301D,2011, 8)   u64 block_size
  tag (301D,2012, 4)   u32 block_header_template_id
```

- `seq_size == 40`: **partial** entries of 48 bytes (no offset/size: they are in the seektable).
  `seq_size == 72`: **full** entries of 80 bytes. `table_size % entry_size != 0` is invalid.
- Field byte positions in an entry: coordinates at +16 (five `u32`); full form: offset at +44,
  size at +60, template id at +76.
- Both v1 samples use the partial form (173421 entries in sample A). The full form is defined but
  no sample was available.
- Table order is chunk by chunk ([Chunks and clusters](#chunks-v1-and-clusters-v2)). First
  entries of v1 sample A: `(13541,22063,0,2,1)`, `(13535,22057,0,1,1)`, `(14047,22057,0,1,1)`,
  `(13535,22569,0,1,1)`, `(14047,22569,0,1,1)`, `(13532,22054,0,0,1)`, `(13788,22054,0,0,1)`, ...

### v1: seektable

At `data_offset`:

```
tag (301D,2015, seektable_size)              // name unknown; size may be 0xFFFFFFFF (undefined)
entries[seektable_size / 40]:                // entry i at data_offset + 8 + 40 * i
  tag (FFFE,E000, 32)
  tag (301D,2010, 8)  u64 block_data_offset  // at +16 in the entry
  tag (301D,2011, 8)  u64 block_size         // at +32 in the entry
```

- If the size is undefined, the entry count is that of the full grid (40 bytes per entry).
- There is an entry for **every possible codeblock of the padded grid**; absent codeblocks have
  offset 0 and size 0. v1 sample A: 393228 entries, 173421 non-zero; v1 sample B: 1572876 entries.
- Index of a codeblock (`block_id`), from its decoded tile index:

```
tile_count(s)   = grid_w(s) * grid_h(s)                 // full padded grid, see Levels and geometry
H_total         = sum_{s=0..max_scale} tile_count(s)
LL_total        = tile_count(max_scale)
per_color       = H_total + LL_total
base            = sum_{s < (coef == 0 ? scale + 1 : scale)} tile_count(s)   // LL blocks follow all H blocks
block_id        = base + block_y * grid_w(scale) + block_x + color * per_color
```

  v1 sample A: `per_color = 131070 + 6`, `3 * 131076 = 393228` = the entry count.
- The payload is `block_size` bytes at the absolute `block_data_offset`. In v1 sample A, 80954 of
  173421 codeblocks are 8 bytes or less (empty, all-zero coefficients); the largest is 49312 bytes.
- The seektable is 16 MB (v1 sample A) to 63 MB (v1 sample B); it is only needed at open.

### v2: cluster header templates

Each `UFSImageClusterHeaderTemplate` (index = order of appearance = template id) holds:

- 5 dimension ranges: the **base** values are the `start` of each (x, y, colour, scale,
  waveletcoef).
- `UFS_IMAGE_BLOCK_HEADERS`: one `UFSImageBlockHeader` per codeblock of the cluster, in cluster
  order, each with `UFS_IMAGE_BLOCK_COORDINATE` = up to 5 raw integers and a block template id.
- `UFS_IMAGE_DIMENSIONS_IN_CLUSTER`: which dimension each raw integer adds to, as indices into
  `[x, y, colour, scale, waveletcoef]`. Its element is `0x2021` in files.

```
for each block header j:
  rel = [base_x, base_y, base_color, base_scale, base_wcoef]
  for d in 0..len(raw[j]): rel[dimension_order[d]] += raw[j][d]
  // v2 waveletcoef values are "HL" "LH" "HH" "LL": index 3 = LL
  coefficient = rel.wcoef == 3 ? 0 /*LL*/ : 1 /*H*/
```

v2 sample, template 0: ranges `x "1 2 1023"`, `y "1 2 1023"`, `colour "0 1 2"`, `scale "0 1 2"`,
`wcoef "0 1 2"`; order `0 1 3 2` (x, y, scale, colour); first headers `9 9 2 0` (x = 10, y = 10,
scale 2, colour 0), `3 3 1 0`, `515 3 1 0`, `3 515 1 0`, `515 515 1 0` (scale 1), `0 0 0 0`,
`256 0 0 0`, ... (scale 0). Template 2 has order `0 1 3 4 2` and includes LL entries (the top
chunk). No format limit is known on the number of templates, blocks per template, envelopes or
vertices.

### v2: cluster header table `UFS_IMAGE_CLUSTER_HEADER_TABLE (301D,201F)`

Base64 like the v1 table. Decoded:

```
u32 table_size                                   // = decoded_len - 4 (3624936 in the v2 sample)
repeat until end:
  tag (FFFE,E000, cluster_len)                   // next cluster at pos + 8 + cluster_len
  tag (301D,2019, 4*k)   u32 x, y [, scale]      // cluster coordinates; k = 3 in files (scale = template base scale)
  tag (301D,201A, 4)     u32 cluster_header_template_id
  tag (301D,201B, 8)     u64 cluster_data_offset // absolute
  tag (301D,201C, 8)     u64 cluster_size
  tag (301D,201D, 4*m)   u32 block_offset[m]     // relative to cluster_data_offset
  tag (301D,201E, 4*m)   u32 block_size[m]       // m = blocks of the template (21*3, 22*3, ...)
```

- Codeblock `j` of a cluster: `x = cluster_x + rel[j].x`, `y = cluster_y + rel[j].y`,
  colour/scale/coefficient from `rel[j]`, payload at `cluster_data_offset + block_offset[j]`,
  `block_size[j]` bytes.
- v2 sample: 6123 clusters, 385764 codeblocks. First cluster: coordinates `(1025, 50177, 0)`,
  template 0, data offset 4999210, size 6314, 63 blocks; block offsets `8, 622, 636, 650, 743, ...`
  (each skips the 8-byte item tag of its block), sizes `606, 6, 6, 85, 1577, ...`.
- A cluster whose items end past `pos + 8 + cluster_len` is an error.
- Empty v2 codeblocks are 6 bytes (`<= 8` -> all-zero block).

### Chunks (v1) and clusters (v2)

A chunk (v1) or cluster (v2) is a contiguous byte range holding, **for each colour in order Y,
Co, Cg**, the codeblocks of one tile at a "chunk scale" `C` and of its descendants down two
scales:

```
per colour: [H(C, X, Y)]                                    1 block
            [H(C-1, 2X+i, 2Y+j)  for j in 0..2, i in 0..2]  4 blocks, row-major
            [H(C-2, 4X+i, 4Y+j)  for j in 0..4, i in 0..4]  16 blocks, row-major
            [LL(C, X, Y)]                                    top chunks only (C == max_scale)
```

- Non-top chunks: `C` with `(C + 1) % 3 == 0` (2, 5, 8, ...), 21 blocks per colour.
- Top chunks (`C = max_scale`): `max_scale % 3 == 0` -> 1 H block per colour, `== 1` -> 1 + 4,
  `== 2` -> 1 + 4 + 16, plus 1 LL. E.g. max_scale 7 -> 6 per colour (scales 7, 6, then LL);
  max_scale 8 -> 22 (scale 8, 4 x scale 7, 16 x scale 6, LL 8).
- Index of the H codeblock of tile `(s, x, y)` inside its chunk:

```
d = C - s                       // 0, 1 or 2
k = d == 0 ? 0
  : d == 1 ? 1 + (y % 2) * 2 + (x % 2)
  :          5 + (y % 4) * 4 + (x % 4)
index(color) = chunk_first + k + color * blocks_per_color
LL (top chunk only): chunk_first + (blocks_per_color - 1) + color * blocks_per_color
```

- A chunk's byte range runs from its first block's offset to the end of its last block (v2 also
  stores `cluster_size`). One read of a chunk gives 21 tiles x 3 colours over 3 scales.
- Relying on table order to link codeblocks to tiles is fragile (v2 clusters in particular);
  indexing codeblocks by their decoded `(scale, block_x, block_y, color, coefficient)` is robust
  and is what lamelle does.

A tile **exists** iff codeblocks map to it. Tiles that do not exist are background.

## Levels and geometry

### Constants

| Name | Value |
|---|---|
| codeblock size | 128 x 128 (template 0; every known file) |
| tile size | 256 x 256 |
| padding per level | 3 samples |
| levels | `n = level_count` = numsteps of the general header's scale range (8 or 9 in the samples) |

### Tile grids

```
n = level_count
level0_padding = (3 << n) - 3
grid_w(0) = ceil(width_including_padding  / (128 << n)) << (n - 1)    // tiles at level 0
grid_h(0) = ceil(height_including_padding / (128 << n)) << (n - 1)
grid_w(s) = grid_w(0) >> s ;  grid_h(s) = grid_h(0) >> s
tile_count(s) = grid_w(s) * grid_h(s)
downsample(s) = 2^s ;  mpp(s) = mpp * 2^s
```

The grid is the padded image rounded up to a whole number of top-level tiles (a power-of-two
grid): most grid tiles do not exist. v1 sample A: 256 x 384 at level 0 (131070 tiles over 8
levels); v1 sample B and the v2 sample: 768 x 512 (524286 tiles over 9 levels), of which only
about 70k exist.

Sample `p` (0..255) of tile `tx` at level `s` is **tile-grid sample** `g = 256 * tx + p` of
level `s`.

### Per-level origin and the API offset

The tile grid of level `s` starts `origin_offset(s)` level-0 pixels into the padded image:

```
origin_offset(0) = 0
origin_offset(s) = first_valid_coef_pixel(s - 1) = (3 << (s - 1)) - 2      // 1, 4, 10, 22, 46, 94, 190, 382
```

Unpadded level-`s` pixel `X` is tile-grid sample `g` of level `s`:

```
offset(s) = (level0_padding - origin_offset(s)) >> s        // floor
g = X + offset(s)
```

Closed form with `n` levels: `offset(0) = 3 * 2^n - 3`, `offset(s) = 3 * 2^(n-s) - 2` for
`s >= 1`. Equivalently, tile-grid sample `g` of level `s` is centred on padded level-0 position
`g * 2^s + 2^(s+1) - 2`, and level-`s` pixel `X` (`s >= 1`) has its 5/3 low-pass centre on
level-0 image pixel `2^s * X + 1`; `origin_offset` is half a level-`s` pixel before that centre,
and the floor in `offset(s)` makes both views agree.

`offset(s) = level0_padding >> s` is a tempting but wrong simplification: equal for `s <= 1`,
one pixel too large for every `s >= 2` (a 1-pixel drift against the Philips SDK from level 2 on).
Bilinear resampling to "fix" the placement is also wrong: placement is integer.

### Valid range per level (the Philips SDK view)

The Philips SDK reports, per level, a **valid range** smaller than `width >> s`:

```
start(0) = 0, end_x(0) = width - 1, end_y(0) = height - 1
per level step:  start = (start + 1) / 2 + 1        // = ceil(start / 2) + 1 -> 0, 1, 2, 2, 2, ...
                 end   = end / 2 - 1                 // floor, and >= 0
dims(s) = (end_x - start + 1, end_y - start + 1)
```

- All `n` scales are levels `0..n-1`, downsample `2^s`, level-0 mpp = header mpp.
- Level pixel 0 is SDK pixel `start(s)`, so the API -> tile-grid offset is
  `offset(s) + start(s)`.
- A region read places each tile at integer position `256 * tx - (offset(s) + start(s))` and
  copies it without resampling; regions with no tile are background.

v1 sample A (n = 8, padding 765, image 37382 x 73222):

| L | origin_offset | offset(s) | `padding >> s` (wrong) | start | level dims | API -> grid offset | grid tiles |
|---|---|---|---|---|---|---|---|
| 0 | 0 | 765 | 765 | 0 | 37382 x 73222 | 765 | 256 x 384 |
| 1 | 1 | 382 | 382 | 1 | 18689 x 36609 | 383 | 128 x 192 |
| 2 | 4 | 190 | 191 | 2 | 9342 x 18302 | 192 | 64 x 96 |
| 3 | 10 | 94 | 95 | 2 | 4669 x 9149 | 96 | 32 x 48 |
| 4 | 22 | 46 | 47 | 2 | 2333 x 4573 | 48 | 16 x 24 |
| 5 | 46 | 22 | 23 | 2 | 1165 x 2285 | 24 | 8 x 12 |
| 6 | 94 | 10 | 11 | 2 | 581 x 1141 | 12 | 4 x 6 |
| 7 | 190 | 4 | 5 | 2 | 289 x 569 | 6 | 2 x 3 |

v2 sample (n = 9, padding 1533, image 171998 x 71111): `offset(s)` 1533, 766, 382, 190, 94, 46,
22, 10, 4; `start(s)` 0, 1, 2, 2, ...; level dims 171998x71111, 85997x35554, 42996x17775,
21496x8886, 10746x4441, 5371x2219, 2684x1108, 1340x552, 668x274.

### Valid-data envelopes

- v2: `UFS_IMAGE_VALID_DATA_ENVELOPES` holds polygons; each `UFS_IMAGE_OPP_EXTREME_VERTEX` = `"a b"`
  = (x, y) in **padded level-0 pixels** (subtract `level0_padding`). The polygons are orthogonal,
  given by their vertex set; pixels run from the minimum up to the maximum, excluded. v2 sample:
  4 envelopes, 130 vertices (e.g. `1535 51168`, `1535 66142`, `5535 21041`, ...).
- v1: no envelopes. The SDK equivalent is the bounding box of every 4-connected group of existing
  level-0 tiles, `tile * 256 - padding`, clipped to the image.
- Per level, every edge erodes like the valid range: a start edge `v -> ceil(v / 2) + 1`, an end
  edge (last pixel included) `v -> floor(v / 2) - 1`, per level step; the result is then cut into
  rectangles and shifted by `-start(s)`.

## Pixel data

Decoding a level region = (1) Hulsken-decode the codeblocks it depends on, (2) inverse 5/3
synthesis from the top scale down to the level, (3) YCoCg-R -> RGB.

### Hulsken codec: interface

Background: B. Hulsken, *Fast Compression Method for Medical Images on the Web*.

```
decode(compressed, w = 128, h = 128, coefficient: 0 | 1, version: 1 | 2) -> planes
  coeff_count = coefficient == 1 ? 3 : 1
  output: coeff_count planes of w*h i16, row-major; for H: plane 0 = HL, 1 = LH, 2 = HH
```

`version` is the Hulsken version (1 for compressor 16, 2 for compressor 19). Coefficients are
16-bit sign-magnitude words.

### Bit reader and empty blocks

- `peek(pos) = read_u64_le(buf[pos / 8 ..]) >> (pos % 8)` gives at least 57 valid bits. Peeks
  read up to 7 bytes past the end of the block; pad the block with zero bytes (or return zeros
  past the end).
- `if compressed.len() <= 8`: all planes are zero (an empty codeblock).
- `total_bits = compressed.len() * 8`.

### Header (byte aligned)

```
pos = 0 (bits)
v1:  serialized_length = u32 at byte 0;  pos = 32
     bitmask[c] = 0xFFFF for every c (may be replaced, see "v1 trailing bitmasks")
v2:  bitmask[c] = u16 at bytes 2c..2c+2, c < coeff_count;  pos = 16 * coeff_count
     total_mask_bits = sum popcount(bitmask[c])
     serialized_length = total_mask_bits * (w * h / 8)
check: serialized_length <= 2 * coeff_count * w * h * 2, else the block is corrupt
zerorun_symbol    = u8 at byte pos / 8; pos += 8
zero_counter_size = u8 (a bit count); pos += 8
```

`serialized_length` is the length in bytes of the run-expanded symbol stream: all stored
bitplanes, plus in v1 possibly `2 * coeff_count` trailing bitmask bytes.

### v2 bitplane pointer table (skipped)

```
agg = OR of bitmask[c]
n_ptr = popcount(agg)
ptr_bits = floor(log2(serialized_length)) + 5
pos += (n_ptr - 1) * ptr_bits              // bitplane offsets; not needed to decode
```

`serialized_length` is a multiple of 2048 here, so `floor(log2)` is `31 - leading_zeros` of a
`u32`. If every mask is 0 (`serialized_length == 0`, `n_ptr == 0`), nothing is read.

### Huffman table

The tree follows immediately, bit-packed, serialised depth-first, left (0) before right (1). Each
leaf is written as `k` `0` bits (descend `k` levels to the left from the current node), one `1`
bit (leaf marker), then the 8-bit symbol (LSB-first). Code bit `d` is the branch taken at depth
`d`; bit 0 of a code is the first bit read from the message.

```
code: u32 = 0; size: u32 = 0
loop {
    if pos >= total_bits { error }
    while bit(pos) == 0 { pos += 1; size += 1 }          // descend
    pos += 1                                             // the '1' leaf marker
    sym = bits(pos, 8) as u8; pos += 8
    table[sym] = (code, size)                            // size 0 only for a one-leaf tree
    if size == 0 { break }                               // the root is a leaf
    // next leaf: go up to the deepest left (0) branch, take its right sibling
    hb = 1 << (size - 1)
    while code & hb != 0 {
        size -= 1
        if size == 0 { break }
        code &= hb - 1
        hb >>= 1
    }
    if size == 0 { break }                               // every branch taken: tree complete
    code |= hb
}
```

- A message code matches when `peek & ((1 << size) - 1) == code`.
- Code lengths fit in 16 bits in all observed files.
- **One-leaf tree**: the only symbol has `size == 0`; every decoded symbol then consumes exactly
  **1 bit**, whatever its value.

### Message: symbols with zero-run escapes

`zr_code, zr_len = table[zerorun_symbol]`, `zr_len = max(zr_len, 1)`,
`cmask = (1 << zero_counter_size) - 1`, `plus = version == 2 ? 1 : 0` (v2 stores the run length
minus one).

```
out = [0u8; serialized_length]; n = 0                 // n may overshoot serialized_length
while pos < total_bits && n < serialized_length {
    (sym, len) = decode(peek(pos)); len = max(len, 1)
    pos += len
    if sym != zerorun_symbol { out[n] = sym; n += 1; continue }
    count = peek(pos) & cmask; pos += zero_counter_size
    if count == 0 { out[n] = sym; n += 1; continue }   // escaped literal zerorun_symbol
    actual = count + plus
    if n + actual >= serialized_length || pos >= total_bits {
        n += actual; break                             // zeros up to the end
    }
    loop {                                             // consecutive zero-run symbols extend the counter
        p = peek(pos)
        if (p & ((1 << zr_len) - 1)) != zr_code { actual = count + plus; break }
        count = (count << zero_counter_size) | ((p >> zr_len) & cmask)
        pos += zr_len + zero_counter_size
        actual = count + plus
        if n + actual >= serialized_length || pos >= total_bits { break }
    }
    n += actual                                        // zeros (out is pre-zeroed)
}
// valid data: n == serialized_length. In v2, n < serialized_length is a cut or damaged codeblock
```

- Continuation symbols never act as escapes: a zero continuation counter just shifts.
- `count` can in theory exceed 32 bits (each continuation adds `zero_counter_size` bits): use 64
  bits and saturate.

### v1 trailing bitmasks

`bpp = w * h / 8 = 2048` bytes per bitplane.

```
if version == 1:
    extra = (n * 8) % (w * h)
    if extra > 0:                                  // deduce coeff_count (no-op on consistent data)
        if coeff_count != 1 && extra == 16 { coeff_count = 1 }
        else if coeff_count != 3 && extra == 48 { coeff_count = 3 }
    if n < 16 * coeff_count * bpp:                 // some bitplanes are absent
        bitmask[c] = u16 at out[n - 2*coeff_count + 2c]   for c < coeff_count
        total_mask_bits = sum popcount(bitmask[c])
        (expect n == total_mask_bits * bpp + 2 * coeff_count)
    else:
        total_mask_bits = 16 * coeff_count         // all planes present, masks 0xFFFF
```

### Bitplane order and unpacking

`total_mask_bits` bitplanes of `bpp` bytes follow each other in `out` (plane `p` at
`out[p * bpp ..]`). Each plane is assigned to `(coefficient c, target bit t)` of a 16-bit
**sign-magnitude** word (bit 15 = sign, bits 0..14 = magnitude):

```
v1 (coefficient-major; mask bit b: 0 = sign, b >= 1 = magnitude bit b-1; sign first, then lsb..msb):
    for c in 0..coeff_count: for b in 0..16 ascending: if bitmask[c] & (1 << b):
        next plane -> (c, t = b == 0 ? 15 : b - 1)
v2 (bit-major, coefficients interleaved; sign first, then msb..lsb):
    for b in 0..16: for c in 0..coeff_count: if bitmask[c] & (1 << b):
        next plane -> (c, t = 15 - b)
```

Unpacking (sample `i` takes bit `i % 8` of byte `i / 8`, LSB-first):

```
raw[c][8j + k] |= ((plane[j] >> k) & 1) << t      for j in 0..bpp, k in 0..8
```

The multiply trick `bswap64(((0x8040201008040201 * b) & 0x8080808080808080) >> 7)` spreads byte
`b` into eight 0/1 bytes in the same order.

### Sample order: 4x4 blocks

The `w * h` samples of a plane come in groups of 16 = 4x4 blocks, blocks in raster order, samples
inside a block in raster order (a plain raster, not a snake order):

```
for g in 0..(w*h/16):
    bx = (g % (w/4)) * 4;  by = (g / (w/4)) * 4
    for r in 0..4: for q in 0..4:
        plane_out[(by + r) * w + bx + q] = raw[g*16 + r*4 + q]
```

Planes of coefficients with `bitmask[c] == 0` are all zero.

### Sign-magnitude to two's complement

```
v = (x & 0x8000) != 0 ? -((x & 0x7FFF) as i16) : x as i16       // 0x8000 ("-0") -> 0
```

### Inverse wavelet transform

LeGall **5/3 reversible integer lifting** (the v2 header says
`UFS_IMAGE_PIXEL_TRANSFORM_METHOD = legall53`), **one decomposition level per scale**, separable:
**all rows first (horizontal), then all columns (vertical)**. Because the integer lifting rounds,
the order matters.

**Coefficient planes.** For scale `s` and colour `c`, the four sub-bands form global planes
indexed by coefficient `(mx, my)`: coefficient `m` of tile `t` is index `128 * t + m`. The LL
plane at scale `s` is the samples of scale `s + 1` (same index: LL coefficient `i` = tile-grid
sample `i` of level `s + 1`), or at the top scale the stored LL codeblocks. HL is horizontally
high / vertically low, LH horizontally low / vertically high.

**Cells without data.** A cell (the 128x128 coefficients of one tile at one scale) is replaced by
fixed values when:

- the tile does not exist at scale `s` (or is outside the grid): LL = `(255, 0, 0)` for (Y, Co,
  Cg), H = 0;
- the tile exists but its parent tile `(s + 1, tx / 2, ty / 2)` does not (`s < max_scale`):
  LL = `(255, 0, 0)`; its H come from the file;
- at the top scale, a missing LL codeblock: LL = `(255, 0, 0)`; a missing H codeblock: 0.

So missing data is "Y LL 255, Co/Cg LL 0, all H 0" (white).

**1-D synthesis**, in sample coordinates: low coefficient `L[m]` sits on sample `2m + 2`, high
coefficient `H[m]` on sample `2m + 1`:

```
// 1. undo update -> even samples
X[2m + 2] = L[m] - ((H[m] + H[m + 1] + 2) >> 2)
// 2. undo predict -> odd samples
X[2m + 1] = H[m] + ((X[2m] + X[2m + 2]) >> 1)
```

(`>>` = arithmetic shift = floor division.) Sample `g` thus depends on coefficients
`floor((g - 2) / 2) ..= floor((g + 1) / 2)` (L and H), so the samples of a tile depend on a
margin of the neighbouring cells.

**2-D**: for each coefficient row `my`, synthesise horizontally `(LL, HL)` -> the vertically-low
row and `(LH, HH)` -> the vertically-high row; then synthesise every column vertically from those
two. Values are stored as **i16** between passes (computed in at least 32 bits, truncated to i16 on
store); 16-bit overflow, which would make 16-bit-wrapping and 32-bit arithmetic differ, does not
occur for 8-bit imagery (LL about 0..255, small H).

**Per-tile formulation** (equivalent; gives the same values).
Constants: `B = 128`, margin `PAD = 4`, quadrant side `Q = B + 2*PAD = 136`, buffer side
`W = 2Q = 272`, first valid sample `7`. For tile `T = (s, tx, ty)` and colour `c`:

```
buf = [i16; 272 * 272] filled with 0
if c == 0: buf[r][q] = 255 for r < 136, q < 136          // LL quadrant of Y = white
quadrant origins (row, col): LL (0,0), HL (0,136), LH (136,0), HH (136,136)
for dy in -1..=1, dx in -1..=1:
    n = tile (s, tx+dx, ty+dy)
    skip if n is outside the level grid
    skip if n != T and n does not exist
    for sub in [LL, HL, LH, HH]:
        src = cell of n for sub (substituted as above when missing)
        rows: dy = -1: src rows B-4..B  -> dst rows 0..4
              dy =  0: src rows 0..B    -> dst rows 4..4+B
              dy = +1: src rows 0..4    -> dst rows 4+B..Q
        cols: the same with dx
        copy src[rows][cols] into quadrant(sub)[dst rows][dst cols]
synthesise 2-D on buf with N = 136 per band: all 272 rows, then all 272 columns
```

On a buffer of `2N` values `x[0..N] = L`, `x[N..2N] = H`, the 1-D step is, with symmetric
extension at the buffer edges (`H[N] = H[N-1]`, `X[-1] = X[1]`):

```
for n in 0..N-1: X[2n+1] = L[n] - ((H[n] + H[n+1] + 2) >> 2)
                 X[2N-1] = L[N-1] - ((H[N-1] + 1) >> 1)
X[0] = H[0] + X[1]
for n in 1..N:   X[2n] = H[n] + ((X[2n-1] + X[2n+1]) >> 1)
```

Low-pass samples land on **odd** buffer positions, high-pass on **even** ones (buffer position
`j` = tile-grid sample `256 * tile + j - 7`). The valid 256x256 region is `buf[7..263][7..263]`;
the edge extension never reaches it.

- The pixels of tile `T` (level `s`) are that region, per colour.
- The LL of the four children at scale `s - 1` are its four 128x128 quadrants:
  `child(2tx+i, 2ty+j).LL[c] = buf[7 + 128j .. 7 + 128j + 128][7 + 128i .. 7 + 128i + 128]`.
  Children receive the raw synthesised values (no absolute value, no clamp).
- At the top scale the LL comes from the tile's LL codeblock; it is the conceptual level
  `max_scale + 1`, never displayed.

The reconstruction of tile `(s, x, y)` thus needs the H codeblocks of its 3x3 neighbourhood at
scale `s` and the LL of the same neighbourhood, i.e. the reconstructed parents `(s + 1, nx / 2,
ny / 2)` (at most 2x2 distinct), recursively up to `max_scale`. A child's LL depends only on its
parent's reconstruction, so memoising per tile, or synthesising arbitrary windows top-down as in
the global formulation, gives identical values.

### Colour: YCoCg-R to RGB

Per sample, from the three synthesised channels (i16):

1. **Y = |Y|** (`-32768 -> 0`). Co and Cg are signed.
2. Inverse YCoCg-R with **floor** halving and clamping to `0..255` on **both** ends:

```
tmp = Y - (Cg >> 1)
G   = tmp + Cg
B   = tmp - (Co >> 1)
R   = B + Co
r, g, b = clamp(R, 0, 255), clamp(G, 0, 255), clamp(B, 0, 255)
```

Halving by truncation toward zero (`Cg / 2`) or clamping only the top (negative values wrapping to
bright pixels) gives wrong pixels: 8k-55k of 65536 pixels per tile differ. 16-bit intermediate
arithmetic differs from 32-bit only if `|Y| + |Co| + |Cg|` overflows i16, which does not happen.

## Missing data and background

- Tiles that do not exist are background; the image area is sparse (about 70k of 524k grid tiles
  exist on a 9-level scan).
- Inside the synthesis, missing cells take the values above (white in YCoCg). Synthesising an
  absent tile next to existing ones yields a few non-white border samples (506 px on one tile of
  the v2 sample); such tiles are not displayed, so readers paint background there instead.
- The Philips SDK fills background with 254; white (255) is common elsewhere. Background is
  outside the valid-data envelopes and not part of the pixel-exact contract.
- `bitmask` all zero / blocks of 8 bytes or less: all-zero coefficients, not missing data.

## Associated images

| Name | Source | Notes |
|---|---|---|
| `label` | `PIM_DP_IMAGE_DATA (301D,1005)` of the `DPScannedImage` with type `LABELIMAGE` | base64 JPEG in the XML; size only known from the JPEG SOF |
| `macro` | `PIM_DP_IMAGE_DATA` of the image with type `MACROIMAGE` | same |

v1 sample A: label 67270 base64 characters, macro 81805. The v2 sample has neither. A trailing
`/` after the base64 data is an artefact and is dropped.

## Properties

lamelle sets:

| Property | Source |
|---|---|
| `openslide.vendor` | `philips` |
| `openslide.mpp-x`, `openslide.mpp-y` | `UFS_IMAGE_DIMENSION_SCALE_FACTOR` of dimensions 0 and 1 of the WSI general header, if both `> 0` |
| `openslide.bounds-x`, `-y`, `-width`, `-height` | box around the [valid-data envelopes](#valid-data-envelopes) at level 0, clipped to the image; only when it is not the whole image |
| `openslide.barcode` | `PIM_DP_UFS_BARCODE` (301D,1002), base64-decoded, trimmed (may be spaces) |
| `philips.DICOM_MANUFACTURER` | (0008,0070), e.g. `PHILIPS` |
| `philips.DICOM_MANUFACTURERS_MODEL_NAME` | (0008,1090), e.g. `UFS Scanner` |
| `philips.DICOM_DEVICE_SERIAL_NUMBER` | (0018,1000), e.g. `FMTnnnn` |
| `philips.DICOM_SOFTWARE_VERSIONS` | (0018,1020), quoted list |
| `philips.DICOM_ACQUISITION_DATETIME` | (0008,002A), `YYYYMMDDhhmmss.ffffff` |
| `philips.PIM_DP_UFS_INTERFACE_VERSION` | (301D,1001), `major.minor` |
| `philips.DICOM_DERIVATION_DESCRIPTION` | (0008,2111) of the WSI image, `PHILIPS UFS V... \| Quality=q \| DWT=d \| Compressor=c` |

Vendor prefix rule: `philips.` + the attribute `Name`, value = trimmed attribute text.

Other header values available but not exposed:

| Value | Source |
|---|---|
| last calibration date / time | (0018,1200) / (0018,1201), quoted lists |
| lossy compression / ratio / method | (0028,2110) `"01"` / (0028,2112) / (0028,2114) `PHILIPS_DP_1_0` |
| mpp unit | (301D,2006) `MicroMeter` |
| scanner rack / slot / operator / calibration status | (101D,1007..100A) |
| post-processing (sharpness, CLAHE) | (301D,1015..1018), informational |

No objective power or magnification attribute exists in the samples (attribute census); nothing
is derived from the mpp.

## ICC profile

`DICOM_ICCPROFILE (0028,2000)` under `DP_COLOR_MANAGEMENT (301D,1013)` of an image, base64. v1
sample A has two (the WSI's, 24505 base64 characters, and one for an associated image); the v2
sample has none. The profile is not applied to the decoded pixels by the Philips-SDK-exact
pipeline, and lamelle does not expose it.

## Quirks

- **v1 vs v2 naming**: block templates use `UFS_IMAGE_DIMENSION_IN_BLOCK` = `"1 0 4"` (v1) vs
  `UFS_IMAGE_DIMENSIONS_IN_BLOCK` = `"0 1 4"` (v2); waveletcoef discrete values are
  `LL LH HL HH` (v1) vs `HL LH HH LL` (v2); hex digits upper-case (v1) vs lower-case (v2);
  `&quot;` entities in v2 string arrays.
- `UFS_IMAGE_DIMENSIONS_IN_CLUSTER` has element `0x2021` in the files seen.
- `DP_COLOR_MANAGEMENT` is `(301D,1013)`.
- v2 block coordinates are one pixel larger than the v1 formula expects; truncating division
  absorbs it.
- NUL bytes may sit between the end of the XML and the `0x04` marker.
- The v1 seektable size may be `0xFFFFFFFF`.
- The v1 full-form block header table (80-byte entries) is defined but was not seen in a file.
- Empty codeblocks are common (47 % of the codeblocks of v1 sample A): 8 bytes or less (6 in
  v2) means all-zero coefficients.
- v2 blocks whose masks are all zero have no bitplane pointer table (`log2(0)` must not be
  evaluated).
- One-leaf Huffman trees: 1 bit per symbol.
- A tempting per-level offset `padding >> s` is one pixel off from level 2 on; truncating colour
  halving and top-only clamping give wrong colours (see above).
- The quantizer settings in the header are informational.

## How lamelle reads it

- **Open** ([`crates/lamelle-core/src/formats/isyntax/header.rs`](../crates/lamelle-core/src/formats/isyntax/header.rs)): reads the file in
  4 MiB windows up to the first `0x04` (one window at a time from a local file or bytes already held, four at a time
  from other blobs such as object stores; error if the header exceeds 256 MiB or the file ends first), trims trailing CR/LF/NUL, checks
  the nesting (64 levels at most, the samples nest 11 deep; roxmltree parses recursively), parses
  the XML as UTF-8 into a DOM (no DTD, at most 2²⁰ nodes; the samples have none and 1 790), and
  finds the first image of type `WSI` (error if none). Version: major of
  `PIM_DP_UFS_INTERFACE_VERSION` (5 if absent). Rejects: general header with fewer than 4 ranges,
  level count outside `1..=16`, image sides outside `1..=2³¹` or offsets past ±2³¹ grid pixels,
  an image not larger than its padding (`width` or `height` below 1 without it), more than 2²⁶ level-0 blocks (the samples: 393 216), no block template; `Unsupported`:
  codeblock size (from template 0's x range) other than 128, compression method other than
  16/19. Block coordinates off the grid (negative, or more than a block past it) and colours other
  than 0-2 are skipped; header envelopes keep at most 1024 polygons of 256 vertices, 4096
  vertices in all: a polygon past either number of vertices is replaced by the box around it, and
  the polygons past the 1024th by one box around them all, so that no area with data is reported
  empty.
- **Codeblock index**: a sparse map `(scale, block_x, block_y)` -> per colour the H and LL
  `(offset, size)`; only present tiles are indexed (a few MiB, where a dense per-grid-tile table
  would cost ~68 MiB on a 9-level slide). Codeblocks with a colour outside `0..3` or a scale
  outside `0..=max_scale` are ignored; no codeblock at all is an error.
  - v1 full form: offsets and sizes from the table. v1 partial form: checks the `(301D,2015)` tag
    at `data_offset`, computes every `block_id`, sorts them and reads the seektable in spans of
    up to 65536 entries, 32 spans at a time (concurrent on object stores); entries with size 0 are
    skipped. The seektable size field is not used.
  - v2: templates from the DOM, then clusters from the decoded table while the item tag is
    `(FFFE,E000)`; the six fields are read by their lengths (element numbers not checked);
    `cluster_size` is not used; a cluster with an unknown template id is skipped.
- **Levels**: the SDK valid range per level, downsample `2^s`, tile 256x256; API -> grid offset
  `offset(s) + start(s)`.
- **Read** ([`pyramid.rs`](../crates/lamelle-core/src/formats/isyntax/pyramid.rs)): each level is a
  derived level (`IsyntaxLevel`, a `Synthesize`): the core plans its pieces and the codeblocks
  they need ([ARCHITECTURE, Formats are data](../ARCHITECTURE.md#formats-are-data)). The
  requested rectangle, clipped to the level's valid range, is cut into pieces of at most
  1024x1024 samples from the read's origin; a piece touching no existing tile is skipped, and a
  piece touching an absent tile is cut into one piece per existing tile. For each piece, lamelle
  computes the chain of coefficient windows up to the top scale (each window is a rectangle of
  samples of the scale above, plus a margin of one coefficient), decodes the codeblocks of
  existing tiles they overlap (H per scale, LL at the top), and synthesises from the top down,
  applying the cell substitutions above; only the parts of existing tiles are painted, the rest
  is background. This is the global formulation of the transform; it gives the per-tile values
  because a window excludes the samples a step computes inexactly (its first and last two
  positions). Each level reports the valid-data envelopes, eroded to it as described in
  [Valid-data envelopes](#valid-data-envelopes), as its data regions.
- **Cache**: decoded H (3 colours x 3 planes x 128x128 i16 = 288 KiB per tile) and top LL
  (96 KiB per tile) codeblocks, and the RGB of each piece (keyed by its exact position and
  size), in the shared tile cache with single flight
  ([ARCHITECTURE, Claims and the chunk cache](../ARCHITECTURE.md#claims-and-the-chunk-cache)).
  Every codeblock decode is handed to the decode pool. On object stores, the missing codeblocks
  of a read are fetched in one batch of merged requests: codeblocks at most 64 KiB apart share one,
  and so do codeblocks further apart when the request already holds at least as many useful bytes as
  the gap (up to 1 MiB). Codeblocks larger than 64 MiB (or than the `tile_bytes` limit) are refused
  (damaged index).
- **Codecs**: Hulsken in [`hulsken.rs`](../crates/lamelle-core/src/formats/isyntax/hulsken.rs) (12-bit fast Huffman
  table plus a search of longer codes, code lengths up to 32 accepted); 5/3 in
  [`wavelet.rs`](../crates/lamelle-core/src/formats/isyntax/wavelet.rs) (i32 arithmetic, i16 storage). A damaged
  codeblock (oversized `serialized_length`, `zero_counter_size > 32`, tree past the end, unknown
  symbol, a v2 message shorter than its bitplanes, missing v1 bitmasks, bitplane count mismatch) fails the read with a decode error.
- **Associated images**: the base64 text is kept from the header read (its size counts against
  the `tile_table_bytes` limit); the open decodes only its start, up to the JPEG's scan, for the
  image's size. A label or macro that is not a readable JPEG does not fail the open: it is listed
  with size 0 and reading it returns its error. On request the whole text is
  base64-decoded leniently (non-alphabet characters skipped, a trailing `/` dropped when it
  breaks the last quantum, a lone last character dropped) and JPEG-decoded to RGB.

## Compatibility

- Geometry follows the Philips SDK (Philips Pathology SDK, pixelengine 5.1): levels = the SDK
  valid ranges, integer tile placement, no resampling.
- Pixels: the decoding described here is that of libisyntax and fastslide with their SDK pixel
  fixes (LUMCPathAI/libisyntax#59, NKI-AI/fastslide#82, in fastslide 0.8.3 and later). Those were
  measured bit-exact with the SDK inside the valid-data envelopes, at every level, on one v1 and
  one v2 scan; outside the envelopes only the background differs (SDK 254, fastslide 255). That
  measurement was made outside this repository: no SDK output is stored here, and no test runs
  the SDK.
- The algorithms of this spec were checked with an independent reference decoder written from
  it: 156 of 156 random codeblocks (H and LL) per sample identical, and 18 tiles over levels 0..7
  (v1 sample A, Hulsken v1) and 16 tiles over levels 0..8 (v2 sample, Hulsken v2) identical to
  libisyntax with the fix above, absent tiles included.
- lamelle's region reads are byte-identical to fastslide 0.8.6 inside the valid-data envelopes
  (each level's data regions), on all 9 levels of both test slides (v1 and v2 samples): fastslide
  level pixel `(x + start(s), y + start(s))` is lamelle's `(x, y)`. 1,242 regions of up to
  256 x 256 (three per data region per level). `bench/tests/parity_fastslide.rs`
  (`make parity-fastslide`) checks it. lamelle's own pixels are also pinned by the golden check
  of the real slides (`make non-regression-pixels`).
- Property names follow the OpenSlide conventions (`openslide.*`, vendor prefix `philips.`).

## Open items

- v1 full-form block header tables: supported, never seen in a file.
- Files with NUL padding before the `0x04` marker: handled by trimming, not tested on a real file.
- Valid-data envelopes are exposed as each level's data regions, and their bounding box as
  `openslide.bounds-*` (when it is not the whole image), but painting does not use them: the
  level is painted wherever tiles exist.
- The ICC profile is not exposed.
- Tile existence: lamelle counts a tile as existing if any codeblock (any colour) maps to it; a
  decoder keyed on the Y codeblocks only agrees as long as the three colours are always stored
  together, which holds on the samples but is not stated by the format.
- Codeblock sizes other than 128 and compressors other than 16/19 are not known to exist.
- The meaning of the v2 bitplane pointer values and of the seektable tag name is not documented.

## References

- B. Hulsken, *Fast Compression Method for Medical Images on the Web* (2020, arXiv preprint
  2005.08713): the entropy coder.
- D. Le Gall and A. Tabatabai, *Sub-band coding of digital images using symmetric short kernel
  filters and arithmetic coding techniques* (ICASSP 1988): the 5/3 filter bank; its reversible
  integer lifting form is the one of ISO/IEC 15444-1 (JPEG 2000), Annex F.
- H. Malvar and G. Sullivan, *YCoCg-R: A Color Space with RGB Reversibility and Low Dynamic
  Range* (JVT-I014, 2003): the colour transform.
- DICOM PS3.5 (data element tags, items and sequence delimiters), whose tag layout the binary
  part reuses.
