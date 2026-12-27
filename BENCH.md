# Benchmarks

How fast lamelle 0.4.0 reads slides, against [OpenSlide](https://openslide.org/) 4.0.1 and
[fastslide](https://github.com/NKI-AI/fastslide) 0.8.7, on every format both read, and against
lamelle 0.3.0. lamelle reads each slide from a local file and from S3; OpenSlide and fastslide read
local files only.

On this page, "0.4.0" is commit [a781fe5](https://github.com/AzAvalon/lamelle/commit/a781fe5): the code of
0.4.0 before its last changes, which were not measured. iSyntax slides read from S3 were measured before a
later change to how they are read: their S3 numbers here do not include it. Every measured cell is in
[bench/results/aws/a781fe5c2f4f638006603f5253c1795c4317bd95.json](bench/results/aws/a781fe5c2f4f638006603f5253c1795c4317bd95.json),
and for 0.3.0, measured in the same run, in
[03dea2c.json](bench/results/aws/03dea2cb06aeca6d19a563ebda2a95303320875a.json). These numbers come from one
run on dedicated AWS x86 machines: GitHub's shared runners, where the benchmark runs on every change ([How
we benchmark](#how-we-benchmark)), are noisier and are never compared with them. The tables and charts of
this page are written from those files by [bench/ci/tables.py](bench/ci/tables.py).

## How we measured

The run uses `lamelle-bench matrix` ([bench/README.md](bench/README.md#a-run-on-aws-for-the-site)),
on AWS instead of GitHub's runners.

- **Machine:** AWS m6a.2xlarge machines (AMD EPYC 7R13, 4 cores, 8 vCPU), one benchmark at a time
  on each. A slide is read on one machine, by every library and every version of lamelle.
- **Disk:** a gp3 volume of 90 GiB with 6,000 IOPS and 500 MB/s. It holds the slides and lamelle's
  disk cache. The S3 bucket is in the same region.
- **Build:** release profile, `target-cpu=x86-64-v3`, branches aligned to 32 bytes and functions to
  64 (`-C llvm-args=-x86-align-branch-boundary=32 -C llvm-args=-x86-align-branch=fused+jcc+jmp
  -C llvm-args=-align-all-functions=6`), Rust 1.100.1, the `avx512` feature off, in the CI image of
  [base-images](https://github.com/AzAvalon/base-images) (0.5.1). 0.4.0 has its own decoders
  (lamelle-jpeg 0.3.0, lamelle-j2k 0.2.0, lamelle-jxr 0.2.0), 0.3.0 its own (0.2.1, 0.1.1, 0.1.0);
  both use lamelle-zstd 0.1.1.
- **Libraries:** OpenSlide 4.0.1, and fastslide 0.8.7 built from its release tag (its package has
  no C library). The same 1 GiB tile cache and the same number of decode threads for all three,
  jemalloc for every allocation. Each measurement (library, slide, scenario, thread count) runs in
  its own process. lamelle is read by a program built without fastslide: loading that library, even
  unused, moves the stacks of the threads, which changes speeds. OpenSlide and fastslide are built
  from source in release mode with no CPU target set by us; the `x86-64-v3` and alignment flags apply
  to lamelle only. OpenSlide uses Debian's libjpeg-turbo and OpenJPEG. It is timed in the same program
  as fastslide, which loads fastslide's library only in the processes that time fastslide.
- **Rounds:** the versions of lamelle run in turn on the same machine, in another order each round,
  with OpenSlide and fastslide before or after them. Each round also shifts the stacks of the
  threads by another amount, the same for every version, so that no version gains from a lucky
  position.
- **Scenarios:** every read is a Deep Zoom tile, read as a region of the slide's stored levels.
  `viewer` is 8 users who fit the slide to a 1920 x 1080 view, then zoom onto 3 points of the
  tissue and pan, like a slide viewer: 512 px tiles, 6 reads in flight each. `random` reads 1000
  tiles of 512 px at random levels (the 8 finest) and random places on the tissue, 16 in flight.
  `scan224@0.5` reads a block of 32 x 32 tiles of 224 px around a point of the slide at about
  0.5 µm per pixel (a model's input); `scan512@4` a block of 16 x 16 tiles of 512 px at about
  4 µm per pixel. A block is clipped to the slide, so small slides read fewer tiles.
- **Threads:** `t1` and `t4` pin the run to 1 or 4 cores, and give each library as many decode
  threads. A scan keeps that many reads in flight; `viewer` keeps 48 and `random` 16 at both
  counts. The tables below show 4 threads; 1 thread is in the full data.
- **Warm and cold:** a pass repeats its workload, with the slides opened again and the tile
  caches emptied, until it has read for 2 seconds (it starts no read after 60 seconds). *Cold*
  drops the slide's file from the page cache before every repetition of the workload, so nearly
  every byte comes from the volume; *warm* runs with the file in the page cache. From S3 a pass reads
  the workload once: *cold* is the first pass of the process (with an empty disk cache), *warm*
  the second (the disk cache holds what the cold pass fetched).
- **Storage and API:** *local file* reads the slide on the machine's volume: lamelle, OpenSlide and
  fastslide, with the blocking `read_region`. *S3* is lamelle alone, reading the slide in place
  from the bucket with its async API (4 runtime threads; `viewer` keeps 48
  reads in flight as on a local file, but `random` and the scans keep 32, where a local file has 16
  for `random` and 1 or 4 for the scans). *S3 + disk cache* is the same with lamelle's disk cache, which keeps the fetched bytes.
  Each storage is read with the API it is used with: a read from a local file blocks for
  microseconds, one from object storage waits on the network, where async frees the caller's
  threads.
- **Slides:** 28 slides: the OpenSlide test slides of each format, synthetic slides for VMU (no
  public sample exists), and public or synthetic slides for the formats OpenSlide does not read (iSyntax, VSI, OME-TIFF, strip TIFF, CZI with JPEG XR),
  every one read from the local volume and from the bucket. fastslide 0.8.7 does not open the ARGOS,
  Leica SCN, VMS and VMU slides.
- **Numbers:** tiles per second (higher is better), latency per read at the 95th and 99th
  percentile (lower is better), and peak resident memory of the process. Each number is the median
  of 6 rounds. After 6 rounds, a lamelle cell where one build came out below 0.97 times another, or
  that varied much, got up to 6 more.
- **Not comparable:** before OpenSlide or fastslide is timed on a cell, the same-image check makes
  sure it reads the same image as lamelle ([bench/README.md](bench/README.md#the-same-image)). A
  cell that fails is not timed, shows as not comparable with its reason, and is left out of every
  ratio. In this run only fastslide fails it (the reasons are under each format).
- Pixels are tested apart from these runs: lamelle against OpenSlide, and against stored
  references for the formats OpenSlide does not read ([bench/README.md](bench/README.md)).

The charts use a linear scale: scans of small tiles reach tens of thousands of tiles per second,
so short bars on the same chart are easier to read in the table under it.

## Summary

<!-- tables.py: summary -->
Throughput of lamelle 0.4.0 on local files against each library, over every cell both measured (every slide and scenario; 1 and 4 threads; warm and cold). A cell is won when lamelle reads at least as many tiles per second. 148 cells against fastslide are left out as not comparable: there fastslide reads another image or another level than lamelle, or returns pixels the check cannot compare with lamelle's (CZI 64, Huron 28, OME-TIFF 16, strip TIFF 8, Trestle 32; the reason under each format).

| lamelle against | cells | won | lost | geometric mean of the speed-up |
|---|--:|--:|--:|--:|
| OpenSlide and fastslide | 508 | 504 | 4 | 7.18× |
| OpenSlide | 320 | 316 | 4 | 11.40× |
| fastslide | 188 | 188 | 0 | 3.27× |
| OpenSlide, warm, 4 threads | 80 | 80 | 0 | 11.35× |
| fastslide, warm, 4 threads | 47 | 47 | 0 | 3.08× |
| OpenSlide, cold, 4 threads | 80 | 78 | 2 | 9.19× |
| fastslide, cold, 4 threads | 47 | 47 | 0 | 3.56× |

The same ratios for 0.3.0 and 0.4.0, measured in the same run against the same numbers of OpenSlide and fastslide:

| lamelle against | speed-up, 0.3.0 | speed-up, 0.4.0 | won, 0.3.0 | won, 0.4.0 |
|---|--:|--:|--:|--:|
| OpenSlide and fastslide | 6.83× | 7.18× | 504 of 508 | 504 of 508 |
| OpenSlide | 10.94× | 11.40× | 316 of 320 | 316 of 320 |
| fastslide | 3.07× | 3.27× | 188 of 188 | 188 of 188 |
| OpenSlide, warm, 4 threads | 10.85× | 11.35× | 80 of 80 | 80 of 80 |
| fastslide, warm, 4 threads | 2.85× | 3.08× | 47 of 47 | 47 of 47 |
| OpenSlide, cold, 4 threads | 8.67× | 9.19× | 78 of 80 | 78 of 80 |
| fastslide, cold, 4 threads | 3.29× | 3.56× | 47 of 47 | 47 of 47 |

lamelle 0.4.0 reading the slide from S3 with the async API, against the blocking reads of the local file (geometric mean of tiles/s, S3 ÷ local file, over every slide, scenario and thread count). `random` and the scans make 32 reads at once from S3, more than on the local file, which helps S3:

| storage | warm | cold |
|---|--:|--:|
| lamelle, S3 | 0.38 (224 cells) | 0.54 (224 cells) |
| lamelle, S3 + disk cache | 0.88 (224 cells) | 0.57 (224 cells) |
<!-- tables.py: end -->

## 0.3.0 and 0.4.0

The gain since 0.3.0 has two parts, measured apart: lamelle itself (0.4.0 built with the decoders
of 0.3.0, against 0.3.0) and the new decoders (0.4.0 against 0.4.0 built with the decoders of
0.3.0). Both builds of 0.4.0 and 0.3.0 ran in turn on the same machine. The numbers of every cell,
with their intervals, are in
[a781fe5.gain.tsv](bench/results/aws/a781fe5c2f4f638006603f5253c1795c4317bd95.gain.tsv). A 95 % interval says how far a ratio
moves when the rounds are drawn again.

**Cold and warm.** On a local file, *cold* drops the slide from the page cache before every pass, so
nearly every byte comes from the disk, and *warm* reads it from the page cache. From S3, *cold* is the first
pass, with an empty disk cache, and *warm* the second, where the disk cache, if it is on, holds what
the first one fetched.

<!-- tables.py: gain -->
tiles/s of 0.4.0 ÷ 0.3.0, geometric mean over the slides, 1 and 4 threads, cold and warm (1344 cells). Above 1, 0.4.0 is faster.

| storage | scenario | lamelle itself | new decoders | both |
|---|---|--:|--:|--:|
| local file | viewer | 1.03 | 1.01 | 1.05 |
| local file | random | 1.03 | 1.01 | 1.05 |
| local file | scan224@0.5 | 1.08 | 1.02 | 1.09 |
| local file | scan512@4 | 1.03 | 1.02 | 1.05 |
| **local file** | **all** | **1.04** | **1.02** | **1.06** |
| S3 | viewer | 1.06 | 1.02 | 1.08 |
| S3 | random | 1.06 | 1.01 | 1.07 |
| S3 | scan224@0.5 | 1.14 | 1.01 | 1.16 |
| S3 | scan512@4 | 1.02 | 1.02 | 1.04 |
| **S3** | **all** | **1.07** | **1.01** | **1.09** |
| S3 + disk cache | viewer | 1.06 | 1.02 | 1.07 |
| S3 + disk cache | random | 1.08 | 1.01 | 1.09 |
| S3 + disk cache | scan224@0.5 | 1.07 | 1.01 | 1.08 |
| S3 + disk cache | scan512@4 | 1.08 | 1.01 | 1.09 |
| **S3 + disk cache** | **all** | **1.07** | **1.01** | **1.08** |

By slide, over every scenario, thread count and pass:

| slide | lamelle: local | lamelle: S3 | lamelle: S3 + cache | decoders: local | decoders: S3 | decoders: S3 + cache |
|---|--:|--:|--:|--:|--:|--:|
| avs | 1.02 | 1.07 | 1.02 | 1.02 | 1.01 | 1.01 |
| avs-stack | 1.08 | 1.12 | 1.06 | 1.00 | 1.00 | 1.01 |
| bif | 1.18 | 1.11 | 1.10 | 1.02 | 1.01 | 1.01 |
| czi | 1.00 | 1.05 | 1.07 | 1.00 | 1.02 | 1.00 |
| czi-jxr | 1.07 | 1.07 | 1.02 | 1.25 | 1.19 | 1.21 |
| czi-zstd0 | 1.00 | 1.00 | 1.01 | 1.00 | 1.01 | 1.00 |
| czi-zstd1 | 1.00 | 1.00 | 1.00 | 1.00 | 1.00 | 1.00 |
| dicom | 1.14 | 1.09 | 1.20 | 1.01 | 1.00 | 1.02 |
| huron | 1.02 | 1.03 | 1.02 | 1.03 | 1.02 | 1.02 |
| huron-raw | 1.00 | 1.05 | 1.01 | 1.00 | 1.02 | 1.00 |
| isyntax | 1.08 | 1.13 | 1.33 | 0.99 | 1.00 | 0.99 |
| isyntax-v2 | 1.10 | 1.05 | 1.27 | 0.99 | 1.00 | 0.99 |
| mrxs | 1.00 | 1.09 | 1.42 | 1.00 | 1.01 | 1.01 |
| ndpi | 1.03 | 1.09 | 1.05 | 1.01 | 1.01 | 1.00 |
| ome | 1.18 | 1.09 | 1.12 | 1.03 | 1.04 | 1.02 |
| philips | 1.06 | 1.15 | 1.13 | 1.01 | 1.00 | 1.00 |
| scn | 1.03 | 1.02 | 1.03 | 1.02 | 1.01 | 1.01 |
| svs | 1.02 | 1.06 | 1.01 | 1.02 | 1.01 | 1.01 |
| tiff-strip-deflate | 1.00 | 1.06 | 1.01 | 1.00 | 1.00 | 1.00 |
| tiff-strip-lzw | 1.00 | 1.03 | 1.02 | 1.00 | 1.00 | 1.00 |
| tiff-strips | 1.01 | 1.07 | 0.98 | 1.00 | 0.98 | 0.99 |
| trestle | 1.04 | 1.10 | 1.09 | 1.00 | 1.02 | 1.00 |
| trestle-cmu3 | 1.02 | 1.10 | 1.08 | 1.00 | 1.00 | 1.00 |
| vms | 1.03 | 1.04 | 1.03 | 1.01 | 1.01 | 1.01 |
| vmu | 1.01 | 1.05 | 0.94 | 1.00 | 1.00 | 0.98 |
| vmu-fract | 1.01 | 1.28 | 1.10 | 1.01 | 1.02 | 1.04 |
| vmu-odd | 1.05 | 1.03 | 0.93 | 1.00 | 0.97 | 0.98 |
| vsi | 1.05 | 1.01 | 1.07 | 1.05 | 1.04 | 1.04 |
<!-- tables.py: end -->

### What is slower than in 0.3.0

Most cells below 0.3.0 are reads from S3, and among them most are with the disk cache. The clearest
are SVS tiles of 224 px on 1 thread and NDPI tiles of 512 px on 4 threads, with a disk cache. Short
scans of VMU, strip TIFF and raw Huron slides with a disk cache are lower too, the VMU ones by the
most; they read few tiles and vary much from one round to the next, so most of their intervals are
wide. We have not found the cause. The same SVS tiles are 5 % slower from S3 without a disk cache too
(1 thread, cold), and warm CZI tiles of 224 px on a local file are 4 % slower on 4 threads.

<!-- tables.py: slower -->
Of 1344 cells, 49 read fewer than 0.97 times as many tiles per second with 0.4.0 as with 0.3.0: 2 on local files, 47 from S3. For 12 of them the whole 95 % interval is below 1:

| slide | storage | scenario | threads | pass | 0.4.0 ÷ 0.3.0 [95 % interval] | lamelle itself | new decoders |
|---|---|---|--:|---|--:|--:|--:|
| vmu | S3 + disk cache | scan512@4 | 4 | cold | 0.50 [0.13 to 0.94] | 0.38 | 1.32 |
| vmu-odd | S3 + disk cache | scan512@4 | 4 | warm | 0.52 [0.47 to 0.70] | 0.70 | 0.74 |
| vmu-fract | S3 + disk cache | scan512@4 | 1 | warm | 0.55 [0.44 to 0.74] | 0.63 | 0.87 |
| vmu-odd | S3 + disk cache | scan512@4 | 1 | warm | 0.68 [0.51 to 0.94] | 0.71 | 0.96 |
| vmu | S3 + disk cache | scan512@4 | 4 | warm | 0.84 [0.69 to 0.96] | 0.88 | 0.96 |
| ndpi | S3 + disk cache | scan512@4 | 4 | warm | 0.92 [0.90 to 0.96] | 0.94 | 0.98 |
| svs | S3 + disk cache | scan224@0.5 | 1 | cold | 0.92 [0.90 to 0.94] | 0.92 | 0.99 |
| huron-raw | S3 + disk cache | random | 1 | warm | 0.92 [0.90 to 0.95] | 0.94 | 0.98 |
| svs | S3 | scan224@0.5 | 1 | cold | 0.95 [0.93 to 0.99] | 0.95 | 1.00 |
| tiff-strips | S3 + disk cache | scan224@0.5 | 4 | warm | 0.95 [0.94 to 0.97] | 0.94 | 1.01 |
| vmu | S3 | scan224@0.5 | 4 | warm | 0.96 [0.92 to 1.00] | 0.96 | 1.00 |
| czi | local file | scan224@0.5 | 4 | warm | 0.96 [0.94 to 0.99] | 0.98 | 0.99 |

Scans of VMU, strip TIFF and raw Huron with a disk cache that are below 0.97, but whose interval reaches 1 or more:

| slide | storage | scenario | threads | pass | 0.4.0 ÷ 0.3.0 [95 % interval] | lamelle itself | new decoders |
|---|---|---|--:|---|--:|--:|--:|
| vmu | S3 + disk cache | scan512@4 | 1 | cold | 0.74 [0.30 to 5.13] | 1.19 | 0.62 |
| tiff-strips | S3 + disk cache | scan512@4 | 1 | cold | 0.75 [0.62 to 1.18] | 0.90 | 0.83 |
| huron-raw | S3 + disk cache | scan512@4 | 4 | warm | 0.79 [0.68 to 1.04] | 0.74 | 1.07 |
| vmu-fract | S3 + disk cache | scan224@0.5 | 4 | cold | 0.89 [0.71 to 1.12] | 0.98 | 0.91 |
| vmu-odd | S3 + disk cache | scan224@0.5 | 1 | warm | 0.89 [0.76 to 1.05] | 0.97 | 0.92 |
| tiff-strips | S3 + disk cache | scan512@4 | 1 | warm | 0.90 [0.82 to 1.04] | 0.99 | 0.91 |
| vmu | S3 + disk cache | scan224@0.5 | 4 | cold | 0.92 [0.81 to 1.21] | 1.02 | 0.90 |
| vmu-odd | S3 + disk cache | scan512@4 | 4 | cold | 0.92 [0.87 to 1.01] | 0.92 | 1.00 |
| vmu-fract | S3 + disk cache | scan224@0.5 | 1 | warm | 0.93 [0.76 to 1.11] | 1.02 | 0.91 |
| vmu | S3 + disk cache | scan224@0.5 | 1 | warm | 0.95 [0.88 to 1.01] | 0.98 | 0.96 |
| huron-raw | S3 + disk cache | scan224@0.5 | 4 | warm | 0.96 [0.94 to 1.01] | 0.96 | 1.00 |
| vmu | S3 + disk cache | scan224@0.5 | 4 | warm | 0.96 [0.90 to 1.01] | 1.02 | 0.95 |

21 more cells are at 0.97 or above and still have their whole interval below 1, 12 of them on local files. The other cells are in the [gain file](bench/results/aws/a781fe5c2f4f638006603f5253c1795c4317bd95.gain.tsv).
<!-- tables.py: end -->

## Network: AWS and GitHub's runners

These measurements were made with lamelle 0.1.0, to compare the two kinds of machine; the
[Summary](#summary) has the ratios of 0.4.0 on AWS. lamelle reads a slide from S3 slower than from a
local file, by how much the network allows. On
AWS, with the machine and the bucket in the same region, an S3 read keeps about half
of the tiles per second of the same read from a local file. On GitHub's shared runners, which reach
the bucket across the internet, it keeps about a fifth. Median over the slides of S3 tiles/s
divided by local-file tiles/s, lamelle, 4 threads, the S3 run without disk cache:

| scenario | AWS x86-64 | AWS arm64 | GitHub runner |
|---|--:|--:|--:|
| viewer, cold | 0.61 | 0.61 | 0.27 |
| viewer, warm | 0.47 | 0.49 | 0.18 |
| random, cold | 0.62 | 0.72 | 0.27 |
| random, warm | 0.53 | 0.58 | 0.18 |

For example, svs in the `viewer` scenario, warm, 4 threads, reads 2,713 tiles/s from S3 on
AWS and 842 on a GitHub runner (3,533 and 2,335 from a local file); iSyntax 1,552 against 350.
GitHub's local-file numbers are of the same order as those on AWS, so the gap comes from the
network, not the CPU. The same ratio on Graviton3 and on the x86-64 machines points the same way.
So the S3 numbers of a run on GitHub's runners measure the link between the runner and the bucket
as much as lamelle, and are never compared with these; use a machine in the bucket's region for any
S3 figure.

## Aperio SVS

CMU-2.svs, JPEG tiles, 78000 x 30462.

```mermaid
---
config:
  xyChart:
    width: 720
    yAxis:
      showLabel: false
      showTick: false
    height: 640
  themeVariables:
    xyChart:
      plotColorPalette: "#0072b2, #56b4e9, #009e73, #e69f00, #cc79a7"
---
xychart-beta horizontal
    title "svs: read_region, tiles/s, 4 threads, warm"
    x-axis ["viewer lamelle 3634", "viewer lamelle S3 2774", "viewer lamelle S3 + disk cache 3807", "viewer OpenSlide 151", "viewer fastslide 1485", "random lamelle 3905", "random lamelle S3 2109", "random lamelle S3 + disk cache 3973", "random OpenSlide 147", "random fastslide 1588", "scan224@0.5 lamelle 48300", "scan224@0.5 lamelle S3 9308", "scan224@0.5 lamelle S3 + disk cache 38200", "scan224@0.5 OpenSlide 3869", "scan224@0.5 fastslide 11690", "scan512@4 lamelle 1252", "scan512@4 lamelle S3 901", "scan512@4 lamelle S3 + disk cache 1248", "scan512@4 OpenSlide 61", "scan512@4 fastslide 611"]
    y-axis "tiles/s, linear scale" 0 --> 50000
    bar [3634, 0, 0, 0, 0, 3905, 0, 0, 0, 0, 48300, 0, 0, 0, 0, 1252, 0, 0, 0, 0]
    bar [0, 2774, 0, 0, 0, 0, 2109, 0, 0, 0, 0, 9308, 0, 0, 0, 0, 901, 0, 0, 0]
    bar [0, 0, 3807, 0, 0, 0, 0, 3973, 0, 0, 0, 0, 38200, 0, 0, 0, 0, 1248, 0, 0]
    bar [0, 0, 0, 151, 0, 0, 0, 0, 147, 0, 0, 0, 0, 3869, 0, 0, 0, 0, 61, 0]
    bar [0, 0, 0, 0, 1485, 0, 0, 0, 0, 1588, 0, 0, 0, 0, 11690, 0, 0, 0, 0, 611]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| svs | **lamelle, local file** | 3634 | 25.8 | 39.5 | 3331 | 29.2 | 48.2 | 1506 |
| svs | lamelle, S3 | 2774 | 47.7 | 74.2 | 2400 | 52.9 | 92.9 | 1605 |
| svs | lamelle, S3 + disk cache | 3807 | 26.4 | 35.1 | 2336 | 57.4 | 102 | 1579 |
| svs | OpenSlide | 151 | 663 | 838 | 149 | 626 | 964 | 1816 |
| svs | fastslide | 1485 | 45.4 | 58.1 | 856 | 87.3 | 157 | 1309 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| svs | **lamelle, local file** | 3905 | 14.2 | 19.4 | 3568 | 15.6 | 21.5 | 1042 |
| svs | lamelle, S3 | 2109 | 67.4 | 168 | 1853 | 70.2 | 143 | 1293 |
| svs | lamelle, S3 + disk cache | 3973 | 27.0 | 32.8 | 1758 | 67.7 | 146 | 1264 |
| svs | OpenSlide | 147 | 278 | 317 | 146 | 270 | 330 | 1081 |
| svs | fastslide | 1588 | 16.9 | 21.5 | 724 | 49.5 | 75.8 | 862 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| svs | **lamelle, local file** | 48300 | 0.16 | 0.18 | 25780 | 0.69 | 1.27 | 209 |
| svs | lamelle, S3 | 9308 | 24.7 | 38.9 | 9157 | 19.7 | 39.0 | 245 |
| svs | lamelle, S3 + disk cache | 38200 | 1.40 | 3.75 | 9539 | 14.6 | 42.9 | 245 |
| svs | OpenSlide | 3869 | 1.32 | 1.53 | 3181 | 2.51 | 3.95 | 238 |
| svs | fastslide | 11690 | 0.62 | 0.79 | 6386 | 1.86 | 2.38 | 187 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| svs | **lamelle, local file** | 1252 | 5.85 | 6.88 | 1016 | 7.28 | 8.38 | 590 |
| svs | lamelle, S3 | 901 | 68.3 | 73.5 | 677 | 89.7 | 96.7 | 549 |
| svs | lamelle, S3 + disk cache | 1248 | 31.2 | 35.5 | 670 | 92.4 | 97.3 | 559 |
| svs | OpenSlide | 61.0 | 75.9 | 77.9 | 55.9 | 92.0 | 96.3 | 526 |
| svs | fastslide | 611 | 11.7 | 13.8 | 324 | 24.3 | 29.0 | 412 |

## Hamamatsu NDPI

OS-1.ndpi, JPEG stripes, 122880 x 110592.

```mermaid
---
config:
  xyChart:
    width: 720
    yAxis:
      showLabel: false
      showTick: false
    height: 640
  themeVariables:
    xyChart:
      plotColorPalette: "#0072b2, #56b4e9, #009e73, #e69f00, #cc79a7"
---
xychart-beta horizontal
    title "ndpi: read_region, tiles/s, 4 threads, warm"
    x-axis ["viewer lamelle 6273", "viewer lamelle S3 2335", "viewer lamelle S3 + disk cache 5985", "viewer OpenSlide 1468", "viewer fastslide 1538", "random lamelle 5583", "random lamelle S3 1510", "random lamelle S3 + disk cache 5188", "random OpenSlide 1021", "random fastslide 994", "scan224@0.5 lamelle 21190", "scan224@0.5 lamelle S3 9248", "scan224@0.5 lamelle S3 + disk cache 17720", "scan224@0.5 OpenSlide 7049", "scan224@0.5 fastslide 7804", "scan512@4 lamelle 6356", "scan512@4 lamelle S3 3186", "scan512@4 lamelle S3 + disk cache 4577", "scan512@4 OpenSlide 899", "scan512@4 fastslide 1485"]
    y-axis "tiles/s, linear scale" 0 --> 30000
    bar [6273, 0, 0, 0, 0, 5583, 0, 0, 0, 0, 21190, 0, 0, 0, 0, 6356, 0, 0, 0, 0]
    bar [0, 2335, 0, 0, 0, 0, 1510, 0, 0, 0, 0, 9248, 0, 0, 0, 0, 3186, 0, 0, 0]
    bar [0, 0, 5985, 0, 0, 0, 0, 5188, 0, 0, 0, 0, 17720, 0, 0, 0, 0, 4577, 0, 0]
    bar [0, 0, 0, 1468, 0, 0, 0, 0, 1021, 0, 0, 0, 0, 7049, 0, 0, 0, 0, 899, 0]
    bar [0, 0, 0, 0, 1538, 0, 0, 0, 0, 994, 0, 0, 0, 0, 7804, 0, 0, 0, 0, 1485]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ndpi | **lamelle, local file** | 6273 | 11.5 | 13.9 | 4699 | 19.4 | 37.3 | 1566 |
| ndpi | lamelle, S3 | 2335 | 47.2 | 78.2 | 2253 | 49.0 | 68.9 | 1567 |
| ndpi | lamelle, S3 + disk cache | 5985 | 13.3 | 17.4 | 2248 | 47.8 | 70.2 | 1605 |
| ndpi | OpenSlide | 1468 | 45.6 | 66.8 | 172 | 566 | 760 | 1582 |
| ndpi | fastslide | 1538 | 30.5 | 35.3 | 495 | 140 | 161 | 1244 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ndpi | **lamelle, local file** | 5583 | 6.59 | 8.54 | 899 | 100 | 179 | 1029 |
| ndpi | lamelle, S3 | 1510 | 95.6 | 150 | 1402 | 95.9 | 150 | 1367 |
| ndpi | lamelle, S3 + disk cache | 5188 | 14.6 | 17.9 | 1335 | 99.4 | 157 | 1268 |
| ndpi | OpenSlide | 1021 | 38.1 | 58.5 | 42.9 | 947 | 1764 | 1313 |
| ndpi | fastslide | 994 | 20.9 | 24.8 | 199 | 129 | 141 | 1137 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ndpi | **lamelle, local file** | 21190 | 1.36 | 1.50 | 16660 | 1.43 | 2.85 | 269 |
| ndpi | lamelle, S3 | 9248 | 14.5 | 63.2 | 7431 | 15.8 | 77.7 | 343 |
| ndpi | lamelle, S3 + disk cache | 17720 | 12.2 | 16.1 | 7225 | 17.0 | 80.4 | 338 |
| ndpi | OpenSlide | 7049 | 3.86 | 4.30 | 795 | 4.81 | 146 | 271 |
| ndpi | fastslide | 7804 | 3.12 | 3.44 | 1973 | 21.6 | 23.6 | 227 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ndpi | **lamelle, local file** | 6356 | 0.92 | 1.01 | 5556 | 1.55 | 2.12 | 231 |
| ndpi | lamelle, S3 | 3186 | 33.2 | 39.7 | 2238 | 47.9 | 58.1 | 254 |
| ndpi | lamelle, S3 + disk cache | 4577 | 11.0 | 12.6 | 2233 | 49.4 | 53.2 | 256 |
| ndpi | OpenSlide | 899 | 5.33 | 7.76 | 183 | 244 | 332 | 255 |
| ndpi | fastslide | 1485 | 3.61 | 4.29 | 493 | 34.0 | 80.4 | 222 |

## Hamamatsu VMS and VMU

vms: CMU-1, a grid of JPEG files. vmu, vmu-odd, vmu-fract: synthetic uncompressed slides (no public sample).

```mermaid
---
config:
  xyChart:
    width: 720
    yAxis:
      showLabel: false
      showTick: false
    height: 536
  themeVariables:
    xyChart:
      plotColorPalette: "#0072b2, #56b4e9, #009e73, #e69f00"
---
xychart-beta horizontal
    title "vms: read_region, tiles/s, 4 threads, warm"
    x-axis ["viewer lamelle 1971", "viewer lamelle S3 1640", "viewer lamelle S3 + disk cache 1857", "viewer OpenSlide 570", "random lamelle 1998", "random lamelle S3 1212", "random lamelle S3 + disk cache 1765", "random OpenSlide 338", "scan224@0.5 lamelle 13930", "scan224@0.5 lamelle S3 5191", "scan224@0.5 lamelle S3 + disk cache 12890", "scan224@0.5 OpenSlide 4789", "scan512@4 lamelle 2873", "scan512@4 lamelle S3 1225", "scan512@4 lamelle S3 + disk cache 2492", "scan512@4 OpenSlide 654"]
    y-axis "tiles/s, linear scale" 0 --> 15000
    bar [1971, 0, 0, 0, 1998, 0, 0, 0, 13930, 0, 0, 0, 2873, 0, 0, 0]
    bar [0, 1640, 0, 0, 0, 1212, 0, 0, 0, 5191, 0, 0, 0, 1225, 0, 0]
    bar [0, 0, 1857, 0, 0, 0, 1765, 0, 0, 0, 12890, 0, 0, 0, 2492, 0]
    bar [0, 0, 0, 570, 0, 0, 0, 338, 0, 0, 0, 4789, 0, 0, 0, 654]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vms | **lamelle, local file** | 1971 | 43.7 | 57.5 | 1854 | 48.2 | 61.1 | 1758 |
| vms | lamelle, S3 | 1640 | 91.7 | 198 | 1502 | 92.2 | 242 | 1918 |
| vms | lamelle, S3 + disk cache | 1857 | 47.6 | 55.1 | 1463 | 86.7 | 166 | 1781 |
| vms | OpenSlide | 570 | 162 | 251 | 99.4 | 1514 | 2353 | 1693 |
| vmu | **lamelle, local file** | 13560 | 5.62 | 7.23 | 3206 | 43.8 | 46.3 | 291 |
| vmu | lamelle, S3 | 2262 | 49.7 | 50.1 | 1893 | 59.1 | 59.9 | 127 |
| vmu | lamelle, S3 + disk cache | 15310 | 6.39 | 6.88 | 2334 | 47.5 | 48.0 | 130 |
| vmu | OpenSlide | 4444 | 13.1 | 19.7 | 1143 | 93.4 | 104 | 345 |
| vmu-odd | **lamelle, local file** | 24170 | 1.11 | 1.30 | 9714 | 3.01 | 3.79 | 101 |
| vmu-odd | lamelle, S3 | 950 | 33.4 | 33.5 | 766 | 41.2 | 41.7 | 49.2 |
| vmu-odd | lamelle, S3 + disk cache | 18420 | 1.59 | 1.62 | 904 | 35.0 | 35.0 | 53.0 |
| vmu-odd | OpenSlide | 8435 | 3.38 | 3.95 | 802 | 39.9 | 40.5 | 128 |
| vmu-fract | **lamelle, local file** | 13780 | 4.01 | 5.10 | 3537 | 28.8 | 30.6 | 268 |
| vmu-fract | lamelle, S3 | 1849 | 42.3 | 42.9 | 1327 | 58.7 | 59.6 | 107 |
| vmu-fract | lamelle, S3 + disk cache | 14150 | 4.85 | 5.20 | 2049 | 37.6 | 38.5 | 107 |
| vmu-fract | OpenSlide | 4376 | 12.7 | 16.3 | 712 | 108 | 116 | 293 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vms | **lamelle, local file** | 1998 | 21.0 | 31.9 | 1380 | 44.9 | 143 | 932 |
| vms | lamelle, S3 | 1212 | 122 | 170 | 1073 | 134 | 202 | 1068 |
| vms | lamelle, S3 + disk cache | 1765 | 44.6 | 67.7 | 1054 | 128 | 321 | 1018 |
| vms | OpenSlide | 338 | 134 | 222 | 37.6 | 1740 | 3161 | 1393 |
| vmu | **lamelle, local file** | 52150 | 0.32 | 9.60 | 32460 | 0.39 | 13.4 | 182 |
| vmu | lamelle, S3 | 15060 | 21.1 | 47.7 | 12240 | 21.3 | 59.2 | 139 |
| vmu | lamelle, S3 + disk cache | 49270 | 0.26 | 19.1 | 16050 | 8.33 | 57.6 | 140 |
| vmu | OpenSlide | 10500 | 2.84 | 30.5 | 8210 | 11.3 | 40.1 | 180 |
| vmu-odd | **lamelle, local file** | 102800 | 0.12 | 6.08 | 83410 | 0.12 | 8.43 | 95.3 |
| vmu-odd | lamelle, S3 | 19920 | 0.28 | 49.7 | 18290 | 0.29 | 53.8 | 58.6 |
| vmu-odd | lamelle, S3 + disk cache | 88010 | 0.14 | 11.0 | 21920 | 0.28 | 44.8 | 58.8 |
| vmu-odd | OpenSlide | 17520 | 0.96 | 22.4 | 10630 | 1.10 | 42.2 | 98.5 |
| vmu-fract | **lamelle, local file** | 64300 | 0.18 | 7.20 | 54390 | 0.21 | 8.94 | 167 |
| vmu-fract | lamelle, S3 | 16300 | 18.7 | 48.2 | 13760 | 20.5 | 57.9 | 116 |
| vmu-fract | lamelle, S3 + disk cache | 60040 | 0.19 | 15.9 | 23580 | 10.3 | 29.6 | 119 |
| vmu-fract | OpenSlide | 11170 | 1.32 | 30.4 | 7832 | 10.9 | 41.1 | 161 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vms | **lamelle, local file** | 13930 | 2.08 | 3.03 | 8915 | 2.63 | 6.82 | 375 |
| vms | lamelle, S3 | 5191 | 35.3 | 105 | 4851 | 32.8 | 121 | 467 |
| vms | lamelle, S3 + disk cache | 12890 | 16.1 | 27.6 | 4881 | 33.3 | 122 | 463 |
| vms | OpenSlide | 4789 | 4.93 | 9.15 | 176 | 266 | 460 | 254 |
| vmu | **lamelle, local file** | 44410 | 0.27 | 0.49 | 2327 | 4.35 | 4.93 | 68.5 |
| vmu | lamelle, S3 | 1113 | 34.5 | 35.8 | 1054 | 43.8 | 44.2 | 96.6 |
| vmu | lamelle, S3 + disk cache | 23920 | 1.98 | 2.21 | 1874 | 32.8 | 33.3 | 105 |
| vmu | OpenSlide | 15120 | 0.49 | 0.57 | 1418 | 5.96 | 7.45 | 44.0 |
| vmu-odd | **lamelle, local file** | 13450 | 0.42 | 0.48 | 2639 | 2.49 | 3.20 | 39.9 |
| vmu-odd | lamelle, S3 | 186 | 32.1 | 32.1 | 160 | 37.5 | 37.5 | 47.9 |
| vmu-odd | lamelle, S3 + disk cache | 4816 | 1.17 | 1.17 | 155 | 38.4 | 38.4 | 50.1 |
| vmu-odd | OpenSlide | 3858 | 1.29 | 1.60 | 188 | 32.2 | 33.0 | 28.2 |
| vmu-fract | **lamelle, local file** | 16070 | 0.50 | 0.83 | 703 | 10.2 | 12.5 | 65.2 |
| vmu-fract | lamelle, S3 | 487 | 40.9 | 40.9 | 365 | 54.3 | 54.3 | 89.7 |
| vmu-fract | lamelle, S3 + disk cache | 7015 | 2.73 | 2.73 | 602 | 32.9 | 32.9 | 94.0 |
| vmu-fract | OpenSlide | 4390 | 1.32 | 1.49 | 255 | 22.5 | 23.0 | 41.0 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vms | **lamelle, local file** | 2873 | 2.94 | 3.46 | 2305 | 6.47 | 8.86 | 152 |
| vms | lamelle, S3 | 1225 | 77.9 | 78.1 | 607 | 176 | 176 | 445 |
| vms | lamelle, S3 + disk cache | 2492 | 19.2 | 20.7 | 1443 | 40.2 | 41.2 | 241 |
| vms | OpenSlide | 654 | 10.1 | 11.4 | 644 | 10.1 | 11.9 | 153 |
| vmu | **lamelle, local file** | 3805 | 0.25 | 0.68 | 532 | 2.31 | 2.59 | 33.5 |
| vmu | lamelle, S3 | 34.6 | 28.9 | 28.9 | 34.2 | 29.2 | 29.2 | 40.1 |
| vmu | lamelle, S3 + disk cache | 825 | 1.15 | 1.15 | 266 | 3.82 | 3.82 | 67.0 |
| vmu | OpenSlide | 644 | 1.73 | 1.93 | 555 | 2.19 | 2.60 | 25.7 |
| vmu-odd | **lamelle, local file** | 11670 | 0.07 | 0.14 | 6331 | 0.16 | 0.20 | 24.7 |
| vmu-odd | lamelle, S3 | 3602 | 0.21 | 0.21 | 2228 | 0.38 | 0.38 | 32.9 |
| vmu-odd | lamelle, S3 + disk cache | 1810 | 0.43 | 0.43 | 2247 | 0.31 | 0.31 | 38.0 |
| vmu-odd | OpenSlide | 8792 | 0.10 | 0.13 | 4463 | 0.22 | 0.40 | 21.2 |
| vmu-fract | **lamelle, local file** | 4122 | 0.23 | 0.69 | 426 | 2.69 | 3.27 | 29.3 |
| vmu-fract | lamelle, S3 | 33.2 | 30.1 | 30.1 | 31.4 | 31.8 | 31.8 | 41.6 |
| vmu-fract | lamelle, S3 + disk cache | 799 | 1.17 | 1.17 | 432 | 2.23 | 2.23 | 61.6 |
| vmu-fract | OpenSlide | 590 | 1.87 | 2.08 | 502 | 2.16 | 2.71 | 27.2 |

## Philips TIFF

Philips-2.tiff (CAMELYON16), 97280 x 217600.

```mermaid
---
config:
  xyChart:
    width: 720
    yAxis:
      showLabel: false
      showTick: false
    height: 640
  themeVariables:
    xyChart:
      plotColorPalette: "#0072b2, #56b4e9, #009e73, #e69f00, #cc79a7"
---
xychart-beta horizontal
    title "philips: read_region, tiles/s, 4 threads, warm"
    x-axis ["viewer lamelle 10800", "viewer lamelle S3 3277", "viewer lamelle S3 + disk cache 11380", "viewer OpenSlide 881", "viewer fastslide 5652", "random lamelle 13900", "random lamelle S3 3573", "random lamelle S3 + disk cache 13030", "random OpenSlide 922", "random fastslide 6928", "scan224@0.5 lamelle 19600", "scan224@0.5 lamelle S3 6025", "scan224@0.5 lamelle S3 + disk cache 30040", "scan224@0.5 OpenSlide 3382", "scan224@0.5 fastslide 8165", "scan512@4 lamelle 12690", "scan512@4 lamelle S3 4203", "scan512@4 lamelle S3 + disk cache 10360", "scan512@4 OpenSlide 837", "scan512@4 fastslide 5284"]
    y-axis "tiles/s, linear scale" 0 --> 40000
    bar [10800, 0, 0, 0, 0, 13900, 0, 0, 0, 0, 19600, 0, 0, 0, 0, 12690, 0, 0, 0, 0]
    bar [0, 3277, 0, 0, 0, 0, 3573, 0, 0, 0, 0, 6025, 0, 0, 0, 0, 4203, 0, 0, 0]
    bar [0, 0, 11380, 0, 0, 0, 0, 13030, 0, 0, 0, 0, 30040, 0, 0, 0, 0, 10360, 0, 0]
    bar [0, 0, 0, 881, 0, 0, 0, 0, 922, 0, 0, 0, 0, 3382, 0, 0, 0, 0, 837, 0]
    bar [0, 0, 0, 0, 5652, 0, 0, 0, 0, 6928, 0, 0, 0, 0, 8165, 0, 0, 0, 0, 5284]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| philips | **lamelle, local file** | 10800 | 4.99 | 6.32 | 9733 | 6.08 | 7.75 | 1202 |
| philips | lamelle, S3 | 3277 | 32.3 | 38.7 | 2946 | 34.7 | 47.2 | 1451 |
| philips | lamelle, S3 + disk cache | 11380 | 5.66 | 7.18 | 2693 | 34.2 | 51.0 | 1361 |
| philips | OpenSlide | 881 | 65.2 | 93.7 | 856 | 65.2 | 105 | 1454 |
| philips | fastslide | 5652 | 5.99 | 19.5 | 4974 | 14.2 | 21.0 | 1194 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| philips | **lamelle, local file** | 13900 | 2.57 | 6.11 | 11970 | 3.29 | 4.37 | 595 |
| philips | lamelle, S3 | 3573 | 37.3 | 42.4 | 3107 | 40.1 | 57.5 | 888 |
| philips | lamelle, S3 + disk cache | 13030 | 6.04 | 7.69 | 3234 | 42.1 | 61.3 | 778 |
| philips | OpenSlide | 922 | 36.0 | 45.2 | 906 | 40.7 | 53.0 | 677 |
| philips | fastslide | 6928 | 15.0 | 31.5 | 4712 | 9.57 | 12.2 | 485 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| philips | **lamelle, local file** | 19600 | 0.71 | 0.88 | 16570 | 1.08 | 1.71 | 298 |
| philips | lamelle, S3 | 6025 | 30.1 | 34.3 | 5689 | 30.4 | 37.8 | 283 |
| philips | lamelle, S3 + disk cache | 30040 | 2.90 | 3.27 | 8038 | 15.9 | 34.8 | 286 |
| philips | OpenSlide | 3382 | 2.19 | 2.64 | 2340 | 3.73 | 4.75 | 267 |
| philips | fastslide | 8165 | 1.53 | 1.97 | 4710 | 2.68 | 3.77 | 206 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| philips | **lamelle, local file** | 12690 | 0.45 | 0.60 | 6429 | 1.46 | 1.73 | 212 |
| philips | lamelle, S3 | 4203 | 29.3 | 30.1 | 3465 | 27.3 | 29.3 | 216 |
| philips | lamelle, S3 + disk cache | 10360 | 4.39 | 4.74 | 3266 | 30.4 | 31.4 | 226 |
| philips | OpenSlide | 837 | 5.12 | 6.25 | 718 | 6.51 | 7.42 | 225 |
| philips | fastslide | 5284 | 0.97 | 1.23 | 2918 | 1.82 | 2.56 | 174 |

## Philips iSyntax

Version 1 and version 2 files. OpenSlide does not read iSyntax. The S3 numbers here, with and without the
disk cache, were measured before a later change to how iSyntax slides are read from S3, and do not include
it.

```mermaid
---
config:
  xyChart:
    width: 720
    yAxis:
      showLabel: false
      showTick: false
    height: 536
  themeVariables:
    xyChart:
      plotColorPalette: "#0072b2, #56b4e9, #009e73, #cc79a7"
---
xychart-beta horizontal
    title "isyntax: read_region, tiles/s, 4 threads, warm"
    x-axis ["viewer lamelle 3925", "viewer lamelle S3 1595", "viewer lamelle S3 + disk cache 4019", "viewer fastslide 1178", "random lamelle 2176", "random lamelle S3 924", "random lamelle S3 + disk cache 2136", "random fastslide 303", "scan224@0.5 lamelle 11500", "scan224@0.5 lamelle S3 3451", "scan224@0.5 lamelle S3 + disk cache 13000", "scan224@0.5 fastslide 1808", "scan512@4 lamelle 4058", "scan512@4 lamelle S3 1123", "scan512@4 lamelle S3 + disk cache 4364", "scan512@4 fastslide 870"]
    y-axis "tiles/s, linear scale" 0 --> 15000
    bar [3925, 0, 0, 0, 2176, 0, 0, 0, 11500, 0, 0, 0, 4058, 0, 0, 0]
    bar [0, 1595, 0, 0, 0, 924, 0, 0, 0, 3451, 0, 0, 0, 1123, 0, 0]
    bar [0, 0, 4019, 0, 0, 0, 2136, 0, 0, 0, 13000, 0, 0, 0, 4364, 0]
    bar [0, 0, 0, 1178, 0, 0, 0, 303, 0, 0, 0, 1808, 0, 0, 0, 870]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| isyntax | **lamelle, local file** | 3925 | 21.8 | 25.8 | 3574 | 24.1 | 30.1 | 1707 |
| isyntax | lamelle, S3 | 1595 | 54.3 | 118 | 1521 | 56.3 | 143 | 1445 |
| isyntax | lamelle, S3 + disk cache | 4019 | 22.5 | 29.1 | 1742 | 53.2 | 146 | 1438 |
| isyntax | fastslide | 1178 | 54.5 | 65.5 | 693 | 98.4 | 130 | 2373 |
| isyntax-v2 | **lamelle, local file** | 2045 | 30.3 | 34.5 | 1864 | 32.3 | 37.2 | 2052 |
| isyntax-v2 | lamelle, S3 | 847 | 82.7 | 119 | 848 | 85.2 | 153 | 1488 |
| isyntax-v2 | lamelle, S3 + disk cache | 2043 | 31.5 | 38.2 | 917 | 84.4 | 156 | 1437 |
| isyntax-v2 | fastslide | 651 | 92.3 | 109 | 317 | 208 | 251 | 2427 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| isyntax | **lamelle, local file** | 2176 | 18.4 | 21.8 | 1950 | 21.5 | 27.4 | 1608 |
| isyntax | lamelle, S3 | 924 | 91.5 | 159 | 893 | 90.5 | 175 | 1437 |
| isyntax | lamelle, S3 + disk cache | 2136 | 36.2 | 42.9 | 1013 | 84.7 | 191 | 1466 |
| isyntax | fastslide | 303 | 106 | 156 | 162 | 234 | 377 | 2029 |
| isyntax-v2 | **lamelle, local file** | 1109 | 31.3 | 35.2 | 989 | 37.1 | 45.4 | 1853 |
| isyntax-v2 | lamelle, S3 | 538 | 136 | 268 | 531 | 132 | 219 | 1482 |
| isyntax-v2 | lamelle, S3 + disk cache | 1078 | 58.8 | 63.7 | 585 | 127 | 231 | 1416 |
| isyntax-v2 | fastslide | 147 | 187 | 267 | 72.1 | 422 | 807 | 2050 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| isyntax | **lamelle, local file** | 11500 | 1.17 | 1.99 | 6391 | 2.19 | 3.54 | 470 |
| isyntax | lamelle, S3 | 3451 | 36.7 | 42.9 | 3330 | 34.3 | 49.2 | 518 |
| isyntax | lamelle, S3 + disk cache | 13000 | 6.55 | 8.22 | 3323 | 34.9 | 53.0 | 588 |
| isyntax | fastslide | 1808 | 6.61 | 15.2 | 940 | 14.2 | 38.2 | 834 |
| isyntax-v2 | **lamelle, local file** | 4266 | 1.97 | 3.06 | 2534 | 3.61 | 4.95 | 719 |
| isyntax-v2 | lamelle, S3 | 2390 | 42.3 | 50.5 | 2115 | 43.6 | 66.3 | 782 |
| isyntax-v2 | lamelle, S3 + disk cache | 4925 | 11.2 | 13.0 | 2173 | 44.5 | 72.6 | 799 |
| isyntax-v2 | fastslide | 806 | 10.2 | 27.9 | 361 | 26.0 | 73.2 | 1212 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| isyntax | **lamelle, local file** | 4058 | 3.55 | 4.90 | 2855 | 4.75 | 6.66 | 373 |
| isyntax | lamelle, S3 | 1123 | 84.0 | 103 | 1002 | 105 | 115 | 487 |
| isyntax | lamelle, S3 + disk cache | 4364 | 18.9 | 22.6 | 923 | 113 | 128 | 532 |
| isyntax | fastslide | 870 | 12.2 | 23.8 | 406 | 26.7 | 55.1 | 562 |
| isyntax-v2 | **lamelle, local file** | 1689 | 5.48 | 9.71 | 1183 | 7.47 | 13.4 | 468 |
| isyntax-v2 | lamelle, S3 | 473 | 169 | 244 | 477 | 142 | 144 | 574 |
| isyntax-v2 | lamelle, S3 + disk cache | 1719 | 29.6 | 32.1 | 449 | 158 | 160 | 569 |
| isyntax-v2 | fastslide | 450 | 16.3 | 41.5 | 170 | 45.3 | 122 | 666 |

## Ventana BIF

OS-2.bif, iScan.

```mermaid
---
config:
  xyChart:
    width: 720
    yAxis:
      showLabel: false
      showTick: false
    height: 640
  themeVariables:
    xyChart:
      plotColorPalette: "#0072b2, #56b4e9, #009e73, #e69f00, #cc79a7"
---
xychart-beta horizontal
    title "bif: read_region, tiles/s, 4 threads, warm"
    x-axis ["viewer lamelle 3752", "viewer lamelle S3 2520", "viewer lamelle S3 + disk cache 3842", "viewer OpenSlide 189", "viewer fastslide 1004", "random lamelle 1612", "random lamelle S3 1084", "random lamelle S3 + disk cache 1626", "random OpenSlide 159", "random fastslide 546", "scan224@0.5 lamelle 8998", "scan224@0.5 lamelle S3 5469", "scan224@0.5 lamelle S3 + disk cache 14040", "scan224@0.5 OpenSlide 758", "scan224@0.5 fastslide 2162", "scan512@4 lamelle 3366", "scan512@4 lamelle S3 2479", "scan512@4 lamelle S3 + disk cache 5004", "scan512@4 OpenSlide 257", "scan512@4 fastslide 883"]
    y-axis "tiles/s, linear scale" 0 --> 15000
    bar [3752, 0, 0, 0, 0, 1612, 0, 0, 0, 0, 8998, 0, 0, 0, 0, 3366, 0, 0, 0, 0]
    bar [0, 2520, 0, 0, 0, 0, 1084, 0, 0, 0, 0, 5469, 0, 0, 0, 0, 2479, 0, 0, 0]
    bar [0, 0, 3842, 0, 0, 0, 0, 1626, 0, 0, 0, 0, 14040, 0, 0, 0, 0, 5004, 0, 0]
    bar [0, 0, 0, 189, 0, 0, 0, 0, 159, 0, 0, 0, 0, 758, 0, 0, 0, 0, 257, 0]
    bar [0, 0, 0, 0, 1004, 0, 0, 0, 0, 546, 0, 0, 0, 0, 2162, 0, 0, 0, 0, 883]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| bif | **lamelle, local file** | 3752 | 25.2 | 32.5 | 3517 | 27.5 | 36.6 | 1408 |
| bif | lamelle, S3 | 2520 | 50.4 | 62.5 | 2242 | 58.5 | 76.4 | 1622 |
| bif | lamelle, S3 + disk cache | 3842 | 25.5 | 32.8 | 2160 | 58.4 | 80.3 | 1634 |
| bif | OpenSlide | 189 | 288 | 355 | 184 | 298 | 382 | 2017 |
| bif | fastslide | 1004 | 63.1 | 81.7 | 931 | 70.5 | 90.5 | 1368 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| bif | **lamelle, local file** | 1612 | 27.4 | 31.9 | 1493 | 30.6 | 37.5 | 1527 |
| bif | lamelle, S3 | 1084 | 78.4 | 108 | 920 | 102 | 154 | 2005 |
| bif | lamelle, S3 + disk cache | 1626 | 48.9 | 53.0 | 864 | 108 | 159 | 1996 |
| bif | OpenSlide | 159 | 167 | 202 | 155 | 188 | 238 | 1613 |
| bif | fastslide | 546 | 63.5 | 79.7 | 483 | 76.7 | 94.3 | 1229 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| bif | **lamelle, local file** | 8998 | 3.56 | 4.89 | 8439 | 3.67 | 5.32 | 442 |
| bif | lamelle, S3 | 5469 | 29.5 | 45.8 | 4818 | 27.0 | 62.7 | 433 |
| bif | lamelle, S3 + disk cache | 14040 | 8.31 | 12.6 | 4758 | 30.4 | 62.5 | 428 |
| bif | OpenSlide | 758 | 12.6 | 17.1 | 698 | 15.0 | 22.5 | 403 |
| bif | fastslide | 2162 | 8.45 | 10.1 | 1585 | 11.7 | 15.1 | 314 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| bif | **lamelle, local file** | 3366 | 4.06 | 4.45 | 2375 | 5.71 | 6.46 | 224 |
| bif | lamelle, S3 | 2479 | 46.3 | 47.9 | 1976 | 57.0 | 60.0 | 216 |
| bif | lamelle, S3 + disk cache | 5004 | 11.0 | 13.9 | 1900 | 57.5 | 60.7 | 221 |
| bif | OpenSlide | 257 | 27.3 | 29.7 | 244 | 30.2 | 32.3 | 274 |
| bif | fastslide | 883 | 12.5 | 14.9 | 745 | 15.4 | 19.2 | 178 |

## 3DHISTECH MIRAX

Mirax2.2-4-BMP.

```mermaid
---
config:
  xyChart:
    width: 720
    yAxis:
      showLabel: false
      showTick: false
    height: 640
  themeVariables:
    xyChart:
      plotColorPalette: "#0072b2, #56b4e9, #009e73, #e69f00, #cc79a7"
---
xychart-beta horizontal
    title "mrxs: read_region, tiles/s, 4 threads, warm"
    x-axis ["viewer lamelle 28100", "viewer lamelle S3 2225", "viewer lamelle S3 + disk cache 15110", "viewer OpenSlide 923", "viewer fastslide 5932", "random lamelle 15570", "random lamelle S3 1673", "random lamelle S3 + disk cache 12970", "random OpenSlide 494", "random fastslide 3281", "scan224@0.5 lamelle 52260", "scan224@0.5 lamelle S3 3190", "scan224@0.5 lamelle S3 + disk cache 22720", "scan224@0.5 OpenSlide 1865", "scan224@0.5 fastslide 7436", "scan512@4 lamelle 123300", "scan512@4 lamelle S3 2724", "scan512@4 lamelle S3 + disk cache 13990", "scan512@4 OpenSlide 4577", "scan512@4 fastslide 26710"]
    y-axis "tiles/s, linear scale" 0 --> 150000
    bar [28100, 0, 0, 0, 0, 15570, 0, 0, 0, 0, 52260, 0, 0, 0, 0, 123300, 0, 0, 0, 0]
    bar [0, 2225, 0, 0, 0, 0, 1673, 0, 0, 0, 0, 3190, 0, 0, 0, 0, 2724, 0, 0, 0]
    bar [0, 0, 15110, 0, 0, 0, 0, 12970, 0, 0, 0, 0, 22720, 0, 0, 0, 0, 13990, 0, 0]
    bar [0, 0, 0, 923, 0, 0, 0, 0, 494, 0, 0, 0, 0, 1865, 0, 0, 0, 0, 4577, 0]
    bar [0, 0, 0, 0, 5932, 0, 0, 0, 0, 3281, 0, 0, 0, 0, 7436, 0, 0, 0, 0, 26710]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| mrxs | **lamelle, local file** | 28100 | 4.45 | 6.28 | 4003 | 50.4 | 90.8 | 1140 |
| mrxs | lamelle, S3 | 2225 | 73.8 | 109 | 2121 | 75.5 | 111 | 1276 |
| mrxs | lamelle, S3 + disk cache | 15110 | 15.2 | 16.7 | 2039 | 76.5 | 110 | 1283 |
| mrxs | OpenSlide | 923 | 130 | 179 | 888 | 143 | 195 | 696 |
| mrxs | fastslide | 5932 | 15.9 | 23.4 | 2221 | 58.4 | 75.3 | 602 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| mrxs | **lamelle, local file** | 15570 | 4.50 | 7.43 | 1533 | 63.3 | 84.2 | 1009 |
| mrxs | lamelle, S3 | 1673 | 103 | 162 | 1484 | 115 | 199 | 1422 |
| mrxs | lamelle, S3 + disk cache | 12970 | 10.7 | 16.9 | 1437 | 122 | 204 | 1312 |
| mrxs | OpenSlide | 494 | 81.9 | 112 | 471 | 95.4 | 123 | 586 |
| mrxs | fastslide | 3281 | 11.5 | 16.6 | 845 | 42.6 | 68.0 | 470 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| mrxs | **lamelle, local file** | 52260 | 0.20 | 0.24 | 4282 | 1.88 | 2.23 | 351 |
| mrxs | lamelle, S3 | 3190 | 38.5 | 74.0 | 3011 | 39.8 | 85.4 | 498 |
| mrxs | lamelle, S3 + disk cache | 22720 | 4.11 | 13.5 | 2712 | 37.3 | 93.8 | 439 |
| mrxs | OpenSlide | 1865 | 4.34 | 5.25 | 1049 | 8.30 | 10.8 | 231 |
| mrxs | fastslide | 7436 | 1.15 | 1.49 | 1860 | 7.95 | 10.0 | 181 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| mrxs | **lamelle, local file** | 123300 | 0.10 | 0.43 | 25920 | 1.53 | 2.08 | 49.8 |
| mrxs | lamelle, S3 | 2724 | 62.9 | 73.3 | 2386 | 80.7 | 85.3 | 86.7 |
| mrxs | lamelle, S3 + disk cache | 13990 | 13.2 | 13.6 | 2241 | 80.4 | 88.7 | 84.8 |
| mrxs | OpenSlide | 4577 | 0.86 | 21.6 | 3205 | 2.86 | 30.5 | 41.5 |
| mrxs | fastslide | 26710 | 0.66 | 2.77 | 8900 | 2.87 | 9.65 | 40.6 |

## DICOM

3DHISTECH-1, one series.

```mermaid
---
config:
  xyChart:
    width: 720
    yAxis:
      showLabel: false
      showTick: false
    height: 640
  themeVariables:
    xyChart:
      plotColorPalette: "#0072b2, #56b4e9, #009e73, #e69f00, #cc79a7"
---
xychart-beta horizontal
    title "dicom: read_region, tiles/s, 4 threads, warm"
    x-axis ["viewer lamelle 7979", "viewer lamelle S3 2400", "viewer lamelle S3 + disk cache 8015", "viewer OpenSlide 756", "viewer fastslide 3647", "random lamelle 6955", "random lamelle S3 1569", "random lamelle S3 + disk cache 6854", "random OpenSlide 746", "random fastslide 2587", "scan224@0.5 lamelle 12770", "scan224@0.5 lamelle S3 11430", "scan224@0.5 lamelle S3 + disk cache 22340", "scan224@0.5 OpenSlide 2309", "scan224@0.5 fastslide 3381", "scan512@4 lamelle 4471", "scan512@4 lamelle S3 6387", "scan512@4 lamelle S3 + disk cache 5671", "scan512@4 OpenSlide 755", "scan512@4 fastslide 1501"]
    y-axis "tiles/s, linear scale" 0 --> 30000
    bar [7979, 0, 0, 0, 0, 6955, 0, 0, 0, 0, 12770, 0, 0, 0, 0, 4471, 0, 0, 0, 0]
    bar [0, 2400, 0, 0, 0, 0, 1569, 0, 0, 0, 0, 11430, 0, 0, 0, 0, 6387, 0, 0, 0]
    bar [0, 0, 8015, 0, 0, 0, 0, 6854, 0, 0, 0, 0, 22340, 0, 0, 0, 0, 5671, 0, 0]
    bar [0, 0, 0, 756, 0, 0, 0, 0, 746, 0, 0, 0, 0, 2309, 0, 0, 0, 0, 755, 0]
    bar [0, 0, 0, 0, 3647, 0, 0, 0, 0, 2587, 0, 0, 0, 0, 3381, 0, 0, 0, 0, 1501]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| dicom | **lamelle, local file** | 7979 | 11.9 | 14.7 | 1664 | 65.3 | 856 | 1320 |
| dicom | lamelle, S3 | 2400 | 61.4 | 470 | 2351 | 59.9 | 435 | 1456 |
| dicom | lamelle, S3 + disk cache | 8015 | 12.7 | 16.6 | 2565 | 27.9 | 441 | 1446 |
| dicom | OpenSlide | 756 | 84.3 | 122 | 376 | 256 | 2914 | 1494 |
| dicom | fastslide | 3647 | 25.0 | 40.7 | 895 | 106 | 1524 | 1407 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| dicom | **lamelle, local file** | 6955 | 7.28 | 10.7 | 1002 | 9.68 | 638 | 709 |
| dicom | lamelle, S3 | 1569 | 145 | 333 | 1567 | 156 | 363 | 970 |
| dicom | lamelle, S3 + disk cache | 6854 | 15.6 | 19.4 | 1463 | 161 | 426 | 911 |
| dicom | OpenSlide | 746 | 40.2 | 66.0 | 254 | 99.2 | 2089 | 1182 |
| dicom | fastslide | 2587 | 34.7 | 45.1 | 522 | 51.2 | 1120 | 1025 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| dicom | **lamelle, local file** | 12770 | 2.25 | 2.78 | 7621 | 2.31 | 3.55 | 332 |
| dicom | lamelle, S3 | 11430 | 5.67 | 48.9 | 8213 | 8.41 | 66.1 | 336 |
| dicom | lamelle, S3 + disk cache | 22340 | 5.10 | 6.62 | 8392 | 8.59 | 59.5 | 344 |
| dicom | OpenSlide | 2309 | 6.40 | 7.09 | 1550 | 6.78 | 8.46 | 302 |
| dicom | fastslide | 3381 | 5.68 | 6.04 | 1915 | 8.59 | 10.3 | 224 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| dicom | **lamelle, local file** | 4471 | 2.06 | 2.15 | 2799 | 4.28 | 4.67 | 47.6 |
| dicom | lamelle, S3 | 6387 | 2.41 | 2.41 | 3550 | 4.28 | 4.28 | 70.5 |
| dicom | lamelle, S3 + disk cache | 5671 | 2.72 | 2.72 | 3484 | 4.47 | 4.47 | 99.6 |
| dicom | OpenSlide | 755 | 9.34 | 9.79 | 600 | 14.7 | 15.3 | 55.9 |
| dicom | fastslide | 1501 | 5.96 | 6.34 | 929 | 11.9 | 12.8 | 53.0 |

## Leica SCN

Leica-1.scn.

```mermaid
---
config:
  xyChart:
    width: 720
    yAxis:
      showLabel: false
      showTick: false
    height: 536
  themeVariables:
    xyChart:
      plotColorPalette: "#0072b2, #56b4e9, #009e73, #e69f00"
---
xychart-beta horizontal
    title "scn: read_region, tiles/s, 4 threads, warm"
    x-axis ["viewer lamelle 4759", "viewer lamelle S3 3475", "viewer lamelle S3 + disk cache 4990", "viewer OpenSlide 488", "random lamelle 3380", "random lamelle S3 2302", "random lamelle S3 + disk cache 3426", "random OpenSlide 413", "scan224@0.5 lamelle 13890", "scan224@0.5 lamelle S3 10260", "scan224@0.5 lamelle S3 + disk cache 21690", "scan224@0.5 OpenSlide 3038", "scan512@4 lamelle 3013", "scan512@4 lamelle S3 2043", "scan512@4 lamelle S3 + disk cache 2961", "scan512@4 OpenSlide 431"]
    y-axis "tiles/s, linear scale" 0 --> 30000
    bar [4759, 0, 0, 0, 3380, 0, 0, 0, 13890, 0, 0, 0, 3013, 0, 0, 0]
    bar [0, 3475, 0, 0, 0, 2302, 0, 0, 0, 10260, 0, 0, 0, 2043, 0, 0]
    bar [0, 0, 4990, 0, 0, 0, 3426, 0, 0, 0, 21690, 0, 0, 0, 2961, 0]
    bar [0, 0, 0, 488, 0, 0, 0, 413, 0, 0, 0, 3038, 0, 0, 0, 431]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| scn | **lamelle, local file** | 4759 | 25.0 | 32.9 | 4436 | 28.1 | 39.2 | 1371 |
| scn | lamelle, S3 | 3475 | 44.5 | 63.4 | 2974 | 54.2 | 87.1 | 1463 |
| scn | lamelle, S3 + disk cache | 4990 | 25.1 | 32.9 | 3010 | 55.7 | 86.4 | 1469 |
| scn | OpenSlide | 488 | 167 | 233 | 476 | 171 | 306 | 1629 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| scn | **lamelle, local file** | 3380 | 17.6 | 22.2 | 3153 | 19.4 | 24.6 | 1266 |
| scn | lamelle, S3 | 2302 | 57.7 | 81.2 | 1809 | 65.9 | 113 | 1528 |
| scn | lamelle, S3 + disk cache | 3426 | 33.6 | 39.5 | 1714 | 78.5 | 126 | 1504 |
| scn | OpenSlide | 413 | 116 | 127 | 399 | 130 | 165 | 1323 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| scn | **lamelle, local file** | 13890 | 0.87 | 1.14 | 12360 | 1.35 | 2.32 | 304 |
| scn | lamelle, S3 | 10260 | 19.5 | 34.9 | 8001 | 19.2 | 48.4 | 306 |
| scn | lamelle, S3 + disk cache | 21690 | 3.79 | 5.98 | 7329 | 25.8 | 49.4 | 288 |
| scn | OpenSlide | 3038 | 2.55 | 3.46 | 2653 | 3.50 | 6.84 | 268 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| scn | **lamelle, local file** | 3013 | 4.09 | 5.45 | 2534 | 5.10 | 6.57 | 398 |
| scn | lamelle, S3 | 2043 | 48.6 | 53.3 | 1530 | 65.9 | 70.8 | 385 |
| scn | lamelle, S3 + disk cache | 2961 | 27.6 | 29.7 | 1503 | 67.2 | 72.4 | 392 |
| scn | OpenSlide | 431 | 24.5 | 25.2 | 389 | 28.5 | 31.2 | 383 |

## Olympus VSI

OS-2.vsi with its .ets files. OpenSlide does not read VSI.

```mermaid
---
config:
  xyChart:
    width: 720
    yAxis:
      showLabel: false
      showTick: false
    height: 536
  themeVariables:
    xyChart:
      plotColorPalette: "#0072b2, #56b4e9, #009e73, #cc79a7"
---
xychart-beta horizontal
    title "vsi: read_region, tiles/s, 4 threads, warm"
    x-axis ["viewer lamelle 1485", "viewer lamelle S3 1111", "viewer lamelle S3 + disk cache 1510", "viewer fastslide 704", "random lamelle 1995", "random lamelle S3 1715", "random lamelle S3 + disk cache 2007", "random fastslide 961", "scan224@0.5 lamelle 2799", "scan224@0.5 lamelle S3 3227", "scan224@0.5 lamelle S3 + disk cache 3794", "scan224@0.5 fastslide 950", "scan512@4 lamelle 934", "scan512@4 lamelle S3 620", "scan512@4 lamelle S3 + disk cache 939", "scan512@4 fastslide 463"]
    y-axis "tiles/s, linear scale" 0 --> 4000
    bar [1485, 0, 0, 0, 1995, 0, 0, 0, 2799, 0, 0, 0, 934, 0, 0, 0]
    bar [0, 1111, 0, 0, 0, 1715, 0, 0, 0, 3227, 0, 0, 0, 620, 0, 0]
    bar [0, 0, 1510, 0, 0, 0, 2007, 0, 0, 0, 3794, 0, 0, 0, 939, 0]
    bar [0, 0, 0, 704, 0, 0, 0, 961, 0, 0, 0, 950, 0, 0, 0, 463]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vsi | **lamelle, local file** | 1485 | 40.1 | 43.6 | 1409 | 41.9 | 45.8 | 1161 |
| vsi | lamelle, S3 | 1111 | 46.6 | 54.4 | 1076 | 49.3 | 60.2 | 1135 |
| vsi | lamelle, S3 + disk cache | 1510 | 40.3 | 44.3 | 1081 | 49.1 | 62.0 | 1146 |
| vsi | fastslide | 704 | 89.8 | 122 | 693 | 95.3 | 127 | 1152 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vsi | **lamelle, local file** | 1995 | 19.5 | 21.4 | 1941 | 20.1 | 22.3 | 491 |
| vsi | lamelle, S3 | 1715 | 44.7 | 49.8 | 1585 | 48.7 | 62.8 | 545 |
| vsi | lamelle, S3 + disk cache | 2007 | 36.9 | 40.2 | 1574 | 49.6 | 62.2 | 536 |
| vsi | fastslide | 961 | 40.6 | 54.8 | 944 | 52.2 | 69.5 | 428 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vsi | **lamelle, local file** | 2799 | 5.42 | 9.74 | 2724 | 6.02 | 9.79 | 314 |
| vsi | lamelle, S3 | 3227 | 20.7 | 53.7 | 2856 | 22.3 | 75.5 | 319 |
| vsi | lamelle, S3 + disk cache | 3794 | 17.8 | 27.0 | 2920 | 23.3 | 70.7 | 312 |
| vsi | fastslide | 950 | 10.9 | 18.6 | 868 | 11.6 | 21.4 | 211 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vsi | **lamelle, local file** | 934 | 5.22 | 5.82 | 743 | 6.72 | 7.03 | 102 |
| vsi | lamelle, S3 | 620 | 61.1 | 64.4 | 518 | 78.1 | 82.2 | 155 |
| vsi | lamelle, S3 + disk cache | 939 | 36.1 | 37.6 | 508 | 77.8 | 81.6 | 148 |
| vsi | fastslide | 463 | 10.3 | 11.2 | 396 | 11.8 | 12.4 | 87.8 |

## ARGOS AVS

Argos-1, flat and as a Z-stack (middle plane).

```mermaid
---
config:
  xyChart:
    width: 720
    yAxis:
      showLabel: false
      showTick: false
    height: 536
  themeVariables:
    xyChart:
      plotColorPalette: "#0072b2, #56b4e9, #009e73, #e69f00"
---
xychart-beta horizontal
    title "avs: read_region, tiles/s, 4 threads, warm"
    x-axis ["viewer lamelle 26070", "viewer lamelle S3 7840", "viewer lamelle S3 + disk cache 26970", "viewer OpenSlide 802", "random lamelle 22550", "random lamelle S3 7894", "random lamelle S3 + disk cache 20490", "random OpenSlide 403", "scan224@0.5 lamelle 30900", "scan224@0.5 lamelle S3 10100", "scan224@0.5 lamelle S3 + disk cache 49900", "scan224@0.5 OpenSlide 5468", "scan512@4 lamelle 37140", "scan512@4 lamelle S3 6995", "scan512@4 lamelle S3 + disk cache 34680", "scan512@4 OpenSlide 1099"]
    y-axis "tiles/s, linear scale" 0 --> 50000
    bar [26070, 0, 0, 0, 22550, 0, 0, 0, 30900, 0, 0, 0, 37140, 0, 0, 0]
    bar [0, 7840, 0, 0, 0, 7894, 0, 0, 0, 10100, 0, 0, 0, 6995, 0, 0]
    bar [0, 0, 26970, 0, 0, 0, 20490, 0, 0, 0, 49900, 0, 0, 0, 34680, 0]
    bar [0, 0, 0, 802, 0, 0, 0, 403, 0, 0, 0, 5468, 0, 0, 0, 1099]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| avs | **lamelle, local file** | 26070 | 4.07 | 5.65 | 23340 | 4.30 | 6.11 | 599 |
| avs | lamelle, S3 | 7840 | 23.7 | 32.6 | 6793 | 25.2 | 38.0 | 585 |
| avs | lamelle, S3 + disk cache | 26970 | 3.85 | 5.52 | 7715 | 25.0 | 38.5 | 581 |
| avs | OpenSlide | 802 | 121 | 161 | 792 | 125 | 169 | 664 |
| avs-stack | **lamelle, local file** | 25910 | 4.07 | 5.62 | 22200 | 4.43 | 6.25 | 602 |
| avs-stack | lamelle, S3 | 4838 | 28.7 | 36.1 | 4680 | 29.6 | 38.6 | 643 |
| avs-stack | lamelle, S3 + disk cache | 27050 | 3.74 | 5.10 | 4648 | 29.8 | 39.4 | 663 |
| avs-stack | OpenSlide | 801 | 122 | 166 | 793 | 126 | 169 | 669 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| avs | **lamelle, local file** | 22550 | 3.49 | 5.60 | 20930 | 3.88 | 5.58 | 355 |
| avs | lamelle, S3 | 7894 | 30.9 | 38.2 | 6525 | 32.0 | 49.3 | 409 |
| avs | lamelle, S3 + disk cache | 20490 | 6.45 | 8.55 | 6270 | 32.4 | 52.9 | 408 |
| avs | OpenSlide | 403 | 77.8 | 89.5 | 403 | 85.3 | 110 | 379 |
| avs-stack | **lamelle, local file** | 22270 | 3.53 | 5.81 | 20570 | 3.97 | 5.66 | 363 |
| avs-stack | lamelle, S3 | 7846 | 30.4 | 38.8 | 6304 | 33.9 | 47.4 | 424 |
| avs-stack | lamelle, S3 + disk cache | 20360 | 6.57 | 8.38 | 5933 | 37.9 | 54.4 | 416 |
| avs-stack | OpenSlide | 404 | 77.5 | 87.2 | 402 | 84.0 | 104 | 379 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| avs | **lamelle, local file** | 30900 | 0.54 | 0.63 | 20030 | 1.23 | 1.70 | 157 |
| avs | lamelle, S3 | 10100 | 26.4 | 30.0 | 8774 | 25.1 | 41.0 | 170 |
| avs | lamelle, S3 + disk cache | 49900 | 1.99 | 2.41 | 8993 | 20.7 | 39.0 | 163 |
| avs | OpenSlide | 5468 | 2.08 | 2.22 | 4461 | 3.16 | 3.73 | 155 |
| avs-stack | **lamelle, local file** | 30760 | 0.54 | 0.65 | 20310 | 1.44 | 2.02 | 217 |
| avs-stack | lamelle, S3 | 6149 | 28.1 | 32.5 | 5792 | 28.7 | 33.6 | 200 |
| avs-stack | lamelle, S3 + disk cache | 46790 | 2.02 | 2.52 | 5781 | 29.0 | 37.0 | 189 |
| avs-stack | OpenSlide | 5460 | 2.08 | 2.21 | 3699 | 3.64 | 4.12 | 155 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| avs | **lamelle, local file** | 37140 | 0.41 | 0.76 | 26020 | 0.76 | 1.63 | 74.8 |
| avs | lamelle, S3 | 6995 | 31.0 | 31.8 | 5201 | 41.7 | 42.7 | 85.0 |
| avs | lamelle, S3 + disk cache | 34680 | 2.06 | 2.68 | 5358 | 40.1 | 40.9 | 84.5 |
| avs | OpenSlide | 1099 | 16.7 | 17.6 | 1084 | 16.8 | 19.4 | 83.9 |
| avs-stack | **lamelle, local file** | 36530 | 0.41 | 0.76 | 21230 | 1.33 | 1.89 | 75.5 |
| avs-stack | lamelle, S3 | 6466 | 30.4 | 31.2 | 5968 | 31.0 | 32.4 | 92.5 |
| avs-stack | lamelle, S3 + disk cache | 28670 | 2.31 | 2.83 | 6108 | 31.1 | 32.1 | 94.8 |
| avs-stack | OpenSlide | 1101 | 16.7 | 17.6 | 1079 | 17.0 | 19.1 | 85.3 |

## Huron

Huron-1, JPEG and uncompressed.

```mermaid
---
config:
  xyChart:
    width: 720
    yAxis:
      showLabel: false
      showTick: false
    height: 562
  themeVariables:
    xyChart:
      plotColorPalette: "#0072b2, #56b4e9, #009e73, #e69f00, #cc79a7"
---
xychart-beta horizontal
    title "huron: read_region, tiles/s, 4 threads, warm"
    x-axis ["viewer lamelle 5887", "viewer lamelle S3 4096", "viewer lamelle S3 + disk cache 6669", "viewer OpenSlide 293", "random lamelle 11950", "random lamelle S3 9151", "random lamelle S3 + disk cache 12420", "random OpenSlide 373", "scan224@0.5 lamelle 17960", "scan224@0.5 lamelle S3 5429", "scan224@0.5 lamelle S3 + disk cache 16930", "scan224@0.5 OpenSlide 3246", "scan224@0.5 fastslide 5017", "scan512@4 lamelle 1075", "scan512@4 lamelle S3 1069", "scan512@4 lamelle S3 + disk cache 801", "scan512@4 OpenSlide 80"]
    y-axis "tiles/s, linear scale" 0 --> 20000
    bar [5887, 0, 0, 0, 11950, 0, 0, 0, 17960, 0, 0, 0, 0, 1075, 0, 0, 0]
    bar [0, 4096, 0, 0, 0, 9151, 0, 0, 0, 5429, 0, 0, 0, 0, 1069, 0, 0]
    bar [0, 0, 6669, 0, 0, 0, 12420, 0, 0, 0, 16930, 0, 0, 0, 0, 801, 0]
    bar [0, 0, 0, 293, 0, 0, 0, 373, 0, 0, 0, 3246, 0, 0, 0, 0, 80]
    bar [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5017, 0, 0, 0, 0]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| huron | **lamelle, local file** | 5887 | 26.4 | 37.8 | 5603 | 27.8 | 38.8 | 484 |
| huron | lamelle, S3 | 4096 | 51.9 | 72.4 | 3450 | 69.6 | 92.3 | 335 |
| huron | lamelle, S3 + disk cache | 6669 | 26.6 | 38.0 | 4934 | 39.8 | 53.7 | 326 |
| huron | OpenSlide | 293 | 209 | 294 | 289 | 281 | 425 | 494 |
| huron-raw | **lamelle, local file** | 10050 | 10.2 | 17.1 | 2540 | 68.8 | 240 | 716 |
| huron-raw | lamelle, S3 | 1820 | 108 | 153 | 1903 | 130 | 168 | 600 |
| huron-raw | lamelle, S3 + disk cache | 11960 | 15.1 | 21.1 | 1994 | 137 | 160 | 568 |
| huron-raw | OpenSlide | 317 | 183 | 269 | 312 | 222 | 326 | 516 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| huron | **lamelle, local file** | 11950 | 9.45 | 14.6 | 11340 | 9.86 | 15.5 | 356 |
| huron | lamelle, S3 | 9151 | 22.3 | 51.3 | 6997 | 28.4 | 65.6 | 315 |
| huron | lamelle, S3 + disk cache | 12420 | 17.3 | 25.5 | 9326 | 22.8 | 32.9 | 299 |
| huron | OpenSlide | 373 | 126 | 245 | 370 | 136 | 247 | 352 |
| huron-raw | **lamelle, local file** | 19230 | 5.39 | 11.2 | 4339 | 35.0 | 58.5 | 531 |
| huron-raw | lamelle, S3 | 4419 | 60.5 | 87.5 | 4052 | 63.6 | 108 | 553 |
| huron-raw | lamelle, S3 + disk cache | 20680 | 10.9 | 19.1 | 3432 | 69.2 | 111 | 524 |
| huron-raw | OpenSlide | 378 | 126 | 267 | 374 | 129 | 255 | 362 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| huron | **lamelle, local file** | 17960 | 0.30 | 0.44 | 10410 | 1.47 | 1.89 | 195 |
| huron | lamelle, S3 | 5429 | 32.6 | 37.0 | 5096 | 32.1 | 41.1 | 236 |
| huron | lamelle, S3 + disk cache | 16930 | 3.23 | 4.30 | 12000 | 4.86 | 6.87 | 225 |
| huron | OpenSlide | 3246 | 1.39 | 1.58 | 2653 | 3.00 | 3.33 | 198 |
| huron | fastslide | 5017 | 1.18 | 1.49 | 2611 | 3.07 | 3.60 | 156 |
| huron-raw | **lamelle, local file** | 69620 | 0.09 | 0.12 | 4906 | 1.68 | 1.83 | 303 |
| huron-raw | lamelle, S3 | 4251 | 38.4 | 42.8 | 4005 | 42.4 | 51.3 | 377 |
| huron-raw | lamelle, S3 + disk cache | 48810 | 1.00 | 1.16 | 3721 | 43.0 | 55.3 | 357 |
| huron-raw | OpenSlide | 4450 | 1.01 | 1.19 | 2035 | 3.53 | 3.85 | 199 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| huron | **lamelle, local file** | 1075 | 5.84 | 6.07 | 882 | 7.08 | 9.34 | 55.5 |
| huron | lamelle, S3 | 1069 | 5.53 | 5.53 | 736 | 8.04 | 8.04 | 67.0 |
| huron | lamelle, S3 + disk cache | 801 | 7.41 | 7.41 | 563 | 10.4 | 10.4 | 94.8 |
| huron | OpenSlide | 80.2 | 74.6 | 78.5 | 61.0 | 100 | 103 | 63.2 |
| huron-raw | **lamelle, local file** | 6062 | 0.91 | 1.14 | 461 | 19.9 | 20.5 | 67.7 |
| huron-raw | lamelle, S3 | 127 | 47.4 | 47.4 | 116 | 51.5 | 51.5 | 93.5 |
| huron-raw | lamelle, S3 + disk cache | 1371 | 4.31 | 4.31 | 114 | 52.3 | 52.3 | 89.5 |
| huron-raw | OpenSlide | 87.4 | 68.6 | 73.5 | 55.5 | 108 | 110 | 63.3 |

¹ Not comparable: fastslide reads another image than lamelle there (or pixels that cannot be compared), so the cell is not timed and is left out of every ratio ([the same-image check](#how-we-benchmark)).

- huron (viewer, random, scan512@4): fastslide reads level 0 (6022 x 10503 px) where lamelle reads a reduced level (1506 x 2626 or 377 x 657 px).
- huron-raw (viewer, random, scan512@4): fastslide reads level 0 (6022 x 10503 px) where lamelle reads a reduced level (1506 x 2626 or 377 x 657 px).
- huron-raw (scan224@0.5): fastslide cannot decode the uncompressed tiles ("Unsupported compression scheme 1").

## Trestle

CMU-1 and CMU-3, overlapping tiles on levels 0-2.

```mermaid
---
config:
  xyChart:
    width: 720
    yAxis:
      showLabel: false
      showTick: false
    height: 536
  themeVariables:
    xyChart:
      plotColorPalette: "#0072b2, #56b4e9, #009e73, #e69f00"
---
xychart-beta horizontal
    title "trestle: read_region, tiles/s, 4 threads, warm"
    x-axis ["viewer lamelle 8963", "viewer lamelle S3 4277", "viewer lamelle S3 + disk cache 9080", "viewer OpenSlide 517", "random lamelle 9310", "random lamelle S3 4173", "random lamelle S3 + disk cache 8834", "random OpenSlide 580", "scan224@0.5 lamelle 23260", "scan224@0.5 lamelle S3 7413", "scan224@0.5 lamelle S3 + disk cache 24810", "scan224@0.5 OpenSlide 2808", "scan512@4 lamelle 8754", "scan512@4 lamelle S3 529", "scan512@4 lamelle S3 + disk cache 8227", "scan512@4 OpenSlide 269"]
    y-axis "tiles/s, linear scale" 0 --> 30000
    bar [8963, 0, 0, 0, 9310, 0, 0, 0, 23260, 0, 0, 0, 8754, 0, 0, 0]
    bar [0, 4277, 0, 0, 0, 4173, 0, 0, 0, 7413, 0, 0, 0, 529, 0, 0]
    bar [0, 0, 9080, 0, 0, 0, 8834, 0, 0, 0, 24810, 0, 0, 0, 8227, 0]
    bar [0, 0, 0, 517, 0, 0, 0, 580, 0, 0, 0, 2808, 0, 0, 0, 269]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| trestle | **lamelle, local file** | 8963 | 7.38 | 8.77 | 8071 | 8.20 | 10.8 | 1165 |
| trestle | lamelle, S3 | 4277 | 38.4 | 44.4 | 3412 | 43.4 | 55.2 | 1249 |
| trestle | lamelle, S3 + disk cache | 9080 | 8.58 | 11.1 | 3172 | 47.5 | 59.8 | 1245 |
| trestle | OpenSlide | 517 | 117 | 165 | 504 | 125 | 169 | 1270 |
| trestle-cmu3 | **lamelle, local file** | 8825 | 7.54 | 9.11 | 7862 | 8.71 | 11.6 | 1319 |
| trestle-cmu3 | lamelle, S3 | 3756 | 42.0 | 59.9 | 3297 | 44.9 | 57.0 | 1476 |
| trestle-cmu3 | lamelle, S3 + disk cache | 8955 | 8.50 | 10.8 | 3189 | 49.1 | 67.0 | 1473 |
| trestle-cmu3 | OpenSlide | 440 | 155 | 207 | 430 | 160 | 208 | 1474 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| trestle | **lamelle, local file** | 9310 | 5.57 | 7.36 | 8608 | 6.12 | 8.27 | 790 |
| trestle | lamelle, S3 | 4173 | 44.6 | 73.9 | 3471 | 45.2 | 88.8 | 919 |
| trestle | lamelle, S3 + disk cache | 8834 | 12.3 | 15.7 | 3403 | 40.9 | 102 | 898 |
| trestle | OpenSlide | 580 | 75.7 | 78.9 | 564 | 76.0 | 104 | 983 |
| trestle-cmu3 | **lamelle, local file** | 8618 | 5.40 | 7.12 | 7860 | 6.10 | 8.11 | 898 |
| trestle-cmu3 | lamelle, S3 | 2895 | 61.0 | 138 | 2915 | 49.8 | 103 | 1091 |
| trestle-cmu3 | lamelle, S3 + disk cache | 8029 | 11.9 | 16.3 | 2851 | 51.7 | 118 | 1062 |
| trestle-cmu3 | OpenSlide | 420 | 76.6 | 85.7 | 412 | 90.1 | 123 | 1111 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| trestle | **lamelle, local file** | 23260 | 0.37 | 0.58 | 11910 | 1.43 | 1.76 | 291 |
| trestle | lamelle, S3 | 7413 | 26.8 | 32.4 | 6572 | 27.9 | 34.6 | 336 |
| trestle | lamelle, S3 + disk cache | 24810 | 2.89 | 3.46 | 6540 | 27.9 | 35.6 | 330 |
| trestle | OpenSlide | 2808 | 2.09 | 2.56 | 2392 | 3.30 | 4.63 | 340 |
| trestle-cmu3 | **lamelle, local file** | 19630 | 0.48 | 0.68 | 9381 | 1.62 | 1.98 | 297 |
| trestle-cmu3 | lamelle, S3 | 6631 | 26.2 | 33.5 | 6190 | 27.8 | 37.0 | 350 |
| trestle-cmu3 | lamelle, S3 + disk cache | 20880 | 3.04 | 4.00 | 5708 | 31.2 | 38.6 | 347 |
| trestle-cmu3 | OpenSlide | 2652 | 2.22 | 2.82 | 2205 | 3.65 | 5.45 | 340 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| trestle | **lamelle, local file** | 8754 | 0.60 | 0.74 | 2526 | 2.10 | 2.53 | 102 |
| trestle | lamelle, S3 | 529 | 94.6 | 98.2 | 482 | 90.0 | 90.1 | 277 |
| trestle | lamelle, S3 + disk cache | 8227 | 5.49 | 5.86 | 483 | 96.3 | 96.7 | 261 |
| trestle | OpenSlide | 269 | 17.5 | 19.6 | 210 | 22.9 | 24.2 | 99.8 |
| trestle-cmu3 | **lamelle, local file** | 9330 | 0.62 | 0.80 | 2293 | 2.93 | 4.04 | 190 |
| trestle-cmu3 | lamelle, S3 | 644 | 83.5 | 103 | 655 | 82.3 | 86.5 | 403 |
| trestle-cmu3 | lamelle, S3 + disk cache | 8811 | 5.37 | 5.88 | 661 | 83.8 | 85.6 | 384 |
| trestle-cmu3 | OpenSlide | 255 | 17.4 | 20.0 | 201 | 22.9 | 24.0 | 164 |

¹ Not comparable: fastslide reads another image than lamelle there (or pixels that cannot be compared), so the cell is not timed and is left out of every ratio ([the same-image check](#how-we-benchmark)).

- trestle (every scenario): fastslide ignores the overlaps of Trestle's tiles: its level 0 is 46592 x 33792 px where lamelle's and OpenSlide's is 40000 x 27712, so it reads other levels and other places.
- trestle-cmu3 (every scenario): fastslide ignores the overlaps of Trestle's tiles: its level 0 is 66304 x 46464 px where lamelle's and OpenSlide's is 56896 x 38080, so it reads other levels and other places.

## Zeiss CZI

Zeiss-5: uncompressed, zstd v0, zstd v1 and JPEG XR. OpenSlide does not read JPEG XR.

```mermaid
---
config:
  xyChart:
    width: 720
    yAxis:
      showLabel: false
      showTick: false
    height: 536
  themeVariables:
    xyChart:
      plotColorPalette: "#0072b2, #56b4e9, #009e73, #e69f00"
---
xychart-beta horizontal
    title "czi: read_region, tiles/s, 4 threads, warm"
    x-axis ["viewer lamelle 12520", "viewer lamelle S3 915", "viewer lamelle S3 + disk cache 7577", "viewer OpenSlide 677", "random lamelle 4985", "random lamelle S3 864", "random lamelle S3 + disk cache 3129", "random OpenSlide 177", "scan224@0.5 lamelle 43000", "scan224@0.5 lamelle S3 3587", "scan224@0.5 lamelle S3 + disk cache 60920", "scan224@0.5 OpenSlide 5376", "scan512@4 lamelle 19460", "scan512@4 lamelle S3 441", "scan512@4 lamelle S3 + disk cache 6432", "scan512@4 OpenSlide 601"]
    y-axis "tiles/s, linear scale" 0 --> 80000
    bar [12520, 0, 0, 0, 4985, 0, 0, 0, 43000, 0, 0, 0, 19460, 0, 0, 0]
    bar [0, 915, 0, 0, 0, 864, 0, 0, 0, 3587, 0, 0, 0, 441, 0, 0]
    bar [0, 0, 7577, 0, 0, 0, 3129, 0, 0, 0, 60920, 0, 0, 0, 6432, 0]
    bar [0, 0, 0, 677, 0, 0, 0, 177, 0, 0, 0, 5376, 0, 0, 0, 601]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| czi | **lamelle, local file** | 12520 | 8.54 | 15.2 | 1604 | 92.8 | 270 | 1252 |
| czi | lamelle, S3 | 915 | 158 | 163 | 900 | 158 | 165 | 738 |
| czi | lamelle, S3 + disk cache | 7577 | 19.3 | 30.0 | 1336 | 146 | 172 | 756 |
| czi | OpenSlide | 677 | 116 | 177 | 596 | 184 | 332 | 1745 |
| czi-zstd0 | **lamelle, local file** | 9615 | 4.95 | 6.76 | 6318 | 8.87 | 10.1 | 115 |
| czi-zstd0 | lamelle, S3 | 9988 | 4.67 | 4.69 | 5226 | 8.83 | 8.98 | 47.7 |
| czi-zstd0 | lamelle, S3 + disk cache | 8313 | 5.63 | 5.68 | 5073 | 9.12 | 9.23 | 48.3 |
| czi-zstd0 | OpenSlide | 1168 | 36.2 | 46.6 | 338 | 140 | 169 | 370 |
| czi-zstd1 | **lamelle, local file** | 10760 | 5.46 | 7.47 | 6627 | 9.74 | 10.6 | 149 |
| czi-zstd1 | lamelle, S3 | 7966 | 5.90 | 5.92 | 5189 | 8.92 | 9.01 | 54.0 |
| czi-zstd1 | lamelle, S3 + disk cache | 7048 | 6.67 | 6.69 | 5260 | 8.76 | 8.95 | 54.9 |
| czi-zstd1 | OpenSlide | 1087 | 39.9 | 45.8 | 345 | 136 | 157 | 326 |
| czi-jxr | **lamelle, local file** | 1195 | 97.3 | 146 | 1186 | 99.4 | 145 | 642 |
| czi-jxr | lamelle, S3 | 1163 | 96.7 | 135 | 1070 | 99.1 | 141 | 606 |
| czi-jxr | lamelle, S3 + disk cache | 1321 | 91.5 | 128 | 1095 | 99.5 | 146 | 583 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| czi | **lamelle, local file** | 4985 | 18.3 | 28.0 | 775 | 138 | 376 | 1693 |
| czi | lamelle, S3 | 864 | 237 | 446 | 866 | 232 | 439 | 1101 |
| czi | lamelle, S3 + disk cache | 3129 | 58.4 | 76.3 | 1158 | 170 | 278 | 1064 |
| czi | OpenSlide | 177 | 241 | 272 | 174 | 241 | 270 | 1721 |
| czi-zstd0 | **lamelle, local file** | 47370 | 0.09 | 12.5 | 42810 | 0.09 | 15.2 | 96.3 |
| czi-zstd0 | lamelle, S3 | 45150 | 0.20 | 21.9 | 35290 | 0.23 | 27.9 | 55.4 |
| czi-zstd0 | lamelle, S3 + disk cache | 42910 | 0.23 | 23.0 | 35680 | 0.22 | 27.5 | 55.6 |
| czi-zstd0 | OpenSlide | 384 | 71.6 | 89.5 | 382 | 71.5 | 97.2 | 175 |
| czi-zstd1 | **lamelle, local file** | 47800 | 0.09 | 12.7 | 42850 | 0.09 | 13.5 | 106 |
| czi-zstd1 | lamelle, S3 | 44100 | 0.17 | 22.4 | 36510 | 0.20 | 26.9 | 61.5 |
| czi-zstd1 | lamelle, S3 + disk cache | 41330 | 0.22 | 23.9 | 35690 | 0.23 | 27.5 | 61.1 |
| czi-zstd1 | OpenSlide | 386 | 71.6 | 81.7 | 381 | 71.6 | 109 | 196 |
| czi-jxr | **lamelle, local file** | 786 | 134 | 200 | 775 | 134 | 198 | 663 |
| czi-jxr | lamelle, S3 | 841 | 223 | 290 | 802 | 223 | 288 | 629 |
| czi-jxr | lamelle, S3 + disk cache | 892 | 221 | 287 | 809 | 218 | 285 | 598 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| czi | **lamelle, local file** | 43000 | 0.54 | 0.61 | 8570 | 2.43 | 11.1 | 297 |
| czi | lamelle, S3 | 3587 | 39.1 | 47.1 | 3184 | 43.7 | 56.4 | 250 |
| czi | lamelle, S3 + disk cache | 60920 | 2.37 | 3.04 | 3057 | 46.5 | 57.8 | 238 |
| czi | OpenSlide | 5376 | 1.87 | 3.54 | 1567 | 15.2 | 17.2 | 235 |
| czi-zstd0 | **lamelle, local file** | 4429 | 3.92 | 4.12 | 2847 | 6.31 | 8.03 | 47.5 |
| czi-zstd0 | lamelle, S3 | 4276 | 4.12 | 4.12 | 2143 | 8.27 | 8.27 | 45.0 |
| czi-zstd0 | lamelle, S3 + disk cache | 3590 | 4.92 | 4.92 | 2102 | 8.41 | 8.41 | 45.6 |
| czi-zstd0 | OpenSlide | 1176 | 11.3 | 15.1 | 877 | 18.6 | 20.1 | 62.1 |
| czi-zstd1 | **lamelle, local file** | 5583 | 3.10 | 4.09 | 3140 | 5.51 | 9.05 | 67.5 |
| czi-zstd1 | lamelle, S3 | 3442 | 5.13 | 5.13 | 2169 | 8.15 | 8.15 | 51.4 |
| czi-zstd1 | lamelle, S3 + disk cache | 2958 | 5.98 | 5.98 | 2131 | 8.29 | 8.29 | 52.3 |
| czi-zstd1 | OpenSlide | 1290 | 10.4 | 12.9 | 896 | 18.2 | 19.2 | 79.5 |
| czi-jxr | **lamelle, local file** | 6065 | 5.45 | 10.8 | 5754 | 6.17 | 11.0 | 183 |
| czi-jxr | lamelle, S3 | 6888 | 28.9 | 39.7 | 5893 | 35.4 | 47.0 | 168 |
| czi-jxr | lamelle, S3 + disk cache | 11820 | 12.1 | 15.8 | 4897 | 39.3 | 54.0 | 165 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| czi | **lamelle, local file** | 19460 | 0.36 | 0.43 | 3130 | 2.49 | 2.79 | 37.1 |
| czi | lamelle, S3 | 441 | 31.6 | 31.6 | 337 | 41.1 | 41.1 | 54.9 |
| czi | lamelle, S3 + disk cache | 6432 | 2.06 | 2.06 | 333 | 41.5 | 41.5 | 57.9 |
| czi | OpenSlide | 601 | 16.2 | 17.4 | 391 | 23.5 | 25.4 | 53.4 |
| czi-zstd0 | **lamelle, local file** | 1467 | 4.17 | 5.91 | 949 | 7.13 | 9.15 | 49.5 |
| czi-zstd0 | lamelle, S3 | 1367 | 4.33 | 4.33 | 688 | 8.64 | 8.64 | 46.5 |
| czi-zstd0 | lamelle, S3 + disk cache | 1152 | 5.14 | 5.14 | 687 | 8.64 | 8.64 | 47.9 |
| czi-zstd0 | OpenSlide | 384 | 14.6 | 22.0 | 287 | 22.1 | 23.7 | 65.7 |
| czi-zstd1 | **lamelle, local file** | 1906 | 3.44 | 5.24 | 1041 | 8.72 | 9.52 | 69.4 |
| czi-zstd1 | lamelle, S3 | 1098 | 5.36 | 5.36 | 699 | 8.45 | 8.45 | 53.3 |
| czi-zstd1 | lamelle, S3 + disk cache | 938 | 6.33 | 6.33 | 680 | 8.70 | 8.70 | 54.0 |
| czi-zstd1 | OpenSlide | 400 | 14.0 | 22.1 | 289 | 21.7 | 23.4 | 83.4 |
| czi-jxr | **lamelle, local file** | 1489 | 4.79 | 5.13 | 1085 | 6.78 | 7.67 | 41.4 |
| czi-jxr | lamelle, S3 | 434 | 32.1 | 32.1 | 352 | 39.3 | 39.3 | 52.8 |
| czi-jxr | lamelle, S3 + disk cache | 2406 | 5.66 | 5.66 | 325 | 42.7 | 42.7 | 53.5 |

¹ Not comparable: fastslide reads another image than lamelle there (or pixels that cannot be compared), so the cell is not timed and is left out of every ratio ([the same-image check](#how-we-benchmark)).

- czi (every scenario): fastslide reads one scene of the slide, lamelle the whole slide with its scenes side by side (level 1: 5660 x 5669 px in fastslide, 25085 x 5670 px in lamelle).
- czi-zstd0 (every scenario): fastslide returns samples that are not 8-bit, so its pixels cannot be compared with lamelle's.
- czi-zstd1 (every scenario): fastslide returns samples that are not 8-bit, so its pixels cannot be compared with lamelle's.
- czi-jxr (every scenario): fastslide reads one scene of the slide, lamelle the whole slide with its scenes side by side (level 1: 5661 x 5669 px in fastslide, 25079 x 5669 px in lamelle).

## OME-TIFF

Leica-1, SubIFD pyramid. OpenSlide does not read OME-TIFF.

```mermaid
---
config:
  xyChart:
    width: 720
    yAxis:
      showLabel: false
      showTick: false
    height: 432
  themeVariables:
    xyChart:
      plotColorPalette: "#0072b2, #56b4e9, #009e73"
---
xychart-beta horizontal
    title "ome: read_region, tiles/s, 4 threads, warm"
    x-axis ["viewer lamelle 2539", "viewer lamelle S3 1667", "viewer lamelle S3 + disk cache 2741", "random lamelle 2869", "random lamelle S3 1734", "random lamelle S3 + disk cache 2868", "scan224@0.5 lamelle 10040", "scan224@0.5 lamelle S3 7331", "scan224@0.5 lamelle S3 + disk cache 13700", "scan512@4 lamelle 857", "scan512@4 lamelle S3 581", "scan512@4 lamelle S3 + disk cache 822"]
    y-axis "tiles/s, linear scale" 0 --> 15000
    bar [2539, 0, 0, 2869, 0, 0, 10040, 0, 0, 857, 0, 0]
    bar [0, 1667, 0, 0, 1734, 0, 0, 7331, 0, 0, 581, 0]
    bar [0, 0, 2741, 0, 0, 2868, 0, 0, 13700, 0, 0, 822]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ome | **lamelle, local file** | 2539 | 35.6 | 62.9 | 2364 | 40.0 | 72.9 | 1514 |
| ome | lamelle, S3 | 1667 | 65.8 | 94.4 | 1529 | 72.0 | 101 | 1602 |
| ome | lamelle, S3 + disk cache | 2741 | 35.6 | 52.9 | 1612 | 76.8 | 103 | 1668 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ome | **lamelle, local file** | 2869 | 19.9 | 34.5 | 2653 | 21.7 | 36.1 | 951 |
| ome | lamelle, S3 | 1734 | 69.0 | 111 | 1511 | 76.8 | 119 | 1270 |
| ome | lamelle, S3 + disk cache | 2868 | 38.8 | 60.8 | 1425 | 80.5 | 126 | 1270 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ome | **lamelle, local file** | 10040 | 1.43 | 2.26 | 9999 | 1.80 | 2.81 | 347 |
| ome | lamelle, S3 | 7331 | 25.9 | 37.6 | 5995 | 24.1 | 54.1 | 343 |
| ome | lamelle, S3 + disk cache | 13700 | 5.96 | 11.5 | 5034 | 28.5 | 56.9 | 330 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ome | **lamelle, local file** | 857 | 8.13 | 10.4 | 760 | 9.70 | 12.3 | 441 |
| ome | lamelle, S3 | 581 | 79.4 | 89.4 | 467 | 107 | 112 | 459 |
| ome | lamelle, S3 + disk cache | 822 | 44.4 | 45.3 | 462 | 108 | 113 | 469 |

¹ Not comparable: fastslide reads another image than lamelle there (or pixels that cannot be compared), so the cell is not timed and is left out of every ratio ([the same-image check](#how-we-benchmark)).

- ome (every scenario): fastslide reads another image of the file (level 0: 1616 x 4668 px) where lamelle reads the slide's pyramid (36832 x 38432 px).

## Strip TIFF

Natural Earth rasters written as strips: a deflate pyramid, and large deflate and LZW strips. OpenSlide does not read them.

```mermaid
---
config:
  xyChart:
    width: 720
    yAxis:
      showLabel: false
      showTick: false
    height: 484
  themeVariables:
    xyChart:
      plotColorPalette: "#0072b2, #56b4e9, #009e73, #cc79a7"
---
xychart-beta horizontal
    title "tiff-strips: read_region, tiles/s, 4 threads, warm"
    x-axis ["viewer lamelle 2638", "viewer lamelle S3 1085", "viewer lamelle S3 + disk cache 3697", "viewer fastslide 1989", "random lamelle 11390", "random lamelle S3 7151", "random lamelle S3 + disk cache 11820", "scan224@0.5 lamelle 8174", "scan224@0.5 lamelle S3 2622", "scan224@0.5 lamelle S3 + disk cache 8236", "scan224@0.5 fastslide 4950", "scan512@4 lamelle 1084", "scan512@4 lamelle S3 546", "scan512@4 lamelle S3 + disk cache 322"]
    y-axis "tiles/s, linear scale" 0 --> 15000
    bar [2638, 0, 0, 0, 11390, 0, 0, 8174, 0, 0, 0, 1084, 0, 0]
    bar [0, 1085, 0, 0, 0, 7151, 0, 0, 2622, 0, 0, 0, 546, 0]
    bar [0, 0, 3697, 0, 0, 0, 11820, 0, 0, 8236, 0, 0, 0, 322]
    bar [0, 0, 0, 1989, 0, 0, 0, 0, 0, 0, 4950, 0, 0, 0]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| tiff-strips | **lamelle, local file** | 2638 | 30.1 | 38.5 | 2487 | 33.4 | 43.3 | 322 |
| tiff-strips | lamelle, S3 | 1085 | 64.4 | 72.1 | 1030 | 73.3 | 80.8 | 239 |
| tiff-strips | lamelle, S3 + disk cache | 3697 | 22.1 | 27.4 | 1951 | 42.3 | 42.9 | 209 |
| tiff-strips | fastslide | 1989 | 39.1 | 45.7 | 1081 | 79.6 | 91.3 | 184 |
| tiff-strip-deflate | **lamelle, local file** | 1813 | 142 | 157 | 1775 | 147 | 161 | 404 |
| tiff-strip-deflate | lamelle, S3 | 1364 | 211 | 224 | 1248 | 233 | 247 | 266 |
| tiff-strip-deflate | lamelle, S3 + disk cache | 1955 | 138 | 151 | 1242 | 234 | 250 | 256 |
| tiff-strip-deflate | fastslide | 960 | 268 | 293 | 750 | 350 | 424 | 1255 |
| tiff-strip-lzw | **lamelle, local file** | 1879 | 137 | 152 | 1781 | 146 | 164 | 408 |
| tiff-strip-lzw | lamelle, S3 | 1295 | 225 | 235 | 1184 | 247 | 260 | 275 |
| tiff-strip-lzw | lamelle, S3 + disk cache | 1985 | 139 | 150 | 1212 | 242 | 255 | 271 |
| tiff-strip-lzw | fastslide | 772 | 361 | 488 | 638 | 446 | 574 | 1225 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| tiff-strips | **lamelle, local file** | 11390 | 7.55 | 35.5 | 10840 | 7.98 | 37.4 | 262 |
| tiff-strips | lamelle, S3 | 7151 | 41.7 | 82.5 | 6362 | 41.4 | 91.6 | 257 |
| tiff-strips | lamelle, S3 + disk cache | 11820 | 22.1 | 42.9 | 8232 | 30.7 | 69.2 | 232 |
| tiff-strip-deflate | **lamelle, local file** | 379 | 85.4 | 191 | 370 | 81.6 | 222 | 1494 |
| tiff-strip-deflate | lamelle, S3 | 373 | 40.2 | 2631 | 368 | 25.1 | 2654 | 641 |
| tiff-strip-deflate | lamelle, S3 + disk cache | 383 | 18.4 | 2580 | 370 | 18.7 | 2664 | 588 |
| tiff-strip-deflate | fastslide | 96.2 | 350 | 408 | 95.0 | 355 | 423 | 1878 |
| tiff-strip-lzw | **lamelle, local file** | 386 | 78.3 | 176 | 381 | 78.0 | 202 | 1527 |
| tiff-strip-lzw | lamelle, S3 | 377 | 18.2 | 2622 | 374 | 18.2 | 2643 | 599 |
| tiff-strip-lzw | lamelle, S3 + disk cache | 392 | 18.1 | 2525 | 375 | 18.1 | 2635 | 526 |
| tiff-strip-lzw | fastslide | 97.2 | 336 | 376 | 96.2 | 339 | 402 | 1775 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| tiff-strips | **lamelle, local file** | 8174 | 4.73 | 7.76 | 6951 | 5.59 | 9.88 | 71.0 |
| tiff-strips | lamelle, S3 | 2622 | 46.1 | 47.8 | 2201 | 55.1 | 56.8 | 84.8 |
| tiff-strips | lamelle, S3 + disk cache | 8236 | 14.2 | 15.1 | 2258 | 53.8 | 55.4 | 108 |
| tiff-strips | fastslide | 4950 | 7.69 | 11.0 | 2580 | 16.9 | 21.7 | 47.9 |
| tiff-strip-deflate | **lamelle, local file** | 529 | 105 | 130 | 513 | 108 | 135 | 136 |
| tiff-strip-deflate | lamelle, S3 | 641 | 196 | 196 | 592 | 212 | 212 | 202 |
| tiff-strip-deflate | lamelle, S3 + disk cache | 954 | 132 | 132 | 595 | 211 | 211 | 238 |
| tiff-strip-deflate | fastslide | 318 | 181 | 209 | 233 | 243 | 293 | 333 |
| tiff-strip-lzw | **lamelle, local file** | 550 | 110 | 116 | 537 | 113 | 119 | 148 |
| tiff-strip-lzw | lamelle, S3 | 611 | 206 | 206 | 558 | 225 | 226 | 234 |
| tiff-strip-lzw | lamelle, S3 + disk cache | 1045 | 120 | 120 | 556 | 226 | 226 | 247 |
| tiff-strip-lzw | fastslide | 397 | 151 | 160 | 313 | 191 | 205 | 295 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| tiff-strips | **lamelle, local file** | 1084 | 1.07 | 1.47 | 720 | 1.79 | 2.12 | 30.1 |
| tiff-strips | lamelle, S3 | 546 | 1.77 | 1.77 | 502 | 1.91 | 1.91 | 43.0 |
| tiff-strips | lamelle, S3 + disk cache | 322 | 3.04 | 3.04 | 472 | 2.02 | 2.02 | 73.5 |
| tiff-strip-deflate | **lamelle, local file** | 7.06 | 167 | 167 | 6.69 | 173 | 173 | 200 |
| tiff-strip-deflate | lamelle, S3 | 4.37 | 229 | 229 | 3.56 | 281 | 281 | 270 |
| tiff-strip-deflate | lamelle, S3 + disk cache | 7.12 | 140 | 140 | 3.59 | 279 | 279 | 268 |
| tiff-strip-deflate | fastslide | 3.85 | 269 | 269 | 2.92 | 360 | 360 | 476 |
| tiff-strip-lzw | **lamelle, local file** | 7.76 | 154 | 154 | 7.14 | 163 | 163 | 246 |
| tiff-strip-lzw | lamelle, S3 | 4.58 | 218 | 218 | 3.65 | 274 | 274 | 294 |
| tiff-strip-lzw | lamelle, S3 + disk cache | 7.84 | 128 | 128 | 3.62 | 276 | 276 | 287 |
| tiff-strip-lzw | fastslide | 4.79 | 221 | 221 | 3.86 | 274 | 274 | 310 |

¹ Not comparable: fastslide reads another image than lamelle there (or pixels that cannot be compared), so the cell is not timed and is left out of every ratio ([the same-image check](#how-we-benchmark)).

- tiff-strips (random, scan512@4): fastslide lists the file's separate 500 x 300 and 250 x 250 images as levels 4 and 5 and reads them where lamelle reads its 750 x 500 last level.

## Where lamelle is slower

Every cell where lamelle on local files reads fewer tiles per second than OpenSlide or fastslide. [ROADMAP.md](ROADMAP.md) says why and what we plan.

<!-- tables.py: behind -->
| slide | read | scenario | pass | threads | lamelle 0.4.0 | other | other tiles/s | lamelle ÷ other |
|---|---|---|---|--:|--:|---|--:|--:|
| vmu | read_region | scan512@4 | cold | 1 | 484 | OpenSlide | 609 | 0.79 |
| vmu | read_region | scan512@4 | cold | 4 | 532 | OpenSlide | 555 | 0.96 |
| vmu-fract | read_region | scan512@4 | cold | 1 | 424 | OpenSlide | 545 | 0.78 |
| vmu-fract | read_region | scan512@4 | cold | 4 | 426 | OpenSlide | 502 | 0.85 |

Peak memory is not always lower: on local files, lamelle's is above OpenSlide's in 121 of 320 cells (up to 1.74 times, on vmu-fract) and above fastslide's in 108 of 188 cells (up to 2.15 times, on mrxs).
<!-- tables.py: end -->

## How we benchmark

The benchmark runs on GitHub's 4-vCPU Arm runner (`ubuntu-26.04-arm`: 4 real cores, where an x64
runner's 4 vCPUs are 2 cores with SMT), in the CI image, which has OpenSlide 4.0.1 and fastslide
built in. `.github/workflows/bench.yml` has two modes, each answering one question; both are
`make` targets, so a laptop with the image runs the same thing.

**How does lamelle compare with OpenSlide and fastslide?** `make bench-compare`, on every push to
`develop`, on every release and by hand: every slide, one runner per family of formats, so that
every ratio is measured on one machine. `read_region` of lamelle, OpenSlide and fastslide on local
files with the blocking API, reading the scenarios `viewer`, `random`, `scan224@0.5` and
`scan512@4`, each at 1 and 4 threads, 3 repetitions. On a release and on a run by hand that asks
for it, then lamelle from the slide bucket (R2, read in place: real network latency) with the
async API, without and with its disk cache: each storage with the API it is used with (a read from
a local file blocks for microseconds; one from object storage waits on the network, where async
frees the caller's threads). In the bucket, `random` and the scans keep 32 reads at once
([TUNING.md](TUNING.md) says why, [bench/README.md](bench/README.md#the-setup-of-each-scenario) gives the
setup of each scenario). The S3 numbers of this page's AWS run were made with 32 too. That pass reads the same scenarios at the same thread counts,
3 repetitions; lamelle's request runtime keeps its default 4 I/O threads. Each of its tile reads
is a paid R2 request (about half a million a run before this pass was cut down), so a push to
`develop` does not run it. The numbers are in each job's summary and in an artifact per
family.

**Is a pull request faster or slower?** `make bench-self`, when a maintainer adds the `bench`
label to a pull request (and on every push while it stays), or by hand. One runner a family (nine, as
`compare`) builds both versions of `lamelle-bench` and runs them one after the other, swapping the
order at each repetition (A/B), so that both meet the same machine at the same time; a ratio never
crosses two runners. A last job merges the cells of every family into one report. lamelle only, on nine
slides (one each of svs, philips, dicom, isyntax, czi-jxr, huron, trestle, vmu and tiff-strips),
scenarios `scan512@4`, `viewer` and `random` on local files (blocking API), the scan at 1 and 4
threads and `viewer` and `random` at 4; by hand with `bucket`, also the same scenarios at the same
thread counts from the bucket (async API, without and with the disk cache); 3 repetitions. The report
(`bench/ci/ab.py`) gives tiles/s, p95, p99 and peak memory of the pull request ÷ the base, in the job summary and in a comment. A change is flagged only past its
noise bound: twice the larger spread of the two sides' repetitions, at least 5 % for tiles/s,
15 % for p95, 25 % for p99 and 10 % for memory, and every repetition of one side past every
repetition of the other. Tails under 1 ms are never flagged.
Run it by hand with `base` set to the branch itself to see the noise of the runner (an A/A run).

GitHub's runners are shared machines: numbers are compared only within one job, never one run's
against another's.

**The same image.** Before OpenSlide or fastslide is timed on a cell, `lamelle-bench` checks that
it reads the same image as lamelle: the same areas of the same levels, with pixels close to
lamelle's ([bench/README.md](bench/README.md#the-same-image) gives the rules). A cell that fails is
"not comparable": not timed, shown as `n/c`, left out of every ratio, with its reason. In the
run of this page ([Summary](#summary)) it found fastslide 0.8.7 reading another image or level than lamelle on
the strip TIFF pyramid (random and scan512@4), Huron (all but scan224@0.5; there, fastslide cannot
decode the tiles of the uncompressed Huron slide), both Trestle slides (fastslide ignores Trestle's tile
overlaps: its level 0 is 46592 px wide where lamelle's and OpenSlide's is 40000), one scene of
the CZI and another image of the OME-TIFF; on the zstd CZI it returns samples that are not 8-bit.
The cells left out on this page are those of that run.

### The runs on AWS

The [benchmark site](https://azavalon.github.io/lamelle/) also shows runs made by hand on AWS, for the
releases and for some commits: choose "AWS" as the machine. All were made under these conditions:

| | |
|---|---|
| Machine | EC2 `m6a.2xlarge`: AMD EPYC 7R13, 4 cores (8 vCPU), 32 GiB of memory (26 GiB for the benchmark), used by one benchmark at a time. Each slide is read by every library on the same machine |
| Disk | EBS `gp3` volume, 90 GiB, provisioned with **6,000 IOPS and 500 MB/s**. It holds the slides and lamelle's disk cache |
| Limit of the machine | 312.5 MB/s and 12,000 IOPS with EBS over time, more only in bursts: a long run that reads from the disk can get less than the 500 MB/s of the volume |
| S3 | a bucket in the same region (`eu-west-3`); the network of the machine gives 3.125 Gbit/s, up to 12.5 in bursts |
| Slides | 28 |
| Libraries | OpenSlide 4.0.1, fastslide and lamelle, each with a tile cache of 1 GiB and as many threads as the run: 1 or 4, on as many cores. fastslide is 0.8.7, built from its release tag, in the run of 0.3.0 and 0.4.0, and 0.8.6 in the others |
| Reads at once | local files: `viewer` 48, `random` 16, the scans as many as threads; S3: `viewer` 48, `random` and the scans 32 |
| Cold | local files: the slide is dropped from the page cache before each repetition of the workload; S3: the first pass, with an empty disk cache |
| Warm | local files: the slide is in the page cache; S3: the second pass, where the disk cache holds what the first one fetched. Its files are still in the page cache, so the disk is not read |
| Numbers | 0.3.0 and 0.4.0: the median of 6 rounds or more. 0.1.0, 0.2.0 and 195372f: the median of 3 repetitions |

To know when comparing versions:

- 0.3.0 and 0.4.0 were measured in one run, built with the alignment flags of [How we
  measured](#how-we-measured). 0.1.0, 0.2.0 and 195372f were measured before, with 3 repetitions and
  without the alignment flag: small differences between them and the two others say little.
- 0.1.0 was measured with the C decoders (libjpeg-turbo, OpenJPEG), as its benchmark chose them. Later
  versions use lamelle's default decoders.
- Each version ran in a benchmark program built from its own source, without fastslide for lamelle.
- 195372f read ten slides on another machine of the same type: `philips`, `avs-stack`, `vmu-odd`,
  `isyntax`, `isyntax-v2`, `czi-zstd1`, `czi-jxr`, `tiff-strips`, `ome` and `huron-raw`.
<!-- tables.py: drift -->
- The libraries lamelle is compared with did not read at quite the same speed in the runs made at other times. Against the run of 0.4.0, geometric mean of tiles/s: 0.1.0: OpenSlide -0.8 %, fastslide -0.6 %; 0.2.0: OpenSlide -0.8 %, fastslide -0.5 %; 195372f: OpenSlide -1.0 %, fastslide -2.2 %.
<!-- tables.py: end -->
- BIF: 0.4.0 places the slide's image tiles differently (a fix for the seams between them), so pixels
  differ from 0.3.0 and levels are a few pixels narrower or taller. In the viewer, random and 512 px
  scans, some reads on the right or bottom edge therefore have another size, most by less than 50 pixels
  and a few by up to 187 (under 0.25 % of all pixels read). The 224 px scan makes identical reads. 195372f also reads the slide at slightly
  different places than 0.1.0 to 0.3.0.
- Cold reads of the VMU slides in S3 change by several times from one repetition to the next.

The AWS limits come from Amazon's pages on [EBS-optimized
instances](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/ebs-optimized.html) and [general purpose
instances](https://docs.aws.amazon.com/ec2/latest/instancetypes/gp.html).
[bench/README.md](bench/README.md#a-run-on-aws-for-the-site) says how to add a run.

## Run it again

In the CI image (`docker run --rm -it -v "$PWD:/w" -w /w ghcr.io/azavalon/base:0.5.1-lamelle-debian-dev`,
with the OpenSlide and fastslide it holds), with the slides downloaded
(`make pull-slides`) and the AWS_* variables of the bucket set:

```sh
make bench-compare BENCH_SLIDES=svs                          # lamelle, OpenSlide, fastslide
make bench-self BASE=origin/develop BENCH_SLIDES=svs          # this tree against develop
```

Results go to `target/bench`: `fs/` (local files) and `bucket/` for `bench-compare`, each with
its `README.md`, `summary.json` and `results.jsonl`; `ab.md` and `ab.json` for `bench-self`.
`lamelle-bench` itself has more options ([bench/README.md](bench/README.md)).
