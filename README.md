<h1 align="center"><img src="assets/lamelle.svg" alt="lamelle" width="420"></h1>

[![CI](https://github.com/AzAvalon/lamelle/actions/workflows/ci.yml/badge.svg?branch=develop)](https://github.com/AzAvalon/lamelle/actions/workflows/ci.yml)
[![Crates.io](https://img.shields.io/crates/v/lamelle)](https://crates.io/crates/lamelle)
[![docs.rs](https://img.shields.io/docsrs/lamelle)](https://docs.rs/lamelle)
[![PyPI](https://img.shields.io/pypi/v/lamelle)](https://pypi.org/project/lamelle/)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)
[![MSRV](https://img.shields.io/badge/rustc-1.99%2B-orange.svg)](#support)

lamelle reads whole-slide images: the very large image pyramids of digital pathology. It is
written in Rust. It reads local files, and files in object storage (S3, GCS, Azure, HTTP),
without downloading them first.

- **19 formats, one API.** Aperio SVS, generic, Philips, Huron, Trestle and OME TIFF, ARGOS,
  Leica SCN, Roche BIF, Hamamatsu NDPI, VMS and VMU, 3DHISTECH MIRAX, DICOM WSI, Olympus VSI,
  Zeiss CZI, Philips iSyntax, KFBio KFB and OME-Zarr 0.5. The format is found from the file's
  content; VSI and MIRAX also by their extension.
- **Built for servers.** A `Slide` is a cheap handle that every thread can share. An engine
  holds one tile cache and one pool of decode threads for all its slides.
- **Fast on object storage.** A read fetches only the bytes it needs, in as few requests as it
  can. Fetched bytes can be kept in memory and on disk.
- **Close to OpenSlide.** The same names for the properties it gives, and the same levels except on
  Roche BIF. The same JPEG pixels as OpenSlide 4.0.1, apart from a few cases (see the
  [crate README](crates/lamelle/README.md#pixels-and-openslide)).
- **Decoders in Rust.** One decoder per format, all written in Rust: lamelle-jpeg,
  lamelle-j2k, lamelle-jxr and lamelle-zstd. No C decoder to build. The features that open URLs
  build AWS-LC, the TLS library, and need a C compiler.

## Example

```sh
cargo add lamelle
```

This example is copied from [crates/lamelle/README.md](crates/lamelle/README.md), where the
doc tests compile it.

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

The [guide](crates/lamelle/GUIDE.md) shows the rest: engines and settings, your own buffers,
async reads, object storage, custom store clients, tiles, Deep Zoom, errors, untrusted
files and logs. The [examples](examples/README.md) are small programs you can run.

## Get the best speed

**Read [TUNING.md](TUNING.md) before you use lamelle in production.** It is short, and it can change your
speed several times over, above all for slides in object storage:

- **Ask for several reads at once.** On S3, 32 reads at once instead of 4 made random reads 2.8 times
  faster and scans 1.5 times faster. lamelle cannot do this for you.
- **On a slow link, change two settings for random reads or a viewer.** Random reads were 2.4 to 3.7 times
  faster. Do not keep these settings for scans: they can make them slower.
- **For scans of MIRAX, iSyntax or OME-TIFF slides on S3 in the same region, set `readahead` to 16 MiB**
  ([how much it gains](TUNING.md#readahead)).
- **If you read the same remote slides again, use [a disk cache](TUNING.md#a-disk-cache).**
- **If memory is short, lower the [two memory caches](TUNING.md#memory):** 256 MiB and 1 GiB by default.

On local files, keep the default settings.

## Python and the browser

- [Python](lamelle-py/README.md): `pip install lamelle`, NumPy arrays, reads from many threads.
- [WebAssembly](lamelle-wasm/README.md): `npm install lamelle`, slides read in the browser, with a tile source for
  OpenSeadragon.
- [lamelle viewer](https://azavalon.github.io/lamelle-viewer/): try it in your browser, on your own
  slides or on slides from a URL.

## Features

The default build reads local files. Each Cargo feature adds one thing:

| Feature | Adds |
|---|---|
| `s3`, `gcs`, `azure`, `http` | opening `s3://`, `gs://`, `az://`, `abfs(s)://` and `http(s)://` URLs |
| `object-store` | `Slide::open_store`, to open slides with an `object_store` client of your own |
| `deepzoom` | Deep Zoom tiles (`lamelle::deepzoom`) and `Slide::thumbnail` |
| `avx512` | AVX-512 kernels in the decoders, for the x86-64 processors that have it (Ice Lake, Zen 4 and later); the others keep AVX2, and the pixels are the same. Off by default, and not in the Python wheels or the npm package |
| `tracing` (default) | the library's events sent to the `tracing` crate |

## Support

- Linux (x86-64, aarch64), macOS (Apple silicon) and Windows (x86-64).
- Rust 1.99 or later, edition 2024.
- Every slide is treated as untrusted input. Report a vulnerability as
  [SECURITY.md](SECURITY.md) explains.

## Documentation

- [GUIDE.md](crates/lamelle/GUIDE.md): the Rust API, with examples. Every item is described on
  [docs.rs](https://docs.rs/lamelle).
- [TUNING.md](TUNING.md): the settings and the number of reads that suit your slides, your link and your way
  of reading, with measured gains and costs.
- [MIGRATION.md](MIGRATION.md): upgrading from 0.2 or 0.3 to 0.4, for Rust, Python and JavaScript.
- [ARCHITECTURE.md](ARCHITECTURE.md): how lamelle works inside.
  [specs/design-notes.md](specs/design-notes.md): why it is built this way.
- [specs/](specs/README.md): one file per slide format.
- [bench/](bench/README.md): the benchmark and the pixel tests against OpenSlide.
- [Benchmark results](https://azavalon.github.io/lamelle/): lamelle against OpenSlide and
  fastslide, on every merge to develop and on every release, with charts per format and scenario.
- [ROADMAP.md](ROADMAP.md): what is planned, and where lamelle is still slower.
- [CONTRIBUTING.md](CONTRIBUTING.md): how to build, test and send changes.

## Acknowledgements

[OpenSlide](https://openslide.org) defined the property names, the level geometry and the test
data that lamelle follows. [fastslide](https://github.com/NKI-AI/fastslide) was an inspiration
and the pixel reference for iSyntax, VSI and CZI JPEG XR.
[libisyntax](https://github.com/LUMCPathAI/libisyntax) showed how iSyntax files are laid out.
The KFB layout and reading rules follow petunia-kfbio from petunia 0.1.2 by ymvk
(https://github.com/ymvk/petunia, doi:10.5281/zenodo.24953864), used under MIT OR Apache-2.0
with the author's permission.

## License

MIT or Apache-2.0, at your option. Unless you state otherwise, a contribution you submit is
licensed the same way, without any other terms.
