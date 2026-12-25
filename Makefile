# Every task of lamelle, the same on a laptop and in CI: each CI job runs one or more of these
# targets in the CI image (ghcr.io/azavalon/base:<version>-lamelle-debian-dev), which has every
# tool and library they need (Rust toolchains and targets, cargo tools, OpenSlide, fastslide,
# Firefox, Node.js, uv, the AWS CLI). Outside that image, CONTRIBUTING.md lists what to install.
#
# Real slides: a Cloudflare R2 bucket, read with the AWS CLI and the AWS_* variables
# (AWS_ENDPOINT_URL, AWS_REGION=auto, AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY), downloaded to
# LAMELLE_TEST_DATA (default tests/data, ignored by git).

SHELL := /bin/bash
.SHELLFLAGS := -eu -o pipefail -c

LAMELLE_TEST_DATA ?= $(CURDIR)/tests/data
SLIDES_BUCKET ?= s3://lamelle-ci-assets
# Python of `make python` (uv downloads it when missing) and the dependency resolution
PYTHON ?= 3.15
RESOLUTION ?= highest
# The pinned nightly of the CI image (Miri, sanitizers, cargo-fuzz), else the latest
NIGHTLY ?= $(or $(RUST_NIGHTLY),nightly)
# Firefox of `make wasm-test`: Firefox ESR in the CI image
FIREFOX ?= $(or $(shell command -v firefox-esr || command -v firefox),/snap/bin/firefox)
export FIREFOX

# Unit tests and fuzz replays live in the core; public API tests and examples in the facade.
LAMELLE_PACKAGES := -p lamelle-core -p lamelle

# The golden corpus is recorded for x86-64-v3 and its checker (api::golden) refuses another build:
# its tests run only on an x86-64 Linux CPU with the x86-64-v3 features, which .cargo/config.toml
# builds for. Elsewhere they are left out.
X86_64_V3 := $(shell [ "$$(uname -m)" = x86_64 ] && grep -m1 '^flags' /proc/cpuinfo | tr ' ' '\n' \
	| grep -cxE 'avx2|bmi2|fma|movbe')
NOT_GOLDEN := $(if $(filter 4,$(X86_64_V3)),,-E 'not test(/^api::golden::/)')

# `--all-features` turns the feature `avx512` on. The decoders stay on AVX2 all the same, what the
# default features run, so that no target depends on the processor it runs on. `make test-avx512`
# runs the AVX-512 kernels.
LAMELLE_JPEG_SIMD ?= avx2
LAMELLE_J2K_SIMD ?= avx2
LAMELLE_JXR_SIMD ?= avx2
export LAMELLE_JPEG_SIMD LAMELLE_J2K_SIMD LAMELLE_JXR_SIMD

# The real-slide golden checks: every real slide read and compared with its stored answers.
GOLDEN := test(/^api::golden::/) | binary(deepzoom_golden)
# Ignored tests that a harness runs, not `--run-ignored all`: through a local S3 server, and the
# browser's (`make wasm-test` runs those)
HARNESS := test(/local_s3_server|from_a_browser|write_browser_site/)

# The machine's target: cargo-fuzz builds for its own target by default, which is musl when it was
# installed as a static binary (as in the CI image)
HOST := $(shell rustc -vV | sed -n 's/^host: //p')

.PHONY: fmt lint rules hack pre-commit semver \
        test test-avx512 test-baseline-cpu test-32bit python fuzz-build fuzz \
        wasm-build wasm-test wasm-pack \
        conformance-full pull-slides check-slides slides-manifest test-slides non-regression-pixels parity parity-fastslide \
        bench-compare bench-self coverage miri asan

## Formats the code (`make lint` checks it).
fmt:
	cargo fmt --all

