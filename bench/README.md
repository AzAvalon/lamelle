# `bench/`: lamelle against OpenSlide and fastslide

This is a separate workspace crate (`lamelle-bench`), so that lamelle builds and tests without
OpenSlide installed. It holds:

- the benchmark (`lamelle-bench`);
- the pixel tests against OpenSlide;
- the list of test slides both use;
- what runs them on GitHub Actions (`.github/workflows/bench.yml`, `ci/`).

## Layout

```
bench/
├── slides.toml            the test slides: path under LAMELLE_TEST_DATA and in the slide bucket, whether OpenSlide reads them
├── src/                   shared code (the library of this crate)
│   ├── manifest.rs        slides.toml
│   ├── backend/           one Backend per library: lamelle_slide.rs (lamelle), openslide.rs, fastslide.rs
│   │                      (feature `fastslide`); library.rs (Library, the Backend trait), open.rs
│   ├── scan.rs            Deep Zoom tiles: the region of a stored level a tile of a power-of-two downsample reads
│   ├── same_image.rs      the same-image check (below)
│   ├── setup.rs           the same tile cache and pool size for every library
│   └── bin/
│       ├── lamelle-bench/  the benchmark (below)
│       └── stress.rs       many threads read one slide through a small tile cache: every read must match a
│                           single-threaded read
├── tests/                 parity.rs (pixel parity with OpenSlide 4.0.1), parity_fastslide.rs (iSyntax pixels
│                          against fastslide, `make parity-fastslide`), verify_reference.rs (the stored
│                          reads of reference/), cli.rs (`lamelle-bench run` on a small slide)
├── reference/             stored reads of every slide (`lamelle-bench verify --against`)
├── results/               the runs on AWS (results/aws/), which the site shows and BENCH.md reports; 0.1.0/cells.tsv
└── ci/                    ab.py (the A/B report of `make bench-self`), pages.py (the benchmark site), store_aws.py
                           (keeps a run on AWS for the site), tables.py (the tables of BENCH.md), and their tests
```

Slides come from `LAMELLE_TEST_DATA` (default the repository's `tests/data`, filled by
`make pull-slides`; layout of `slides.toml`), the slide list from `LAMELLE_BENCH_SLIDES` (default
`slides.toml`), the slide bucket from `LAMELLE_BENCH_BUCKET`. Tissue profiles and disk caches go
to `LAMELLE_BENCH_SCRATCH` (default `~/.cache/lamelle-bench`). No VMU sample is public: the
`vmu/` slides are synthetic, kept with the others.

## `make` targets

`.github/workflows/bench.yml`, in the CI image on GitHub's 4-vCPU Arm runner
(`ubuntu-26.04-arm`), runs one of two `make` targets (BENCH.md, "How we benchmark", says why each
is built this way):

| Mode | When | What |
|---|---|---|
| `make bench-compare` | every push to `develop`, every release, by hand | lamelle, OpenSlide and fastslide on local files with the blocking API, one runner per family of formats; on a release and by hand with `bucket`, then lamelle from the slide bucket with the async API, without and with its disk cache |
| `make bench-self` | label `bench` on a pull request, by hand | lamelle of the PR against its base (`BASE`), both built and run alternately (A/B) in one job a family (nine jobs, one slide each, merged into one report), local files (blocking API); by hand with `bucket`, also the bucket (async API, without and with the disk cache); `ci/ab.py` flags changes past the noise bound in a comment |

Both read the slides `make pull-slides` downloads; with `BENCH_BUCKET=1`, also the bucket in
place (`SLIDES_BUCKET` and the AWS_* variables).

The bucket pass is off by default because R2 bills it: each tile read from the bucket is a GET,
an R2 Class B request, paid past the free tier of 10 million a month. A compare run of every
slide sent about 515,000 of them and an A/B run about 260,000 (iSyntax alone about 330,000 and
200,000). So CI reads the bucket only on a published release
and on a run started by hand with `bucket` checked (`bench.yml`); a push to `develop` and the
`bench` label read local files only, and the benchmark site has S3 numbers for releases and for the runs
on AWS only.
When it runs, its report gives the S3 requests it sent.

`make` variables:

| Variable | Default | What |
|---|---|---|
| `BENCH_SLIDES` | empty: every slide | formats of `slides.toml`, comma-separated |
| `BENCH_BUCKET` | `0` | `1`: also the bucket pass (paid R2 requests) |
| `BENCH_BUCKET_OPTS` | 32 reads at once for `random` and the scans | the setup of each scenario in the bucket pass ([below](#the-setup-of-each-scenario)) |
| `BENCH_SCENARIOS` | `viewer,random,scan224@0.5,scan512@4` | `bench-compare`'s scenarios, in both passes (`bench-self` reads `scan512@4,viewer,random`) |
| `BENCH_THREADS` | `1,$(nproc)` | thread counts |
| `BENCH_REPS` | `3` | repetitions (CI: 3 for both modes) |
| `BENCH_OUT` | `target/bench` | where results go |
| `BASE` | `origin/develop` | `bench-self`'s base |
| `SLIDES_BUCKET` | `s3://lamelle-ci-assets` | the slide bucket |

`bench-compare` reads every scenario at every thread count (`--all-threads`), on local files and in the bucket;
`bench-self` reads the scan at every thread count and `viewer` and `random` at the largest only.

Results: `BENCH_OUT/fs` and, with the bucket pass, `BENCH_OUT/bucket` for `bench-compare`, each
with `README.md`, `summary.json` and `results.jsonl`; `BENCH_OUT/ab.md` and `ab.json` for `bench-self`. In CI, the
job summary and an artifact.

## The setup of each scenario

| Scenario | Local files, every library | Slide bucket, lamelle alone |
|---|---|---|
| `viewer` | 8 users, 6 reads at once each | the same |
| `random` | 16 reads at once | 32 reads at once |
| `scan224@0.5`, `scan512@4` | as many reads at once as threads | 32 reads at once |

- **Local files** compare libraries, so each reads the same way, with the same cache and threads.
- **The slide bucket** shows what lamelle can do, so each scenario has the setup that
  [TUNING.md](../TUNING.md) advises for 4 cores, at every thread count. More reads at once give more tiles
  per second, and each read takes longer: read the two together.
- The other settings are lamelle's defaults, but for the tile cache: 1 GiB, as for every library. In the same
  region as the bucket, other settings gave at most 5 % more on average for `random` and the scans, except at
  1 thread.
- The `README.md` of a bucket run states its setup at the top, and each record has it (`conc`, `os`). The A/B
  report `ab.md` does not.

To measure another setup:

```sh
make bench-compare BENCH_BUCKET=1 BENCH_BUCKET_OPTS="--scenario-opts 'random=--conc;16'"
```

This replaces the whole setup: a scenario you do not name goes back to its setup on local files.
An empty `BENCH_BUCKET_OPTS=` gives 16 random reads at once, and as many reads of a scan as threads.

## A run on AWS for the site

The [benchmark site](https://azavalon.github.io/lamelle/) shows the runs of one kind of machine at a time:
GitHub's runners, or AWS. The runs on AWS are made by hand, for the releases and for any commit worth it, on
machines in the region of the slide bucket. To add one:

1. Take machines and disks like those of [the other runs](../BENCH.md#the-runs-on-aws), all of one type: the site
   gives one set of conditions for all of them. Read each slide on one machine only, the same for every version.
2. On each machine, build the benchmark twice: `FULL` with `--features fastslide`, for OpenSlide and fastslide, and
   `PLAIN` without it, for lamelle. Loading fastslide, even unused, can change the speed of lamelle, so do not use
   `make bench-compare` here: it has one program for all. For another version of lamelle, build `PLAIN` from the
   sources of that version, and keep the same `FULL`. The command is `cargo build --release --locked -p lamelle-bench
   --bin lamelle-bench`; copy the first program elsewhere before the second build, which has the same name.
3. Run both passes, with the slides of that machine in `SLIDES`, then `FULL report OUT/fs` and
   `FULL report OUT/bucket`:

   ```sh
   # LAMELLE_TEST_DATA: the local slides; LAMELLE_BENCH_BUCKET: s3://BUCKET, with its AWS_* variables;
   # LAMELLE_BENCH_SCRATCH: a directory of the EBS volume, for the disk cache;
   # LAMELLE_BENCH_SLIDES: one slides.toml for every version
   ALL="--slides SLIDES --scenarios viewer,random,scan224@0.5,scan512@4 --all-threads --threads 1,4 --reps 3"
   FULL matrix --storage fs --libs lamelle,openslide,fastslide \
     --sides lamelle=PLAIN,openslide=FULL,fastslide=FULL $ALL --out OUT/fs
   FULL matrix --storage bucket --libs lamelle --sides lamelle=PLAIN --api async --variants plain,dc --no-verify \
     --scenario-opts 'random=--conc;32' --scenario-opts 'scan224@0.5=--conc;32' \
     --scenario-opts 'scan512@4=--conc;32' $ALL --out OUT/bucket
   ```
4. Copy each `OUT` to `RESULTS/extra-1-1-bench-NAME/`, a different `NAME` for each machine.
5. `python3 bench/ci/store_aws.py --results RESULTS --sha COMMIT --ref TAG --label "MACHINE"` (no `--ref` for a
   commit that is not a release). For a commit measured just before a release, use `--ref "pre-TAG (COMMIT)"`: the
   site does not count it as a release. Commit `bench/results/aws/COMMIT.json`: the next deploy of the site shows it.
6. For a release that BENCH.md reports, keep next to it `bench/results/aws/COMMIT.gain.tsv`, the change of
   every lamelle cell since the release before, split between lamelle itself and the decoders:
   - Build three `PLAIN` programs: the release before (`v030` in the columns), the new commit (`newnew`), and
     the new commit with the decoders of the release before (`newold`): a copy of its sources in whose
     `Cargo.lock` the `lamelle-jpeg`, `lamelle-j2k` and `lamelle-jxr` entries are those of the old release,
     with the requirements of `crates/lamelle-core/Cargo.toml` set to those versions (and a feature that names
     something an old decoder lacks emptied). Run the three in turn in every round, on the same machine.
   - Each ratio is the median tiles/s of one program over the median of another, over the rounds all three
     have: `newold_v030` (lamelle itself), `newnew_newold` (the decoders) and `newnew_v030` (both).
   - Each `_lo` and `_hi` is the 95 % interval of its ratio: draw the rounds again 2,000 times, with
     replacement and the same rounds for both programs, and take the 2.5th and 97.5th percentiles of the
     ratio of medians.
   - When the decoders did not change, `newold` is `newnew`: write 1.000 for `newnew_newold` and its bounds.
   - The columns are those of the file of the current release.
7. Set `NEW` and `OLD` in `bench/ci/tables.py`, run `python3 -I bench/ci/tables.py`, and check the text written
   by hand. `make rules` fails when BENCH.md and the result files differ.

## The same image

Before `run` times OpenSlide or fastslide, a child process (`lamelle-bench same-image`, the run's
options) checks that the library reads the same image as lamelle (`src/same_image.rs`):

- every planned read is the same rectangle of the same level (the same index in both level
  lists), whatever size each library gives that level; or else it reads a level of the same
  size (sides within 1 %);
- on six reads of at least 32 x 32 px (more, up to 64, until one has detail: not blank; when no
  planned read has detail, a grid of 512 px reads over each level the plan reads), the pixels are
  close to lamelle's: 16 px block means at most 8 apart on average, at their best alignment. The
  alignment is searched within 32 px, widened by the difference of the two levels' sides (at most
  160 px; OpenSlide's BIF levels drift by tens of pixels): every 8 px on images reduced 8 times,
  then every 2 px and every pixel around the best. JPEG decoders and OpenSlide's resampling pass;
  another level or another image fails.

A cell that fails is recorded `not_comparable` with the reason: it is not timed, it shows as
`n/c`, and it is left out of every ratio. A check that cannot run (the library cannot open the
slide, crashes, or takes more than 15 minutes) records the cell as an `error`, also not timed.
Seen on the test slides in the run of BENCH.md: fastslide 0.8.7 reads the separate
500 x 300 and 250 x 250 images of the strip TIFF as levels 4 and 5, a single scene of the CZI,
another image of the OME-TIFF, level 0 of Huron where lamelle reads a reduced level (all but
scan224@0.5), and Trestle levels of other sizes; it returns samples that are not 8-bit on the
zstd CZI and cannot decode the uncompressed Huron tiles.

## Pixel parity

```sh
make parity        # tests/parity.rs, against the OpenSlide pkg-config finds (4.0.1 in the CI image)
```

The test reads three regions on every level of every slide that OpenSlide reads. They must be
byte-identical where both libraries place tiles at whole pixels (lamelle-jpeg gives
libjpeg-turbo's bytes); where OpenSlide resamples fractional positions (MIRAX below level 0,
Aperio levels whose downsample is not an integer), the mean difference must stay small. BIF is left out: lamelle places its tiles where
their joints put them, OpenSlide on their mean advance, so level sizes differ by design. Missing
slides are skipped and reported. A new format joins the test with a `[[slide]]` entry in
`slides.toml` and a test in `tests/parity.rs`.

`lamelle-bench verify` compares lamelle with OpenSlide on a sample of each scenario's reads:
identical, close (mean difference per byte at most 8) or different. `matrix` runs it on local
files for every slide OpenSlide reads, unless `--no-verify` (`make bench-compare` runs it,
`make bench-self` does not).

The pixel check of each lamelle `run` (and so of each `matrix` cell, local files and S3) compares
the pieces it read the way the run reads (`--api`) with lamelle's own blocking reads of them: it
finds a read path that disagrees with another, not a pixel change of lamelle's. Pixel regressions
are caught by the stored references: `lamelle-bench verify --lib lamelle --against
reference/verify.json` (`tests/verify_reference.rs`, the stored reads of every
slide of `slides.toml`), and the golden corpus of the crate. A reference of another build is
skipped. `LAMELLE_GOLDEN_UPDATE=1` runs the test with `--record`: the stored reads are recorded
again with this build.

## `lamelle-bench`

Commands: `run` (one measurement), `matrix` (every combination, each as a child `run`),
`verify`, `tissue`, `report` (tables and charts) and `check` (regressions against a baseline
summary). A `run` reads with the blocking API, or lamelle's async API (`--api async`). Its passes
are `cold` and `warm` by default. Every library gets the same 1 GiB tile cache, the same number of
pool threads (`src/setup.rs`), and jemalloc for every allocation. Each measurement runs in its own
process, so that memory numbers belong to one library. `matrix` pins each run to as many cores as
its thread count (`--pin auto`).

Scenarios (`src/bin/lamelle-bench/spec.rs`, `workload.rs`), all reading Deep Zoom tiles as regions
of the stored levels:

| Scenario | What |
|---|---|
| `viewer` | 8 users, 6 reads in flight each: each fits the slide to a 1920 x 1080 view, then zooms onto tissue points and pans; 512 px tiles |
| `random` | 512 px tiles at random levels (the 8 finest) on the tissue, 16 in flight (32 in the bucket pass) |
| `scanT@M` | a block of window x window tiles of T px around the slide's centre (or the point in `slides.toml`), at the level for about M µm per pixel; as many reads in flight as threads (32 in the bucket pass) |
| `multi` | random tiles over several slides open at once |

The default workloads are the full ones. `matrix` uses the profile `quick` unless `--profile
full`: 3 tissue points per viewer user instead of 6, 1000 random tiles instead of 3000, a window
of 32 instead of 48 for scans finer than 2 µm per pixel (16 for coarser ones in both), and passes
that stop starting reads after 60 s instead of 600 s. It also gives each child `run` the
allocator settings of a tile server
(`MALLOC_CONF=background_thread:true,dirty_decay_ms:1000,muzzy_decay_ms:1000`, or
`LAMELLE_BENCH_MALLOC_CONF`). A `run` started by hand gets neither: export the same
`MALLOC_CONF` and pass the same options, or its numbers differ from `matrix`'s. Without
jemalloc's background thread, freed memory is purged at once and every library pays page faults
a `matrix` run does not.

To run the local-file pass of `make bench-compare` by hand on one format:

```sh
cargo build --release -p lamelle-bench --features fastslide --bin lamelle-bench
target/release/lamelle-bench matrix --storage fs --libs lamelle,openslide,fastslide --slides svs \
    --scenarios viewer,random,scan224@0.5,scan512@4 --all-threads --threads 1,4 --out results
target/release/lamelle-bench report results
```

| File | What |
|---|---|
| `main.rs` | usage and dispatch |
| `args.rs` | `--key value` options |
| `spec.rs` | scenarios, slides and storage, opening a slide with a library |
| `workload.rs` | the reads of each scenario, planned on the slide's tissue |
| `tissue.rs` | tissue profiles (`tissue`), measured once and saved |
| `exec.rs` | running a workload on its threads (blocking) or its runtime (async), latencies |
| `run.rs` | `run`: one library, one scenario, one thread count |
| `lamelle_opts.rs` | lamelle's settings for A/B runs (`--os`, `--tuning`, `--disk-cache`) |
| `pixcheck.rs` | the pixel check of a lamelle `run` |
| `matrix.rs` | `matrix`: every combination as a child `run`, repeated in rotating order |
| `verify.rs` | `verify`: pixels against OpenSlide, or against stored reads (`--against`) |
| `same.rs` | `same-image`: the same-image check of a `run` of OpenSlide or fastslide, in a child process (`src/same_image.rs`) |
| `report.rs`, `markdown.rs` | `report`: medians (`summary.json`) and tables (`README.md`) |
| `svg.rs` | `report`: charts (`charts/`): OpenSlide, lamelle fs, lamelle S3 with disk cache; cold and warm; 1 and 4 threads; tiles/s and p95/p99 latency per scenario and slide, with geometric means. `report --charts OUT DIR...` merges shards |
| `check.rs` | `check`: regressions against a baseline summary: throughput, CPU, p95 and p99 latency, S3 GETs per tile, memory, failed reads, pixels |
| `record.rs` | the JSON records on stdout |
| `procstat.rs` | CPU, memory, storage reads, CPU pinning, page-cache drops |
