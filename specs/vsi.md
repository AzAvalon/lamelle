# Olympus / Evident cellSens VSI

| | |
|---|---|
| Format | A small TIFF (`.vsi`: previews plus a binary Olympus tag tree) next to a directory of ETS files, one tiled pyramid each (JPEG 2000, JPEG or raw tiles, levels halving) |
| File extensions | `.vsi`, with `_<stem>_/stack*/frame_*.ets` |
| Vendor / scanners | Olympus, now Evident: VS110, VS120, VS200 slide scanners, cellSens / VS-ASW software |
| lamelle | `Container::Vsi`, vendor `Vendor::Olympus`, reader in [`crates/lamelle/src/formats/vsi/`](../crates/lamelle/src/formats/vsi/) |
| Support | Brightfield 8-bit RGB stacks (JPEG 2000, JPEG, raw); `macro` and `label` associated images. Refused with `Error::Unsupported`: a primary stack of 16-bit samples or not 3 channels (fluorescence, multi-channel, Z or T stacks). Stacks with another codec are skipped |

All integers are little-endian. "Level coordinates" are pixels of the level being read
([ARCHITECTURE, One read, end to end](../ARCHITECTURE.md#one-read-end-to-end)).

Facts marked *(sample)* were checked on the reference sample: a VS120 brightfield scan, 20x,
JPEG 2000 tiles; a 1,120,191-byte `.vsi`, a 7.2 MB overview ETS and a 304 MB main ETS. Facts
marked *(unverified)* come from the layout of the files and the Bio-Formats format page
(References), without a sample that exercises them.

## Overview

A cellSens slide is a set of files. The `.vsi` is a classic TIFF whose directories hold small
previews (a thumbnail, the slide macro photo, a label or mask, a focus map). Between and around
those directories the file holds a binary tag tree (the "Olympus tag tree") that describes every
acquired image: its name, its true pixel size (the "boundary"), its physical pixel size, its
channels and dimensions. The pixels of the acquired images are not in the `.vsi`: each is an ETS
file in a sibling directory named after the `.vsi`, `_<stem>_/stack<N>/frame_t.ets`.

An ETS file is one image pyramid: a fixed header, the ETS header (pixel type, channels, codec,
tile size, background colour), the tile payloads, and a table of tile records (coordinates,
pyramid level, file offset, length). Each pyramid level halves the previous one. A brightfield
slide usually has two stacks: a low-resolution overview of the whole glass (stack number below
10000) and the scanned region at objective resolution (stack number 10000 or above).

## Detection

lamelle picks the VSI reader by extension, because the pixels are in other files:

1. A path that is not a MRXS slide and whose name ends in `.vsi` (any case) is opened as VSI. The
   check comes before every content check (DICOM, VMS, iSyntax, CZI, TIFF): IFD 0 of a `.vsi` is a
   small stripped RGB image that a generic TIFF reader would otherwise claim.
2. The data directory is `<parent>/_<stem>_/`, the stem keeping its case (`OS.vsi` →
   `_OS_/`). No existence check is made first: the open fails with a corrupt-file error when the
   directory holds no `stack*/frame_*.ets`.

A bare `.ets` or a data directory given alone is not opened (no `.vsi`: no true size, no pixel
size, no associated images). Extra signals, not used for detection *(sample)*: IFD 0 `Make` is
`Olympus Soft Imaging Solutions`; the tag-tree volume header at byte 8 has version word 21321
(`"IS"`). An ETS file starts with the magic `SIS\0`.

## File structure

### File set

```
<stem>.vsi                         TIFF container + Olympus tag tree
_<stem>_/stack1/frame_t.ets        overview pyramid          (sample: 494 tiles, 6 levels)
_<stem>_/stack10001/frame_t.ets    scanned region at 20x     (sample: 19,312 tiles, 9 levels)
_<stem>_/stack*/blob_*.ets         vector layers, masks: not pixel data, never opened
```

- A stack folder is a directory of the data directory whose name starts with `stack`
  (case-sensitive).
- A pixel file is a file directly in a stack folder whose name starts with `frame_` and ends with
  `.ets` (both any case). Other files (`blob_*.ets`) are ignored.
- The **stack number** is every decimal digit of the folder name, concatenated and parsed:
  `stack10001` → 10001, `stack1x2` → 12. A folder without digits has no number.
- Stacks are taken in the order of their paths compared component by component (so
  `stack1/frame_t.ets` < `stack10001/frame_t.ets`). The order decides how stacks are matched with
  the images of the tag tree (see [From stacks to images](#from-stacks-to-images)).

### The `.vsi` TIFF

A classic little-endian TIFF. Its directories are previews; none is pyramid data.

| IFD | Content | lamelle |
|---|---|---|
| 0 | Thumbnail, stripped, uncompressed RGB | not exposed |
| 1 | Macro photo of the slide | `macro` |
| 2 | Label (or a sample mask, see Quirks) | `label` |
| 3 and later | Other previews (focus map...) | ignored |

The sample's chain *(sample)*. Every IFD has `Make` = `Olympus Soft Imaging Solutions`,
`Model` = `VC50`, `Artist` (315) = `VS120` and a `DateTime`:

| IFD | Size | Compression | Samples × bits | Storage |
|---|---|---|---|---|
| 0 | 262 × 512 | 1 (none) | 3 × 8 | 8 strips of 50,304 B, RowsPerStrip 64 |
| 1 | 211 × 412 | 34712 (JPEG 2000) | 3 × 8 | 1 strip |
| 2 | 676 × 1320 | 34712 | 1 × 8 (gray) | 1 strip |
| 3 | 189 × 303 | 34712 | 3 × 8 | 1 strip |
| 4 | 29 × 47 | 34712 | 1 × 16 | 1 strip |

Compression 34712 holds a JPEG 2000 codestream whose components are RGB (or gray) as decoded: no
YCbCr conversion after the codec. The TIFF resolution tags are a 72 or 96 dpi placeholder, never
the pixel size.

### Olympus tag tree: binary layout

The tree is not contiguous: its volumes and fields are scattered through the file between TIFF
strips and directories (on the sample, field headers and payloads sit anywhere in bytes
52..1,092,503 of 1,120,191). Read the whole `.vsi` and walk it from byte 8, right after the TIFF
header. A file shorter than 32 bytes has no tree.

The tree is made of **volumes**, each a header followed by a linked list of **fields**.

Volume header, 24 bytes at `volume_start`:

| Off | Type | Meaning |
|---|---|---|
| 0 | u16 | header size (not needed; 24, 32 or 0 on the sample) |
| 2 | u16 | version (not needed; 21321, 52 or 115 on the sample) |
| 4 | u32 | reserved |
| 8 | i64 | `data_field_offset`: first field, relative to `volume_start` |
| 16 | u32 | flags; `field_count = flags & 0x0FFFFFFF` |
| 20 | u32 | reserved |

The walk of a volume stops when `volume_start + 24 >= file size`, when
`volume_start + data_field_offset` falls outside the file, or when `field_count` exceeds the file
size (corrupt).

Field header, 16 bytes, plus 4 when the extra-tag flag is set:

| Off | Type | Meaning |
|---|---|---|
| 0 | u32 | type word (bits below) |
| 4 | i32 | tag; a negative tag ends the current volume |
| 8 | u32 | `next_field`, relative to `volume_start`; 0 = last field of the volume |
| 12 | u32 | `data_size`: payload length in bytes, or **the value itself** for inline fields |
| 16 | i32 | extra tag, present iff bit `0x08000000`; for tag 2007 it is a dimension index |

Type-word bits:

| Bits | Meaning |
|---|---|
| `0x08000000` | extra tag present |
| `0x10000000` | extended field |
| `0x40000000` | inline: `data_size` is the value, no payload follows |
| `& 0x00FFFFFF` | the value type |

Value types used:

| Type | Meaning |
|---|---|
| 0, 1, 2 | with the extended bit: a **container** (see below) |
| 3, 4, ... | numeric payloads; tag 2053 holds four i32, tag 2019 two f64 |
| 13 | ASCII text |
| 8192 | UTF-16LE text |
| 269 | colour array, RGB triples |
| 270 | colour array, BGR triples |

Walking a volume:

1. Go to `volume_start + data_field_offset`. Repeat at most `field_count` times:
2. Read the field header (stop if it does not fit in the file). A negative tag ends the volume.
3. A field is a **container** when it is extended and its value type is 0, 1 or 2. The cursor
   then stands on a nested volume:
   - type 0 ("nested sequence"): walk sibling volumes one after another until `data_size` bytes
     are consumed, stopping when a volume makes no progress;
   - types 1 and 2: walk exactly one nested volume.
4. Otherwise, unless inline, the payload is the `data_size` bytes after the header; a payload
   that does not fit in the file ends the walk.
5. `next_field == 0` ends the volume; otherwise continue at `volume_start + next_field`.

Cap the nesting depth (lamelle: 32) and the number of fields (lamelle: 2^20; offsets may point
backwards, so an uncapped walk of a crafted file can revisit containers without end). Flattened in pre-order, the sample's tree has 10,416
volumes and 3,142 fields *(sample)*.

Text values: UTF-16LE (type 8192) or 8-bit (type 13); NULs are dropped and spaces and tabs
trimmed at both ends.

### Tag tree: meaning

The tree lists the acquired images in document order. Over the flattened field list:

- **An image starts** at a field with tag 2018 (external pixels) whose previous field has tag
  2002 (frame group). It ends at the next image start, or at the first field with tag 2109
  (document scope) or 2062 (slide scope).
- **Within an image**, the first value of each tag wins; later values describe the image's masks
  and focus maps and are ignored (see Quirks).

| Tag | Form | Meaning |
|---|---|---|
| 2030 | text | image name (`Overview`, `20x`); skip empty values and `"0"` |
| 2053 | payload ≥ 16 B | boundary rectangle, four i32 `x, y, w, h`: the image's true size is `w × h` |
| 2019 | payload ≥ 16 B | two f64: pixel size in µm, x then y; only a positive pair counts |
| 2007 | container with extra tag | opens a dimension; the extra tag is its index; following 2023 fields apply to the last index seen |
| 2023 | inline | kind of the current dimension (`data_size`): 1 focus (Z), 2 time, 3 or 4 channel; its slot in an ETS tile record is the dimension index + 2. First value per kind wins; ignored before any 2007 |
| type 269 / 270 | payload ≥ 3 B | a channel colour: the last RGB triple (BGR swapped for 270), pending |
| 2419 | text | a channel name; takes the pending colour, which is then cleared |
| 34 | text, anywhere in the tree | device (scanner software) name, first non-empty value |

On a brightfield file tag 2023 is not inline (type 2 payload form), so no dimension slots are
set; that is the expected brightfield case *(sample)*.

Sample tree *(sample)*:

| Image | Name | Boundary (2053) | Pixel size (2019), µm |
|---|---|---|---|
| 0 | `Overview` | 6753 × 13196 | 3.4887564563687983, 3.4892279303264564 |
| 1 | `20x` | 48502 × 77578 | 0.3460559834973875, 0.34605325860336383 |

Device name: `VS-ASW FL`. Later values in the same images: the overview also has a 676 × 1320
rectangle, scale 34.85 and the name `Sample Mask`; the 20x image a 29 × 47 rectangle, scale
578.77 and the name `20x FocusMap`. These match TIFF IFDs 2 and 4.

### ETS file

Each `frame_*.ets` is one pyramid:

```
0                 SIS header (64 B)
ets_offset        ETS header (ets_nbytes B)
...               tile payloads, any order
tiles_offset      tile table: n_tiles records
```

**SIS header**, 64 bytes at offset 0:

| Off | Type | Field | Rule / sample |
|---|---|---|---|
| 0 | 4 B | magic `SIS\0` | required |
| 4 | u32 | header size | must be 64 |
| 8 | u32 | version | sample: 2 |
| 12 | u32 | `ndim`: coordinate slots per tile record | 4 to 6; sample: 4 |
| 16 | u64 | `ets_offset` | sample: 64 |
| 24 | u32 | `ets_nbytes` | sample: 228 |
| 28 | u32 | padding | |
| 32 | u64 | `tiles_offset` | sample: 7,177,135 / 303,674,432 |
| 40 | u32 | `n_tiles` | sample: 494 / 19,312 |
| 44 | 5 × u32 | reserved | word at 48 = 7,194,919 / 293,987,643 on the sample, meaning unknown |

**ETS header**, at `ets_offset`:

| Off | Type | Field | Rule / sample (both stacks) |
|---|---|---|---|
| 0 | 4 B | magic `ETS\0` | required |
| 4 | u32 | version | 0x00030003 |
| 8 | u32 | pixel type | 2 (u8) or 4 (u16); sample: 2 |
| 12 | u32 | channels | 1 to 4; sample: 3 |
| 16 | u32 | colour space | not used for decoding; sample: 4 |
| 20 | u32 | compression | see below; sample: 3 |
| 24 | u32 | quality | not used; sample: 90 |
| 28 | u32 | tile width | non-zero; sample: 512 |
| 32 | u32 | tile height | non-zero; sample: 512 |
| 36 | u32 | tile depth | only 1 is meaningful; sample: 1 |
| 40 | 17 × u32 | pixel information hints | sample: all 0 |
| 108 | 10 × u32 (40 B) | background colour: one sample per channel, u8 or u16 by pixel type, from the start of the block | sample: `FF FF FF` (white) |
| 148 | u32 | component order | sample: 1 |
| 152 | u32 | use pyramid | sample: 1 |
| 156.. | | zero up to `ets_nbytes` | |

Compression values: 0 raw, 2 JPEG, 3 JPEG 2000, 5 lossless JPEG, 8 PNG, 9 BMP. Pixel types: 1
i8, 2 u8, 3 i16, 4 u16, 5 i32, 6 u32, up to 10 f64. Only compression 0, 2, 3 and pixel types 2
and 4 are known in slides; values other than compression 3 and pixel type 2 are *(unverified)*.

**Tile table**, at `tiles_offset`: `n_tiles` records of `4 + 4 × ndim + 16` bytes (36 for
`ndim` 4, 40 for 5):

| Off | Type | Field |
|---|---|---|
| 0 | u32 | marker, equal to `ndim` in every record |
| 4 | u32 | slot 0: tile column |
| 8 | u32 | slot 1: tile row |
| 12 .. | u32 each | slots 2 .. `ndim`−2: other axes (channel, Z, T; the tag tree says which) |
| 4 + 4 × (`ndim`−1) | u32 | last slot: pyramid level |
| 4 + 4 × `ndim` | u64 | payload offset |
| +8 | u32 | payload length |
| +12 | u32 | padding |

Brightfield RGB files have `ndim` 4 (column, row, one axis, level); 16-bit fluorescence files
have 5 *(unverified)*.

A file is consistent when:

1. the table lies inside the file;
2. every record's marker equals `ndim`;
3. every payload has a non-zero offset, `offset + length ≤ file size`, and starts at or after
   `ets_offset + ets_nbytes`;
4. every record's level is below 32 and its column and row below 2^24 (lamelle allocates levels
   and grids from them);
5. when the declared codec is JPEG or JPEG 2000, the first record's payload, if its first bytes
   identify a codec, is of the declared codec: `FF 4F FF 51` (JPEG 2000 codestream) or
   `00 00 00 0C 'jP  '` (JP2) is JPEG 2000, `FF D8 FF` is JPEG. Raw is never identified this way,
   and a stack declaring raw is not checked.

lamelle skips a stack that is not consistent. It also refuses a table of more than 2^24 records,
and one larger than `Limits::tile_table_bytes` (a limit: it fails the open).

Layout on the sample *(sample)*:

- The table is the end of the file (`tiles_offset + n_tiles × 36` = file size): 17,784 B and
  695,232 B.
- Records are sorted by (level, row, column), without duplicates; every other-axis slot and
  every padding word is 0.
- Payloads start at 292 = 64 + 228. In the overview they are in table order without gaps; in the
  main stack they are in acquisition order, levels interleaved (only 2,752 of 14,288 level-0
  right neighbours are adjacent in the file), with 10 small gaps.
- Payloads are 247 to 29,127 bytes, about 15.7 KB on average.

A payload is exactly `[offset, offset + length)`: a complete codestream, no shared tables.

### From stacks to images

Each consistent ETS is matched with an image of the tag tree, in stack order:

1. The ETS's level-0 grid is `max(column) + 1` × `max(row) + 1` over the records of level 0.
2. Its image is the first image of the tree, in document order, not yet taken by an earlier
   stack, with a non-zero boundary and `ceil(w / tile_w)` × `ceil(h / tile_h)` equal to that
   grid. The image is then taken.
3. A stack without a match has no true size, no pixel size and no name.

**The slide's image** (the "primary" stack) is the stack, among the stacks kept (consistent, of
codec 0, 2 or 3) numbered 10000 or more, whose ETS file is largest in bytes. Without such a stack, the largest ETS file overall. Ties keep
the first in stack order. On the sample: `stack10001`, image `20x`.

## Levels and geometry

From the primary stack's tile records:

- Keep the records whose other-axis slots (2 .. `ndim`−2) are all 0. For a brightfield file that
  is every record. A later record for the same (level, column, row) replaces the earlier.
- Levels are `0 ..= max(level)`. Per level, the grid is `max(column) + 1` × `max(row) + 1` over
  the kept records.
- **Density check**: a non-empty level with `cols × rows > 4 × tiles + 16`, `tiles` counting
  distinct cells, is refused (corrupt): it guards against files whose coordinates are flags rather than positions.
- Trailing empty levels are dropped. An empty level in the middle stays; every read of it is
  background.

Sizes and downsamples:

```
size[0]   = boundary w × h of the matched image        (else cols[0] × tile_w, rows[0] × tile_h)
size[i]   = ceil(size[i-1].w / 2) × ceil(size[i-1].h / 2)
downsample[i] = 2^i                                     (nominal, not a ratio of sizes)
tile size     = ETS tile width × height, every level
```

The tile grid of each level covers its size; pixel `(x, y)` of level `i` is pixel
`(x mod tile_w, y mod tile_h)` of tile `(x / tile_w, y / tile_h)`. Tiles at the right and bottom
are stored at full size, padded by the encoder (the JPEG 2000 SIZ of the sample's tile (94, 151)
is 512 × 512); the padding is outside the level.

`size[i] × 2^i` is generally not `size[0]` (190 × 256 = 48,640, not 48,502): use the nominal
downsample.

Main stack of the sample, tile 512 × 512, boundary 48502 × 77578 *(sample)*:

| Level | Tiles | Grid | Grid in pixels | Level size | Pixels used in last column / row | Payload bytes |
|---|---|---|---|---|---|---|
| 0 | 14440 | 95 × 152 | 48640 × 77824 | 48502 × 77578 | 374 / 266 | 226,610,870 |
| 1 | 3648 | 48 × 76 | 24576 × 38912 | 24251 × 38789 | 187 / 389 | 54,991,073 |
| 2 | 912 | 24 × 38 | 12288 × 19456 | 12126 × 19395 | 350 / 451 | 15,769,229 |
| 3 | 228 | 12 × 19 | 6144 × 9728 | 6063 × 9698 | 431 / 482 | 4,544,949 |
| 4 | 60 | 6 × 10 | 3072 × 5120 | 3032 × 4849 | 472 / 241 | 1,298,692 |
| 5 | 15 | 3 × 5 | 1536 × 2560 | 1516 × 2425 | 492 / 377 | 343,641 |
| 6 | 6 | 2 × 3 | 1024 × 1536 | 758 × 1213 | 246 / 189 | 85,012 |
| 7 | 2 | 1 × 2 | 512 × 1024 | 379 × 607 | 379 / 95 | 23,654 |
| 8 | 1 | 1 × 1 | 512 × 512 | 190 × 304 | 190 / 304 | 6,282 |

Every level is a full grid with `ceil(size / 512)` = grid. The overview stack (boundary
6753 × 13196) has 6 levels: 6753 × 13196, 3377 × 6598, 1689 × 3299, 845 × 1650, 423 × 825,
212 × 413; grids 14 × 26, 7 × 13, 4 × 7, 2 × 4, 1 × 2, 1 × 1.

## Pixel data

The codec of a tile is recognised from its first bytes; the declared compression only decides
raw:

| Tile | Recognised by | Decoding |
|---|---|---|
| JPEG 2000 | `FF 4F FF 51` (codestream) or `00 00 00 0C 'jP  '` (JP2) | dicom-toolkit-jpeg2000 by default, OpenJPEG when asked for; components taken as RGB with no conversion afterwards (the codestream's own multiple-component transform is undone by the codec) |
| JPEG | `FF D8 FF` | baseline JPEG to RGB; YCbCr or RGB as the stream's markers say (JFIF, Adobe, component IDs): no ETS field overrides it |
| raw | declared compression 0 and neither of the above | lamelle reads only 8-bit RGB: the first `tile_w × tile_h × 3` bytes, interleaved; a shorter payload is corrupt |

Sample tiles *(sample)*: JPEG 2000 codestreams, 3 unsigned 8-bit components (Ssiz 7), no
subsampling, multiple-component transform on (irreversible colour transform), 9/7 irreversible
wavelet, 5 decompositions, 2 quality layers, RPCL progression.

Colour: the ETS colour-space field (4 on the sample) and component-order field are not used.
lamelle never swaps channels.

16-bit and multi-channel stacks *(unverified, not read by lamelle)*:

- pixel type 4 stores u16 samples; JPEG is not used with it, JPEG 2000 gives 1 or 3 components;
- channel, Z and T are the record slots the tag tree names (2007 + 2023); without that
  information, slot 2 is the channel;
- the values of each axis need not be dense: map the distinct values of each axis to dense
  indices in ascending order;
- a plane is one (Z, T) pair; each channel is a separate gray tile.

## Missing data and background

- The ETS background colour (header +108) fills every pixel of a level that no tile covers: a
  cell absent from the table, a cell of a level whose records were all dropped, and anything
  outside the level. On the sample it is white.
- lamelle reads 8-bit RGB: the background is the first three bytes (channels 1 or 2 repeat the
  last available byte).
- A table record of length 0, or longer than `Limits::tile_bytes`, reads as a missing tile
  (background), as in TIFF.
- A tile whose decoded size is smaller than its cell paints what it has; the rest of the cell is
  background. A tile that declares more than the ETS tile size, or decodes to no pixel, is an
  error for the reads that need it; other tiles still read.

## Associated images

| Name | Source | Notes |
|---|---|---|
| `macro` | `.vsi` TIFF IFD 1 | Present when the `.vsi` parses as a TIFF and the directory exists, is non-empty and has a sample layout lamelle reads (checked at open; the pixels are decoded on request). Sample: 211 × 412, JPEG 2000 RGB |
| `label` | `.vsi` TIFF IFD 2 | Same rules. Sample: 676 × 1320, JPEG 2000 gray, expanded to RGB (R = G = B). On the sample it is the overview's sample mask rather than a label (see Quirks) |

IFD 0 (the thumbnail) and IFDs 3 and later are not exposed.

## Properties

| Property | Source |
|---|---|
| `openslide.vendor` | `olympus-vsi` |
| `olympus.scanner` | Tag 34 of the tag tree (device name), else `Olympus VS`. Sample: `VS-ASW FL` |
| `openslide.mpp-x`, `openslide.mpp-y` | Tag 2019 of the primary stack's image; absent when the stack has no match. Never from the TIFF resolution. Sample: 0.3460559834973875, 0.34605325860336383 |
| `openslide.background-color` | ETS background, `RRGGBB` upper-case hex. Sample: `FFFFFF` |

Vendor-specific properties use the prefix `olympus.`. No objective power, bounds or date are
reported; the slide is the primary stack's whole level 0 (`0, 0, size[0]`).

## ICC profile

None is read.

## Quirks

- **First value wins.** An image's span of the tag tree also holds the boundary, scale and name
  of its masks and focus maps (sample: a 676 × 1320 `Sample Mask` in the overview, a 29 × 47
  `20x FocusMap` in the main image). Only the first 2053 / 2019 / 2030 value is the image's.
- **IFD 2 is not always a label.** On the sample it has the size of the overview's mask
  (676 × 1320), which suggests a mask rather than a label photo *(inferred)*.
- **Matching is by tile count.** Two images with the same level-0 grid are paired with stacks in
  document order and stack order; nothing else ties a stack to its image.
- **Primary by file size**, not by tile count or pixel count.
- **Stack numbers concatenate digits**: `stack1x2` is 12.
- **Payload order is not table order** in large stacks: neighbouring tiles are rarely adjacent
  in the file (acquisition order), so merged range reads find fewer neighbours than in TIFF.
- **The tag tree is spread over the whole `.vsi`**, between TIFF strips: there is no small header
  to read.
- **`ndim` up to 6** is accepted; only 4 was seen.

## How lamelle reads it

Open ([`open.rs`](../crates/lamelle/src/formats/vsi/open.rs)):

1. List `_<stem>_/`, then every `stack*` folder in it at once (a request each on an object
   store, at most 10,000 entries each; the listing gives every object's size: no HEAD). Keep `stack*/frame_*.ets` exactly
   two levels down; sort by path components.
2. Read the `.vsi` in one read, at most its first 256 MiB, and parse the tag tree
   ([`tags.rs`](../crates/lamelle/src/formats/vsi/tags.rs)): only the boundary (2053), pixel size (2019) and
   device name (34) are kept. When that read holds the whole `.vsi`, the same bytes serve the
   TIFF parse of step 5.
3. Every ETS file is opened and parsed at once ([`ets.rs`](../crates/lamelle/src/formats/vsi/ets.rs)): read
   the first 8 KiB (SIS header, ETS header and background must lie in it), then the whole tile
   table in one read, then, when the declared codec is JPEG or JPEG 2000, 16 bytes of the first payload for the
   codec check. Then, for every
   stack in order: a stack that is damaged, or declares a codec other than 0, 2 or 3, is
   skipped (not an error); a storage failure or a limit fails the open, and so does a stack of
   the slide's own that does not open. Every stack kept claims
   its image (see [From stacks to images](#from-stacks-to-images)). All tables are read at open,
   because the claim order needs every stack's grid.
4. Pick the primary stack among the stacks kept; refuse it with `Unsupported` unless it is pixel type 2 with 3
   channels; build its levels (density check and level sizes as above). The levels of the other
   stacks are never built.
5. Open the `.vsi` as a TIFF for `macro` (directory 1) and `label` (directory 2); one that does
   not parse is left out.

Read ([`reader.rs`](../crates/lamelle/src/formats/vsi/reader.rs)):

- Every read is planned ([ARCHITECTURE, One read, end to end](../ARCHITECTURE.md#one-read-end-to-end)): one planned tile per
  grid cell present in the table, one byte range each, painted at its cell clipped to the level.
  Cells missing from the table are left to the background fill.
- Cache key: (slide, level, `row × cols + col`). Decoded tiles are cached whole.
- 512 × 512 tiles are heavy: they are handed to the decode pool, and with the OpenJPEG back-end
  a lone read of one JPEG 2000 tile decodes it on up to 4 OpenJPEG threads
  ([ARCHITECTURE, The decode pool](../ARCHITECTURE.md#the-decode-pool),
  [Formats are data](../ARCHITECTURE.md#formats-are-data)).
- A tile's codec is told by its first bytes (`Codec::Sniff`). JPEG tiles decode with zune-jpeg
  by default, or libjpeg-turbo when asked for (`JpegChoice::Turbo`, feature `turbojpeg`);
  JPEG 2000 tiles with dicom-toolkit-jpeg2000 by default, or OpenJPEG (`J2kChoice::OpenJpeg`,
  feature `openjpeg`), 8-bit components only.
- On object stores ETS files use the `vsi` fetch profile (exact ranges, no block reads; default
  512 KiB chunks, 2 MiB ahead;
  [ARCHITECTURE, The store](../ARCHITECTURE.md#the-store)).

Open on an object store, in round trips: the listing (the data directory, then its stack
folders at once), the `.vsi` (one GET, 1.1 MB on the sample), then per stack the header block, the table (17,784 B and 695,232 B on the sample; it ends at end
of file) and the first payload's head, which usually falls in the header block.

## Compatibility

- OpenSlide (4.0.1) has no VSI driver, so there is no OpenSlide geometry or pixel output to
  match. Property names follow OpenSlide's conventions (`openslide.vendor`, `openslide.mpp-*`,
  `openslide.background-color`).
- Geometry (primary stack, image matching, `ceil` halving, power-of-two downsamples, ETS
  background) agrees with existing VSI readers, so coordinates carry over between them.
- Pixels of the reference sample (JPEG 2000, 9 levels), read with lamelle's OpenJPEG back-end
  (`J2kChoice::OpenJpeg`, the OpenJPEG 2.5.3 that the `openjpeg` feature builds), are
  byte-identical, inside the image, to an independent reader: the ETS tile table parsed as
  above, each codestream decoded by Debian's libopenjp2 2.5.3 (the CI image's). Measured on
  1,212 tiles, every tile of levels 3 to 8 and 300 of each of levels 0 to 2, cropped to the
  level. This holds provided OpenJPEG is compiled without floating-point contraction (with fused
  multiply-adds about 3 bytes in 100,000 differ by 1;
  [design notes, Decoding](design-notes.md#7-decoding)). The golden check of the real slides
  (`make non-regression-pixels`, `crates/lamelle-testkit/golden-real/turbojpeg-openjpeg/vsi.json`)
  keeps those pixels: any change to them fails it. At the right and bottom edges lamelle returns
  the requested size with the background beyond the level; a reader that clamps the region
  returns a smaller image there.
- The default pure-Rust JPEG 2000 back-end (dicom-toolkit-jpeg2000) is not byte-identical to
  OpenJPEG on the 9/7 wavelet. On those 1,212 tiles, 64.3 % of the bytes are equal, 91.3 % at
  most 1 apart, 0.63 % more than 5 apart, and 0.09 % more than 10 apart, at most 51 (mean
  difference 0.39 to 0.59 per level). Its own golden pixels (`golden-real/pure-rust/vsi.json`)
  keep it from changing.

## Open items

- **16-bit and fluorescence stacks** (pixel type 4; channel, Z or T planes; several channels with
  names and colours from tags 2419 and 269/270): refused with `Unsupported`. No sample to
  validate them against.
- **JPEG-coded ETS tiles**: lamelle decodes with the accurate IDCT and fancy upsampling on
  purpose. A reader using the fast integer IDCT without fancy upsampling gives different pixels;
  exact pixels are preferred over agreeing with such a reader. No JPEG-coded sample has been
  checked.
- **Raw ETS tiles**: implemented, not checked on a sample.
- **Other stacks**: only the primary stack is exposed; the overview and further regions are not.
- **Density check before claiming**: lamelle applies the density check to the primary stack
  only, after matching. A non-primary stack that would fail it still claims its image; this only
  matters for files with several stacks of the same level-0 grid.
- **A `.vsi` over 256 MiB**: only its first 256 MiB are parsed for the tag tree.

## References

- Bio-Formats, cellSens VSI format page:
  <https://bio-formats.readthedocs.io/en/stable/formats/cellsens-vsi.html>
- TIFF 6.0 specification (Adobe, 1992).
- ITU-T T.800 / ISO/IEC 15444-1 (JPEG 2000 core coding system); ITU-T T.81 / ISO/IEC 10918-1
  (JPEG).