## rustfmt, clippy on every feature set (all, default, none, the browser target), the test kit,
## the benchmark (with fastslide: the CI image has it) and the bindings, rustdoc.
lint:
	cargo fmt --all --check
	cargo clippy $(LAMELLE_PACKAGES) --all-targets --all-features -- -D warnings
	cargo clippy $(LAMELLE_PACKAGES) --all-targets -- -D warnings
	cargo clippy $(LAMELLE_PACKAGES) --all-targets --no-default-features -- -D warnings
	cargo clippy $(LAMELLE_PACKAGES) --no-default-features --target wasm32-unknown-unknown -- -D warnings
	cargo clippy $(LAMELLE_PACKAGES) --no-default-features --features deepzoom --target wasm32-unknown-unknown -- -D warnings
	cargo clippy -p lamelle-testkit --all-targets -- -D warnings
	cargo clippy -p lamelle-bench --all-targets --features fastslide -- -D warnings
	cargo clippy -p lamelle-py --all-targets -- -D warnings
	cargo clippy -p lamelle-wasm --target wasm32-unknown-unknown -- -D warnings
	cargo clippy -p lamelle-wasm --all-targets -- -D warnings
	RUSTDOCFLAGS="-D warnings" cargo doc $(LAMELLE_PACKAGES) --no-deps --all-features

## The module rules and invariants of ARCHITECTURE.md, and the bench's A/B report (no build).
rules:
	python3 tools/ci/module_rules.py
	python3 tools/ci/invariants.py
	python3 -m unittest discover -s bench/ci -p 'test_*.py'

## Every Cargo feature of the core and the facade builds alone.
hack:
	cargo hack check $(LAMELLE_PACKAGES) --each-feature --no-dev-deps

## The commit hooks on the whole tree (.pre-commit-config.yaml).
pre-commit:
	CI=1 uvx prek@0.5.12 run --all-files --show-diff-on-failure

## The facade's public API against the last release (cargo-semver-checks). Release tags are the bare
## version (.releaserc): the newest without a prerelease part. Before the first release of
## `lamelle` there is nothing to compare with.
semver:
	base=$$(git tag --list '[0-9]*' --sort=-v:refname | grep -E '^[0-9]+\.[0-9]+\.[0-9]+$$' | head -1 || true); \
	if [ -z "$$base" ] || ! git cat-file -e "$$base:crates/lamelle/Cargo.toml" 2> /dev/null; then \
		echo "semver: no release of lamelle yet: nothing to compare"; \
	else \
		cargo semver-checks check-release -p lamelle --baseline-rev "$$base"; \
	fi

## Unit and synthetic-slide tests (no slides needed, debug build) on every feature, then those that
## the default features can change, the browser binding's native tests and the doc tests.
##
## Without the object store clients and Deep Zoom, only the public API, the logs, the errors, the
## local files, the list of formats and the store's stubs are other code: the decoders, the parsers
## and the engine are the same, and their tests run above. `make lint` and `make hack` build every
## set of features.
DEFAULT_FEATURES := package(lamelle) | test(/^(api|core::(error|log|telemetry)|formats::registry|local|store)::/)
test:
	cargo nextest run $(LAMELLE_PACKAGES) -p lamelle-testkit --all-features --no-fail-fast $(NOT_GOLDEN)
	cargo nextest run $(LAMELLE_PACKAGES) --no-fail-fast -E '($(DEFAULT_FEATURES)) & not test(/^api::golden::/)'
	cargo test -p lamelle-wasm
	cargo test $(LAMELLE_PACKAGES) --doc --all-features

## The tests of the pixels on the AVX-512 kernels of the decoders (feature `avx512`). Run by hand: it
## needs a processor that has them (Ice Lake, Zen 4 and later), which a CI runner may not have.
test-avx512:
	grep -qw avx512_vbmi2 /proc/cpuinfo || { echo "test-avx512: this processor has no AVX-512 kernels to run"; exit 1; }
	LAMELLE_JPEG_SIMD=avx512 LAMELLE_J2K_SIMD=avx512 LAMELLE_JXR_SIMD=avx512 \
		cargo nextest run $(LAMELLE_PACKAGES) --all-features --no-fail-fast \
		-E 'test(/^(codecs|api::(golden|same_pixels))::/)'

