# OME-Zarr

| | |
|---|---|
| Format | OME-Zarr 0.5 (OME-NGFF): a directory of Zarr version 3 arrays, one for each level of the pyramid |
| File extensions | none; the directory is often called `*.zarr` or `*.ome.zarr` |
| Vendor / scanners | none: an open format, written by converters and by image servers |
| lamelle | `Container::Zarr`, no vendor, flavor `ome-zarr`; reader in [`crates/lamelle-core/src/formats/zarr/`](../crates/lamelle-core/src/formats/zarr/) |
| Support | 8-bit RGB, colours together or apart; one file per chunk, or shards; plain samples, JPEG, PNG, WebP; Zstandard, gzip, CRC-32C, transpose. Refused (`Error::Unsupported`): Zarr version 2, OME-Zarr before 0.5, other sample types, other numbers of channels, several depths or times, any other codec (Blosc among them), plates |

## Overview

Zarr stores an array of any number of dimensions as a grid of equal chunks. Each chunk goes through a
list of codecs, and is written to a file of its own, or together with others in a larger file, a
shard. The files are found by their names: nothing lists them. A chunk that holds only the fill value
may be left out.

OME-Zarr says how to keep an image in Zarr: which arrays are its levels, what their axes are, and the
size of a pixel. It says nothing about codecs, so the codecs of a file are the writer's choice.

## Detection

1. The path is a directory that holds a `zarr.json` and no DICOM file, or it is a `zarr.json`.
2. A directory with `.zgroup`, `.zattrs` or `.zarray`, and no `zarr.json` or DICOM file, is Zarr version
   2: it is refused by name.

This comes before DICOM, which claims every other directory. Only when other files are beside the
`zarr.json` are their first bytes read, to see whether they are DICOM. Files named as chunks
(`0.12.3`, `c.0.12.3`) are not looked at.

## File structure

```text
slide.zarr/
  zarr.json          the group: attributes.ome
  0/zarr.json        the array of level 0
  0/c/0/0/0          a chunk, or a shard, of level 0
  0/c/0/1/0
  1/zarr.json        the array of level 1
  ...
```

The `zarr.json` of the group:

```json
{
  "zarr_format": 3,
  "node_type": "group",
  "attributes": {
    "ome": {
      "version": "0.5",
      "multiscales": [{
        "axes": [
          {"name": "y", "type": "space", "unit": "micrometer"},
          {"name": "x", "type": "space", "unit": "micrometer"},
          {"name": "c", "type": "channel"}
        ],
        "datasets": [
          {"path": "0", "coordinateTransformations": [{"type": "scale", "scale": [0.25, 0.25, 1]}]},
          {"path": "1", "coordinateTransformations": [{"type": "scale", "scale": [0.5, 0.5, 1]}]}
        ]
      }]
    }
  }
}
```

The `zarr.json` of an array:

| Key | Read as |
|---|---|
| `zarr_format`, `node_type` | must be 3 and `array` |
| `shape` | the size of the level, in the order of the axes |
| `data_type` | must be `uint8` |
| `chunk_grid` | must be `regular`; `chunk_shape` is the shape of a file: a chunk, or a shard |
| `chunk_key_encoding` | `default` (`c/0/1/0`) or `v2` (`0.1.0`), with the separator `/` or `.` |
| `fill_value` | 0 to 255: the value of a chunk that is not stored |
| `codecs` | see [Pixel data](#pixel-data) |
| `storage_transformers` | must be absent or empty |

`attributes` and `dimension_names` are not used. As the specification of Zarr asks, a field that it does
not have is refused by name, in an array or in a group, unless it is an object with
`"must_understand": false`. `consolidated_metadata`, which zarr-python writes in a group, is ignored.

### Shards

An array whose only codec is `sharding_indexed` keeps several chunks in one file. The configuration of
the codec gives the shape of the chunks, their codecs, and the codecs of the index. The index is at the
end of the file (`index_location` `end`, the default) or at its start:

| Bytes | Meaning |
|---|---|
| 8, little-endian | offset of chunk 0 in the file |
| 8, little-endian | length of chunk 0 |
| ... | 16 bytes for each chunk of the shard, in the order of the dimensions, the last one fastest |
| 4, little-endian | CRC-32C of the bytes above, when the index has the codec `crc32c` |

A chunk whose offset and length are both 2^64 - 1 is not stored. The length of the index follows from the
shapes, so a reader finds it from the length of the file. The chunks of a shard may be in any order.

## Levels and geometry

The levels are the `datasets` of the first entry of `multiscales`, in the order given, which must be from
the largest to the smallest. The size of a level is the `shape` of its array. The downsample is the mean
of the width and height ratios to level 0, as for the other formats; the `scale` of the levels
is not used for it.

The axes are found by their `type` and name. `y`, `x` and a channel of three values are needed, in any order
that keeps `y` before `x` in the stored chunks: a `transpose` may put them so. `t` and `z` may be there with
one step. OME-Zarr 0.5 wants time first, then the channel, then the axes of space. lamelle does not insist: many
writers of RGB images put the channel last, as in the example above.

Two levels with the same `path` are refused.

The chunks are the tiles. A chunk at the right or bottom edge is stored whole, and cut to the level.
For an array with shards, the tiles are the small chunks.

With the attribute `bioformats2raw.layout`, the group holds images in the groups `0`, `1`...: the first
is read.

## Pixel data

The codecs are applied from first to last when a chunk is written, and undone from last to first. lamelle
reads:

| Codec | Meaning |
|---|---|
| `transpose` | the dimensions stored in another order |
| `bytes` | the samples as they are |
| `jpeg`, `imagecodecs_jpeg` | the chunk is one JPEG image |
| `png`, `imagecodecs_png` | the chunk is one PNG image |
| `webp`, `imagecodecs_webp` | the chunk is one WebP image, lossless or lossy |
| `zstd` | a Zstandard frame |
| `gzip` | gzip members |
| `crc32c` | the bytes, then their CRC-32C, which is checked |

Plain samples are stored as red, green, blue of each pixel, or as three planes, in one chunk or in one
chunk for each colour. An image codec takes chunks of rows, columns, colours, or of one colour (JPEG and
PNG).

An image must hold what its chunk does: its size, 8 bits a sample, and three colours, or one for a chunk of
one colour. A grey image in a chunk of three colours, 16-bit samples or an alpha channel are an error. A
PNG with a palette is read as the colours of the palette.

A JPEG image is decoded to RGB as the stream says: by its JFIF or Adobe marker and, without them, by
the identifiers of its components: RGB when they are the letters `R`, `G` and `B`, else YCbCr. With `"encoded_color_space": "rgb"`, an image of the codec `jpeg` that has neither marker is read as
RGB; a marker still decides, as the text of that codec asks. The `colorspace_jpeg` of `imagecodecs_jpeg` decides
over the markers, as in imagecodecs. A configuration that asks for other samples than RGB or grey, or that
keeps the tables outside the chunks, is refused.

A list of codecs has at most 8, for the chunks as for the index of a shard.

Any other name is refused, with the name in the error, even when the codec says
`"must_understand": false`: its chunks may need it. A caller can say which of the codecs above a name
stands for (`EngineBuilder::zarr_codec` in Rust, `zarr_codecs` in Python, `zarrCodecs` in JavaScript). The error of
an unknown name says so. The configuration of such a codec for JPEG may hold the settings above, which
mean the same: `"encoded_color_space": "rgb"` is followed, and samples other than RGB or grey, or tables
outside the chunks, are refused. Other settings, such as a quality, are ignored, and so is a configuration that is
not there. The format, the size and the colours of the images are checked as under the names of the
table. The name cannot be empty. The names of the table, and those that the specification of Zarr has (`blosc`,
`sharding_indexed`), keep their meaning: the engine refuses to give them another one.

## Missing data

A chunk is not stored when its file is not there, or when the index of its shard says so. Its pixels
have the fill value. A chunk of one colour that is not stored gives the fill value for that colour only.

A file that is not found is always a chunk of the fill value, so a slide copied in part
cannot be told from a whole one: its lost chunks read as background, without an error.

## Properties

| Property | From |
|---|---|
| `openslide.mpp-x`, `openslide.mpp-y` | the `scale` of level 0, times the `scale` of the whole image, when the axis has a `unit` of length |
| `openslide.background-color` | `fill_value`, for the three colours |
| `ome.name`, `ome.version` | the name of the image, the version of OME-Zarr |
| `zarr.<name>` | the attributes of the group beside `ome`: texts, numbers and booleans; those in objects by their path (`zarr.scanner.model`) |

There is no `openslide.vendor`, no objective power, no associated image and no ICC profile: OME-Zarr has no
place for them.

## Quirks

- The names `jpeg`, `png` and `webp` are not in the core specification of Zarr. `jpeg` is a
  registered extension; the names with `imagecodecs_` are those of the Python package imagecodecs.
- Some writers store the colours first (`c`, `y`, `x`), which image codecs cannot take as they are: they add
  a `transpose`, or store plain samples.

## How lamelle reads it

- **Open**: the `zarr.json` of the group, then those of all the levels at once. No chunk is touched. A
  `zarr.json` of more than 4 MiB is refused (`Limits::tag_bytes` can lower it).
- **Files**: one blob stands for all the files of a slide, at most 8,388,608. A file is opened by the first
  read that needs it. 32 local files, or 1,024 of a store, are kept open. What was seen of a file
  is remembered: a file that is replaced, added or removed while the slide is open is an error once it is
  opened again.
- **Files of a read**: each is a request. A level of more than 1,024 files whose files (chunks, or
  shards) are less than 64 pixels wide or high is refused (`Error::Unsupported`), unless they are as
  wide or high as the level. In such a level, a read of 256 x 256 pixels opens 75 files at most,
  and one of 16,384 x 16,384 in files of 256 x 256 and one colour opens 12,288.
- **Files of one read**: a region, a tile, a thumbnail or a Deep Zoom tile asks for 65,536 files
  at most: those of chunks, one for each colour when they are apart, or the shards. Over that, the
  read fails (`Error::Unsupported`) before anything is asked, and the error gives the number of
  files. A composed Deep Zoom read (`composed_levels`) is counted whole, not by its blocks. A shard
  takes more than one request: its first block and its index, both kept, then those of its chunks.
  The largest window of the default `Limits::read_bytes` (1 GiB) covers 5,625 files of 256 x 256
  pixels, 16,875 with the colours apart. A reduced read (`reduce`, `reduced_decode`) covers more of
  a level for the same bytes, and can meet the limit on files of that size.
  A large read is made in bands, rows of chunks after rows of chunks, and asks for the files of each
  band in its turn.
- **Images without a pyramid**: a thumbnail, or a Deep Zoom tile of an overview, reads the whole of
  the smallest level that is large enough. A level of more than 65,536 files cannot be read so: it
  takes a pyramid, larger chunks or shards. In files of 64 x 64 pixels that is a level of more than
  16,384 x 16,384 pixels; with the colours apart, a third of the pixels. In larger files, another
  limit comes first: the level is read as one region, so the default `Limits::read_bytes` refuses one
  of more than 18,918 x 18,918 pixels. The composed levels of Deep Zoom (`composed_levels`) read it a
  block at a time and do not meet that one: they go up to 65,536 files, 65,536 x 65,536 pixels in
  files of 256 x 256. The requests are sent even when no file is there, and a `zarr.json` of a few
  hundred bytes can describe such a level.
- **Shard indexes** are read once, checked, and kept in the metadata cache. A shard of more than 1,048,576
  chunks is refused. The indexes that a read needs are fetched together.
- **Names**: the path of a chunk is made of numbers only. The path of a level comes from the file, and must
  stay in the directory of the image: `..` is refused.
- **Symbolic links** on a local disk: a `zarr.json` or a file of chunks that is a link is an error, never a
  missing chunk. A link to a directory is followed, so a level may be on another disk. In a directory that
  other people write to, remove the links first ([SECURITY.md](../SECURITY.md)).
- **Local files** of one chunk are read whole, not mapped. Shards are mapped as `LocalOptions` says.
- **Stores**: the slide is given by its prefix, or by its `zarr.json`. A shard is fetched in blocks of
  1 MiB, kept in the block cache, and read ahead as other files. The first read of a shard waits for three
  requests: its first block, which gives its length, its index, and its chunks. A file of one chunk
  of up to 1 MiB takes one request. A missing file costs one request, once.
- **Opening by the `zarr.json`** lists nothing: each document and chunk is asked for by its name.
- **Opening by a prefix** lists what is right under it, to tell an image from a DICOM series. S3, Google
  Cloud Storage and Azure list that level alone, however many chunks the levels have. Opening sends two
  listings: one to see that the prefix is a directory, one of what it holds, 1,000 entries a request. An
  HTTP server, or a client of the caller's own, lists every object under the prefix: past 10,000 of them
  the listing is given up and the `zarr.json` asked for. It is asked for too when an HTTP server has no
  listings or lists nothing, and when the credentials may not list. Such credentials get "forbidden" for a
  missing file, which is an error: they read a slide whose chunks are all stored.
  Without a listing, the `zarr.json` is not asked for below a name with the extension of another format: a
  directory named like `slide.tif` is opened by the address of its `zarr.json`.
- **In a browser** nothing is listed: a URL that is no file, and has not the extension of another format, is taken for
  the folder of an image, whose `zarr.json` is asked for. The URL of each file is that of the folder, the name of the file with its
  special characters encoded, and the query of the URL given. A name with a part that is empty, `.` or
  `..` is refused, so that no file is asked for outside the folder.
- **Caches**: the files of a slide have no common version, so each open of a slide has decoded tiles of its
  own in the tile cache. Fetched bytes are shared, by the version of each file.

## Compatibility

OpenSlide does not read Zarr. The reader is checked against zarr-python 3.5 with imagecodecs, and
against the Rust crate `zarrs` 0.23: the same pixels for every codec of the table, with and without shards,
with the index at the start and at the end, the axes in every order, colours together and apart, chunks left out, both
encodings of the keys, and every sampling of JPEG.

## Open items

- Several images in `multiscales`: only the first is read.
- 16-bit samples, other numbers of channels and fluorescence.
- `omero` display settings and `labels` are ignored.
- Zarr version 2 with OME-Zarr 0.4, and the Blosc codec.

## References

- Zarr version 3 core specification: <https://zarr-specs.readthedocs.io/en/latest/v3/core/index.html>
- The sharding codec: <https://zarr-specs.readthedocs.io/en/latest/v3/codecs/sharding-indexed/index.html>
- Registered extensions: <https://github.com/zarr-developers/zarr-extensions>
- OME-Zarr 0.5: <https://ngff.openmicroscopy.org/0.5/>
