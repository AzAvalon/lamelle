# `src/codecs/`: decoders

Chunk bytes go in, and a checked `Chunk` comes out (RGB8, in a buffer of the core's pool).
`CodecSet::new()` implements the core's `Decoders` for every `Codec` variant. Every decoder is
Rust; there is one per codec, so no setting or Cargo feature changes the pixels. The design:
[Codecs](../../../../ARCHITECTURE.md#codecs).

| File | Decodes | Decoder | Notes |
|---|---|---|---|
| `jpeg/decode.rs` | JPEG: tiles, abbreviated streams joined to TIFF `JPEGTables`, RGB-coded streams, DCT-scaled decodes (1/2, 1/4, 1/8), lossless and 12-bit streams | lamelle-jpeg | libjpeg-turbo's bytes; a lossless stream is decoded whole and box-averaged at a reduced scale |
| `jpeg/header.rs` | JPEG headers: marker segments up to the scan, the frame size patched into a copy, restart markers | | shared with the NDPI and VMS drivers |
| `jpeg/rust.rs` | the calls into lamelle-jpeg | | one decoder a thread |
| `jpeg/restart.rs` | restart segments of one image decoded as one frame (`Codec::RestartJpeg`: NDPI, VMS) | as JPEG | |
| `j2k/` | JPEG 2000 (Aperio 33003/33005, DICOM including HTJ2K, VSI) | lamelle-j2k | YCbCr by table lookups; the main header is checked before the decoder allocates; reduced resolutions skip wavelet levels |
| `jpegxr.rs` | JPEG XR (Zeiss CZI subblocks), 8- and 16-bit RGB/BGR | lamelle-jxr (pure Rust) | jxrlib's pixels; size and layout checked against the subblock before decoding; one decoder a thread |
| `samples.rs` | TIFF sample codecs: LZW (weezl; old-style LSB-first LZW too), deflate (flate2 on zlib-rs), PackBits, Zstandard, raw; predictor 2; YCbCr data units; 16-bit samples to 8 | Rust | `SAMPLE_COMPRESSIONS` is what TIFF directories are checked against at open |
| `ycbcr.rs` | YCbCr to RGB tables: the JPEG 2000 ones (OpenSlide's formula) and TIFF's (libtiff's, from `YCbCrCoefficients` and `ReferenceBlackWhite`) | Rust | built once by the codec set, shared by every decode |
| `png.rs`, `bmp.rs` | MIRAX PNG and 24-bit BMP images | png; Rust | the size must be the level's |
| `rle.rs` | DICOM RLE Lossless | Rust | |
| `raw.rs` | uncompressed DICOM frames; CZI subblocks, uncompressed or Zstandard (v0, v1, HiLo) | Rust | |
| `zstandard.rs` | Zstandard frames into a buffer of known size (TIFF 50000, CZI), or of the size they state up to a limit (Zarr) | lamelle-zstd | libzstd's bytes; one decoder a thread |
| `webp.rs` | WebP images, lossless and lossy (Zarr) | image-webp | the size must be the chunk's |
| `packed.rs` | byte codecs around another codec: Zstandard, gzip, CRC-32C (`Codec::Packed`: Zarr) | as the codec, and flate2 | each step's output is bounded |
| `crc32c.rs` | the CRC-32C behind Zarr bytes and shard indexes | Rust | |
| `sniff.rs` | Olympus VSI tiles: JPEG 2000, JPEG or raw RGB by their first bytes | as JPEG and JPEG 2000 | |
| `set.rs` | `CodecSet`, the `Decoders` implementation; what each codec can do is one table in the core (`core/ability.rs`) | | the frame size rules each format asks for (`FrameRule`); the planes of `Codec::Planes`, JPEG ones decoded as grey samples, interleaved |
| `check.rs`, `env.rs`, `fields.rs` | size checks before allocation, what one decode works with, header field readers | | |
| `expand.rs` | grey, separate planes and extra samples to RGB, for every codec that decodes to them | | |

JPEG 2000 and JPEG XR decode a part of a chunk (`DecodeReq::region`, in the chunk's pixels at
the read's resolution) with the pixels of the whole decode cut to it: lamelle-j2k reads and
decodes the code-blocks the region needs when the codestream has the wavelet levels of the
reduction and the image starts on a multiple of it (else the picture is decoded whole and cut),
and lamelle-jxr decodes the macroblocks the region and its filters reach, in the stream's tiles
it touches. A region decode that fails falls back to the whole decode cut, in both decoders,
so a fault of it costs time, never a read, and an error is the whole decode's; lamelle-j2k's
failures are remembered per codestream on each thread (a bounded list), so a codestream it
refuses is not tried again. The other way round, damage in a part of a stream that a region
does not reach lets that region decode while the whole decode fails: the first read of a
large chunk may succeed and the next one, which decodes the chunk whole, fail. A region that
misses the picture is the whole decode cut, so the stream is checked as for any region. A part
saves nothing on the 256 x 256 tiles of JPEG 2000 slides (every region needs
most of their code-blocks), and most of the decode of a 2056 x 2464 CZI camera tile for a
512 x 512 window (its stream is tiled by about 240 pixels). lamelle-jxr's reduced scales (1/4
from the DC and low-pass bands, 1/16 from the DC band) are not used: their pixels are not the box
average of the whole decode (on the CZI test slide's tiles, 1/4 differs from it in 74 % of the
samples, by 3.7 levels on average and 72 at most).

JPEG tiles (`Codec::Jpeg`) decode a part too, with lamelle-jpeg's crop
(`DecodeOptions::with_crop`), from tiles of 1 Mpx of which the read paints a quarter or less
(`RegionWorth::LARGE`): at least three quarters of the transform and colour conversion is
skipped then. In a tile of one scan, the scan below the part is not read, and restart intervals
that hold nothing of the part are passed over. The rest of the scan has to be read from its
start, so a part costs a third to two thirds of a tile without restart markers: the first four
reads of a level decode whole tiles (`RegionWorth::after`), as they may be the start of a scan
or of a viewer. A tile whose marker an Aperio scanner may have overwritten is always decoded
whole.

**A damaged JPEG tile may give wrong pixels without an error, and a read of a part checks less
than a read of the whole tile.** What a part sees of the damage depends on the tile:

- One scan, no restart markers: damage below the part is not seen. Damage above it is an error
  only if the decoder meets a code that does not exist or the end of the data; otherwise the part
  may hold wrong pixels, until a read of the whole tile fails.
- One scan with restart markers: the markers are counted first, and a tile that lacks some is
  decoded whole. Damage inside an interval that holds nothing of the part is not seen, and
  changes no pixel of the part.
- Several scans (progressive, or one scan a component): every scan is read to its end, so a part
  sees what the whole decode sees.

A part that fails at full scale is an error at once. A decode that fails at a reduced scale,
of a part or of the tile, is made once more, whole and at full scale, and averaged: a tile is
decoded twice at most.

The restart-marker JPEG blocks of NDPI and VMS (`Codec::RestartJpeg`) use the same crop, from
blocks of 2^15 pixels of which the read paints half or less (`Decoders::region_worth`): the inverse DCT, upsampling and colour
conversion of the blocks outside the part, and the MCUs after its last row, are skipped. The
part's left edge is widened to a whole iMCU inside the decoder, its columns dropped in place
(`jpeg/rust.rs`). The crop decodes in strict mode, which passes over the restart intervals
holding no MCU of the part to the next marker without decoding them, and decodes nothing after
the part's last row: that data is not checked, so a corrupt NDPI or VMS block can be read as a
part where its whole decode fails (the block's marker count is still checked before either).

What each codec stream decodes to is recorded in the test kit's codec table (`streams.rs`,
`crates/lamelle-testkit/golden/codecs/pure-rust.json`); `LAMELLE_GOLDEN_UPDATE=1` records it again. lamelle-j2k is at most 1
level from OpenJPEG, where its 9/7 wavelet rounds with fused multiply-adds.

Format-owned decoders stay with their format: the iSyntax Hulsken decoder and wavelet synthesis
(`Codec::Custom`).
