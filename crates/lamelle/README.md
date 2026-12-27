<p align="center"><img src="https://raw.githubusercontent.com/AzAvalon/lamelle/main/assets/lamelle.svg" alt="lamelle" width="360"></p>

# lamelle

lamelle reads whole-slide images: the very large image pyramids of digital pathology. It is
written in Rust. It reads local files, and files in object storage (S3, GCS, Azure, HTTP),
without downloading them first.

It reads Aperio SVS, generic, Philips, Huron, Trestle and OME TIFF, ARGOS, Leica SCN, Roche
BIF, Hamamatsu NDPI, VMS and VMU, 3DHISTECH MIRAX, DICOM WSI, Olympus VSI, Zeiss CZI, Philips
iSyntax, KFBio KFB and OME-Zarr 0.5. It finds the format from the file's content; VSI and MIRAX
slides are also told by their extension.

## Example

```sh
cargo add lamelle
```

```rust no_run
use lamelle::{ReadRequest, blocking::Slide};

fn main() -> lamelle::Result<()> {
    let slide = Slide::open("CMU-1.svs")?; // or "s3://bucket/CMU-1.svs" with the feature `s3`
    println!("{:?}, {} levels", slide.info().vendor, slide.levels().len());

    // 512 x 512 RGB pixels of the level to read for a 4x downsample, in that level's pixels
    let level = slide.best_level(4.0);
    let request = ReadRequest::builder()
        .location(1024, 2048)
        .level(level)
        .size(512, 512)
        .build();
    let image = slide.read(request)?;
    assert_eq!(image.as_bytes().len(), 512 * 512 * 3);
    Ok(())
}
```

The [guide](https://github.com/AzAvalon/lamelle/blob/main/crates/lamelle/GUIDE.md) shows the
rest: engines and settings, your own buffers, async reads, object storage, custom store clients,
tiles, Deep Zoom, errors, untrusted files and logs. The
[examples](https://github.com/AzAvalon/lamelle/blob/main/examples/README.md) are small programs
you can run.

## Python and the browser

- [Python](https://github.com/AzAvalon/lamelle/blob/main/lamelle-py/README.md):
  `pip install lamelle`, NumPy arrays, reads from many threads.
- [WebAssembly](https://github.com/AzAvalon/lamelle/blob/main/lamelle-wasm/README.md): slides
  read in the browser (`npm install lamelle`), with a tile source for OpenSeadragon.

## Features

The default build reads local files. Its decoders are all Rust. The features that open URLs build
AWS-LC, the TLS library, and need a C compiler. Each Cargo feature adds one thing:

| Feature | Adds |
|---|---|
| `s3`, `gcs`, `azure`, `http` | opening `s3://`, `gs://`, `az://`, `abfs(s)://` and `http(s)://` URLs (TLS by AWS-LC, C) |
| `object-store` | `Slide::open_store`, to open slides with an `object_store` client of your own |
| `deepzoom` | Deep Zoom pyramids (`lamelle::deepzoom`) and `Slide::thumbnail` |
| `avx512` | AVX-512 kernels in the decoders, for the x86-64 processors that have it (Ice Lake, Zen 4 and later); the others keep AVX2, and the pixels are the same. Off by default, and not in the Python wheels or the npm package |
| `tracing` (default) | the library's events sent to the `tracing` crate |

## Pixels and OpenSlide

lamelle uses OpenSlide's level geometry and property names. Where OpenSlide copies the stored
JPEG pixels, lamelle returns the same bytes as OpenSlide 4.0.1: its JPEG decoder, lamelle-jpeg,
gives libjpeg-turbo's bytes. Its JPEG 2000 decoder, lamelle-j2k, is within one level of OpenJPEG
where the 9/7 wavelet rounds with fused multiply-adds. lamelle differs from OpenSlide where
OpenSlide resamples (levels whose downsample is not a whole number, tiles at fractional positions
in MIRAX and CZI), for the tile positions and level sizes of Roche BIF, and for overlapping CZI fields.
`make parity` checks this on the test slides, except for BIF
([bench/tests/parity.rs](https://github.com/AzAvalon/lamelle/blob/main/bench/tests/parity.rs)).

## Support

- Linux (x86-64, aarch64), macOS (Apple silicon) and Windows (x86-64).
- Rust 1.99 or later, edition 2024.
- Every slide is treated as untrusted input: see
  [SECURITY.md](https://github.com/AzAvalon/lamelle/blob/main/SECURITY.md).
- How it works inside:
  [ARCHITECTURE.md](https://github.com/AzAvalon/lamelle/blob/main/ARCHITECTURE.md). Why things
  are as they are:
  [specs/design-notes.md](https://github.com/AzAvalon/lamelle/blob/main/specs/design-notes.md).

## License

MIT or Apache-2.0, at your option.