## x86-64 without the repository's x86-64-v3 default (.cargo/config.toml): the build a baseline
## CPU runs. RUSTFLAGS replaces the configured flags; the golden corpus is left out, and so are the
## modules that compute no pixels (`make test` runs them): the instructions change nothing there.
NO_PIXELS := core::(cache|cursor|error|geom|io|limits|log|size|sync|task|telemetry)|local|store
test-baseline-cpu:
	RUSTFLAGS="-C target-cpu=x86-64" \
		cargo nextest run $(LAMELLE_PACKAGES) --all-features --no-fail-fast \
		-E 'not test(/^(api::golden|$(NO_PIXELS))::/)'

## The tests on i686 Linux, a 32-bit target: sizes and offsets past 4 GiB fail with
## Error::LimitExceeded (Limit::AddressSpace) instead of truncating. Every feature of the API, and
## the replay of the fuzz seeds; the golden corpus is left out. Needs gcc-multilib and
## g++-multilib (in the amd64 CI image).
LAMELLE_32BIT_FEATURES := tracing,s3,gcs,azure,http,deepzoom,fuzzing
test-32bit:
	cargo nextest run $(LAMELLE_PACKAGES) --target i686-unknown-linux-gnu --no-fail-fast \
		--no-default-features --features $(LAMELLE_32BIT_FEATURES) -E 'not test(/^api::golden::/)'
	cargo test $(LAMELLE_PACKAGES) --doc --target i686-unknown-linux-gnu \
		--no-default-features --features $(LAMELLE_32BIT_FEATURES)

## The damaged slides of every format, far more than those of `make test`; fuzz.yml runs it
## each night. Optimized, with the overflow checks and the debug assertions of a test build.
conformance-full:
	LAMELLE_CONFORMANCE=full CARGO_PROFILE_DEV_OPT_LEVEL=2 cargo test -p lamelle-core --all-features --test format_conformance

## The Python package built in place by maturin, then pytest, on Python PYTHON with the
## RESOLUTION of uv (highest, or lowest-direct for the oldest versions pyproject.toml allows).
python:
	uv venv --allow-existing --python $(PYTHON)
	uv pip install --resolution $(RESOLUTION) -e ".[test]"
	uv run --no-sync mypy lamelle-py/python lamelle-py/tests
	uv run --no-sync pytest -v lamelle-py/tests

## Every fuzz target builds (nightly, AddressSanitizer). The seeds and regressions replay in a
## normal test (fuzzing::tests); fuzz.yml runs the targets.
fuzz-build:
	cd crates/lamelle-core && cargo +$(NIGHTLY) fuzz build -a --target $(HOST)

## One fuzz target (`cargo fuzz list` in crates/lamelle-core) for FUZZ_SECONDS, from
## its seeds and the corpus of earlier runs (fuzz/corpus/<target>, kept by fuzz.yml's cache).
## Failing inputs go to fuzz/artifacts/<target>.
FUZZ_SECONDS ?= 60
fuzz:
	mkdir -p crates/lamelle-core/fuzz/corpus/$(FUZZ_TARGET)
	cd crates/lamelle-core && cargo +$(NIGHTLY) fuzz run -a --target $(HOST) $(FUZZ_TARGET) \
		fuzz/corpus/$(FUZZ_TARGET) fuzz/seeds/$(FUZZ_TARGET) -- \
		-max_total_time=$(FUZZ_SECONDS) -rss_limit_mb=2048 -max_len=65536 -timeout=30

## The WebAssembly module of the browser binding, its JavaScript and its workers
## (lamelle-wasm/js) in examples/wasm/pkg. wasm-bindgen-cli must be the version of Cargo.lock's
## wasm-bindgen.
WASM_OUT = $(or $(CARGO_TARGET_DIR),target)/wasm32-unknown-unknown/wasm/lamelle_wasm.wasm
wasm-build:
	cargo build -p lamelle-wasm --target wasm32-unknown-unknown --profile wasm
	rm -rf examples/wasm/pkg
	wasm-bindgen --target web --no-typescript --out-dir examples/wasm/pkg $(WASM_OUT)
	cp lamelle-wasm/js/lamelle.js lamelle-wasm/js/lamelle.d.ts \
		lamelle-wasm/js/pool.js lamelle-wasm/js/worker.js \
		lamelle-wasm/js/errors.js examples/wasm/pkg/

