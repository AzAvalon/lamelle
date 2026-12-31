# Benchmarks

How fast lamelle 0.4.1 reads slides, against [OpenSlide](https://openslide.org/) 4.0.1 and
[fastslide](https://github.com/NKI-AI/fastslide) 0.8.7, on every format both read, and against
lamelle 0.4.0. lamelle reads each slide from a local file and from S3; OpenSlide and fastslide read
local files only.

On this page, "0.4.1" is commit [d2c2cbf](https://github.com/AzAvalon/lamelle/commit/d2c2cbf): the code of the
release, which adds only its version number and CI settings. "0.4.0" is the release itself. Every measured
cell is in [bench/results/aws/d2c2cbfbfbb5971d7e85b26b567fc67a372dd8c9.json](bench/results/aws/d2c2cbfbfbb5971d7e85b26b567fc67a372dd8c9.json),
and for 0.4.0, measured in the same run, in
[43339e3.json](bench/results/aws/43339e355a89a3261b9fc76f3bd47ab1e9fa2226.json). These numbers come from one
run on dedicated AWS x86 machines: GitHub's shared runners, where the benchmark runs on every change ([How
we benchmark](#how-we-benchmark)), are noisier and are never compared with them. The tables and charts of
this page are written from those files by [bench/ci/tables.py](bench/ci/tables.py).

## How we measured

The run uses `lamelle-bench matrix` ([bench/README.md](bench/README.md#a-run-on-aws-for-the-site)),
on AWS instead of GitHub's runners.

- **Machine:** AWS m6a.2xlarge machines (AMD EPYC 7R13, 4 cores, 8 vCPU), one benchmark at a time
  on each. A slide is read on one machine, by every library and every version of lamelle; the slides
  were shared between 13 machines.
- **Disk:** a gp3 volume of 90 GiB with 6,000 IOPS and 500 MB/s. It holds the slides and lamelle's
  disk cache. The S3 bucket is in the same region.
- **Build:** release profile, `target-cpu=x86-64-v3`, branches aligned to 32 bytes and functions to
  64 (`-C llvm-args=-x86-align-branch-boundary=32 -C llvm-args=-x86-align-branch=fused+jcc+jmp
  -C llvm-args=-align-all-functions=6`), Rust 1.99.0, the `avx512` feature off, in the CI image of
  [base-images](https://github.com/AzAvalon/base-images) (0.5.1). 0.4.0 and 0.4.1 have the same
  decoders (lamelle-jpeg 0.3.0, lamelle-j2k 0.2.1, lamelle-jxr 0.2.1, lamelle-zstd 0.1.1).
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
  of 6 rounds.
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
Throughput of lamelle 0.4.1 on local files against each library, over every cell both measured (every slide and scenario; 1 and 4 threads; warm and cold). A cell is won when lamelle reads at least as many tiles per second. 148 cells against fastslide are left out as not comparable: there fastslide reads another image or another level than lamelle, or returns pixels the check cannot compare with lamelle's (CZI 64, Huron 28, OME-TIFF 16, strip TIFF 8, Trestle 32; the reason under each format).

| lamelle against | cells | won | lost | geometric mean of the speed-up |
|---|--:|--:|--:|--:|
| OpenSlide and fastslide | 508 | 504 | 4 | 7.17× |
| OpenSlide | 320 | 316 | 4 | 11.40× |
| fastslide | 188 | 188 | 0 | 3.25× |
| OpenSlide, warm, 4 threads | 80 | 80 | 0 | 11.34× |
| fastslide, warm, 4 threads | 47 | 47 | 0 | 3.09× |
| OpenSlide, cold, 4 threads | 80 | 78 | 2 | 9.22× |
| fastslide, cold, 4 threads | 47 | 47 | 0 | 3.51× |

The same ratios for 0.4.0 and 0.4.1, measured in the same run against the same numbers of OpenSlide and fastslide:

| lamelle against | speed-up, 0.4.0 | speed-up, 0.4.1 | won, 0.4.0 | won, 0.4.1 |
|---|--:|--:|--:|--:|
| OpenSlide and fastslide | 7.14× | 7.17× | 504 of 508 | 504 of 508 |
| OpenSlide | 11.34× | 11.40× | 316 of 320 | 316 of 320 |
| fastslide | 3.24× | 3.25× | 188 of 188 | 188 of 188 |
| OpenSlide, warm, 4 threads | 11.21× | 11.34× | 80 of 80 | 80 of 80 |
| fastslide, warm, 4 threads | 3.09× | 3.09× | 47 of 47 | 47 of 47 |
| OpenSlide, cold, 4 threads | 9.19× | 9.22× | 78 of 80 | 78 of 80 |
| fastslide, cold, 4 threads | 3.50× | 3.51× | 47 of 47 | 47 of 47 |

lamelle 0.4.1 reading the slide from S3 with the async API, against the blocking reads of the local file (geometric mean of tiles/s, S3 ÷ local file, over every slide, scenario and thread count). `random` and the scans make 32 reads at once from S3, more than on the local file, which helps S3:

| storage | warm | cold |
|---|--:|--:|
| lamelle, S3 | 0.39 (224 cells) | 0.54 (224 cells) |
| lamelle, S3 + disk cache | 0.88 (224 cells) | 0.56 (224 cells) |
<!-- tables.py: end -->

## 0.4.0 and 0.4.1

0.4.1 changes one thing in how slides are read: the tile cache keeps large decoded tiles, which 0.4.0
mostly dropped. The CZI slides with large tiles gain from it: over every storage, `viewer` is 1.58 times
as fast on the JPEG XR slide and 1.27 times on the uncompressed one, and `random` 1.35 and 1.26 times. Their
scans do not gain. The tiles kept take memory: the peak is 1.28 times that of 0.4.0 on the JPEG XR slide and
1.11 times on the uncompressed one. The other slides read at the speed of 0.4.0, but for the cells
[below](#what-is-slower-than-in-040).

Both versions ran in turn on the same machine. They have the same decoders, so the "new decoders" columns
are 1.00. The numbers of every cell, with their intervals, are in
[d2c2cbf.gain.tsv](bench/results/aws/d2c2cbfbfbb5971d7e85b26b567fc67a372dd8c9.gain.tsv) (its columns named `v030` are 0.4.0). A 95 % interval says how
far a ratio moves when the rounds are drawn again. The change from 0.3.0 to 0.4.0, measured before the last
changes of 0.4.0, is in [a781fe5.gain.tsv](bench/results/aws/a781fe5c2f4f638006603f5253c1795c4317bd95.gain.tsv).

**Cold and warm.** On a local file, *cold* drops the slide from the page cache before every pass, so
nearly every byte comes from the disk, and *warm* reads it from the page cache. From S3, *cold* is the first
pass, with an empty disk cache, and *warm* the second, where the disk cache, if it is on, holds what
the first one fetched.

<!-- tables.py: gain -->
tiles/s of 0.4.1 ÷ 0.4.0, geometric mean over the slides, 1 and 4 threads, cold and warm (1344 cells). Above 1, 0.4.1 is faster.

| storage | scenario | lamelle itself | new decoders | both |
|---|---|--:|--:|--:|
| local file | viewer | 1.02 | 1.00 | 1.02 |
| local file | random | 1.02 | 1.00 | 1.02 |
| local file | scan224@0.5 | 1.00 | 1.00 | 1.00 |
| local file | scan512@4 | 1.00 | 1.00 | 1.00 |
| **local file** | **all** | **1.01** | **1.00** | **1.01** |
| S3 | viewer | 1.04 | 1.00 | 1.04 |
| S3 | random | 1.02 | 1.00 | 1.02 |
| S3 | scan224@0.5 | 1.01 | 1.00 | 1.01 |
| S3 | scan512@4 | 0.99 | 1.00 | 0.99 |
| **S3** | **all** | **1.01** | **1.00** | **1.01** |
| S3 + disk cache | viewer | 1.03 | 1.00 | 1.03 |
| S3 + disk cache | random | 1.03 | 1.00 | 1.03 |
| S3 + disk cache | scan224@0.5 | 1.00 | 1.00 | 1.00 |
| S3 + disk cache | scan512@4 | 0.99 | 1.00 | 0.99 |
| **S3 + disk cache** | **all** | **1.01** | **1.00** | **1.01** |

By slide, over every scenario, thread count and pass:

| slide | lamelle: local | lamelle: S3 | lamelle: S3 + cache | decoders: local | decoders: S3 | decoders: S3 + cache |
|---|--:|--:|--:|--:|--:|--:|
| avs | 1.01 | 1.00 | 1.00 | 1.00 | 1.00 | 1.00 |
| avs-stack | 1.00 | 1.00 | 1.00 | 1.00 | 1.00 | 1.00 |
| bif | 1.01 | 1.01 | 1.01 | 1.00 | 1.00 | 1.00 |
| czi | 1.06 | 1.17 | 1.13 | 1.00 | 1.00 | 1.00 |
| czi-jxr | 1.24 | 1.18 | 1.20 | 1.00 | 1.00 | 1.00 |
| czi-zstd0 | 1.00 | 1.00 | 0.99 | 1.00 | 1.00 | 1.00 |
| czi-zstd1 | 1.00 | 1.00 | 1.00 | 1.00 | 1.00 | 1.00 |
| dicom | 1.01 | 1.01 | 1.08 | 1.00 | 1.00 | 1.00 |
| huron | 1.00 | 1.00 | 1.02 | 1.00 | 1.00 | 1.00 |
| huron-raw | 1.00 | 1.00 | 1.01 | 1.00 | 1.00 | 1.00 |
| isyntax | 1.00 | 0.99 | 1.01 | 1.00 | 1.00 | 1.00 |
| isyntax-v2 | 1.00 | 0.99 | 1.00 | 1.00 | 1.00 | 1.00 |
| mrxs | 1.00 | 1.02 | 0.99 | 1.00 | 1.00 | 1.00 |
| ndpi | 1.00 | 1.05 | 1.00 | 1.00 | 1.00 | 1.00 |
| ome | 1.00 | 1.02 | 1.00 | 1.00 | 1.00 | 1.00 |
| philips | 1.00 | 1.00 | 1.00 | 1.00 | 1.00 | 1.00 |
| scn | 1.01 | 1.01 | 1.00 | 1.00 | 1.00 | 1.00 |
| svs | 1.01 | 1.00 | 1.01 | 1.00 | 1.00 | 1.00 |
| tiff-strip-deflate | 1.00 | 1.00 | 1.00 | 1.00 | 1.00 | 1.00 |
| tiff-strip-lzw | 0.99 | 1.00 | 1.00 | 1.00 | 1.00 | 1.00 |
| tiff-strips | 1.00 | 0.97 | 1.00 | 1.00 | 1.00 | 1.00 |
| trestle | 1.00 | 0.98 | 1.00 | 1.00 | 1.00 | 1.00 |
| trestle-cmu3 | 1.00 | 1.01 | 1.01 | 1.00 | 1.00 | 1.00 |
| vms | 0.99 | 0.99 | 0.99 | 1.00 | 1.00 | 1.00 |
| vmu | 1.01 | 1.02 | 0.89 | 1.00 | 1.00 | 1.00 |
| vmu-fract | 1.01 | 1.01 | 1.00 | 1.00 | 1.00 | 1.00 |
| vmu-odd | 1.00 | 1.00 | 1.02 | 1.00 | 1.00 | 1.00 |
| vsi | 1.00 | 1.00 | 1.00 | 1.00 | 1.00 | 1.00 |
<!-- tables.py: end -->

### What is slower than in 0.4.0

Nearly all the cells below come from S3, where speed varies the most: 0.4.0 measured against itself in the
same run also gives cells under 0.97. So the low cells were measured again, apart from the numbers of this page:

- VMU and DICOM slides, 480 rounds on 4 machines: three cells are really slower, all VMU from S3 with a warm
  disk cache. `scan512@4` on `vmu` is at 0.74 on 1 thread and 0.84 on 4 threads, and `scan224@0.5` on
  `vmu-fract` at 0.95 on 1 thread.
- The other slides, again on the same machine and on another: six cells were under 0.97 both times.
  Over 480 more rounds on 4 machines, they are between 0.98 and 1.00, within the noise.

<!-- tables.py: slower -->
Of 1344 cells, 121 read fewer than 0.97 times as many tiles per second with 0.4.1 as with 0.4.0: 4 on local files, 117 from S3. For 23 of them the whole 95 % interval is below 1:

| slide | storage | scenario | threads | pass | 0.4.1 ÷ 0.4.0 [95 % interval] | lamelle itself | new decoders |
|---|---|---|--:|---|--:|--:|--:|
| vmu | S3 + disk cache | scan512@4 | 1 | warm | 0.66 [0.43 to 0.82] | 0.66 | 1.00 |
| mrxs | S3 + disk cache | scan512@4 | 1 | warm | 0.83 [0.75 to 0.95] | 0.83 | 1.00 |
| vmu | S3 + disk cache | scan512@4 | 4 | warm | 0.84 [0.52 to 0.94] | 0.84 | 1.00 |
| tiff-strips | S3 + disk cache | scan512@4 | 1 | warm | 0.86 [0.76 to 1.00] | 0.86 | 1.00 |
| vmu-odd | S3 | scan512@4 | 4 | cold | 0.88 [0.78 to 0.98] | 0.88 | 1.00 |
| trestle | S3 | viewer | 4 | warm | 0.89 [0.66 to 0.99] | 0.89 | 1.00 |
| czi-jxr | S3 | scan512@4 | 4 | warm | 0.89 [0.83 to 0.96] | 0.89 | 1.00 |
| vmu-odd | S3 + disk cache | scan224@0.5 | 4 | warm | 0.90 [0.86 to 0.94] | 0.90 | 1.00 |
| avs | S3 | scan512@4 | 1 | cold | 0.91 [0.86 to 0.99] | 0.91 | 1.00 |
| vmu | S3 | viewer | 4 | cold | 0.93 [0.81 to 0.99] | 0.93 | 1.00 |
| czi | S3 + disk cache | scan224@0.5 | 1 | cold | 0.94 [0.89 to 0.97] | 0.94 | 1.00 |
| isyntax-v2 | S3 + disk cache | viewer | 4 | cold | 0.94 [0.91 to 0.98] | 0.94 | 1.00 |
| bif | S3 + disk cache | scan224@0.5 | 4 | cold | 0.95 [0.86 to 0.98] | 0.95 | 1.00 |
| czi | S3 + disk cache | scan512@4 | 1 | cold | 0.95 [0.85 to 1.00] | 0.95 | 1.00 |
| avs | S3 + disk cache | scan224@0.5 | 4 | warm | 0.96 [0.91 to 0.99] | 0.96 | 1.00 |
| isyntax | S3 | random | 4 | warm | 0.96 [0.91 to 0.99] | 0.96 | 1.00 |
| mrxs | S3 | random | 4 | warm | 0.96 [0.90 to 0.99] | 0.96 | 1.00 |
| trestle-cmu3 | S3 + disk cache | viewer | 4 | cold | 0.96 [0.92 to 0.99] | 0.96 | 1.00 |
| isyntax | S3 + disk cache | scan512@4 | 4 | warm | 0.96 [0.95 to 1.00] | 0.96 | 1.00 |
| mrxs | S3 + disk cache | scan224@0.5 | 1 | warm | 0.96 [0.81 to 1.00] | 0.96 | 1.00 |
| philips | S3 | viewer | 1 | warm | 0.96 [0.93 to 1.00] | 0.96 | 1.00 |
| dicom | S3 + disk cache | scan224@0.5 | 1 | cold | 0.97 [0.94 to 0.99] | 0.97 | 1.00 |
| trestle | S3 + disk cache | scan224@0.5 | 4 | warm | 0.97 [0.94 to 0.98] | 0.97 | 1.00 |

Scans of VMU, strip TIFF and raw Huron with a disk cache that are below 0.97, but whose interval reaches 1 or more:

| slide | storage | scenario | threads | pass | 0.4.1 ÷ 0.4.0 [95 % interval] | lamelle itself | new decoders |
|---|---|---|--:|---|--:|--:|--:|
| vmu-fract | S3 + disk cache | scan512@4 | 1 | cold | 0.45 [0.29 to 1.07] | 0.45 | 1.00 |
| vmu | S3 + disk cache | scan512@4 | 4 | cold | 0.61 [0.18 to 1.25] | 0.61 | 1.00 |
| vmu | S3 + disk cache | scan512@4 | 1 | cold | 0.83 [0.13 to 10.40] | 0.83 | 1.00 |
| vmu-fract | S3 + disk cache | scan512@4 | 1 | warm | 0.84 [0.55 to 1.88] | 0.84 | 1.00 |
| vmu | S3 + disk cache | scan224@0.5 | 4 | cold | 0.87 [0.67 to 1.15] | 0.87 | 1.00 |
| huron-raw | S3 + disk cache | scan512@4 | 4 | cold | 0.88 [0.69 to 1.00] | 0.88 | 1.00 |
| vmu-fract | S3 + disk cache | scan224@0.5 | 4 | cold | 0.91 [0.62 to 1.25] | 0.91 | 1.00 |
| vmu-fract | S3 + disk cache | scan512@4 | 4 | warm | 0.91 [0.50 to 1.31] | 0.91 | 1.00 |
| vmu-odd | S3 + disk cache | scan224@0.5 | 1 | cold | 0.92 [0.76 to 1.23] | 0.92 | 1.00 |
| vmu-odd | S3 + disk cache | scan512@4 | 1 | warm | 0.95 [0.74 to 1.24] | 0.95 | 1.00 |
| huron-raw | S3 + disk cache | scan512@4 | 1 | warm | 0.95 [0.76 to 1.27] | 0.95 | 1.00 |
| tiff-strips | S3 + disk cache | scan512@4 | 1 | cold | 0.96 [0.52 to 1.79] | 0.96 | 1.00 |
| vmu-odd | S3 + disk cache | scan224@0.5 | 1 | warm | 0.96 [0.79 to 1.35] | 0.96 | 1.00 |
| vmu-odd | S3 + disk cache | scan224@0.5 | 4 | cold | 0.96 [0.53 to 1.54] | 0.96 | 1.00 |

37 more cells are at 0.97 or above and still have their whole interval below 1, 22 of them on local files. The other cells are in the [gain file](bench/results/aws/d2c2cbfbfbb5971d7e85b26b567fc67a372dd8c9.gain.tsv).
<!-- tables.py: end -->

## Network: AWS and GitHub's runners

These measurements were made with lamelle 0.1.0, to compare the two kinds of machine; the
[Summary](#summary) has the ratios of 0.4.1 on AWS. lamelle reads a slide from S3 slower than from a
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
    x-axis ["viewer lamelle 3654", "viewer lamelle S3 2690", "viewer lamelle S3 + disk cache 3851", "viewer OpenSlide 151", "viewer fastslide 1480", "random lamelle 3931", "random lamelle S3 2310", "random lamelle S3 + disk cache 3990", "random OpenSlide 148", "random fastslide 1584", "scan224@0.5 lamelle 48460", "scan224@0.5 lamelle S3 9641", "scan224@0.5 lamelle S3 + disk cache 38670", "scan224@0.5 OpenSlide 3873", "scan224@0.5 fastslide 11710", "scan512@4 lamelle 1259", "scan512@4 lamelle S3 678", "scan512@4 lamelle S3 + disk cache 1253", "scan512@4 OpenSlide 61", "scan512@4 fastslide 608"]
    y-axis "tiles/s, linear scale" 0 --> 50000
    bar [3654, 0, 0, 0, 0, 3931, 0, 0, 0, 0, 48460, 0, 0, 0, 0, 1259, 0, 0, 0, 0]
    bar [0, 2690, 0, 0, 0, 0, 2310, 0, 0, 0, 0, 9641, 0, 0, 0, 0, 678, 0, 0, 0]
    bar [0, 0, 3851, 0, 0, 0, 0, 3990, 0, 0, 0, 0, 38670, 0, 0, 0, 0, 1253, 0, 0]
    bar [0, 0, 0, 151, 0, 0, 0, 0, 148, 0, 0, 0, 0, 3873, 0, 0, 0, 0, 61, 0]
    bar [0, 0, 0, 0, 1480, 0, 0, 0, 0, 1584, 0, 0, 0, 0, 11710, 0, 0, 0, 0, 608]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| svs | **lamelle, local file** | 3654 | 26.4 | 39.1 | 3381 | 29.0 | 45.5 | 1580 |
| svs | lamelle, S3 | 2690 | 54.2 | 124 | 2395 | 58.6 | 100 | 1605 |
| svs | lamelle, S3 + disk cache | 3851 | 26.1 | 35.0 | 2333 | 56.3 | 102 | 1585 |
| svs | OpenSlide | 151 | 671 | 837 | 149 | 633 | 956 | 1835 |
| svs | fastslide | 1480 | 46.5 | 56.2 | 969 | 78.1 | 131 | 1304 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| svs | **lamelle, local file** | 3931 | 14.3 | 19.5 | 3582 | 15.5 | 21.6 | 1100 |
| svs | lamelle, S3 | 2310 | 61.1 | 134 | 1909 | 67.8 | 127 | 1301 |
| svs | lamelle, S3 + disk cache | 3990 | 26.8 | 32.8 | 1814 | 78.4 | 136 | 1261 |
| svs | OpenSlide | 148 | 278 | 318 | 146 | 270 | 328 | 1077 |
| svs | fastslide | 1584 | 16.9 | 21.7 | 855 | 40.3 | 59.3 | 861 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| svs | **lamelle, local file** | 48460 | 0.16 | 0.18 | 26770 | 0.68 | 1.14 | 206 |
| svs | lamelle, S3 | 9641 | 29.4 | 33.1 | 9351 | 22.0 | 33.3 | 244 |
| svs | lamelle, S3 + disk cache | 38670 | 1.45 | 3.72 | 9413 | 19.2 | 40.5 | 239 |
| svs | OpenSlide | 3873 | 1.32 | 1.50 | 3392 | 2.12 | 3.21 | 236 |
| svs | fastslide | 11710 | 0.62 | 0.78 | 7448 | 1.41 | 1.89 | 182 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| svs | **lamelle, local file** | 1259 | 5.86 | 6.85 | 1069 | 6.91 | 8.06 | 562 |
| svs | lamelle, S3 | 678 | 130 | 145 | 664 | 102 | 106 | 547 |
| svs | lamelle, S3 + disk cache | 1253 | 31.6 | 35.8 | 634 | 115 | 117 | 552 |
| svs | OpenSlide | 60.8 | 75.6 | 78.2 | 56.9 | 87.8 | 91.9 | 524 |
| svs | fastslide | 608 | 11.8 | 13.7 | 364 | 20.3 | 23.4 | 410 |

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
    x-axis ["viewer lamelle 6305", "viewer lamelle S3 2361", "viewer lamelle S3 + disk cache 6046", "viewer OpenSlide 1471", "viewer fastslide 1568", "random lamelle 5608", "random lamelle S3 1509", "random lamelle S3 + disk cache 5242", "random OpenSlide 1019", "random fastslide 1008", "scan224@0.5 lamelle 21200", "scan224@0.5 lamelle S3 8732", "scan224@0.5 lamelle S3 + disk cache 17790", "scan224@0.5 OpenSlide 6977", "scan224@0.5 fastslide 7828", "scan512@4 lamelle 6458", "scan512@4 lamelle S3 3176", "scan512@4 lamelle S3 + disk cache 4722", "scan512@4 OpenSlide 906", "scan512@4 fastslide 1500"]
    y-axis "tiles/s, linear scale" 0 --> 30000
    bar [6305, 0, 0, 0, 0, 5608, 0, 0, 0, 0, 21200, 0, 0, 0, 0, 6458, 0, 0, 0, 0]
    bar [0, 2361, 0, 0, 0, 0, 1509, 0, 0, 0, 0, 8732, 0, 0, 0, 0, 3176, 0, 0, 0]
    bar [0, 0, 6046, 0, 0, 0, 0, 5242, 0, 0, 0, 0, 17790, 0, 0, 0, 0, 4722, 0, 0]
    bar [0, 0, 0, 1471, 0, 0, 0, 0, 1019, 0, 0, 0, 0, 6977, 0, 0, 0, 0, 906, 0]
    bar [0, 0, 0, 0, 1568, 0, 0, 0, 0, 1008, 0, 0, 0, 0, 7828, 0, 0, 0, 0, 1500]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ndpi | **lamelle, local file** | 6305 | 11.4 | 13.9 | 4688 | 19.8 | 37.4 | 1644 |
| ndpi | lamelle, S3 | 2361 | 45.7 | 69.6 | 2284 | 49.3 | 75.4 | 1589 |
| ndpi | lamelle, S3 + disk cache | 6046 | 12.8 | 17.1 | 2220 | 48.7 | 71.3 | 1605 |
| ndpi | OpenSlide | 1471 | 45.4 | 64.3 | 171 | 557 | 796 | 1586 |
| ndpi | fastslide | 1568 | 30.1 | 34.0 | 494 | 142 | 172 | 1242 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ndpi | **lamelle, local file** | 5608 | 6.57 | 8.57 | 898 | 104 | 182 | 1022 |
| ndpi | lamelle, S3 | 1509 | 96.3 | 164 | 1392 | 98.9 | 177 | 1354 |
| ndpi | lamelle, S3 + disk cache | 5242 | 14.2 | 17.1 | 1326 | 100 | 159 | 1257 |
| ndpi | OpenSlide | 1019 | 37.9 | 57.5 | 42.7 | 946 | 1786 | 1307 |
| ndpi | fastslide | 1008 | 21.0 | 24.5 | 198 | 129 | 141 | 1134 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ndpi | **lamelle, local file** | 21200 | 1.36 | 1.50 | 16690 | 1.42 | 2.85 | 267 |
| ndpi | lamelle, S3 | 8732 | 15.4 | 64.4 | 7334 | 17.3 | 78.3 | 343 |
| ndpi | lamelle, S3 + disk cache | 17790 | 12.5 | 15.6 | 6994 | 17.0 | 81.5 | 337 |
| ndpi | OpenSlide | 6977 | 3.95 | 4.30 | 800 | 4.78 | 145 | 268 |
| ndpi | fastslide | 7828 | 3.10 | 3.49 | 2004 | 21.2 | 23.1 | 224 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ndpi | **lamelle, local file** | 6458 | 0.91 | 1.00 | 5624 | 1.56 | 2.07 | 230 |
| ndpi | lamelle, S3 | 3176 | 34.6 | 40.9 | 2253 | 47.8 | 60.0 | 252 |
| ndpi | lamelle, S3 + disk cache | 4722 | 10.5 | 11.5 | 2259 | 47.5 | 59.0 | 256 |
| ndpi | OpenSlide | 906 | 5.28 | 7.32 | 184 | 244 | 333 | 253 |
| ndpi | fastslide | 1500 | 3.61 | 4.22 | 496 | 29.3 | 80.6 | 219 |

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
    x-axis ["viewer lamelle 1981", "viewer lamelle S3 1603", "viewer lamelle S3 + disk cache 1860", "viewer OpenSlide 575", "random lamelle 2012", "random lamelle S3 1207", "random lamelle S3 + disk cache 1785", "random OpenSlide 339", "scan224@0.5 lamelle 13900", "scan224@0.5 lamelle S3 5301", "scan224@0.5 lamelle S3 + disk cache 12540", "scan224@0.5 OpenSlide 4853", "scan512@4 lamelle 2833", "scan512@4 lamelle S3 1174", "scan512@4 lamelle S3 + disk cache 2471", "scan512@4 OpenSlide 653"]
    y-axis "tiles/s, linear scale" 0 --> 15000
    bar [1981, 0, 0, 0, 2012, 0, 0, 0, 13900, 0, 0, 0, 2833, 0, 0, 0]
    bar [0, 1603, 0, 0, 0, 1207, 0, 0, 0, 5301, 0, 0, 0, 1174, 0, 0]
    bar [0, 0, 1860, 0, 0, 0, 1785, 0, 0, 0, 12540, 0, 0, 0, 2471, 0]
    bar [0, 0, 0, 575, 0, 0, 0, 339, 0, 0, 0, 4853, 0, 0, 0, 653]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vms | **lamelle, local file** | 1981 | 43.9 | 54.3 | 1845 | 51.3 | 63.0 | 1843 |
| vms | lamelle, S3 | 1603 | 96.7 | 205 | 1498 | 94.6 | 202 | 1980 |
| vms | lamelle, S3 + disk cache | 1860 | 46.3 | 58.1 | 1468 | 89.9 | 168 | 1889 |
| vms | OpenSlide | 575 | 161 | 246 | 100 | 1478 | 2561 | 1702 |
| vmu | **lamelle, local file** | 13320 | 5.60 | 7.22 | 3590 | 44.4 | 47.1 | 282 |
| vmu | lamelle, S3 | 2285 | 49.2 | 49.6 | 1683 | 67.2 | 67.6 | 127 |
| vmu | lamelle, S3 + disk cache | 17250 | 5.68 | 6.18 | 2172 | 51.6 | 52.0 | 130 |
| vmu | OpenSlide | 4483 | 13.6 | 20.2 | 1145 | 93.4 | 99.2 | 333 |
| vmu-odd | **lamelle, local file** | 23180 | 1.16 | 1.36 | 9624 | 3.14 | 4.12 | 100 |
| vmu-odd | lamelle, S3 | 878 | 36.5 | 36.6 | 785 | 41.3 | 41.4 | 47.2 |
| vmu-odd | lamelle, S3 + disk cache | 16510 | 1.73 | 1.80 | 814 | 38.9 | 38.9 | 50.3 |
| vmu-odd | OpenSlide | 8311 | 3.31 | 4.06 | 802 | 40.1 | 41.2 | 126 |
| vmu-fract | **lamelle, local file** | 11760 | 4.83 | 6.05 | 3761 | 27.2 | 29.5 | 261 |
| vmu-fract | lamelle, S3 | 1929 | 40.9 | 41.3 | 1239 | 62.6 | 64.0 | 102 |
| vmu-fract | lamelle, S3 + disk cache | 12470 | 5.79 | 6.08 | 2020 | 38.2 | 38.9 | 111 |
| vmu-fract | OpenSlide | 4098 | 13.3 | 17.2 | 710 | 108 | 117 | 295 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vms | **lamelle, local file** | 2012 | 21.1 | 32.1 | 1373 | 46.9 | 145 | 935 |
| vms | lamelle, S3 | 1207 | 125 | 167 | 1105 | 144 | 189 | 1058 |
| vms | lamelle, S3 + disk cache | 1785 | 44.0 | 71.2 | 1053 | 117 | 289 | 1007 |
| vms | OpenSlide | 339 | 132 | 222 | 38.4 | 1725 | 3277 | 1417 |
| vmu | **lamelle, local file** | 52050 | 0.30 | 9.27 | 31730 | 0.42 | 13.5 | 178 |
| vmu | lamelle, S3 | 14590 | 21.8 | 51.2 | 11620 | 23.3 | 63.0 | 135 |
| vmu | lamelle, S3 + disk cache | 45000 | 0.30 | 20.4 | 15990 | 15.3 | 45.8 | 132 |
| vmu | OpenSlide | 10410 | 2.72 | 30.6 | 8255 | 11.4 | 39.4 | 178 |
| vmu-odd | **lamelle, local file** | 101200 | 0.12 | 6.68 | 83600 | 0.12 | 8.38 | 95.4 |
| vmu-odd | lamelle, S3 | 18620 | 0.33 | 53.2 | 17200 | 0.36 | 57.3 | 56.4 |
| vmu-odd | lamelle, S3 + disk cache | 74820 | 0.26 | 13.0 | 19740 | 0.37 | 49.9 | 55.5 |
| vmu-odd | OpenSlide | 17810 | 0.88 | 22.9 | 10580 | 1.10 | 43.4 | 93.3 |
| vmu-fract | **lamelle, local file** | 57390 | 0.24 | 7.85 | 50810 | 0.27 | 9.46 | 170 |
| vmu-fract | lamelle, S3 | 15900 | 17.6 | 46.7 | 12740 | 21.3 | 60.6 | 113 |
| vmu-fract | lamelle, S3 + disk cache | 51140 | 0.24 | 18.0 | 19290 | 6.69 | 42.0 | 117 |
| vmu-fract | OpenSlide | 10650 | 1.63 | 30.5 | 7520 | 13.6 | 41.4 | 160 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vms | **lamelle, local file** | 13900 | 2.09 | 3.02 | 8701 | 2.63 | 6.97 | 371 |
| vms | lamelle, S3 | 5301 | 37.2 | 99.3 | 4865 | 29.3 | 124 | 471 |
| vms | lamelle, S3 + disk cache | 12540 | 16.9 | 27.1 | 4869 | 38.6 | 114 | 455 |
| vms | OpenSlide | 4853 | 4.87 | 9.22 | 179 | 264 | 444 | 251 |
| vmu | **lamelle, local file** | 43970 | 0.27 | 0.48 | 2990 | 3.53 | 4.64 | 65.5 |
| vmu | lamelle, S3 | 1163 | 39.6 | 40.3 | 949 | 51.3 | 67.8 | 92.8 |
| vmu | lamelle, S3 + disk cache | 25250 | 1.93 | 2.06 | 2067 | 33.0 | 33.1 | 98.7 |
| vmu | OpenSlide | 15120 | 0.48 | 0.56 | 1409 | 6.07 | 7.58 | 41.3 |
| vmu-odd | **lamelle, local file** | 12290 | 0.46 | 0.52 | 2747 | 2.33 | 2.81 | 37.0 |
| vmu-odd | lamelle, S3 | 171 | 35.0 | 35.0 | 157 | 38.3 | 38.3 | 44.9 |
| vmu-odd | lamelle, S3 + disk cache | 4721 | 1.15 | 1.15 | 115 | 52.3 | 52.3 | 47.2 |
| vmu-odd | OpenSlide | 3683 | 1.34 | 1.59 | 188 | 32.1 | 32.9 | 25.9 |
| vmu-fract | **lamelle, local file** | 14850 | 0.55 | 0.90 | 723 | 9.86 | 11.5 | 63.2 |
| vmu-fract | lamelle, S3 | 455 | 44.0 | 44.0 | 342 | 57.9 | 57.9 | 87.5 |
| vmu-fract | lamelle, S3 + disk cache | 6377 | 3.02 | 3.02 | 502 | 39.5 | 39.5 | 88.3 |
| vmu-fract | OpenSlide | 4122 | 1.41 | 1.69 | 259 | 22.0 | 22.3 | 38.2 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vms | **lamelle, local file** | 2833 | 2.97 | 3.47 | 2298 | 6.33 | 8.84 | 149 |
| vms | lamelle, S3 | 1174 | 79.6 | 79.8 | 612 | 170 | 170 | 451 |
| vms | lamelle, S3 + disk cache | 2471 | 19.1 | 23.2 | 1440 | 37.0 | 37.7 | 240 |
| vms | OpenSlide | 653 | 10.0 | 11.6 | 646 | 10.1 | 11.7 | 152 |
| vmu | **lamelle, local file** | 3732 | 0.26 | 0.68 | 547 | 2.37 | 3.12 | 29.2 |
| vmu | lamelle, S3 | 35.6 | 28.0 | 28.0 | 31.8 | 31.4 | 31.4 | 37.8 |
| vmu | lamelle, S3 + disk cache | 735 | 1.29 | 1.29 | 300 | 4.87 | 4.87 | 62.6 |
| vmu | OpenSlide | 633 | 1.68 | 1.98 | 585 | 2.13 | 2.35 | 23.4 |
| vmu-odd | **lamelle, local file** | 11280 | 0.07 | 0.11 | 6508 | 0.16 | 0.24 | 21.6 |
| vmu-odd | lamelle, S3 | 3721 | 0.22 | 0.22 | 2100 | 0.39 | 0.39 | 29.8 |
| vmu-odd | lamelle, S3 + disk cache | 2921 | 0.26 | 0.26 | 2236 | 0.30 | 0.30 | 34.8 |
| vmu-odd | OpenSlide | 8407 | 0.10 | 0.20 | 5057 | 0.23 | 0.43 | 19.0 |
| vmu-fract | **lamelle, local file** | 3946 | 0.27 | 0.54 | 474 | 2.36 | 2.74 | 26.4 |
| vmu-fract | lamelle, S3 | 33.3 | 30.0 | 30.0 | 30.1 | 33.2 | 33.2 | 38.5 |
| vmu-fract | lamelle, S3 + disk cache | 597 | 1.59 | 1.59 | 226 | 4.37 | 4.37 | 57.7 |
| vmu-fract | OpenSlide | 553 | 1.96 | 2.42 | 497 | 2.37 | 2.69 | 25.4 |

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
    x-axis ["viewer lamelle 10900", "viewer lamelle S3 3297", "viewer lamelle S3 + disk cache 11390", "viewer OpenSlide 887", "viewer fastslide 5717", "random lamelle 14060", "random lamelle S3 3480", "random lamelle S3 + disk cache 13110", "random OpenSlide 927", "random fastslide 7043", "scan224@0.5 lamelle 19800", "scan224@0.5 lamelle S3 6154", "scan224@0.5 lamelle S3 + disk cache 30420", "scan224@0.5 OpenSlide 3403", "scan224@0.5 fastslide 8416", "scan512@4 lamelle 12550", "scan512@4 lamelle S3 4292", "scan512@4 lamelle S3 + disk cache 10780", "scan512@4 OpenSlide 836", "scan512@4 fastslide 5179"]
    y-axis "tiles/s, linear scale" 0 --> 40000
    bar [10900, 0, 0, 0, 0, 14060, 0, 0, 0, 0, 19800, 0, 0, 0, 0, 12550, 0, 0, 0, 0]
    bar [0, 3297, 0, 0, 0, 0, 3480, 0, 0, 0, 0, 6154, 0, 0, 0, 0, 4292, 0, 0, 0]
    bar [0, 0, 11390, 0, 0, 0, 0, 13110, 0, 0, 0, 0, 30420, 0, 0, 0, 0, 10780, 0, 0]
    bar [0, 0, 0, 887, 0, 0, 0, 0, 927, 0, 0, 0, 0, 3403, 0, 0, 0, 0, 836, 0]
    bar [0, 0, 0, 0, 5717, 0, 0, 0, 0, 7043, 0, 0, 0, 0, 8416, 0, 0, 0, 0, 5179]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| philips | **lamelle, local file** | 10900 | 5.03 | 6.14 | 9744 | 6.20 | 7.79 | 1214 |
| philips | lamelle, S3 | 3297 | 31.8 | 36.5 | 2833 | 34.3 | 48.1 | 1465 |
| philips | lamelle, S3 + disk cache | 11390 | 5.59 | 6.90 | 2589 | 34.1 | 53.4 | 1380 |
| philips | OpenSlide | 887 | 65.2 | 86.8 | 861 | 63.2 | 97.4 | 1432 |
| philips | fastslide | 5717 | 5.38 | 19.5 | 5012 | 14.4 | 21.1 | 1192 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| philips | **lamelle, local file** | 14060 | 2.54 | 6.12 | 11950 | 3.27 | 4.36 | 584 |
| philips | lamelle, S3 | 3480 | 38.7 | 45.0 | 3138 | 39.8 | 59.9 | 890 |
| philips | lamelle, S3 + disk cache | 13110 | 6.02 | 7.42 | 3281 | 43.3 | 61.7 | 778 |
| philips | OpenSlide | 927 | 36.1 | 45.2 | 912 | 40.2 | 49.8 | 677 |
| philips | fastslide | 7043 | 13.6 | 31.5 | 4854 | 9.26 | 11.9 | 483 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| philips | **lamelle, local file** | 19800 | 0.70 | 0.87 | 16980 | 1.04 | 1.70 | 289 |
| philips | lamelle, S3 | 6154 | 30.7 | 34.7 | 5921 | 26.3 | 37.1 | 280 |
| philips | lamelle, S3 + disk cache | 30420 | 2.67 | 3.06 | 8085 | 20.8 | 37.9 | 280 |
| philips | OpenSlide | 3403 | 2.19 | 2.63 | 2330 | 3.69 | 4.88 | 270 |
| philips | fastslide | 8416 | 1.50 | 1.93 | 4706 | 2.67 | 4.12 | 205 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| philips | **lamelle, local file** | 12550 | 0.46 | 0.60 | 6277 | 1.48 | 1.80 | 209 |
| philips | lamelle, S3 | 4292 | 29.0 | 29.7 | 3503 | 27.8 | 28.7 | 214 |
| philips | lamelle, S3 + disk cache | 10780 | 4.24 | 4.45 | 3348 | 29.7 | 30.8 | 223 |
| philips | OpenSlide | 836 | 5.21 | 6.31 | 720 | 6.56 | 7.38 | 223 |
| philips | fastslide | 5179 | 0.98 | 1.23 | 2916 | 1.80 | 2.53 | 172 |

## Philips iSyntax

Version 1 and version 2 files. OpenSlide does not read iSyntax.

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
    x-axis ["viewer lamelle 3852", "viewer lamelle S3 1518", "viewer lamelle S3 + disk cache 3929", "viewer fastslide 1171", "random lamelle 2184", "random lamelle S3 932", "random lamelle S3 + disk cache 2122", "random fastslide 300", "scan224@0.5 lamelle 11340", "scan224@0.5 lamelle S3 3496", "scan224@0.5 lamelle S3 + disk cache 12920", "scan224@0.5 fastslide 1781", "scan512@4 lamelle 4036", "scan512@4 lamelle S3 991", "scan512@4 lamelle S3 + disk cache 4168", "scan512@4 fastslide 861"]
    y-axis "tiles/s, linear scale" 0 --> 15000
    bar [3852, 0, 0, 0, 2184, 0, 0, 0, 11340, 0, 0, 0, 4036, 0, 0, 0]
    bar [0, 1518, 0, 0, 0, 932, 0, 0, 0, 3496, 0, 0, 0, 991, 0, 0]
    bar [0, 0, 3929, 0, 0, 0, 2122, 0, 0, 0, 12920, 0, 0, 0, 4168, 0]
    bar [0, 0, 0, 1171, 0, 0, 0, 300, 0, 0, 0, 1781, 0, 0, 0, 861]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| isyntax | **lamelle, local file** | 3852 | 22.1 | 27.1 | 3521 | 24.8 | 30.4 | 1725 |
| isyntax | lamelle, S3 | 1518 | 55.9 | 79.7 | 1492 | 57.9 | 116 | 1461 |
| isyntax | lamelle, S3 + disk cache | 3929 | 23.6 | 28.2 | 1735 | 54.8 | 150 | 1460 |
| isyntax | fastslide | 1171 | 55.1 | 65.2 | 693 | 101 | 136 | 2366 |
| isyntax-v2 | **lamelle, local file** | 2090 | 29.4 | 33.1 | 1915 | 31.3 | 35.0 | 2069 |
| isyntax-v2 | lamelle, S3 | 992 | 66.5 | 124 | 952 | 67.6 | 151 | 1512 |
| isyntax-v2 | lamelle, S3 + disk cache | 2084 | 30.9 | 36.8 | 1043 | 62.8 | 170 | 1469 |
| isyntax-v2 | fastslide | 658 | 91.5 | 107 | 363 | 182 | 223 | 2425 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| isyntax | **lamelle, local file** | 2184 | 18.4 | 21.4 | 1953 | 21.4 | 27.5 | 1634 |
| isyntax | lamelle, S3 | 932 | 85.1 | 258 | 955 | 82.5 | 175 | 1443 |
| isyntax | lamelle, S3 + disk cache | 2122 | 36.2 | 40.8 | 1061 | 78.4 | 174 | 1488 |
| isyntax | fastslide | 300 | 105 | 159 | 162 | 239 | 376 | 2026 |
| isyntax-v2 | **lamelle, local file** | 1133 | 30.7 | 34.7 | 1033 | 34.8 | 42.2 | 1868 |
| isyntax-v2 | lamelle, S3 | 654 | 102 | 272 | 618 | 111 | 238 | 1515 |
| isyntax-v2 | lamelle, S3 + disk cache | 1117 | 57.8 | 62.4 | 646 | 115 | 224 | 1462 |
| isyntax-v2 | fastslide | 150 | 182 | 261 | 82.4 | 367 | 674 | 2048 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| isyntax | **lamelle, local file** | 11340 | 1.18 | 2.00 | 6301 | 2.28 | 3.69 | 467 |
| isyntax | lamelle, S3 | 3496 | 34.2 | 43.2 | 3344 | 35.8 | 51.0 | 523 |
| isyntax | lamelle, S3 + disk cache | 12920 | 6.63 | 8.88 | 3371 | 34.4 | 50.1 | 587 |
| isyntax | fastslide | 1781 | 6.71 | 15.3 | 959 | 13.8 | 38.0 | 832 |
| isyntax-v2 | **lamelle, local file** | 4394 | 1.90 | 2.97 | 2804 | 3.22 | 4.49 | 722 |
| isyntax-v2 | lamelle, S3 | 2398 | 41.4 | 57.3 | 2154 | 43.3 | 68.6 | 798 |
| isyntax-v2 | lamelle, S3 + disk cache | 5013 | 11.0 | 12.9 | 2163 | 46.5 | 73.2 | 798 |
| isyntax-v2 | fastslide | 820 | 9.81 | 27.4 | 423 | 21.7 | 61.7 | 1210 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| isyntax | **lamelle, local file** | 4036 | 3.55 | 4.97 | 2825 | 4.76 | 6.79 | 368 |
| isyntax | lamelle, S3 | 991 | 83.7 | 98.2 | 1032 | 96.3 | 116 | 484 |
| isyntax | lamelle, S3 + disk cache | 4168 | 22.4 | 24.6 | 958 | 108 | 132 | 526 |
| isyntax | fastslide | 861 | 12.1 | 23.4 | 409 | 26.5 | 55.5 | 559 |
| isyntax-v2 | **lamelle, local file** | 1706 | 5.41 | 10.1 | 1258 | 7.04 | 13.6 | 464 |
| isyntax-v2 | lamelle, S3 | 529 | 120 | 132 | 497 | 138 | 140 | 573 |
| isyntax-v2 | lamelle, S3 + disk cache | 1732 | 30.9 | 35.0 | 453 | 155 | 159 | 607 |
| isyntax-v2 | fastslide | 459 | 16.0 | 40.6 | 201 | 38.1 | 102 | 664 |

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
    x-axis ["viewer lamelle 3863", "viewer lamelle S3 2534", "viewer lamelle S3 + disk cache 3937", "viewer OpenSlide 188", "viewer fastslide 1004", "random lamelle 1648", "random lamelle S3 1091", "random lamelle S3 + disk cache 1669", "random OpenSlide 158", "random fastslide 543", "scan224@0.5 lamelle 8740", "scan224@0.5 lamelle S3 5071", "scan224@0.5 lamelle S3 + disk cache 13630", "scan224@0.5 OpenSlide 750", "scan224@0.5 fastslide 2176", "scan512@4 lamelle 3354", "scan512@4 lamelle S3 2558", "scan512@4 lamelle S3 + disk cache 5324", "scan512@4 OpenSlide 255", "scan512@4 fastslide 874"]
    y-axis "tiles/s, linear scale" 0 --> 15000
    bar [3863, 0, 0, 0, 0, 1648, 0, 0, 0, 0, 8740, 0, 0, 0, 0, 3354, 0, 0, 0, 0]
    bar [0, 2534, 0, 0, 0, 0, 1091, 0, 0, 0, 0, 5071, 0, 0, 0, 0, 2558, 0, 0, 0]
    bar [0, 0, 3937, 0, 0, 0, 0, 1669, 0, 0, 0, 0, 13630, 0, 0, 0, 0, 5324, 0, 0]
    bar [0, 0, 0, 188, 0, 0, 0, 0, 158, 0, 0, 0, 0, 750, 0, 0, 0, 0, 255, 0]
    bar [0, 0, 0, 0, 1004, 0, 0, 0, 0, 543, 0, 0, 0, 0, 2176, 0, 0, 0, 0, 874]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| bif | **lamelle, local file** | 3863 | 25.2 | 32.4 | 3612 | 27.6 | 37.1 | 1419 |
| bif | lamelle, S3 | 2534 | 51.5 | 62.0 | 2301 | 58.9 | 78.5 | 1642 |
| bif | lamelle, S3 + disk cache | 3937 | 25.8 | 31.6 | 2195 | 60.4 | 82.3 | 1650 |
| bif | OpenSlide | 188 | 286 | 353 | 184 | 305 | 383 | 2015 |
| bif | fastslide | 1004 | 62.0 | 79.3 | 922 | 70.5 | 89.7 | 1358 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| bif | **lamelle, local file** | 1648 | 27.6 | 33.2 | 1538 | 30.7 | 38.2 | 1561 |
| bif | lamelle, S3 | 1091 | 83.3 | 108 | 913 | 106 | 153 | 2002 |
| bif | lamelle, S3 + disk cache | 1669 | 49.5 | 54.4 | 871 | 112 | 166 | 2020 |
| bif | OpenSlide | 158 | 172 | 205 | 154 | 187 | 233 | 1602 |
| bif | fastslide | 543 | 64.0 | 79.7 | 482 | 76.1 | 94.3 | 1220 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| bif | **lamelle, local file** | 8740 | 3.59 | 4.97 | 8492 | 3.64 | 5.26 | 460 |
| bif | lamelle, S3 | 5071 | 30.8 | 48.3 | 4710 | 28.5 | 67.4 | 438 |
| bif | lamelle, S3 + disk cache | 13630 | 8.56 | 12.2 | 4450 | 31.8 | 68.9 | 432 |
| bif | OpenSlide | 750 | 12.4 | 17.0 | 692 | 15.1 | 22.3 | 411 |
| bif | fastslide | 2176 | 8.30 | 10.0 | 1599 | 11.6 | 14.6 | 312 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| bif | **lamelle, local file** | 3354 | 4.08 | 4.42 | 2352 | 5.73 | 6.34 | 221 |
| bif | lamelle, S3 | 2558 | 45.1 | 46.8 | 1885 | 59.5 | 62.5 | 214 |
| bif | lamelle, S3 + disk cache | 5324 | 10.8 | 12.2 | 1894 | 60.1 | 64.0 | 219 |
| bif | OpenSlide | 255 | 27.4 | 29.5 | 242 | 30.6 | 32.3 | 285 |
| bif | fastslide | 874 | 12.3 | 15.4 | 744 | 15.5 | 18.7 | 175 |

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
    x-axis ["viewer lamelle 28450", "viewer lamelle S3 2226", "viewer lamelle S3 + disk cache 15260", "viewer OpenSlide 925", "viewer fastslide 5989", "random lamelle 15570", "random lamelle S3 1677", "random lamelle S3 + disk cache 13210", "random OpenSlide 500", "random fastslide 3349", "scan224@0.5 lamelle 51380", "scan224@0.5 lamelle S3 3084", "scan224@0.5 lamelle S3 + disk cache 20840", "scan224@0.5 OpenSlide 1883", "scan224@0.5 fastslide 7550", "scan512@4 lamelle 133800", "scan512@4 lamelle S3 3071", "scan512@4 lamelle S3 + disk cache 14340", "scan512@4 OpenSlide 4671", "scan512@4 fastslide 27420"]
    y-axis "tiles/s, linear scale" 0 --> 150000
    bar [28450, 0, 0, 0, 0, 15570, 0, 0, 0, 0, 51380, 0, 0, 0, 0, 133800, 0, 0, 0, 0]
    bar [0, 2226, 0, 0, 0, 0, 1677, 0, 0, 0, 0, 3084, 0, 0, 0, 0, 3071, 0, 0, 0]
    bar [0, 0, 15260, 0, 0, 0, 0, 13210, 0, 0, 0, 0, 20840, 0, 0, 0, 0, 14340, 0, 0]
    bar [0, 0, 0, 925, 0, 0, 0, 0, 500, 0, 0, 0, 0, 1883, 0, 0, 0, 0, 4671, 0]
    bar [0, 0, 0, 0, 5989, 0, 0, 0, 0, 3349, 0, 0, 0, 0, 7550, 0, 0, 0, 0, 27420]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| mrxs | **lamelle, local file** | 28450 | 4.44 | 6.41 | 3997 | 50.3 | 92.4 | 1139 |
| mrxs | lamelle, S3 | 2226 | 74.4 | 104 | 2050 | 80.6 | 113 | 1278 |
| mrxs | lamelle, S3 + disk cache | 15260 | 15.4 | 17.2 | 2063 | 74.1 | 106 | 1274 |
| mrxs | OpenSlide | 925 | 128 | 172 | 893 | 147 | 200 | 699 |
| mrxs | fastslide | 5989 | 15.8 | 23.1 | 2221 | 58.4 | 74.6 | 598 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| mrxs | **lamelle, local file** | 15570 | 4.46 | 7.25 | 1530 | 62.8 | 84.8 | 1003 |
| mrxs | lamelle, S3 | 1677 | 101 | 163 | 1526 | 111 | 185 | 1431 |
| mrxs | lamelle, S3 + disk cache | 13210 | 10.9 | 17.1 | 1372 | 125 | 237 | 1309 |
| mrxs | OpenSlide | 500 | 81.7 | 111 | 474 | 95.1 | 130 | 585 |
| mrxs | fastslide | 3349 | 11.2 | 15.9 | 837 | 43.8 | 67.8 | 469 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| mrxs | **lamelle, local file** | 51380 | 0.20 | 0.24 | 4182 | 1.94 | 2.12 | 348 |
| mrxs | lamelle, S3 | 3084 | 40.0 | 74.0 | 2932 | 40.4 | 84.2 | 496 |
| mrxs | lamelle, S3 + disk cache | 20840 | 4.32 | 14.5 | 2722 | 37.2 | 89.4 | 438 |
| mrxs | OpenSlide | 1883 | 4.26 | 5.20 | 1049 | 8.33 | 11.0 | 227 |
| mrxs | fastslide | 7550 | 1.13 | 1.47 | 1798 | 8.36 | 10.4 | 178 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| mrxs | **lamelle, local file** | 133800 | 0.09 | 0.35 | 26360 | 1.51 | 2.07 | 47.1 |
| mrxs | lamelle, S3 | 3071 | 63.0 | 66.4 | 2328 | 80.3 | 87.4 | 85.8 |
| mrxs | lamelle, S3 + disk cache | 14340 | 12.7 | 13.1 | 2433 | 78.8 | 84.0 | 81.8 |
| mrxs | OpenSlide | 4671 | 0.85 | 21.2 | 3253 | 2.82 | 29.3 | 40.2 |
| mrxs | fastslide | 27420 | 0.59 | 2.69 | 8993 | 2.90 | 9.47 | 38.5 |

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
    x-axis ["viewer lamelle 8248", "viewer lamelle S3 2885", "viewer lamelle S3 + disk cache 8101", "viewer OpenSlide 756", "viewer fastslide 3616", "random lamelle 6953", "random lamelle S3 1478", "random lamelle S3 + disk cache 6793", "random OpenSlide 742", "random fastslide 2592", "scan224@0.5 lamelle 12600", "scan224@0.5 lamelle S3 11710", "scan224@0.5 lamelle S3 + disk cache 22040", "scan224@0.5 OpenSlide 2389", "scan224@0.5 fastslide 3369", "scan512@4 lamelle 4513", "scan512@4 lamelle S3 5912", "scan512@4 lamelle S3 + disk cache 6529", "scan512@4 OpenSlide 758", "scan512@4 fastslide 1508"]
    y-axis "tiles/s, linear scale" 0 --> 30000
    bar [8248, 0, 0, 0, 0, 6953, 0, 0, 0, 0, 12600, 0, 0, 0, 0, 4513, 0, 0, 0, 0]
    bar [0, 2885, 0, 0, 0, 0, 1478, 0, 0, 0, 0, 11710, 0, 0, 0, 0, 5912, 0, 0, 0]
    bar [0, 0, 8101, 0, 0, 0, 0, 6793, 0, 0, 0, 0, 22040, 0, 0, 0, 0, 6529, 0, 0]
    bar [0, 0, 0, 756, 0, 0, 0, 0, 742, 0, 0, 0, 0, 2389, 0, 0, 0, 0, 758, 0]
    bar [0, 0, 0, 0, 3616, 0, 0, 0, 0, 2592, 0, 0, 0, 0, 3369, 0, 0, 0, 0, 1508]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| dicom | **lamelle, local file** | 8248 | 12.1 | 14.9 | 1649 | 68.0 | 869 | 1413 |
| dicom | lamelle, S3 | 2885 | 51.1 | 380 | 2630 | 57.6 | 370 | 1607 |
| dicom | lamelle, S3 + disk cache | 8101 | 12.9 | 17.1 | 2975 | 27.5 | 365 | 1616 |
| dicom | OpenSlide | 756 | 85.0 | 118 | 371 | 261 | 2904 | 1492 |
| dicom | fastslide | 3616 | 25.4 | 41.7 | 882 | 112 | 1543 | 1397 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| dicom | **lamelle, local file** | 6953 | 7.30 | 10.7 | 993 | 9.66 | 647 | 687 |
| dicom | lamelle, S3 | 1478 | 134 | 437 | 1687 | 152 | 318 | 960 |
| dicom | lamelle, S3 + disk cache | 6793 | 16.4 | 20.1 | 1725 | 157 | 381 | 900 |
| dicom | OpenSlide | 742 | 43.5 | 64.6 | 255 | 99.9 | 2084 | 1178 |
| dicom | fastslide | 2592 | 34.7 | 45.1 | 514 | 50.4 | 1128 | 1014 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| dicom | **lamelle, local file** | 12600 | 2.27 | 2.78 | 7664 | 2.32 | 3.56 | 336 |
| dicom | lamelle, S3 | 11710 | 5.97 | 46.8 | 8020 | 8.05 | 63.6 | 332 |
| dicom | lamelle, S3 + disk cache | 22040 | 4.87 | 6.28 | 8440 | 8.83 | 61.9 | 345 |
| dicom | OpenSlide | 2389 | 6.10 | 7.03 | 1549 | 6.72 | 8.48 | 316 |
| dicom | fastslide | 3369 | 5.70 | 6.05 | 1887 | 8.69 | 10.9 | 222 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| dicom | **lamelle, local file** | 4513 | 2.05 | 2.13 | 2694 | 4.42 | 5.58 | 45.6 |
| dicom | lamelle, S3 | 5912 | 2.61 | 2.61 | 3620 | 4.23 | 4.23 | 68.7 |
| dicom | lamelle, S3 + disk cache | 6529 | 2.38 | 2.38 | 3562 | 4.37 | 4.37 | 97.0 |
| dicom | OpenSlide | 758 | 9.26 | 9.66 | 596 | 15.1 | 16.1 | 52.3 |
| dicom | fastslide | 1508 | 5.89 | 6.33 | 929 | 12.0 | 13.0 | 50.1 |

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
    x-axis ["viewer lamelle 4689", "viewer lamelle S3 3468", "viewer lamelle S3 + disk cache 4901", "viewer OpenSlide 484", "random lamelle 3351", "random lamelle S3 2317", "random lamelle S3 + disk cache 3356", "random OpenSlide 410", "scan224@0.5 lamelle 13730", "scan224@0.5 lamelle S3 10190", "scan224@0.5 lamelle S3 + disk cache 21320", "scan224@0.5 OpenSlide 3045", "scan512@4 lamelle 2938", "scan512@4 lamelle S3 2029", "scan512@4 lamelle S3 + disk cache 2850", "scan512@4 OpenSlide 429"]
    y-axis "tiles/s, linear scale" 0 --> 30000
    bar [4689, 0, 0, 0, 3351, 0, 0, 0, 13730, 0, 0, 0, 2938, 0, 0, 0]
    bar [0, 3468, 0, 0, 0, 2317, 0, 0, 0, 10190, 0, 0, 0, 2029, 0, 0]
    bar [0, 0, 4901, 0, 0, 0, 3356, 0, 0, 0, 21320, 0, 0, 0, 2850, 0]
    bar [0, 0, 0, 484, 0, 0, 0, 410, 0, 0, 0, 3045, 0, 0, 0, 429]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| scn | **lamelle, local file** | 4689 | 25.7 | 33.3 | 4408 | 28.4 | 39.0 | 1371 |
| scn | lamelle, S3 | 3468 | 46.1 | 65.4 | 2999 | 53.4 | 92.9 | 1500 |
| scn | lamelle, S3 + disk cache | 4901 | 23.7 | 33.9 | 2975 | 59.3 | 86.7 | 1505 |
| scn | OpenSlide | 484 | 171 | 232 | 474 | 177 | 309 | 1597 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| scn | **lamelle, local file** | 3351 | 18.2 | 23.0 | 3117 | 19.8 | 25.1 | 1310 |
| scn | lamelle, S3 | 2317 | 56.4 | 83.5 | 1773 | 66.2 | 109 | 1595 |
| scn | lamelle, S3 + disk cache | 3356 | 34.5 | 39.0 | 1711 | 72.8 | 127 | 1558 |
| scn | OpenSlide | 410 | 116 | 125 | 399 | 130 | 171 | 1312 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| scn | **lamelle, local file** | 13730 | 0.88 | 1.14 | 12460 | 1.35 | 2.30 | 303 |
| scn | lamelle, S3 | 10190 | 19.1 | 33.9 | 7606 | 20.2 | 51.0 | 308 |
| scn | lamelle, S3 + disk cache | 21320 | 3.71 | 6.01 | 6920 | 27.7 | 54.2 | 281 |
| scn | OpenSlide | 3045 | 2.56 | 3.19 | 2659 | 3.52 | 6.50 | 276 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| scn | **lamelle, local file** | 2938 | 4.18 | 5.72 | 2477 | 5.18 | 6.73 | 403 |
| scn | lamelle, S3 | 2029 | 51.1 | 56.4 | 1512 | 70.1 | 72.8 | 384 |
| scn | lamelle, S3 + disk cache | 2850 | 28.1 | 29.7 | 1456 | 69.8 | 74.4 | 392 |
| scn | OpenSlide | 429 | 24.6 | 25.4 | 387 | 28.7 | 31.3 | 380 |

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
    x-axis ["viewer lamelle 1538", "viewer lamelle S3 1138", "viewer lamelle S3 + disk cache 1563", "viewer fastslide 705", "random lamelle 2074", "random lamelle S3 1769", "random lamelle S3 + disk cache 2090", "random fastslide 955", "scan224@0.5 lamelle 2935", "scan224@0.5 lamelle S3 3354", "scan224@0.5 lamelle S3 + disk cache 3997", "scan224@0.5 fastslide 934", "scan512@4 lamelle 964", "scan512@4 lamelle S3 624", "scan512@4 lamelle S3 + disk cache 960", "scan512@4 fastslide 459"]
    y-axis "tiles/s, linear scale" 0 --> 4000
    bar [1538, 0, 0, 0, 2074, 0, 0, 0, 2935, 0, 0, 0, 964, 0, 0, 0]
    bar [0, 1138, 0, 0, 0, 1769, 0, 0, 0, 3354, 0, 0, 0, 624, 0, 0]
    bar [0, 0, 1563, 0, 0, 0, 2090, 0, 0, 0, 3997, 0, 0, 0, 960, 0]
    bar [0, 0, 0, 705, 0, 0, 0, 955, 0, 0, 0, 934, 0, 0, 0, 459]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vsi | **lamelle, local file** | 1538 | 38.7 | 42.5 | 1457 | 40.4 | 44.4 | 1233 |
| vsi | lamelle, S3 | 1138 | 45.3 | 56.2 | 1094 | 48.0 | 57.7 | 1205 |
| vsi | lamelle, S3 + disk cache | 1563 | 38.6 | 43.7 | 1091 | 47.5 | 60.1 | 1207 |
| vsi | fastslide | 705 | 90.6 | 124 | 692 | 95.9 | 129 | 1150 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vsi | **lamelle, local file** | 2074 | 18.7 | 20.4 | 2018 | 19.2 | 21.2 | 494 |
| vsi | lamelle, S3 | 1769 | 43.9 | 50.4 | 1618 | 48.8 | 63.2 | 546 |
| vsi | lamelle, S3 + disk cache | 2090 | 35.7 | 39.4 | 1622 | 49.4 | 57.2 | 526 |
| vsi | fastslide | 955 | 40.7 | 55.2 | 938 | 53.4 | 69.5 | 426 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vsi | **lamelle, local file** | 2935 | 4.93 | 8.82 | 2820 | 5.50 | 8.96 | 323 |
| vsi | lamelle, S3 | 3354 | 19.8 | 52.4 | 3008 | 21.8 | 72.2 | 315 |
| vsi | lamelle, S3 + disk cache | 3997 | 17.0 | 25.4 | 3013 | 21.1 | 69.8 | 308 |
| vsi | fastslide | 934 | 10.6 | 18.9 | 858 | 11.6 | 21.6 | 209 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vsi | **lamelle, local file** | 964 | 4.99 | 5.57 | 759 | 6.51 | 6.89 | 98.0 |
| vsi | lamelle, S3 | 624 | 60.3 | 63.4 | 509 | 77.3 | 82.5 | 152 |
| vsi | lamelle, S3 + disk cache | 960 | 35.0 | 36.3 | 513 | 76.1 | 78.6 | 146 |
| vsi | fastslide | 459 | 10.4 | 11.0 | 395 | 11.9 | 12.5 | 85.0 |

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
    x-axis ["viewer lamelle 26310", "viewer lamelle S3 7739", "viewer lamelle S3 + disk cache 27960", "viewer OpenSlide 803", "random lamelle 22610", "random lamelle S3 8667", "random lamelle S3 + disk cache 21590", "random OpenSlide 405", "scan224@0.5 lamelle 31310", "scan224@0.5 lamelle S3 9733", "scan224@0.5 lamelle S3 + disk cache 49300", "scan224@0.5 OpenSlide 5512", "scan512@4 lamelle 37350", "scan512@4 lamelle S3 7330", "scan512@4 lamelle S3 + disk cache 33170", "scan512@4 OpenSlide 1099"]
    y-axis "tiles/s, linear scale" 0 --> 50000
    bar [26310, 0, 0, 0, 22610, 0, 0, 0, 31310, 0, 0, 0, 37350, 0, 0, 0]
    bar [0, 7739, 0, 0, 0, 8667, 0, 0, 0, 9733, 0, 0, 0, 7330, 0, 0]
    bar [0, 0, 27960, 0, 0, 0, 21590, 0, 0, 0, 49300, 0, 0, 0, 33170, 0]
    bar [0, 0, 0, 803, 0, 0, 0, 405, 0, 0, 0, 5512, 0, 0, 0, 1099]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| avs | **lamelle, local file** | 26310 | 4.05 | 5.65 | 23510 | 4.30 | 6.08 | 593 |
| avs | lamelle, S3 | 7739 | 24.9 | 32.9 | 6817 | 25.8 | 41.0 | 578 |
| avs | lamelle, S3 + disk cache | 27960 | 3.68 | 5.21 | 7721 | 25.4 | 39.0 | 578 |
| avs | OpenSlide | 803 | 121 | 162 | 795 | 126 | 168 | 666 |
| avs-stack | **lamelle, local file** | 26200 | 4.03 | 5.61 | 22170 | 4.38 | 6.28 | 596 |
| avs-stack | lamelle, S3 | 4841 | 30.4 | 35.2 | 4408 | 31.6 | 41.3 | 637 |
| avs-stack | lamelle, S3 + disk cache | 26800 | 3.91 | 5.48 | 4711 | 30.9 | 36.6 | 663 |
| avs-stack | OpenSlide | 801 | 124 | 164 | 797 | 125 | 168 | 666 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| avs | **lamelle, local file** | 22610 | 3.48 | 5.65 | 20980 | 3.88 | 5.59 | 355 |
| avs | lamelle, S3 | 8667 | 27.2 | 36.1 | 6661 | 31.1 | 50.5 | 410 |
| avs | lamelle, S3 + disk cache | 21590 | 6.24 | 8.50 | 6205 | 33.7 | 52.0 | 402 |
| avs | OpenSlide | 405 | 78.6 | 87.3 | 403 | 83.9 | 104 | 375 |
| avs-stack | **lamelle, local file** | 22610 | 3.46 | 5.67 | 20870 | 3.89 | 5.55 | 355 |
| avs-stack | lamelle, S3 | 7716 | 31.7 | 38.4 | 6441 | 32.8 | 47.2 | 425 |
| avs-stack | lamelle, S3 + disk cache | 20250 | 6.52 | 8.87 | 6133 | 33.8 | 48.7 | 412 |
| avs-stack | OpenSlide | 404 | 77.5 | 87.7 | 403 | 85.0 | 102 | 377 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| avs | **lamelle, local file** | 31310 | 0.53 | 0.62 | 20430 | 1.20 | 1.65 | 152 |
| avs | lamelle, S3 | 9733 | 24.3 | 30.4 | 9002 | 20.1 | 38.8 | 167 |
| avs | lamelle, S3 + disk cache | 49300 | 2.11 | 2.51 | 7719 | 28.6 | 49.6 | 161 |
| avs | OpenSlide | 5512 | 2.07 | 2.20 | 4447 | 3.17 | 3.73 | 152 |
| avs-stack | **lamelle, local file** | 30390 | 0.55 | 0.65 | 20870 | 1.42 | 2.02 | 213 |
| avs-stack | lamelle, S3 | 6339 | 27.0 | 32.8 | 5428 | 29.4 | 35.2 | 197 |
| avs-stack | lamelle, S3 + disk cache | 47030 | 1.99 | 2.46 | 5238 | 30.3 | 33.9 | 185 |
| avs-stack | OpenSlide | 5518 | 2.07 | 2.20 | 3729 | 3.62 | 4.08 | 152 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| avs | **lamelle, local file** | 37350 | 0.40 | 0.76 | 26310 | 0.76 | 1.57 | 72.0 |
| avs | lamelle, S3 | 7330 | 30.1 | 31.0 | 4950 | 45.5 | 47.2 | 82.7 |
| avs | lamelle, S3 + disk cache | 33170 | 2.13 | 2.44 | 4921 | 42.7 | 43.8 | 82.1 |
| avs | OpenSlide | 1099 | 16.7 | 17.6 | 1088 | 16.8 | 19.1 | 81.5 |
| avs-stack | **lamelle, local file** | 36880 | 0.41 | 0.76 | 21090 | 1.32 | 1.89 | 72.8 |
| avs-stack | lamelle, S3 | 6301 | 32.1 | 33.1 | 5858 | 30.5 | 31.6 | 90.4 |
| avs-stack | lamelle, S3 + disk cache | 26840 | 2.44 | 3.14 | 5396 | 31.5 | 32.5 | 92.3 |
| avs-stack | OpenSlide | 1094 | 16.8 | 18.2 | 1080 | 17.0 | 19.4 | 81.4 |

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
    x-axis ["viewer lamelle 5783", "viewer lamelle S3 4028", "viewer lamelle S3 + disk cache 6380", "viewer OpenSlide 293", "random lamelle 11640", "random lamelle S3 8978", "random lamelle S3 + disk cache 12410", "random OpenSlide 373", "scan224@0.5 lamelle 17900", "scan224@0.5 lamelle S3 5610", "scan224@0.5 lamelle S3 + disk cache 16590", "scan224@0.5 OpenSlide 3240", "scan224@0.5 fastslide 4948", "scan512@4 lamelle 1083", "scan512@4 lamelle S3 953", "scan512@4 lamelle S3 + disk cache 792", "scan512@4 OpenSlide 80"]
    y-axis "tiles/s, linear scale" 0 --> 20000
    bar [5783, 0, 0, 0, 11640, 0, 0, 0, 17900, 0, 0, 0, 0, 1083, 0, 0, 0]
    bar [0, 4028, 0, 0, 0, 8978, 0, 0, 0, 5610, 0, 0, 0, 0, 953, 0, 0]
    bar [0, 0, 6380, 0, 0, 0, 12410, 0, 0, 0, 16590, 0, 0, 0, 0, 792, 0]
    bar [0, 0, 0, 293, 0, 0, 0, 373, 0, 0, 0, 3240, 0, 0, 0, 0, 80]
    bar [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4948, 0, 0, 0, 0]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| huron | **lamelle, local file** | 5783 | 26.8 | 38.5 | 5457 | 29.0 | 40.1 | 486 |
| huron | lamelle, S3 | 4028 | 54.6 | 74.7 | 3416 | 67.5 | 92.5 | 331 |
| huron | lamelle, S3 + disk cache | 6380 | 28.8 | 42.1 | 4839 | 39.8 | 52.0 | 319 |
| huron | OpenSlide | 293 | 210 | 305 | 288 | 282 | 437 | 493 |
| huron-raw | **lamelle, local file** | 9749 | 10.0 | 16.9 | 2537 | 72.9 | 248 | 708 |
| huron-raw | lamelle, S3 | 1818 | 121 | 196 | 1985 | 130 | 148 | 602 |
| huron-raw | lamelle, S3 + disk cache | 11400 | 15.3 | 22.1 | 1929 | 139 | 160 | 560 |
| huron-raw | OpenSlide | 317 | 181 | 274 | 311 | 220 | 324 | 499 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| huron | **lamelle, local file** | 11640 | 9.59 | 15.2 | 11150 | 10.1 | 15.8 | 354 |
| huron | lamelle, S3 | 8978 | 25.0 | 51.3 | 6788 | 31.1 | 70.5 | 311 |
| huron | lamelle, S3 + disk cache | 12410 | 17.6 | 25.6 | 9119 | 23.2 | 30.8 | 291 |
| huron | OpenSlide | 373 | 126 | 250 | 368 | 134 | 248 | 344 |
| huron-raw | **lamelle, local file** | 18580 | 5.51 | 11.7 | 4331 | 33.8 | 59.0 | 535 |
| huron-raw | lamelle, S3 | 4220 | 62.0 | 110 | 3963 | 67.4 | 108 | 546 |
| huron-raw | lamelle, S3 + disk cache | 19330 | 11.2 | 20.0 | 4022 | 65.0 | 118 | 524 |
| huron-raw | OpenSlide | 377 | 126 | 260 | 373 | 134 | 257 | 355 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| huron | **lamelle, local file** | 17900 | 0.30 | 0.38 | 10440 | 1.44 | 1.87 | 194 |
| huron | lamelle, S3 | 5610 | 29.5 | 34.8 | 5158 | 29.6 | 42.4 | 235 |
| huron | lamelle, S3 + disk cache | 16590 | 3.36 | 4.36 | 12300 | 4.61 | 5.85 | 218 |
| huron | OpenSlide | 3240 | 1.40 | 1.61 | 2653 | 2.96 | 3.27 | 195 |
| huron | fastslide | 4948 | 1.20 | 1.51 | 2620 | 3.00 | 3.49 | 153 |
| huron-raw | **lamelle, local file** | 65080 | 0.09 | 0.15 | 4901 | 1.69 | 1.95 | 306 |
| huron-raw | lamelle, S3 | 4435 | 38.6 | 43.0 | 3325 | 44.0 | 131 | 375 |
| huron-raw | lamelle, S3 + disk cache | 47080 | 1.07 | 1.25 | 3889 | 43.7 | 53.6 | 355 |
| huron-raw | OpenSlide | 4530 | 0.99 | 1.22 | 2191 | 3.11 | 3.53 | 196 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| huron | **lamelle, local file** | 1083 | 5.83 | 6.08 | 874 | 7.08 | 8.91 | 52.8 |
| huron | lamelle, S3 | 953 | 6.22 | 6.22 | 758 | 7.82 | 7.82 | 65.3 |
| huron | lamelle, S3 + disk cache | 792 | 7.48 | 7.48 | 556 | 10.7 | 10.7 | 92.2 |
| huron | OpenSlide | 80.3 | 74.6 | 78.0 | 60.7 | 102 | 104 | 59.5 |
| huron-raw | **lamelle, local file** | 5832 | 0.95 | 1.16 | 484 | 19.9 | 20.7 | 64.1 |
| huron-raw | lamelle, S3 | 151 | 39.8 | 39.8 | 122 | 49.0 | 49.0 | 91.2 |
| huron-raw | lamelle, S3 + disk cache | 1268 | 4.66 | 4.66 | 112 | 53.5 | 53.5 | 88.0 |
| huron-raw | OpenSlide | 88.3 | 68.0 | 70.4 | 56.0 | 108 | 109 | 60.4 |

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
    x-axis ["viewer lamelle 8697", "viewer lamelle S3 3814", "viewer lamelle S3 + disk cache 8897", "viewer OpenSlide 517", "random lamelle 9090", "random lamelle S3 3942", "random lamelle S3 + disk cache 8599", "random OpenSlide 577", "scan224@0.5 lamelle 23070", "scan224@0.5 lamelle S3 7306", "scan224@0.5 lamelle S3 + disk cache 23690", "scan224@0.5 OpenSlide 2828", "scan512@4 lamelle 9052", "scan512@4 lamelle S3 399", "scan512@4 lamelle S3 + disk cache 8481", "scan512@4 OpenSlide 269"]
    y-axis "tiles/s, linear scale" 0 --> 30000
    bar [8697, 0, 0, 0, 9090, 0, 0, 0, 23070, 0, 0, 0, 9052, 0, 0, 0]
    bar [0, 3814, 0, 0, 0, 3942, 0, 0, 0, 7306, 0, 0, 0, 399, 0, 0]
    bar [0, 0, 8897, 0, 0, 0, 8599, 0, 0, 0, 23690, 0, 0, 0, 8481, 0]
    bar [0, 0, 0, 517, 0, 0, 0, 577, 0, 0, 0, 2828, 0, 0, 0, 269]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| trestle | **lamelle, local file** | 8697 | 7.48 | 9.01 | 7784 | 8.43 | 11.0 | 1306 |
| trestle | lamelle, S3 | 3814 | 38.6 | 60.1 | 3351 | 44.0 | 54.9 | 1277 |
| trestle | lamelle, S3 + disk cache | 8897 | 8.61 | 10.9 | 3216 | 47.5 | 61.5 | 1262 |
| trestle | OpenSlide | 517 | 117 | 160 | 504 | 126 | 173 | 1254 |
| trestle-cmu3 | **lamelle, local file** | 8685 | 7.73 | 9.42 | 7759 | 9.00 | 11.9 | 1423 |
| trestle-cmu3 | lamelle, S3 | 3488 | 46.0 | 73.6 | 3056 | 50.5 | 73.3 | 1506 |
| trestle-cmu3 | lamelle, S3 + disk cache | 8873 | 9.09 | 11.3 | 3209 | 47.0 | 67.2 | 1491 |
| trestle-cmu3 | OpenSlide | 441 | 152 | 209 | 431 | 161 | 207 | 1456 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| trestle | **lamelle, local file** | 9090 | 5.68 | 7.56 | 8358 | 6.33 | 8.53 | 769 |
| trestle | lamelle, S3 | 3942 | 51.2 | 99.8 | 3415 | 47.0 | 92.2 | 914 |
| trestle | lamelle, S3 + disk cache | 8599 | 12.5 | 16.1 | 3268 | 44.5 | 113 | 894 |
| trestle | OpenSlide | 577 | 75.8 | 79.5 | 564 | 75.8 | 101 | 979 |
| trestle-cmu3 | **lamelle, local file** | 8536 | 5.47 | 7.36 | 7782 | 6.22 | 8.19 | 906 |
| trestle-cmu3 | lamelle, S3 | 3403 | 55.5 | 103 | 2920 | 49.6 | 103 | 1085 |
| trestle-cmu3 | lamelle, S3 + disk cache | 8002 | 11.9 | 14.7 | 2850 | 49.8 | 122 | 1063 |
| trestle-cmu3 | OpenSlide | 419 | 76.8 | 87.2 | 413 | 92.5 | 128 | 1109 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| trestle | **lamelle, local file** | 23070 | 0.38 | 0.59 | 12030 | 1.41 | 1.71 | 290 |
| trestle | lamelle, S3 | 7306 | 27.1 | 33.9 | 6794 | 24.5 | 33.6 | 329 |
| trestle | lamelle, S3 + disk cache | 23690 | 2.79 | 3.35 | 6327 | 29.2 | 37.6 | 326 |
| trestle | OpenSlide | 2828 | 2.09 | 2.56 | 2413 | 3.29 | 4.44 | 337 |
| trestle-cmu3 | **lamelle, local file** | 19430 | 0.48 | 0.68 | 9320 | 1.66 | 2.01 | 293 |
| trestle-cmu3 | lamelle, S3 | 6315 | 25.8 | 36.0 | 5897 | 28.5 | 40.9 | 346 |
| trestle-cmu3 | lamelle, S3 + disk cache | 20720 | 3.08 | 3.99 | 5727 | 33.0 | 40.0 | 340 |
| trestle-cmu3 | OpenSlide | 2630 | 2.25 | 2.83 | 2198 | 3.65 | 5.49 | 338 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| trestle | **lamelle, local file** | 9052 | 0.61 | 0.77 | 2419 | 2.46 | 3.62 | 100 |
| trestle | lamelle, S3 | 399 | 177 | 178 | 505 | 81.6 | 81.8 | 273 |
| trestle | lamelle, S3 + disk cache | 8481 | 5.62 | 6.54 | 482 | 86.3 | 86.5 | 258 |
| trestle | OpenSlide | 269 | 17.5 | 19.8 | 210 | 23.0 | 24.4 | 97.7 |
| trestle-cmu3 | **lamelle, local file** | 9318 | 0.62 | 0.81 | 2296 | 2.83 | 4.15 | 191 |
| trestle-cmu3 | lamelle, S3 | 664 | 63.8 | 78.0 | 683 | 76.8 | 78.3 | 404 |
| trestle-cmu3 | lamelle, S3 + disk cache | 8813 | 5.62 | 6.77 | 602 | 87.3 | 91.1 | 383 |
| trestle-cmu3 | OpenSlide | 256 | 17.7 | 20.0 | 201 | 22.8 | 23.8 | 160 |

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
    x-axis ["viewer lamelle 15360", "viewer lamelle S3 1409", "viewer lamelle S3 + disk cache 12890", "viewer OpenSlide 681", "random lamelle 6912", "random lamelle S3 1179", "random lamelle S3 + disk cache 5080", "random OpenSlide 178", "scan224@0.5 lamelle 43150", "scan224@0.5 lamelle S3 3600", "scan224@0.5 lamelle S3 + disk cache 61660", "scan224@0.5 OpenSlide 5402", "scan512@4 lamelle 19230", "scan512@4 lamelle S3 449", "scan512@4 lamelle S3 + disk cache 6916", "scan512@4 OpenSlide 600"]
    y-axis "tiles/s, linear scale" 0 --> 80000
    bar [15360, 0, 0, 0, 6912, 0, 0, 0, 43150, 0, 0, 0, 19230, 0, 0, 0]
    bar [0, 1409, 0, 0, 0, 1179, 0, 0, 0, 3600, 0, 0, 0, 449, 0, 0]
    bar [0, 0, 12890, 0, 0, 0, 5080, 0, 0, 0, 61660, 0, 0, 0, 6916, 0]
    bar [0, 0, 0, 681, 0, 0, 0, 178, 0, 0, 0, 5402, 0, 0, 0, 600]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| czi | **lamelle, local file** | 15360 | 7.45 | 13.2 | 1600 | 91.3 | 277 | 1437 |
| czi | lamelle, S3 | 1409 | 152 | 162 | 1247 | 129 | 165 | 926 |
| czi | lamelle, S3 + disk cache | 12890 | 12.6 | 18.9 | 1321 | 122 | 169 | 930 |
| czi | OpenSlide | 681 | 110 | 168 | 600 | 172 | 317 | 1710 |
| czi-zstd0 | **lamelle, local file** | 9268 | 5.54 | 6.99 | 6227 | 9.06 | 10.7 | 117 |
| czi-zstd0 | lamelle, S3 | 9299 | 5.01 | 5.06 | 5130 | 8.98 | 9.05 | 45.0 |
| czi-zstd0 | lamelle, S3 + disk cache | 8217 | 5.66 | 5.73 | 5007 | 9.23 | 9.35 | 46.0 |
| czi-zstd0 | OpenSlide | 1160 | 36.7 | 45.9 | 330 | 146 | 176 | 372 |
| czi-zstd1 | **lamelle, local file** | 11040 | 4.59 | 7.17 | 6982 | 9.34 | 10.1 | 129 |
| czi-zstd1 | lamelle, S3 | 7737 | 6.06 | 6.09 | 5256 | 8.79 | 8.91 | 52.0 |
| czi-zstd1 | lamelle, S3 + disk cache | 7251 | 6.46 | 6.50 | 5204 | 8.87 | 8.90 | 52.7 |
| czi-zstd1 | OpenSlide | 1121 | 39.2 | 45.4 | 351 | 134 | 158 | 328 |
| czi-jxr | **lamelle, local file** | 2097 | 78.5 | 126 | 1992 | 79.1 | 132 | 906 |
| czi-jxr | lamelle, S3 | 1772 | 81.0 | 132 | 1568 | 86.5 | 152 | 876 |
| czi-jxr | lamelle, S3 + disk cache | 2262 | 77.2 | 118 | 1552 | 95.1 | 146 | 854 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| czi | **lamelle, local file** | 6912 | 14.1 | 24.4 | 775 | 141 | 386 | 2064 |
| czi | lamelle, S3 | 1179 | 161 | 347 | 1196 | 165 | 335 | 1290 |
| czi | lamelle, S3 + disk cache | 5080 | 36.5 | 48.5 | 1224 | 162 | 285 | 1294 |
| czi | OpenSlide | 178 | 241 | 271 | 174 | 241 | 270 | 1669 |
| czi-zstd0 | **lamelle, local file** | 45630 | 0.10 | 13.3 | 41630 | 0.10 | 15.4 | 96.7 |
| czi-zstd0 | lamelle, S3 | 44790 | 0.16 | 22.0 | 35420 | 0.21 | 27.7 | 52.3 |
| czi-zstd0 | lamelle, S3 + disk cache | 41600 | 0.20 | 23.7 | 35000 | 0.20 | 28.0 | 53.8 |
| czi-zstd0 | OpenSlide | 384 | 71.6 | 83.7 | 381 | 71.6 | 102 | 163 |
| czi-zstd1 | **lamelle, local file** | 48290 | 0.09 | 12.5 | 43540 | 0.09 | 13.4 | 106 |
| czi-zstd1 | lamelle, S3 | 43500 | 0.17 | 22.7 | 36450 | 0.22 | 27.0 | 58.9 |
| czi-zstd1 | lamelle, S3 + disk cache | 41280 | 0.20 | 23.9 | 36040 | 0.22 | 27.2 | 59.2 |
| czi-zstd1 | OpenSlide | 387 | 71.5 | 75.7 | 382 | 71.5 | 93.0 | 205 |
| czi-jxr | **lamelle, local file** | 1184 | 88.8 | 146 | 1142 | 91.2 | 151 | 1068 |
| czi-jxr | lamelle, S3 | 1127 | 170 | 220 | 1012 | 189 | 243 | 1026 |
| czi-jxr | lamelle, S3 + disk cache | 1225 | 160 | 214 | 1017 | 187 | 241 | 996 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| czi | **lamelle, local file** | 43150 | 0.54 | 0.60 | 8519 | 2.50 | 11.2 | 278 |
| czi | lamelle, S3 | 3600 | 39.0 | 46.7 | 3123 | 45.5 | 55.0 | 247 |
| czi | lamelle, S3 + disk cache | 61660 | 2.29 | 2.92 | 3143 | 44.3 | 59.0 | 237 |
| czi | OpenSlide | 5402 | 1.86 | 3.52 | 1534 | 15.7 | 17.7 | 233 |
| czi-zstd0 | **lamelle, local file** | 4355 | 3.98 | 4.33 | 2918 | 6.11 | 7.90 | 45.1 |
| czi-zstd0 | lamelle, S3 | 4075 | 4.31 | 4.31 | 2080 | 8.48 | 8.48 | 42.5 |
| czi-zstd0 | lamelle, S3 + disk cache | 3464 | 5.07 | 5.07 | 2098 | 8.43 | 8.43 | 43.1 |
| czi-zstd0 | OpenSlide | 1150 | 11.6 | 14.1 | 886 | 18.3 | 19.5 | 59.6 |
| czi-zstd1 | **lamelle, local file** | 5675 | 3.12 | 3.42 | 3345 | 5.21 | 8.67 | 65.3 |
| czi-zstd1 | lamelle, S3 | 3495 | 5.03 | 5.03 | 2157 | 8.16 | 8.16 | 48.9 |
| czi-zstd1 | lamelle, S3 + disk cache | 3049 | 5.79 | 5.79 | 2195 | 8.04 | 8.04 | 49.9 |
| czi-zstd1 | OpenSlide | 1331 | 10.1 | 10.8 | 959 | 16.7 | 17.9 | 77.0 |
| czi-jxr | **lamelle, local file** | 6095 | 5.51 | 10.9 | 5736 | 6.25 | 10.8 | 180 |
| czi-jxr | lamelle, S3 | 6793 | 31.1 | 39.4 | 5767 | 33.7 | 48.3 | 163 |
| czi-jxr | lamelle, S3 + disk cache | 12590 | 11.9 | 14.3 | 4426 | 43.7 | 63.1 | 160 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| czi | **lamelle, local file** | 19230 | 0.36 | 0.41 | 3065 | 2.58 | 2.81 | 35.0 |
| czi | lamelle, S3 | 449 | 31.1 | 31.1 | 347 | 39.9 | 39.9 | 53.0 |
| czi | lamelle, S3 + disk cache | 6916 | 1.88 | 1.88 | 326 | 42.6 | 42.6 | 55.1 |
| czi | OpenSlide | 600 | 16.1 | 17.4 | 383 | 23.9 | 25.6 | 48.9 |
| czi-zstd0 | **lamelle, local file** | 1456 | 4.24 | 5.96 | 969 | 6.51 | 9.38 | 46.2 |
| czi-zstd0 | lamelle, S3 | 1267 | 4.66 | 4.66 | 662 | 8.96 | 8.96 | 44.0 |
| czi-zstd0 | lamelle, S3 + disk cache | 1064 | 5.57 | 5.57 | 666 | 8.89 | 8.89 | 45.1 |
| czi-zstd0 | OpenSlide | 374 | 15.3 | 24.8 | 285 | 22.1 | 24.2 | 63.1 |
| czi-zstd1 | **lamelle, local file** | 1933 | 3.36 | 5.75 | 1109 | 6.79 | 8.97 | 65.7 |
| czi-zstd1 | lamelle, S3 | 1108 | 5.35 | 5.35 | 705 | 8.41 | 8.41 | 51.0 |
| czi-zstd1 | lamelle, S3 + disk cache | 969 | 6.11 | 6.11 | 703 | 8.42 | 8.42 | 51.9 |
| czi-zstd1 | OpenSlide | 426 | 13.6 | 17.3 | 309 | 20.3 | 21.6 | 80.5 |
| czi-jxr | **lamelle, local file** | 1495 | 4.78 | 4.92 | 1112 | 6.56 | 7.47 | 38.8 |
| czi-jxr | lamelle, S3 | 413 | 33.7 | 33.7 | 321 | 43.2 | 43.2 | 50.9 |
| czi-jxr | lamelle, S3 + disk cache | 2406 | 5.66 | 5.66 | 314 | 44.1 | 44.1 | 51.9 |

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
    x-axis ["viewer lamelle 2530", "viewer lamelle S3 1691", "viewer lamelle S3 + disk cache 2775", "random lamelle 2851", "random lamelle S3 1762", "random lamelle S3 + disk cache 2887", "scan224@0.5 lamelle 10260", "scan224@0.5 lamelle S3 7469", "scan224@0.5 lamelle S3 + disk cache 13930", "scan512@4 lamelle 851", "scan512@4 lamelle S3 582", "scan512@4 lamelle S3 + disk cache 828"]
    y-axis "tiles/s, linear scale" 0 --> 15000
    bar [2530, 0, 0, 2851, 0, 0, 10260, 0, 0, 851, 0, 0]
    bar [0, 1691, 0, 0, 1762, 0, 0, 7469, 0, 0, 582, 0]
    bar [0, 0, 2775, 0, 0, 2887, 0, 0, 13930, 0, 0, 828]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ome | **lamelle, local file** | 2530 | 36.4 | 67.7 | 2361 | 40.4 | 70.2 | 1536 |
| ome | lamelle, S3 | 1691 | 69.1 | 98.4 | 1583 | 68.3 | 98.9 | 1640 |
| ome | lamelle, S3 + disk cache | 2775 | 35.5 | 51.0 | 1624 | 74.0 | 100 | 1700 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ome | **lamelle, local file** | 2851 | 20.0 | 35.5 | 2636 | 21.7 | 37.0 | 941 |
| ome | lamelle, S3 | 1762 | 67.0 | 105 | 1556 | 72.8 | 119 | 1279 |
| ome | lamelle, S3 + disk cache | 2887 | 37.5 | 61.4 | 1428 | 79.0 | 111 | 1279 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ome | **lamelle, local file** | 10260 | 1.44 | 2.33 | 9904 | 1.77 | 2.83 | 340 |
| ome | lamelle, S3 | 7469 | 24.2 | 38.4 | 6175 | 25.2 | 49.0 | 333 |
| ome | lamelle, S3 + disk cache | 13930 | 5.61 | 11.5 | 5422 | 27.4 | 50.1 | 324 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ome | **lamelle, local file** | 851 | 8.27 | 11.4 | 758 | 9.77 | 12.4 | 440 |
| ome | lamelle, S3 | 582 | 78.5 | 87.8 | 472 | 102 | 106 | 456 |
| ome | lamelle, S3 + disk cache | 828 | 44.0 | 44.7 | 460 | 110 | 113 | 464 |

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
    x-axis ["viewer lamelle 2591", "viewer lamelle S3 1123", "viewer lamelle S3 + disk cache 3667", "viewer fastslide 1979", "random lamelle 11340", "random lamelle S3 7140", "random lamelle S3 + disk cache 11720", "scan224@0.5 lamelle 8253", "scan224@0.5 lamelle S3 2478", "scan224@0.5 lamelle S3 + disk cache 8288", "scan224@0.5 fastslide 5010", "scan512@4 lamelle 1088", "scan512@4 lamelle S3 581", "scan512@4 lamelle S3 + disk cache 316"]
    y-axis "tiles/s, linear scale" 0 --> 15000
    bar [2591, 0, 0, 0, 11340, 0, 0, 8253, 0, 0, 0, 1088, 0, 0]
    bar [0, 1123, 0, 0, 0, 7140, 0, 0, 2478, 0, 0, 0, 581, 0]
    bar [0, 0, 3667, 0, 0, 0, 11720, 0, 0, 8288, 0, 0, 0, 316]
    bar [0, 0, 0, 1979, 0, 0, 0, 0, 0, 0, 5010, 0, 0, 0]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| tiff-strips | **lamelle, local file** | 2591 | 30.2 | 37.1 | 2470 | 34.0 | 44.2 | 306 |
| tiff-strips | lamelle, S3 | 1123 | 59.4 | 65.8 | 1040 | 75.4 | 82.5 | 236 |
| tiff-strips | lamelle, S3 + disk cache | 3667 | 23.0 | 27.2 | 2149 | 40.2 | 40.5 | 203 |
| tiff-strips | fastslide | 1979 | 35.4 | 45.4 | 1093 | 81.2 | 90.5 | 180 |
| tiff-strip-deflate | **lamelle, local file** | 1807 | 144 | 158 | 1765 | 148 | 163 | 380 |
| tiff-strip-deflate | lamelle, S3 | 1333 | 216 | 230 | 1259 | 229 | 245 | 255 |
| tiff-strip-deflate | lamelle, S3 + disk cache | 1967 | 139 | 151 | 1239 | 234 | 249 | 246 |
| tiff-strip-deflate | fastslide | 968 | 263 | 293 | 754 | 352 | 428 | 1318 |
| tiff-strip-lzw | **lamelle, local file** | 1773 | 142 | 161 | 1756 | 146 | 165 | 398 |
| tiff-strip-lzw | lamelle, S3 | 1280 | 225 | 238 | 1172 | 249 | 264 | 278 |
| tiff-strip-lzw | lamelle, S3 + disk cache | 1920 | 140 | 155 | 1142 | 253 | 272 | 261 |
| tiff-strip-lzw | fastslide | 674 | 432 | 512 | 562 | 525 | 594 | 1219 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| tiff-strips | **lamelle, local file** | 11340 | 8.12 | 35.2 | 10840 | 8.04 | 37.3 | 260 |
| tiff-strips | lamelle, S3 | 7140 | 42.8 | 84.9 | 6353 | 39.8 | 104 | 247 |
| tiff-strips | lamelle, S3 + disk cache | 11720 | 22.4 | 41.9 | 8635 | 27.8 | 63.1 | 221 |
| tiff-strip-deflate | **lamelle, local file** | 375 | 82.8 | 194 | 368 | 84.6 | 221 | 1498 |
| tiff-strip-deflate | lamelle, S3 | 374 | 18.8 | 2627 | 369 | 19.2 | 2676 | 587 |
| tiff-strip-deflate | lamelle, S3 + disk cache | 379 | 18.9 | 2605 | 364 | 18.8 | 2718 | 638 |
| tiff-strip-deflate | fastslide | 96.3 | 349 | 397 | 94.6 | 352 | 433 | 1863 |
| tiff-strip-lzw | **lamelle, local file** | 354 | 83.7 | 196 | 348 | 86.6 | 220 | 1486 |
| tiff-strip-lzw | lamelle, S3 | 354 | 20.0 | 2788 | 352 | 20.0 | 2804 | 583 |
| tiff-strip-lzw | lamelle, S3 + disk cache | 359 | 20.2 | 2752 | 341 | 20.4 | 2902 | 551 |
| tiff-strip-lzw | fastslide | 93.9 | 344 | 387 | 93.0 | 342 | 397 | 1760 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| tiff-strips | **lamelle, local file** | 8253 | 4.71 | 7.45 | 6988 | 5.63 | 9.75 | 68.7 |
| tiff-strips | lamelle, S3 | 2478 | 49.1 | 50.6 | 2203 | 55.5 | 56.8 | 82.1 |
| tiff-strips | lamelle, S3 + disk cache | 8288 | 14.7 | 15.0 | 2310 | 52.5 | 54.1 | 100 |
| tiff-strips | fastslide | 5010 | 7.45 | 10.8 | 2607 | 16.6 | 21.4 | 45.4 |
| tiff-strip-deflate | **lamelle, local file** | 527 | 105 | 131 | 513 | 108 | 135 | 133 |
| tiff-strip-deflate | lamelle, S3 | 643 | 195 | 196 | 580 | 217 | 217 | 200 |
| tiff-strip-deflate | lamelle, S3 + disk cache | 953 | 132 | 132 | 586 | 214 | 214 | 234 |
| tiff-strip-deflate | fastslide | 304 | 192 | 219 | 233 | 246 | 290 | 326 |
| tiff-strip-lzw | **lamelle, local file** | 547 | 111 | 116 | 534 | 114 | 120 | 143 |
| tiff-strip-lzw | lamelle, S3 | 609 | 206 | 207 | 542 | 232 | 232 | 233 |
| tiff-strip-lzw | lamelle, S3 + disk cache | 1038 | 121 | 121 | 554 | 226 | 227 | 247 |
| tiff-strip-lzw | fastslide | 395 | 150 | 163 | 311 | 191 | 208 | 288 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| tiff-strips | **lamelle, local file** | 1088 | 1.07 | 1.27 | 744 | 1.72 | 2.06 | 27.9 |
| tiff-strips | lamelle, S3 | 581 | 1.67 | 1.67 | 498 | 1.92 | 1.92 | 41.1 |
| tiff-strips | lamelle, S3 + disk cache | 316 | 3.10 | 3.10 | 437 | 2.21 | 2.21 | 71.5 |
| tiff-strip-deflate | **lamelle, local file** | 7.03 | 169 | 169 | 6.68 | 175 | 175 | 197 |
| tiff-strip-deflate | lamelle, S3 | 4.37 | 229 | 229 | 3.54 | 282 | 282 | 267 |
| tiff-strip-deflate | lamelle, S3 + disk cache | 7.12 | 140 | 140 | 3.52 | 284 | 284 | 264 |
| tiff-strip-deflate | fastslide | 3.85 | 266 | 266 | 2.92 | 363 | 363 | 475 |
| tiff-strip-lzw | **lamelle, local file** | 7.63 | 155 | 155 | 7.04 | 166 | 166 | 277 |
| tiff-strip-lzw | lamelle, S3 | 4.47 | 224 | 224 | 3.60 | 278 | 278 | 294 |
| tiff-strip-lzw | lamelle, S3 + disk cache | 7.75 | 129 | 129 | 3.63 | 275 | 275 | 287 |
| tiff-strip-lzw | fastslide | 4.75 | 219 | 219 | 3.79 | 278 | 278 | 309 |

¹ Not comparable: fastslide reads another image than lamelle there (or pixels that cannot be compared), so the cell is not timed and is left out of every ratio ([the same-image check](#how-we-benchmark)).

- tiff-strips (random, scan512@4): fastslide lists the file's separate 500 x 300 and 250 x 250 images as levels 4 and 5 and reads them where lamelle reads its 750 x 500 last level.

## Where lamelle is slower

Every cell where lamelle on local files reads fewer tiles per second than OpenSlide or fastslide. [ROADMAP.md](ROADMAP.md) says why and what we plan.

<!-- tables.py: behind -->
| slide | read | scenario | pass | threads | lamelle 0.4.1 | other | other tiles/s | lamelle ÷ other |
|---|---|---|---|--:|--:|---|--:|--:|
| vmu | read_region | scan512@4 | cold | 1 | 509 | OpenSlide | 638 | 0.80 |
| vmu | read_region | scan512@4 | cold | 4 | 547 | OpenSlide | 585 | 0.93 |
| vmu-fract | read_region | scan512@4 | cold | 1 | 469 | OpenSlide | 568 | 0.83 |
| vmu-fract | read_region | scan512@4 | cold | 4 | 474 | OpenSlide | 497 | 0.95 |

Peak memory is not always lower: on local files, lamelle's is above OpenSlide's in 133 of 320 cells (up to 1.77 times, on vmu-fract) and above fastslide's in 111 of 188 cells (up to 2.14 times, on mrxs).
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
| Libraries | OpenSlide 4.0.1, fastslide and lamelle, each with a tile cache of 1 GiB and as many threads as the run: 1 or 4, on as many cores. fastslide is 0.8.7, built from its release tag, in the runs of 0.3.0, 0.4.0 and 0.4.1, and 0.8.6 in the others |
| Reads at once | local files: `viewer` 48, `random` 16, the scans as many as threads; S3: `viewer` 48, `random` and the scans 32 |
| Cold | local files: the slide is dropped from the page cache before each repetition of the workload; S3: the first pass, with an empty disk cache |
| Warm | local files: the slide is in the page cache; S3: the second pass, where the disk cache holds what the first one fetched. Its files are still in the page cache, so the disk is not read |
| Numbers | 0.4.0 and 0.4.1: the median of 6 rounds. 0.3.0 and a781fe5: the median of 6 rounds or more. 9047c8f: the median of 3 rounds, and of 9 on S3 for four slides. 0.1.0, 0.2.0 and 195372f: the median of 3 repetitions |

To know when comparing versions:

- 0.4.0 and 0.4.1 were measured in one run. 0.3.0 and a781fe5, the code of 0.4.0 before its last changes, were
  measured in another, three days before, and 9047c8f, a later commit before 0.4.0, between the two. The three
  runs used the same type of machine, CPU, kernel, disk settings, CI image and build flags ([How we
  measured](#how-we-measured)), but not the same physical machines.
- The run of 0.4.1 made exactly the reads of the run of a781fe5, with the same OpenSlide and fastslide. Between
  the two runs, the median cell of these libraries moved by 0.2 % or less, but single cells by up to 13 % warm
  and 18 % cold. So compare two versions inside one run when you can.
- 0.1.0, 0.2.0 and 195372f were measured before, with 3 repetitions and without the alignment flag: small
  differences between them and the others say little.
- 0.1.0 was measured with the C decoders (libjpeg-turbo, OpenJPEG), as its benchmark chose them. Later
  versions use lamelle's default decoders.
- Each version ran in a benchmark program built from its own source, without fastslide for lamelle.
- 195372f read ten slides on another machine of the same type: `philips`, `avs-stack`, `vmu-odd`,
  `isyntax`, `isyntax-v2`, `czi-zstd1`, `czi-jxr`, `tiff-strips`, `ome` and `huron-raw`.
<!-- tables.py: drift -->
- The libraries lamelle is compared with did not read at quite the same speed in the runs made at other times. Against the run of 0.4.1, geometric mean of tiles/s: 0.1.0: OpenSlide -0.9 %, fastslide -1.6 %; 0.2.0: OpenSlide -0.9 %, fastslide -1.5 %; 195372f: OpenSlide -1.1 %, fastslide -3.2 %; 0.3.0: OpenSlide -0.1 %, fastslide -1.0 %; a781fe5: OpenSlide -0.1 %, fastslide -1.0 %; 9047c8f: OpenSlide +0.2 %, fastslide +0.0 %.
<!-- tables.py: end -->
- BIF: since 0.4.0, lamelle places the slide's image tiles differently (a fix for the seams between them), so pixels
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
