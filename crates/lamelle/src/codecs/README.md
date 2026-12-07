# `src/codecs/`: decoders

Chunk bytes go in, and a checked `Chunk` comes out (RGB8, in a buffer of the core's pool).
`CodecSet::new(CodecOptions)` picks the back-end of each codec once; it implements the core's
`Decoders` for every `Codec` variant. C decoders are used only through dependencies,
and only when an engine asks for them by name: `Auto` is the pure-Rust back-end on every build,
so a Cargo feature never changes another build's pixels. The design:
[Codecs](../../../../ARCHITECTURE.md#codecs).

| File | Decodes | Back-ends | Notes |
|---|---|---|---|
| `jpeg/decode.rs` | JPEG: tiles, abbreviated streams joined to TIFF `JPEGTables`, RGB-coded streams, DCT-scaled decodes (1/2, 1/4, 1/8), lossless and 12-bit streams | zune-jpeg; libjpeg-turbo (`turbojpeg`, built from source, needs nasm) when asked | zune-jpeg has no DCT scaling and box-averages a full decode instead; streams of more than 8 bits need libjpeg-turbo |
| `jpeg/header.rs` | JPEG headers: marker segments up to the scan, the frame size patched into a copy, restart markers | | shared with the NDPI and VMS drivers |
| `jpeg/zune.rs`, `jpeg/turbo.rs` | the two JPEG back-ends | | `turbo.rs` holds the only JPEG `unsafe`, in its `ffi` module |
| `jpeg/restart.rs` | restart segments of one image decoded as one frame (`Codec::RestartJpeg`: NDPI, VMS) | as JPEG | |
| `j2k/` | JPEG 2000 (Aperio 33003/33005, DICOM including HTJ2K, VSI) | dicom-toolkit-jpeg2000; OpenJPEG (`openjpeg`) when asked | YCbCr by table lookups; the main header is checked before either decoder allocates; `openjpeg.rs` holds the FFI |
| `jpegxr.rs` | JPEG XR (Zeiss CZI subblocks), 8- and 16-bit RGB/BGR | openreadout-jpegxr (pure Rust, `forbid(unsafe_code)`) | a port of jxrlib, bit-identical to it; size and layout checked against the subblock before decoding |
| `samples.rs` | TIFF sample codecs: LZW (weezl; old-style LSB-first LZW too), deflate (flate2 on zlib-rs), PackBits, Zstandard, raw; predictor 2; YCbCr data units; 16-bit samples to 8 | Rust | `SAMPLE_COMPRESSIONS` is what TIFF directories are checked against at open |
| `ycbcr.rs` | YCbCr to RGB tables: the JPEG 2000 ones (OpenSlide's formula) and TIFF's (libtiff's, from `YCbCrCoefficients` and `ReferenceBlackWhite`) | Rust | built once by the codec set, shared by every decode |
| `png.rs`, `bmp.rs` | MIRAX PNG and 24-bit BMP images | png; Rust | the size must be the level's |
| `rle.rs` | DICOM RLE Lossless | Rust | |
| `raw.rs` | uncompressed DICOM frames; CZI subblocks, uncompressed or Zstandard (v0, v1, HiLo) | Rust, zstd | |
| `sniff.rs` | Olympus VSI tiles: JPEG 2000, JPEG or raw RGB by their first bytes | as JPEG and JPEG 2000 | |
| `set.rs` | `CodecSet`, `CodecOptions`, the `Decoders` implementation, `HEAVY_PIXELS` | | the frame size rules each format asks for (`FrameRule`) |
| `check.rs`, `env.rs`, `fields.rs` | size checks before allocation, what one decode works with, header field readers | | |

The two back-ends of a codec do not give the same pixels. On the streams of the differential
test, zune-jpeg and libjpeg-turbo differ by at most 4 levels, and the two JPEG 2000 decoders by
at most 26 (`streams.rs`, the tests named `*_differ_by_a_few_levels`). One exception: a
JFIF (YCbCr) stream read as RGB, the Adobe marker of `JpegColor::Rgb` spliced before its JFIF
marker, is converted by one JPEG back-end and not by the other (up to 254 levels apart).
The golden corpus is recorded once per back-end set for that reason.

Format-owned decoders stay with their format: the iSyntax Hulsken decoder and wavelet synthesis
(`Codec::Custom`).