## The module (`make wasm-build` first) in headless Firefox: the pool's tests (node), the HTTP
## behaviour, every format of the golden corpus, and one real slide of each format from
## LAMELLE_TEST_DATA, checked against the stored answers. SLIDES=0 skips the real slides.
wasm-test:
	LAMELLE_TEST_DATA=$(LAMELLE_TEST_DATA) uv run --no-project --with pillow -- \
		lamelle-wasm/tests/browser/run.sh

## The npm package of the module (`make wasm-build` first; needs cargo-about).
wasm-pack:
	node lamelle-wasm/npm/pack.mjs

## Downloads the slide bucket to LAMELLE_TEST_DATA: every file but those under `codecs/` (the
## codec crates' samples, which lamelle does not read).
##
## Each GET is an R2 Class B request. The AWS CLI (v1 and v2) downloads a file of
## multipart_threshold (8 MiB) or more in ranged GETs of multipart_chunksize (8 MiB): one GET per
## 8 MiB, about 2,070 for the slides. With SLIDES_CHUNK (128 MiB) about 240, near the floor of one
## GET a file (135). The CLI reads it only from its config file (no variable sets it), so the
## setting goes into a copy of the caller's config (AWS_CONFIG_FILE, else ~/.aws/config) under
## target/, for the profile in use: the caller's own file is left as it is.
SLIDES_CHUNK ?= 128MB
SLIDES_AWS_CONFIG := $(CURDIR)/target/pull-slides.aws-config
pull-slides:
	mkdir -p $(LAMELLE_TEST_DATA) $(dir $(SLIDES_AWS_CONFIG))
	cfg="$${AWS_CONFIG_FILE:-$$HOME/.aws/config}"; rm -f $(SLIDES_AWS_CONFIG); \
		if [ -f "$$cfg" ]; then install -m 600 "$$cfg" $(SLIDES_AWS_CONFIG); else install -m 600 /dev/null $(SLIDES_AWS_CONFIG); fi
	AWS_CONFIG_FILE=$(SLIDES_AWS_CONFIG) aws configure set s3.multipart_chunksize $(SLIDES_CHUNK)
	AWS_CONFIG_FILE=$(SLIDES_AWS_CONFIG) aws s3 sync --only-show-errors --size-only --exclude 'codecs/*' \
		$(SLIDES_BUCKET)/ $(LAMELLE_TEST_DATA)/

## Every file of tests/slides.txt is in LAMELLE_TEST_DATA with its size: a download that missed a
## file fails here, not as a skipped test.
check-slides:
	bad=0; while read -r size key; do \
		case "$$size" in ''|'#'*) continue ;; esac; \
		f="$(LAMELLE_TEST_DATA)/$$key"; \
		if [ ! -f "$$f" ]; then echo "missing: $$key"; bad=1; \
		elif [ "$$(wc -c < "$$f" | tr -d ' ')" != "$$size" ]; then echo "size differs: $$key"; bad=1; fi; \
	done < tests/slides.txt; \
	[ $$bad = 0 ] && echo "slides: every file of tests/slides.txt is in $(LAMELLE_TEST_DATA)"; exit $$bad

