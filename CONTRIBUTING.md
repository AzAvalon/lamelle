# Contributing to lamelle

Thank you for helping. Bug reports, slides that lamelle reads wrongly, fixes and new formats are
all welcome. This page says how to build, test and send a change.

Security issues: do not open a public issue, see [SECURITY.md](SECURITY.md).
Everyone taking part follows the [code of conduct](CODE_OF_CONDUCT.md).

## What you need

The simplest is the CI image, which has every tool and library below:

```sh
docker run --rm -it -v "$PWD:/w" -w /w ghcr.io/azavalon/base:0.5.1-lamelle-debian-dev make test
```

On your own machine:

- Rust: `rust-toolchain.toml` pins the version (rustup installs it on the first build).
- A C compiler: AWS-LC (the TLS library of the object stores) and the Zstandard encoder of the
  tests are built from source; `clang` for `make asan`.
- [cargo-nextest](https://nexte.st) for the tests: `cargo install cargo-nextest --locked`.
- [uv](https://docs.astral.sh/uv/) for the Python bindings, the browser check and the commit hooks.
- For `make lint`, `make parity` and the benchmark: OpenSlide 4.0.1, found by pkg-config. For the
  benchmark's comparison, fastslide too, loaded from `FASTSLIDE_PREFIX/lib/fastslide`
  (`FASTSLIDE_PREFIX` is `/usr` by default). `make lint` also needs
  `rustup target add wasm32-unknown-unknown`. If you do not have these, run it in the CI image.

## Build and test

Every task, in CI too, is a `make` target; the comment above each target in the `Makefile` says
what it does.

```sh
make lint          # rustfmt, clippy on every feature set and target, rustdoc
make test          # unit and synthetic-slide tests (debug build) and the doc tests
make pre-commit    # the commit hooks on the whole tree
```

These need no slides: the tests write the small slides they read. Run them before you open a
pull request.

`make test` runs the decoders on AVX2 at most, whatever your processor has. If you change the feature
`avx512` or update a decoder, also run `make test-avx512` on a processor with AVX-512 (Ice Lake, Zen 4 or
later). CI does not run it.

## Real slides

Some tests read real slides, one per format and vendor. They are ignored by default and live in
the slide bucket (Cloudflare R2, read with an access key), in the layout of `tests/data` (the
keys of `bench/slides.toml`). The bucket is not public. Without a key, open the pull request: CI runs
these tests once a maintainer has reviewed it. With a key:

```sh
export AWS_ENDPOINT_URL=https://<account>.r2.cloudflarestorage.com
export AWS_REGION=auto
export AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=...
make pull-slides             # downloads them to tests/data, for the local-file tests
make test-slides             # the other real-slide tests, on the local files
make non-regression-pixels   # every real slide against its stored answers: one pixel changed fails
make parity                  # pixels against OpenSlide 4.0.1
```

`tests/slides.txt` lists every file of the bucket (but `codecs/`, which lamelle does not read)
with its size: `make check-slides` checks a download against it. R2 bills every GET past a free
tier: `make pull-slides` leaves `codecs/` out and downloads in 128 MB ranges (`SLIDES_CHUNK`),
about 240 GETs instead of 4,200. CI compares every real slide with its golden file on each pull
request (`.github/workflows/slides.yml`). The names of its variables and secrets are at the top of
that file.

A slide that lamelle reads wrongly is the most useful bug report. If you can share it, say where
it can be downloaded; if you cannot, the format, the vendor and scanner, and the output of
`cargo run --release -p lamelle --example metadata -- your.slide out/` help.

## Python bindings

`pyproject.toml` is at the repository root; the bindings' sources are in `lamelle-py/`:

```sh
make python        # builds the extension in .venv, checks the types with mypy, runs the tests
```

## Benchmark

`bench/` holds `lamelle-bench` ([bench/README.md](bench/README.md); how and where it runs:
[BENCH.md](BENCH.md#how-we-benchmark)). A maintainer adds the `bench` label to run the timed A/B
benchmark (`make bench-self` in `bench.yml`): tiles/s, p95, p99 and peak memory against the
base, in a comment, on local files. The benchmark reads the slide bucket in place (S3 numbers)
only on a release and on a run started by hand with `bucket`: each tile read there is a paid R2
request, half a million a run ([bench/README.md](bench/README.md#make-targets)). A change made
for speed says what it gains, measured.

## Rules the code follows

- **Untrusted input.** A slide may be hostile. Sizes, offsets and counts read from a file are
  checked before any arithmetic or allocation (checked math, caps from `Limits`), and a fix to a
  parser comes with a test on a crafted file. The fuzz targets are in
  [crates/lamelle-core/fuzz/](crates/lamelle-core/fuzz/README.md).
- **32-bit targets.** `usize` is 32 bits on WebAssembly: a `u64` or `i64` becomes a `usize`
  through `core::cursor::to_usize` (an error past the address space) or
  `core::cursor::saturating_usize` (a bound, or a value checked after), never `as usize`
  (ARCHITECTURE.md, "Limits"). A `u32` becomes a `usize` losslessly, but a product of two of
  them (`w as usize * h as usize`) can overflow 32 bits: it is bounded first (`Limits`,
  `check_size`) or computed with `checked_mul`. `make test-32bit` runs the tests on i686 Linux.
- **Pixels.** lamelle matches OpenSlide where OpenSlide is right, and follows the file where it
  is not; a change that alters the pixels of a format says so, and a different rendering is
  opt-in.
- **Dependencies.** Edition 2024, MSRV in `Cargo.toml`. Requirements at the major version
  (`"1"`, not `"1.7"`) unless a newer minor is needed (say why in a comment), without default
  features. New features are opt-in: the default features stay `tracing` only.
- **Style.** `use` imports rather than long paths, unit tests at the end of the file they test,
  integration tests in `tests/`. Comments and docs in plain sentences; every public item has one
  (`missing_docs`), in the Rust API, in `__init__.pyi` and in `lamelle.d.ts`.
- **Formats.** A new format comes with its specification in [specs/](specs/README.md), tests on
  synthetic files, and a `[[slide]]` in `bench/slides.toml` with a sample in the slide bucket
  when one can be shared.

## Commits and pull requests

- Branch from `develop` and open the pull request against `develop`.
- Commit messages follow [Conventional Commits](https://www.conventionalcommits.org): they make
  the version and the changelog at release (`feat:` a minor version; `fix:`, `perf:`, `refactor:`
  and `chore:` a patch; `docs:`, `test:` and `ci:` none). Keep one change per commit.
- CI must pass: lint, the module rules, the tests on Linux (x86-64 and i686), the Python
  bindings, the browser binding, the build of the fuzz targets, and the real-slide tests. The
  label `full-ci` adds the sanitizers and a minute of fuzzing per target.
  From a fork, the first CI runs once a maintainer approves them, and the real-slide tests
  (which read the slide bucket) once a maintainer has reviewed the change: each new push waits
  for a new approval.

## License

lamelle is licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option. Unless you explicitly state otherwise, any
contribution intentionally submitted for inclusion in lamelle by you, as defined in the
Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
