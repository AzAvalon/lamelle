# Fuzz targets of lamelle

Coverage-guided fuzzing ([cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz), libFuzzer). A
target passes when every input ends in a result, `Ok` or an error. A panic, a hang, a crash,
more memory than the limit, or an error of kind `Internal` (a panic the library caught) is a
bug.

| Target | Input | Reaches |
|---|---|---|
| one per driver: `dicom-series`, `mrxs`, `vsi`, `dicom`, `vms`, `vmu`, `isyntax`, `czi`, `kfb`, `ndpi`, `trestle`, `leica`, `aperio`, `huron`, `bif`, `philips`, `argos`, `ome-tiff`, `generic-tiff` | the slide's files (layout below) | that driver's probe and open, then reads of every level, data regions, associated images, ICC profile, the first tile |
| `jpeg`, `j2k`, `jpegxr`, `tiff_samples`, `dicom_rle` | mode bytes, then the stream | the decoders, with the arguments the formats give them |
| `xml` | DTD flag, document | the XML parse of the formats' metadata and its nesting check |

A driver target opens its input with that driver only, on an engine with low limits and small
caches (`lamelle::fuzzing::engine`). A slide of one file is the input itself. A slide of
several files (`dicom-series`, `mrxs`, `vsi`, `vms`, `vmu`, `trestle` with its `.Full` macro) takes each file but the last as a
4-byte little-endian length and that many bytes; the last file takes what is left. The paths
are in `lamelle::fuzzing::DRIVER_TARGETS`. A new driver adds one line there and one in
`formats::registry::fuzz_driver`; a unit test checks that every driver has a target.

## Running

Nightly Rust and cargo-fuzz. From `crates/lamelle`:

```sh
export ASAN_OPTIONS=detect_odr_violation=0   # OpenJPEG defines a static twice, not a bug
cargo +nightly fuzz run -a aperio fuzz/corpus/aperio fuzz/seeds/aperio -- \
  -max_total_time=600 -rss_limit_mb=2048 -max_len=65536 -timeout=30
```

`-a` keeps debug assertions and overflow checks in the optimised build. The driver targets'
seeds are in `fuzz/seeds/<target>/`, in each target's layout: slides written by ignored tests
(`LAMELLE_FUZZ_SEEDS=<dir> cargo nextest run -p lamelle --features fuzzing --run-ignored only -E 'test(/write_fuzz_seed|write_seeds/)'`); a test checks that one of each
target opens. The codec targets' seeds are in `fuzz/seeds/<target>/` too (`jpeg`, `j2k`,
`jpegxr`, `tiff_samples`, `dicom_rle`, `xml`). `fuzz/seeds/slide/` holds single-file slides of
any format and `fuzz/seeds/bundle/` slides of several files (a first byte picks the format).
Inputs that once failed are in `fuzz/regressions/`, in the same directories. A test
(`fuzzing::tests`) replays the seeds and regressions through every target they fit, with the
feature `fuzzing` (`cargo nextest run -p lamelle --features fuzzing`).

## A failure

Make the input small (`cargo +nightly fuzz tmin -a <target> <file>`), fix the library where
the file's value enters (a bound or a checked operation), and keep the input in
`fuzz/regressions/<target>/` (`slide/` for a slide of one file) or as a unit test next to
the code.
