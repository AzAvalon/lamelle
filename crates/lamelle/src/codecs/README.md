# `src/codecs/`: decoders

Chunk bytes go in, and a checked `Chunk` comes out (RGB8, in a buffer of the core's pool).
`CodecSet::new(CodecOptions)` picks the back-end of each codec once; it implements the core's
`Decoders` for every `Codec` variant. C decoders are used only through dependencies,
and only when an engine asks for them by name: `Auto` is the pure-Rust back-end on every build,
so a Cargo feature never changes another build's pixels. The design:
[Codecs](../../../../ARCHITECTURE.md#codecs).

| File | Decodes | Back-ends | Notes |
|---|---|---|---|
| `jpeg/decode.rs` | JPEG: tiles, abbreviated streams joined to TIFF `JPEGTables`, RGB-coded streams, DCT-scaled decodes (1/2, 1/4, 1/8), lossless and 12-bit streams | lamelle-jpeg; libjpeg-turbo (`turbojpeg`, built from source, needs nasm) when asked | the same bytes from both; a lossless stream is decoded whole and box-averaged at a reduced scale |
| `jpeg/header.rs` | JPEG headers: marker segments up to the scan, the frame size patched into a copy, restart markers | | shared with the NDPI and VMS drivers |
| `jpeg/rust.rs`, `jpeg/turbo.rs` | the two JPEG back-ends | | `turbo.rs` holds the only JPEG `unsafe`, in its `ffi` module; `rust.rs` keeps one decoder a thread |
| `jpeg/restart.rs` | restart segments of one image decoded as one frame (`Codec::RestartJpeg`: NDPI, VMS) | as JPEG | |
| `j2k/` | JPEG 2000 (Aperio 33003/33005, DICOM including HTJ2K, VSI) | j2k; OpenJPEG (`openjpeg`) when asked | YCbCr by table lookups; the main header is checked before either decoder allocates; reduced resolutions skip wavelet levels in both; `openjpeg.rs` holds the FFI |
| `jpegxr.rs` | JPEG XR (Zeiss CZI subblocks), 8- and 16-bit RGB/BGR | lamelle-jxr (pure Rust) | jxrlib's pixels; size and layout checked against the subblock before decoding; one decoder a thread |
| `samples.rs` | TIFF sample codecs: LZW (weezl; old-style LSB-first LZW too), deflate (flate2 on zlib-rs), PackBits, Zstandard, raw; predictor 2; YCbCr data units; 16-bit samples to 8 | Rust | `SAMPLE_COMPRESSIONS` is what TIFF directories are checked against at open |
| `ycbcr.rs` | YCbCr to RGB tables: the JPEG 2000 ones (OpenSlide's formula) and TIFF's (libtiff's, from `YCbCrCoefficients` and `ReferenceBlackWhite`) | Rust | built once by the codec set, shared by every decode |
| `png.rs`, `bmp.rs` | MIRAX PNG and 24-bit BMP images | png; Rust | the size must be the level's |
| `rle.rs` | DICOM RLE Lossless | Rust | |
| `raw.rs` | uncompressed DICOM frames; CZI subblocks, uncompressed or Zstandard (v0, v1, HiLo) | Rust | |
| `zstandard.rs` | Zstandard frames into a buffer of known size (TIFF 50000, CZI) | lamelle-zstd; libzstd (feature `libzstd`) in its place | the same bytes from both; one decoder a thread |
| `sniff.rs` | Olympus VSI tiles: JPEG 2000, JPEG or raw RGB by their first bytes | as JPEG and JPEG 2000 | |
| `set.rs` | `CodecSet`, `CodecOptions`, the `Decoders` implementation, `HEAVY_PIXELS` | | the frame size rules each format asks for (`FrameRule`) |
| `check.rs`, `env.rs`, `fields.rs` | size checks before allocation, what one decode works with, header field readers | | |

The two JPEG back-ends give the same bytes on every stream of the differential test
(`streams.rs`, `lamelle_jpeg_and_libjpeg_turbo_give_the_same_pixels`). The two JPEG 2000
decoders are at most 1 level apart, where j2k's 9/7 wavelet rounds with fused multiply-adds
(`the_rust_and_openjpeg_decoders_differ_by_a_few_levels`). The golden corpus is recorded once per
back-end set for that reason (`LAMELLE_GOLDEN_UPDATE=1` records a set again).

Format-owned decoders stay with their format: the iSyntax Hulsken decoder and wavelet synthesis
(`Codec::Custom`).