## Rewrites tests/slides.txt from the slide bucket (its comment kept; keys may hold spaces,
## directory markers `dir/` and `codecs/`, which `make pull-slides` leaves out, are left out),
## after a change of the bucket.
slides-manifest:
	{ grep '^#' tests/slides.txt; \
		aws s3api list-objects-v2 --bucket $(patsubst s3://%,%,$(SLIDES_BUCKET)) \
			--query 'Contents[].[Size,Key]' --output text \
		| awk -F'\t' '$$2 !~ /\/$$/ && $$2 !~ /^codecs\// {print $$1 " " $$2}' | LC_ALL=C sort -k2; } > tests/slides.txt.new
	mv tests/slides.txt.new tests/slides.txt

# The real-slide tests link slides into temporary directories: TMPDIR on the slides' file system
# (a job container's /tmp is not), outside LAMELLE_TEST_DATA (the recorded answers name files
# there by their path)
SLIDES_TMPDIR := $(CURDIR)/target/tmp

## Every test on the real slides but the golden checks (`make non-regression-pixels`), from
## local files (`make pull-slides` first). Only these tests, ignored without the slides: `make
## test` runs the others.
test-slides:
	mkdir -p $(SLIDES_TMPDIR)
	TMPDIR=$(SLIDES_TMPDIR) LAMELLE_TEST_DATA=$(LAMELLE_TEST_DATA) \
		cargo nextest run $(LAMELLE_PACKAGES) -p lamelle-testkit --cargo-profile ci --all-features \
		--no-fail-fast --run-ignored only -E 'not ($(GOLDEN)) & not ($(HARNESS))'

## No pixel changed: every real slide (`make pull-slides` first) read and compared with its
## stored answers (crates/lamelle-testkit/golden-real). One pixel changed fails. The golden
## corpus, which needs no slide, runs in `make test`.
non-regression-pixels:
	mkdir -p $(SLIDES_TMPDIR)
	TMPDIR=$(SLIDES_TMPDIR) LAMELLE_TEST_DATA=$(LAMELLE_TEST_DATA) \
		cargo nextest run $(LAMELLE_PACKAGES) --cargo-profile ci --all-features \
		--no-fail-fast --run-ignored only -E '($(GOLDEN)) & not ($(HARNESS))'

## Pixels against OpenSlide on every slide of bench/slides.toml it reads (`make pull-slides`
## first; OpenSlide found by pkg-config, as in the CI image).
parity:
	LAMELLE_TEST_DATA=$(LAMELLE_TEST_DATA) cargo test --profile ci -p lamelle-bench --test parity

# Where the fastslide-capi package is installed: its library is in lib/fastslide
FASTSLIDE_PREFIX ?= /usr

## iSyntax pixels against fastslide 0.8.3 or later (its pixels match the Philips SDK), loaded
## from FASTSLIDE_PREFIX/lib/fastslide as for the benchmark.
parity-fastslide:
	LAMELLE_TEST_DATA=$(LAMELLE_TEST_DATA) LD_LIBRARY_PATH=$(FASTSLIDE_PREFIX)/lib/fastslide:$(LD_LIBRARY_PATH) \
		cargo test --profile ci -p lamelle-bench --features fastslide --test parity_fastslide

## The benchmark (bench/README.md, BENCH.md), in two modes. Both read the real slides from
## LAMELLE_TEST_DATA (`make pull-slides` first); with BENCH_BUCKET=1, also from the slide bucket
## in place (AWS_* variables; every slide is in both, under the same path). Results go to
## BENCH_OUT. BENCH_SLIDES: formats of bench/slides.toml (empty: every slide).
##
## BENCH_BUCKET (default 0): the bucket pass. Its reads are R2 Class B requests, paid past the free
## tier (a compare run of every slide sends about half a million): CI sets it only on a release
## and on a run by hand that asks for it (bench.yml).
BENCH_OUT ?= $(CURDIR)/target/bench
BENCH_BUCKET ?= 0
BENCH_REPS ?= 3
BENCH_SLIDES ?=
BENCH_THREADS ?= 1,$(shell nproc)
# bench-compare's scenarios, the same in every pass, each at every thread count (--all-threads)
BENCH_SCENARIOS ?= viewer,random,scan224@0.5,scan512@4
# What suits each scenario in the bucket, where lamelle reads alone (TUNING.md): more reads at once than
# threads. `viewer` keeps the 48 reads of its 8 users. On local files every library reads the same way
BENCH_BUCKET_OPTS ?= --scenario-opts 'random=--conc;32' --scenario-opts 'scan224@0.5=--conc;32' \
	--scenario-opts 'scan512@4=--conc;32'
BENCH := $(CURDIR)/target/release/lamelle-bench
BENCH_RUN = --threads $(BENCH_THREADS) --reps $(BENCH_REPS)
BENCH_COMPARE = --scenarios $(BENCH_SCENARIOS) --all-threads $(BENCH_RUN)

## compare: lamelle against OpenSlide and fastslide on local files with the blocking API (in the CI
## image; fastslide from FASTSLIDE_PREFIX/lib/fastslide). Each library's pixels are checked against
## lamelle's before it is timed: one that reads another image is recorded not comparable, with its
## reason. Then lamelle from the bucket with the async API, without and with its disk cache: each
## storage with the API it is used with (local files block for microseconds; object storage waits
## on the network). Both passes read the same scenarios (BENCH_SCENARIOS) at every thread count.
## The bucket pass runs only with BENCH_BUCKET=1; BENCH_OUT/bucket is removed otherwise, so that a
## report never shows an earlier run's.
bench-compare:
	cargo build --release --locked -p lamelle-bench --features fastslide --bin lamelle-bench
	rm -rf $(BENCH_OUT)/bucket
	LAMELLE_TEST_DATA=$(LAMELLE_TEST_DATA) LD_LIBRARY_PATH=$(FASTSLIDE_PREFIX)/lib/fastslide:$(LD_LIBRARY_PATH) \
		$(BENCH) matrix --storage fs --libs lamelle,openslide,fastslide \
		$(if $(BENCH_SLIDES),--slides $(BENCH_SLIDES)) $(BENCH_COMPARE) --out $(BENCH_OUT)/fs
	$(BENCH) report $(BENCH_OUT)/fs
ifeq ($(BENCH_BUCKET),1)
	LAMELLE_TEST_DATA=$(LAMELLE_TEST_DATA) LAMELLE_BENCH_BUCKET=$(SLIDES_BUCKET) $(BENCH) matrix --storage bucket \
		--libs lamelle --api async --variants plain,dc --no-verify $(if $(BENCH_SLIDES),--slides $(BENCH_SLIDES)) \
		$(BENCH_COMPARE) $(BENCH_BUCKET_OPTS) --out $(BENCH_OUT)/bucket
	$(BENCH) report $(BENCH_OUT)/bucket
endif

## self: this tree against BASE (a commit), lamelle alone: both builds made here, then run one
## after the other in an order that alternates from one repetition to the next, from local files
## (blocking API) and, with BENCH_BUCKET=1, from the bucket (async API, without and with its disk
## cache). Report: BENCH_OUT/ab.md (PR / base, flagged only past the noise bound of
## bench/ci/ab.py). The base build reads the slide list of its own tree (a path set at build
## time): that tree stays until the runs end.
BASE ?= origin/develop
bench-self:
	rm -rf $(BENCH_OUT)/base-src $(BENCH_OUT)/bin $(BENCH_OUT)/ab-bucket && mkdir -p $(BENCH_OUT)/bin
	git worktree prune
	git worktree add --detach $(BENCH_OUT)/base-src $(BASE)
	cd $(BENCH_OUT)/base-src && CARGO_TARGET_DIR=$(BENCH_OUT)/base-target \
		cargo build --release --locked -p lamelle-bench --bin lamelle-bench
	cp $(BENCH_OUT)/base-target/release/lamelle-bench $(BENCH_OUT)/bin/lamelle-bench-base
	cargo build --release --locked -p lamelle-bench --bin lamelle-bench
	cp $(BENCH) $(BENCH_OUT)/bin/lamelle-bench-pr
	# the base binary reads slides.toml from its build tree (CARGO_MANIFEST_DIR), removed above:
	# both sides read the pull request's, so both measure the same slides
	LAMELLE_TEST_DATA=$(LAMELLE_TEST_DATA) LAMELLE_BENCH_SLIDES=$(CURDIR)/bench/slides.toml \
		$(BENCH_OUT)/bin/lamelle-bench-pr matrix --libs lamelle,lamelle \
		--sides base=lamelle-bench-base,pr=lamelle-bench-pr --storage fs --no-verify \
		$(if $(BENCH_SLIDES),--slides $(BENCH_SLIDES)) --scenarios scan512@4,viewer,random $(BENCH_RUN) \
		--out $(BENCH_OUT)/ab-fs
ifeq ($(BENCH_BUCKET),1)
	LAMELLE_TEST_DATA=$(LAMELLE_TEST_DATA) LAMELLE_BENCH_SLIDES=$(CURDIR)/bench/slides.toml \
		LAMELLE_BENCH_BUCKET=$(SLIDES_BUCKET) $(BENCH_OUT)/bin/lamelle-bench-pr matrix --libs lamelle,lamelle \
		--sides base=lamelle-bench-base,pr=lamelle-bench-pr --storage bucket --api async --variants plain,dc --no-verify \
		$(if $(BENCH_SLIDES),--slides $(BENCH_SLIDES)) --scenarios scan512@4,viewer,random \
		$(BENCH_RUN) $(BENCH_BUCKET_OPTS) --out $(BENCH_OUT)/ab-bucket
endif
	python3 -I bench/ci/ab.py $(BENCH_OUT)/ab-fs $(if $(filter 1,$(BENCH_BUCKET)),$(BENCH_OUT)/ab-bucket) \
		--json $(BENCH_OUT)/ab.json > $(BENCH_OUT)/ab.md
	git worktree remove --force $(BENCH_OUT)/base-src

## Coverage of the nextest tests (lcov.info, cargo-llvm-cov). Coverage needs its own mappings,
## not debug info.
coverage:
	cargo llvm-cov clean --workspace
	CARGO_PROFILE_DEV_DEBUG=0 cargo llvm-cov nextest $(LAMELLE_PACKAGES) --all-features --lcov --output-path lcov.info

## Miri (nightly) on the unit tests of the decode paths, for undefined behaviour: those that reach
## unsafe code (the sample buffers, the pixel loops and the decoders), Miri being ~100x slower.
## lamelle's own unsafe code is the memory map, the disk tier's reads and the choice of a SIMD
## loop, which Miri cannot run: `make asan` covers those.
##
## Miri takes half a minute to start on this crate, so a shard is one process that runs all its
## tests, not one process per test, and the shards run side by side. A shard is the arguments of
## the test program: parts of test names, and the parts another shard runs. A test
## too slow for Miri is marked `#[cfg_attr(miri, ignore)]`.
MIRI := MIRIFLAGS=-Zmiri-disable-isolation cargo +$(NIGHTLY) miri test -p lamelle-core --lib \
	--no-default-features
miri:
	$(MIRI) --no-run
	pids=(); \
	for shard in 'the_coding_decides_over_the_markers --skip subsampled_2_true' \
		'the_coding_decides_over_the_markers --skip subsampled_1_false' \
		'codecs::jpeg::decode:: core::pixel:: --skip the_coding_decides_over_the_markers' \
		'core::buf:: codecs::jpeg:: codecs::j2k:: codecs::rle:: codecs::samples:: codecs::ycbcr:: --skip codecs::jpeg::decode::'; do \
		$(MIRI) -- $$shard & pids+=($$!); \
	done; \
	failed=0; for pid in "$${pids[@]}"; do wait "$$pid" || failed=1; done; exit $$failed

## The tests under AddressSanitizer (nightly): the Rust code, its standard library and the C
## libraries instrumented (AWS-LC of the object stores, the Zstandard encoder of the tests),
## built by clang with the same sanitizer (one ASan runtime); --target keeps build scripts and
## proc macros uninstrumented; -Zbuild-std instruments the standard library. Line tables only: reports keep their file:line stacks. RUSTFLAGS replaces
## the repository's x86-64-v3 default: the golden corpus (recorded for it) is left out.
asan:
	RUSTFLAGS="-Zsanitizer=address --cfg lamelle_asan" CARGO_PROFILE_DEV_DEBUG=line-tables-only CC=clang CXX=clang++ \
	CFLAGS_x86_64_unknown_linux_gnu="-O1 -g -fsanitize=address -fno-omit-frame-pointer" \
	CXXFLAGS_x86_64_unknown_linux_gnu="-O1 -g -fsanitize=address -fno-omit-frame-pointer" \
	ASAN_OPTIONS=detect_leaks=1 \
		cargo +$(NIGHTLY) nextest run $(LAMELLE_PACKAGES) -p lamelle-testkit --all-features --no-fail-fast \
		--profile asan -Zbuild-std --target x86_64-unknown-linux-gnu -E 'not test(/^api::golden::/)'
