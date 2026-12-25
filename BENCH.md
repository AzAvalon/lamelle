# Benchmarks

How fast lamelle 0.1.0 reads slides, against [OpenSlide](https://openslide.org/) 4.0.1 and
[fastslide](https://github.com/NKI-AI/fastslide) 0.8.6, on every format both read. lamelle reads
each slide from a local file and from S3; OpenSlide and fastslide read local files only.

The full table, one line per measured cell, is
[bench/results/0.1.0/cells.tsv](bench/results/0.1.0/cells.tsv). These numbers come from one
run on dedicated AWS x86 machines and are the reference this page keeps: GitHub's shared runners,
where the benchmark now runs ([How we benchmark](#how-we-benchmark)), are noisier and are never
compared with them. Their results stay in each run's job summary and artifacts.

## How we measured

The run is `make bench-compare` ([How we benchmark](#how-we-benchmark)) on AWS instead of
GitHub's runners.

- **Machine:** one AWS m6a.2xlarge node (AMD EPYC 7R13) per family of formats, one test pod per
  node. The benchmark gets 4 dedicated cores. Slides sit on a gp3 volume (local file) or in an S3
  bucket in the same region.
- **Build:** lamelle at commit afbd1e3, release profile, `target-cpu=x86-64-v3`, Rust 1.99, in
  the CI image of [base-images](https://github.com/AzAvalon/base-images) with OpenSlide 4.0.1
  and fastslide 0.8.6 (the build of the change released as its 0.5.0).
- **Libraries:** the same 1 GiB tile cache and the same number of decode threads for all three,
  jemalloc for every allocation. Each measurement (library, slide, scenario, thread count) runs
  in its own process, and the order of the libraries changes at every repetition.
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
  drops the slide's file from the page cache before every repetition of the workload, so every
  byte comes from the volume; *warm* runs with the file in the page cache. From S3 a pass reads
  the workload once: *cold* is the first pass of the process (with an empty disk cache), *warm*
  the second (the disk cache holds what the cold pass fetched).
- **Storage and API:** *local file* reads the slide on the node's volume: lamelle, OpenSlide and
  fastslide, with the blocking `read_region`. *S3* is lamelle alone, reading the slide in place
  from the bucket with its async API (4 runtime threads, as many reads in flight as the blocking
  run). *S3 + disk cache* is the same with lamelle's disk cache, which keeps the fetched bytes.
  Each storage is read with the API it is used with: a read from a local file blocks for
  microseconds, one from object storage waits on the network, where async frees the caller's
  threads.
- **Slides:** the OpenSlide test slides of each format, plus public or synthetic slides for the
  formats OpenSlide does not read (iSyntax, VSI, OME-TIFF, strip TIFF, CZI with JPEG XR), every
  one read from the local volume and from the bucket. fastslide 0.8.6 does not open the ARGOS,
  Leica SCN, VMS and VMU slides.
- **Numbers:** tiles per second (higher is better), latency per read at the 95th and 99th
  percentile (lower is better), and peak resident memory of the process. Each number is the
  median of 3 repetitions.
- **Not comparable:** before OpenSlide or fastslide is timed on a cell, the same-image check
  makes sure it reads the same image as lamelle. Every planned read must read a level of the same
  size as lamelle's (sides within 1 %), and the pixels of 6 reads (more, up to 64, until one shows
  detail) must be close to lamelle's: 16 px block means at most 8 apart on average, at their best
  alignment (within 32 px, widened by up to 128 px for levels of slightly different sizes). A
  cell that fails is not timed, shows as not comparable with its reason, and is left out of every
  ratio. In this run only fastslide fails it, on 148 cells (the reasons are under each format).
  This is the check at commit afbd1e3; the one in the repository now also lets a level of the same
  index but another size pass on its pixels.
- Pixels are tested apart from these runs: lamelle against OpenSlide, and against stored
  references for the formats OpenSlide does not read ([bench/README.md](bench/README.md)).

The charts use a linear scale: scans of small tiles reach tens of thousands of tiles per second,
so short bars on the same chart are easier to read in the table under it.

## Summary

Throughput of lamelle on local files against each library, over every cell both measured (every slide and scenario; 1 and 4 threads; warm and cold). A cell is won when lamelle reads at least as many tiles per second. 148 cells against fastslide are left out as not comparable: there fastslide reads another image or another level than lamelle, or returns pixels the check cannot compare with lamelle's (CZI 64, Huron 28, OME-TIFF 16, strip TIFF 8, Trestle 32; the reason under each format).

| lamelle against | cells | won | lost | geometric mean of the speed-up |
|---|--:|--:|--:|--:|
| OpenSlide and fastslide | 508 | 504 | 4 | 5.39× |
| OpenSlide | 320 | 316 | 4 | 8.59× |
| fastslide | 188 | 188 | 0 | 2.43× |
| OpenSlide, warm, 4 threads | 80 | 80 | 0 | 8.22× |
| fastslide, warm, 4 threads | 47 | 47 | 0 | 2.23× |
| OpenSlide, cold, 4 threads | 80 | 78 | 2 | 7.44× |
| fastslide, cold, 4 threads | 47 | 47 | 0 | 2.73× |

lamelle reading the slide from S3 with the async API, against the blocking reads of the local file (geometric mean of tiles/s, S3 ÷ local file, over every slide, scenario and thread count):

| storage | warm | cold |
|---|--:|--:|
| lamelle, S3 | 0.30 (224 cells) | 0.42 (224 cells) |
| lamelle, S3 + disk cache | 0.81 (224 cells) | 0.49 (224 cells) |

## Network: the sandbox and GitHub's runners

lamelle reads a slide from S3 slower than from a local file, by how much the network allows. On
the sandbox, where the node and the bucket are in the same AWS region, an S3 read keeps about half
of the tiles per second of the same read from a local file. On GitHub's shared runners, which reach
the bucket across the internet, it keeps about a fifth. Median over the slides of S3 tiles/s
divided by local-file tiles/s, lamelle, 4 threads, the S3 run without disk cache:

| scenario | sandbox x86-64 | sandbox arm64 | GitHub runner |
|---|--:|--:|--:|
| viewer, cold | 0.61 | 0.61 | 0.27 |
| viewer, warm | 0.47 | 0.49 | 0.18 |
| random, cold | 0.62 | 0.72 | 0.27 |
| random, warm | 0.53 | 0.58 | 0.18 |

For example, svs in the `viewer` scenario, warm, 4 threads, reads 2,713 tiles/s from S3 on the
sandbox and 842 on a GitHub runner (3,533 and 2,335 from a local file); iSyntax 1,552 against 350.
GitHub's local-file numbers are of the same order as the sandbox's, so the gap comes from the
network, not the CPU. The same ratio on Graviton3 and on the x86-64 nodes points the same way.
So the S3 numbers of a run on GitHub's runners measure the link between the runner and the bucket
as much as lamelle, and are never compared with these; use the sandbox for any S3 figure.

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
    x-axis ["viewer lamelle 2258", "viewer lamelle S3 2014", "viewer lamelle S3 + disk cache 2488", "viewer OpenSlide 151", "viewer fastslide 1451", "random lamelle 2613", "random lamelle S3 1795", "random lamelle S3 + disk cache 2673", "random OpenSlide 147", "random fastslide 1613", "scan224@0.5 lamelle 29104", "scan224@0.5 lamelle S3 6628", "scan224@0.5 lamelle S3 + disk cache 18598", "scan224@0.5 OpenSlide 3813", "scan224@0.5 fastslide 11392", "scan512@4 lamelle 738", "scan512@4 lamelle S3 515", "scan512@4 lamelle S3 + disk cache 786", "scan512@4 OpenSlide 61", "scan512@4 fastslide 601"]
    y-axis "tiles/s, linear scale" 0 --> 30000
    bar [2258, 0, 0, 0, 0, 2613, 0, 0, 0, 0, 29104, 0, 0, 0, 0, 738, 0, 0, 0, 0]
    bar [0, 2014, 0, 0, 0, 0, 1795, 0, 0, 0, 0, 6628, 0, 0, 0, 0, 515, 0, 0, 0]
    bar [0, 0, 2488, 0, 0, 0, 0, 2673, 0, 0, 0, 0, 18598, 0, 0, 0, 0, 786, 0, 0]
    bar [0, 0, 0, 151, 0, 0, 0, 0, 147, 0, 0, 0, 0, 3813, 0, 0, 0, 0, 61, 0]
    bar [0, 0, 0, 0, 1451, 0, 0, 0, 0, 1613, 0, 0, 0, 0, 11392, 0, 0, 0, 0, 601]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| svs | **lamelle, local file** | 2258 | 42.3 | 64.8 | 2096 | 47.6 | 70.6 | 1412 |
| svs | lamelle, S3 | 2014 | 56.5 | 85.5 | 1743 | 67.0 | 106 | 1554 |
| svs | lamelle, S3 + disk cache | 2488 | 39.8 | 59.8 | 1742 | 64.8 | 107 | 1522 |
| svs | OpenSlide | 151 | 658 | 842 | 149 | 639 | 978 | 1774 |
| svs | fastslide | 1451 | 46.4 | 57.9 | 968 | 77.0 | 128 | 1297 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| svs | **lamelle, local file** | 2613 | 21.2 | 27.9 | 2424 | 22.7 | 30.9 | 1016 |
| svs | lamelle, S3 | 1795 | 44.1 | 59.7 | 1484 | 49.4 | 84.9 | 1253 |
| svs | lamelle, S3 + disk cache | 2673 | 21.5 | 26.3 | 1433 | 51.0 | 85.3 | 1211 |
| svs | OpenSlide | 147 | 276 | 319 | 144 | 272 | 335 | 1086 |
| svs | fastslide | 1613 | 16.8 | 21.5 | 854 | 40.2 | 59.0 | 861 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| svs | **lamelle, local file** | 29104 | 0.26 | 0.31 | 22095 | 0.45 | 1.00 | 202 |
| svs | lamelle, S3 | 6628 | 0.38 | 17.0 | 5649 | 0.58 | 17.2 | 234 |
| svs | lamelle, S3 + disk cache | 18598 | 0.36 | 0.47 | 7307 | 0.54 | 8.20 | 235 |
| svs | OpenSlide | 3813 | 1.35 | 1.61 | 3389 | 2.08 | 3.29 | 235 |
| svs | fastslide | 11392 | 0.64 | 0.80 | 7466 | 1.37 | 1.87 | 181 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| svs | **lamelle, local file** | 738 | 10.5 | 11.5 | 669 | 11.5 | 12.7 | 572 |
| svs | lamelle, S3 | 515 | 34.1 | 37.9 | 436 | 36.4 | 48.2 | 535 |
| svs | lamelle, S3 + disk cache | 786 | 9.32 | 10.3 | 419 | 40.7 | 47.1 | 521 |
| svs | OpenSlide | 60.9 | 75.6 | 77.8 | 57.0 | 87.1 | 88.9 | 523 |
| svs | fastslide | 601 | 11.5 | 13.5 | 366 | 20.4 | 23.4 | 411 |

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
    x-axis ["viewer lamelle 3774", "viewer lamelle S3 1792", "viewer lamelle S3 + disk cache 3803", "viewer OpenSlide 1446", "viewer fastslide 1520", "random lamelle 2028", "random lamelle S3 932", "random lamelle S3 + disk cache 1970", "random OpenSlide 1006", "random fastslide 993", "scan224@0.5 lamelle 12062", "scan224@0.5 lamelle S3 2886", "scan224@0.5 lamelle S3 + disk cache 10942", "scan224@0.5 OpenSlide 7049", "scan224@0.5 fastslide 7660", "scan512@4 lamelle 3477", "scan512@4 lamelle S3 1420", "scan512@4 lamelle S3 + disk cache 2850", "scan512@4 OpenSlide 893", "scan512@4 fastslide 1489"]
    y-axis "tiles/s, linear scale" 0 --> 15000
    bar [3774, 0, 0, 0, 0, 2028, 0, 0, 0, 0, 12062, 0, 0, 0, 0, 3477, 0, 0, 0, 0]
    bar [0, 1792, 0, 0, 0, 0, 932, 0, 0, 0, 0, 2886, 0, 0, 0, 0, 1420, 0, 0, 0]
    bar [0, 0, 3803, 0, 0, 0, 0, 1970, 0, 0, 0, 0, 10942, 0, 0, 0, 0, 2850, 0, 0]
    bar [0, 0, 0, 1446, 0, 0, 0, 0, 1006, 0, 0, 0, 0, 7049, 0, 0, 0, 0, 893, 0]
    bar [0, 0, 0, 0, 1520, 0, 0, 0, 0, 993, 0, 0, 0, 0, 7660, 0, 0, 0, 0, 1489]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ndpi | **lamelle, local file** | 3774 | 19.5 | 22.9 | 3401 | 22.1 | 27.9 | 1537 |
| ndpi | lamelle, S3 | 1792 | 55.9 | 91.4 | 1576 | 61.7 | 93.0 | 1597 |
| ndpi | lamelle, S3 + disk cache | 3803 | 20.0 | 24.5 | 1630 | 61.7 | 94.1 | 1545 |
| ndpi | OpenSlide | 1446 | 45.9 | 64.6 | 166 | 583 | 821 | 1595 |
| ndpi | fastslide | 1520 | 31.3 | 36.6 | 490 | 141 | 168 | 1237 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ndpi | **lamelle, local file** | 2028 | 19.6 | 24.5 | 900 | 75.1 | 160 | 1831 |
| ndpi | lamelle, S3 | 932 | 87.1 | 104 | 757 | 94.4 | 120 | 2133 |
| ndpi | lamelle, S3 + disk cache | 1970 | 19.3 | 23.1 | 749 | 97.6 | 123 | 2096 |
| ndpi | OpenSlide | 1006 | 39.0 | 58.8 | 41.7 | 991 | 1811 | 1304 |
| ndpi | fastslide | 993 | 21.3 | 24.5 | 196 | 133 | 143 | 1132 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ndpi | **lamelle, local file** | 12062 | 2.60 | 2.81 | 10632 | 2.70 | 4.14 | 266 |
| ndpi | lamelle, S3 | 2886 | 2.91 | 36.1 | 2707 | 3.85 | 37.0 | 338 |
| ndpi | lamelle, S3 + disk cache | 10942 | 2.81 | 3.65 | 2787 | 3.65 | 36.8 | 327 |
| ndpi | OpenSlide | 7049 | 3.80 | 4.32 | 789 | 4.87 | 147 | 268 |
| ndpi | fastslide | 7660 | 3.19 | 3.54 | 1951 | 21.7 | 23.8 | 222 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ndpi | **lamelle, local file** | 3477 | 1.71 | 1.86 | 3233 | 2.01 | 2.53 | 226 |
| ndpi | lamelle, S3 | 1420 | 22.4 | 30.7 | 1162 | 23.0 | 33.6 | 248 |
| ndpi | lamelle, S3 + disk cache | 2850 | 2.17 | 2.63 | 1183 | 26.3 | 33.4 | 246 |
| ndpi | OpenSlide | 893 | 5.27 | 8.43 | 182 | 247 | 338 | 254 |
| ndpi | fastslide | 1489 | 3.61 | 4.29 | 483 | 38.0 | 82.1 | 219 |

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
    x-axis ["viewer lamelle 1069", "viewer lamelle S3 995", "viewer lamelle S3 + disk cache 1064", "viewer OpenSlide 563", "random lamelle 846", "random lamelle S3 632", "random lamelle S3 + disk cache 820", "random OpenSlide 340", "scan224@0.5 lamelle 8956", "scan224@0.5 lamelle S3 1233", "scan224@0.5 lamelle S3 + disk cache 8385", "scan224@0.5 OpenSlide 4785", "scan512@4 lamelle 1864", "scan512@4 lamelle S3 805", "scan512@4 lamelle S3 + disk cache 1574", "scan512@4 OpenSlide 649"]
    y-axis "tiles/s, linear scale" 0 --> 10000
    bar [1069, 0, 0, 0, 846, 0, 0, 0, 8956, 0, 0, 0, 1864, 0, 0, 0]
    bar [0, 995, 0, 0, 0, 632, 0, 0, 0, 1233, 0, 0, 0, 805, 0, 0]
    bar [0, 0, 1064, 0, 0, 0, 820, 0, 0, 0, 8385, 0, 0, 0, 1574, 0]
    bar [0, 0, 0, 563, 0, 0, 0, 340, 0, 0, 0, 4785, 0, 0, 0, 649]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vms | **lamelle, local file** | 1069 | 82.3 | 108 | 1017 | 90.7 | 111 | 1712 |
| vms | lamelle, S3 | 995 | 117 | 213 | 930 | 134 | 203 | 2042 |
| vms | lamelle, S3 + disk cache | 1064 | 79.2 | 98.6 | 925 | 118 | 177 | 1924 |
| vms | OpenSlide | 563 | 163 | 250 | 100 | 1435 | 2525 | 1636 |
| vmu | **lamelle, local file** | 13896 | 5.30 | 7.01 | 4032 | 43.5 | 46.4 | 288 |
| vmu | lamelle, S3 | 1930 | 58.5 | 59.0 | 1475 | 76.5 | 76.7 | 154 |
| vmu | lamelle, S3 + disk cache | 16741 | 5.44 | 5.68 | 1763 | 63.6 | 64.7 | 146 |
| vmu | OpenSlide | 4614 | 14.6 | 20.4 | 1091 | 98.6 | 105 | 344 |
| vmu-odd | **lamelle, local file** | 20053 | 1.50 | 1.68 | 8424 | 3.63 | 4.00 | 96.5 |
| vmu-odd | lamelle, S3 | 924 | 34.5 | 34.5 | 730 | 43.5 | 43.5 | 51.7 |
| vmu-odd | lamelle, S3 + disk cache | 18968 | 1.59 | 1.59 | 766 | 41.4 | 41.5 | 53.4 |
| vmu-odd | OpenSlide | 8592 | 3.26 | 3.93 | 773 | 41.5 | 42.6 | 125 |
| vmu-fract | **lamelle, local file** | 13679 | 4.00 | 5.49 | 6821 | 9.92 | 28.4 | 275 |
| vmu-fract | lamelle, S3 | 841 | 94.0 | 94.8 | 761 | 104 | 104 | 114 |
| vmu-fract | lamelle, S3 + disk cache | 9207 | 7.93 | 8.31 | 3545 | 21.8 | 22.2 | 117 |
| vmu-fract | OpenSlide | 4446 | 12.6 | 16.3 | 694 | 111 | 119 | 282 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vms | **lamelle, local file** | 846 | 51.2 | 64.3 | 784 | 54.8 | 72.4 | 1640 |
| vms | lamelle, S3 | 632 | 95.5 | 145 | 576 | 105 | 176 | 1965 |
| vms | lamelle, S3 + disk cache | 820 | 48.0 | 67.5 | 596 | 92.7 | 155 | 1816 |
| vms | OpenSlide | 340 | 130 | 201 | 37.9 | 1705 | 3193 | 1391 |
| vmu | **lamelle, local file** | 55766 | 0.27 | 9.09 | 31906 | 0.37 | 12.6 | 182 |
| vmu | lamelle, S3 | 12775 | 0.28 | 31.5 | 9862 | 0.36 | 49.4 | 157 |
| vmu | lamelle, S3 + disk cache | 51610 | 0.23 | 9.84 | 15427 | 0.21 | 49.9 | 139 |
| vmu | OpenSlide | 10869 | 2.22 | 30.5 | 8402 | 10.8 | 39.9 | 183 |
| vmu-odd | **lamelle, local file** | 99958 | 0.12 | 6.17 | 80638 | 0.12 | 8.54 | 93.3 |
| vmu-odd | lamelle, S3 | 19474 | 0.14 | 50.8 | 18126 | 0.17 | 54.1 | 58.0 |
| vmu-odd | lamelle, S3 + disk cache | 89658 | 0.14 | 11.0 | 23038 | 0.15 | 42.5 | 54.9 |
| vmu-odd | OpenSlide | 17392 | 0.98 | 23.9 | 10579 | 1.14 | 43.8 | 92.1 |
| vmu-fract | **lamelle, local file** | 66844 | 0.16 | 6.27 | 53484 | 0.22 | 8.94 | 169 |
| vmu-fract | lamelle, S3 | 9827 | 0.24 | 51.9 | 8666 | 0.24 | 59.3 | 129 |
| vmu-fract | lamelle, S3 + disk cache | 45358 | 0.19 | 15.7 | 20456 | 0.24 | 25.2 | 127 |
| vmu-fract | OpenSlide | 11163 | 1.36 | 30.4 | 7889 | 10.3 | 41.6 | 156 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vms | **lamelle, local file** | 8956 | 3.30 | 4.84 | 6314 | 5.13 | 7.70 | 340 |
| vms | lamelle, S3 | 1233 | 32.3 | 64.3 | 1129 | 32.7 | 66.6 | 378 |
| vms | lamelle, S3 + disk cache | 8385 | 3.42 | 5.08 | 2056 | 4.00 | 57.8 | 413 |
| vms | OpenSlide | 4785 | 4.93 | 9.35 | 178 | 263 | 454 | 251 |
| vmu | **lamelle, local file** | 48040 | 0.26 | 0.45 | 3680 | 2.59 | 4.15 | 64.5 |
| vmu | lamelle, S3 | 255 | 33.9 | 37.5 | 251 | 34.6 | 54.9 | 88.7 |
| vmu | lamelle, S3 + disk cache | 23832 | 0.35 | 0.41 | 2145 | 13.6 | 19.9 | 94.5 |
| vmu | OpenSlide | 16748 | 0.45 | 0.53 | 1420 | 6.02 | 7.26 | 40.6 |
| vmu-odd | **lamelle, local file** | 12858 | 0.43 | 0.49 | 2570 | 2.58 | 3.53 | 35.3 |
| vmu-odd | lamelle, S3 | 164 | 36.5 | 36.5 | 165 | 36.4 | 36.4 | 49.2 |
| vmu-odd | lamelle, S3 + disk cache | 4161 | 1.34 | 1.34 | 160 | 37.3 | 37.3 | 50.9 |
| vmu-odd | OpenSlide | 3946 | 1.29 | 1.49 | 190 | 31.8 | 32.6 | 25.5 |
| vmu-fract | **lamelle, local file** | 16666 | 0.49 | 0.79 | 1786 | 3.95 | 7.38 | 61.8 |
| vmu-fract | lamelle, S3 | 129 | 37.6 | 37.6 | 119 | 45.4 | 45.4 | 82.2 |
| vmu-fract | lamelle, S3 + disk cache | 7506 | 0.98 | 0.98 | 610 | 23.8 | 23.8 | 83.3 |
| vmu-fract | OpenSlide | 4364 | 1.26 | 1.54 | 255 | 22.5 | 23.3 | 38.0 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vms | **lamelle, local file** | 1864 | 5.43 | 5.87 | 1600 | 6.59 | 9.35 | 150 |
| vms | lamelle, S3 | 805 | 34.1 | 54.1 | 765 | 35.8 | 47.0 | 194 |
| vms | lamelle, S3 + disk cache | 1574 | 5.15 | 5.93 | 1094 | 7.84 | 13.9 | 206 |
| vms | OpenSlide | 649 | 10.0 | 12.0 | 644 | 10.2 | 11.7 | 152 |
| vmu | **lamelle, local file** | 3900 | 0.25 | 0.64 | 493 | 2.94 | 3.29 | 27.9 |
| vmu | lamelle, S3 | 30.5 | 32.8 | 32.8 | 36.0 | 27.6 | 27.6 | 38.1 |
| vmu | lamelle, S3 + disk cache | 1060 | 0.90 | 0.90 | 534 | 1.77 | 1.77 | 58.3 |
| vmu | OpenSlide | 640 | 1.89 | 1.97 | 562 | 2.17 | 2.42 | 23.2 |
| vmu-odd | **lamelle, local file** | 11762 | 0.06 | 0.12 | 6427 | 0.15 | 0.19 | 20.8 |
| vmu-odd | lamelle, S3 | 2672 | 0.33 | 0.33 | 2609 | 0.32 | 0.32 | 29.5 |
| vmu-odd | lamelle, S3 + disk cache | 3605 | 0.23 | 0.23 | 2940 | 0.28 | 0.28 | 34.0 |
| vmu-odd | OpenSlide | 8836 | 0.09 | 0.18 | 5075 | 0.20 | 0.38 | 18.4 |
| vmu-fract | **lamelle, local file** | 4213 | 0.25 | 0.28 | 411 | 2.96 | 4.34 | 24.6 |
| vmu-fract | lamelle, S3 | 29.1 | 34.3 | 34.3 | 23.2 | 43.0 | 43.0 | 40.1 |
| vmu-fract | lamelle, S3 + disk cache | 662 | 1.46 | 1.46 | 472 | 2.06 | 2.06 | 55.5 |
| vmu-fract | OpenSlide | 597 | 1.76 | 1.94 | 506 | 2.35 | 2.72 | 24.2 |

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
    x-axis ["viewer lamelle 8349", "viewer lamelle S3 3115", "viewer lamelle S3 + disk cache 7336", "viewer OpenSlide 886", "viewer fastslide 5743", "random lamelle 10644", "random lamelle S3 2120", "random lamelle S3 + disk cache 6844", "random OpenSlide 922", "random fastslide 6978", "scan224@0.5 lamelle 12859", "scan224@0.5 lamelle S3 2674", "scan224@0.5 lamelle S3 + disk cache 11313", "scan224@0.5 OpenSlide 3489", "scan224@0.5 fastslide 8354", "scan512@4 lamelle 8453", "scan512@4 lamelle S3 3339", "scan512@4 lamelle S3 + disk cache 6006", "scan512@4 OpenSlide 835", "scan512@4 fastslide 5407"]
    y-axis "tiles/s, linear scale" 0 --> 15000
    bar [8349, 0, 0, 0, 0, 10644, 0, 0, 0, 0, 12859, 0, 0, 0, 0, 8453, 0, 0, 0, 0]
    bar [0, 3115, 0, 0, 0, 0, 2120, 0, 0, 0, 0, 2674, 0, 0, 0, 0, 3339, 0, 0, 0]
    bar [0, 0, 7336, 0, 0, 0, 0, 6844, 0, 0, 0, 0, 11313, 0, 0, 0, 0, 6006, 0, 0]
    bar [0, 0, 0, 886, 0, 0, 0, 0, 922, 0, 0, 0, 0, 3489, 0, 0, 0, 0, 835, 0]
    bar [0, 0, 0, 0, 5743, 0, 0, 0, 0, 6978, 0, 0, 0, 0, 8354, 0, 0, 0, 0, 5407]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| philips | **lamelle, local file** | 8349 | 6.37 | 7.51 | 7502 | 8.10 | 10.3 | 1174 |
| philips | lamelle, S3 | 3115 | 34.0 | 40.0 | 2796 | 37.5 | 53.3 | 1417 |
| philips | lamelle, S3 + disk cache | 7336 | 9.03 | 12.3 | 2423 | 35.2 | 61.0 | 1335 |
| philips | OpenSlide | 886 | 66.7 | 87.3 | 862 | 62.0 | 106 | 1452 |
| philips | fastslide | 5743 | 5.37 | 18.0 | 4894 | 14.4 | 20.8 | 1196 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| philips | **lamelle, local file** | 10644 | 3.28 | 5.40 | 9580 | 4.09 | 5.24 | 558 |
| philips | lamelle, S3 | 2120 | 34.1 | 38.6 | 1933 | 36.0 | 47.8 | 870 |
| philips | lamelle, S3 + disk cache | 6844 | 8.07 | 14.7 | 2037 | 33.0 | 52.7 | 830 |
| philips | OpenSlide | 922 | 36.0 | 45.2 | 911 | 39.7 | 50.2 | 671 |
| philips | fastslide | 6978 | 14.5 | 31.7 | 4260 | 11.2 | 15.1 | 480 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| philips | **lamelle, local file** | 12859 | 1.10 | 1.37 | 7152 | 2.29 | 3.01 | 228 |
| philips | lamelle, S3 | 2674 | 1.48 | 31.2 | 2470 | 2.11 | 32.0 | 274 |
| philips | lamelle, S3 + disk cache | 11313 | 1.17 | 1.48 | 3851 | 2.01 | 20.8 | 285 |
| philips | OpenSlide | 3489 | 2.09 | 2.59 | 2061 | 4.33 | 5.78 | 282 |
| philips | fastslide | 8354 | 1.49 | 1.96 | 4000 | 3.06 | 4.72 | 203 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| philips | **lamelle, local file** | 8453 | 0.71 | 0.88 | 4519 | 2.03 | 2.30 | 202 |
| philips | lamelle, S3 | 3339 | 1.09 | 27.6 | 2650 | 2.03 | 18.4 | 221 |
| philips | lamelle, S3 + disk cache | 6006 | 1.06 | 1.31 | 2617 | 2.15 | 18.3 | 232 |
| philips | OpenSlide | 835 | 5.14 | 6.44 | 681 | 7.10 | 8.05 | 223 |
| philips | fastslide | 5407 | 0.97 | 1.20 | 2510 | 2.07 | 3.20 | 170 |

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
    x-axis ["viewer lamelle 3679", "viewer lamelle S3 1574", "viewer lamelle S3 + disk cache 3204", "viewer fastslide 1168", "random lamelle 2007", "random lamelle S3 860", "random lamelle S3 + disk cache 1550", "random fastslide 304", "scan224@0.5 lamelle 10525", "scan224@0.5 lamelle S3 1080", "scan224@0.5 lamelle S3 + disk cache 9528", "scan224@0.5 fastslide 1812", "scan512@4 lamelle 3733", "scan512@4 lamelle S3 292", "scan512@4 lamelle S3 + disk cache 552", "scan512@4 fastslide 872"]
    y-axis "tiles/s, linear scale" 0 --> 15000
    bar [3679, 0, 0, 0, 2007, 0, 0, 0, 10525, 0, 0, 0, 3733, 0, 0, 0]
    bar [0, 1574, 0, 0, 0, 860, 0, 0, 0, 1080, 0, 0, 0, 292, 0, 0]
    bar [0, 0, 3204, 0, 0, 0, 1550, 0, 0, 0, 9528, 0, 0, 0, 552, 0]
    bar [0, 0, 0, 1168, 0, 0, 0, 304, 0, 0, 0, 1812, 0, 0, 0, 872]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| isyntax | **lamelle, local file** | 3679 | 23.2 | 27.9 | 3369 | 25.8 | 31.2 | 1666 |
| isyntax | lamelle, S3 | 1574 | 54.7 | 106 | 1499 | 56.6 | 144 | 1408 |
| isyntax | lamelle, S3 + disk cache | 3204 | 31.1 | 67.8 | 1552 | 58.1 | 147 | 1536 |
| isyntax | fastslide | 1168 | 54.5 | 65.9 | 691 | 102 | 141 | 2370 |
| isyntax-v2 | **lamelle, local file** | 1889 | 32.6 | 36.9 | 1748 | 34.2 | 38.7 | 2013 |
| isyntax-v2 | lamelle, S3 | 832 | 90.2 | 117 | 858 | 85.9 | 136 | 1497 |
| isyntax-v2 | lamelle, S3 + disk cache | 1743 | 38.2 | 84.5 | 852 | 86.2 | 165 | 1502 |
| isyntax-v2 | fastslide | 657 | 92.6 | 109 | 365 | 186 | 208 | 2429 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| isyntax | **lamelle, local file** | 2007 | 20.1 | 23.7 | 1823 | 23.1 | 29.6 | 1596 |
| isyntax | lamelle, S3 | 860 | 53.7 | 79.9 | 809 | 54.0 | 115 | 1376 |
| isyntax | lamelle, S3 + disk cache | 1550 | 24.0 | 118 | 858 | 55.1 | 155 | 1570 |
| isyntax | fastslide | 304 | 105 | 157 | 161 | 239 | 381 | 2026 |
| isyntax-v2 | **lamelle, local file** | 994 | 34.7 | 38.8 | 905 | 39.9 | 47.4 | 1845 |
| isyntax-v2 | lamelle, S3 | 469 | 80.5 | 180 | 491 | 81.7 | 166 | 1461 |
| isyntax-v2 | lamelle, S3 + disk cache | 879 | 40.1 | 97.0 | 499 | 76.7 | 222 | 1549 |
| isyntax-v2 | fastslide | 150 | 182 | 253 | 83.0 | 361 | 691 | 2051 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| isyntax | **lamelle, local file** | 10525 | 1.29 | 2.23 | 6161 | 2.29 | 3.76 | 481 |
| isyntax | lamelle, S3 | 1080 | 29.3 | 38.6 | 1056 | 28.6 | 36.4 | 516 |
| isyntax | lamelle, S3 + disk cache | 9528 | 1.23 | 1.73 | 1322 | 28.2 | 48.8 | 579 |
| isyntax | fastslide | 1812 | 6.61 | 15.5 | 937 | 14.3 | 37.8 | 834 |
| isyntax-v2 | **lamelle, local file** | 3926 | 2.15 | 3.34 | 2600 | 3.50 | 5.07 | 722 |
| isyntax-v2 | lamelle, S3 | 700 | 32.0 | 39.8 | 660 | 32.7 | 39.2 | 751 |
| isyntax-v2 | lamelle, S3 + disk cache | 3940 | 1.76 | 2.17 | 823 | 35.1 | 48.7 | 773 |
| isyntax-v2 | fastslide | 827 | 9.82 | 27.3 | 422 | 21.3 | 58.4 | 1212 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| isyntax | **lamelle, local file** | 3733 | 3.92 | 5.49 | 2739 | 5.00 | 7.22 | 387 |
| isyntax | lamelle, S3 | 292 | 40.6 | 48.4 | 281 | 42.8 | 46.2 | 456 |
| isyntax | lamelle, S3 + disk cache | 552 | 48.7 | 50.9 | 262 | 50.7 | 61.6 | 497 |
| isyntax | fastslide | 872 | 12.0 | 23.6 | 404 | 26.9 | 55.9 | 558 |
| isyntax-v2 | **lamelle, local file** | 1544 | 6.10 | 11.2 | 1183 | 7.53 | 14.0 | 468 |
| isyntax-v2 | lamelle, S3 | 140 | 50.5 | 72.2 | 133 | 58.0 | 93.6 | 534 |
| isyntax-v2 | lamelle, S3 + disk cache | 303 | 50.5 | 53.5 | 123 | 62.9 | 170 | 556 |
| isyntax-v2 | fastslide | 459 | 15.7 | 41.2 | 203 | 36.2 | 101 | 661 |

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
    x-axis ["viewer lamelle 2408", "viewer lamelle S3 1986", "viewer lamelle S3 + disk cache 2474", "viewer OpenSlide 201", "viewer fastslide 1066", "random lamelle 779", "random lamelle S3 587", "random lamelle S3 + disk cache 758", "random OpenSlide 156", "random fastslide 535", "scan224@0.5 lamelle 3246", "scan224@0.5 lamelle S3 1092", "scan224@0.5 lamelle S3 + disk cache 3191", "scan224@0.5 OpenSlide 751", "scan224@0.5 fastslide 2207", "scan512@4 lamelle 1999", "scan512@4 lamelle S3 1260", "scan512@4 lamelle S3 + disk cache 1903", "scan512@4 OpenSlide 254", "scan512@4 fastslide 874"]
    y-axis "tiles/s, linear scale" 0 --> 4000
    bar [2408, 0, 0, 0, 0, 779, 0, 0, 0, 0, 3246, 0, 0, 0, 0, 1999, 0, 0, 0, 0]
    bar [0, 1986, 0, 0, 0, 0, 587, 0, 0, 0, 0, 1092, 0, 0, 0, 0, 1260, 0, 0, 0]
    bar [0, 0, 2474, 0, 0, 0, 0, 758, 0, 0, 0, 0, 3191, 0, 0, 0, 0, 1903, 0, 0]
    bar [0, 0, 0, 201, 0, 0, 0, 0, 156, 0, 0, 0, 0, 751, 0, 0, 0, 0, 254, 0]
    bar [0, 0, 0, 0, 1066, 0, 0, 0, 0, 535, 0, 0, 0, 0, 2207, 0, 0, 0, 0, 874]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| bif | **lamelle, local file** | 2408 | 45.2 | 56.2 | 2206 | 49.9 | 63.4 | 1358 |
| bif | lamelle, S3 | 1986 | 62.7 | 82.1 | 1734 | 73.4 | 98.8 | 1579 |
| bif | lamelle, S3 + disk cache | 2474 | 45.3 | 55.6 | 1756 | 71.9 | 98.8 | 1555 |
| bif | OpenSlide | 201 | 277 | 341 | 197 | 300 | 395 | 1986 |
| bif | fastslide | 1066 | 66.8 | 85.8 | 985 | 74.3 | 100 | 1373 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| bif | **lamelle, local file** | 779 | 57.2 | 64.9 | 724 | 61.9 | 75.1 | 1450 |
| bif | lamelle, S3 | 587 | 73.6 | 83.7 | 528 | 90.8 | 119 | 1942 |
| bif | lamelle, S3 + disk cache | 758 | 53.6 | 58.5 | 518 | 90.3 | 112 | 1951 |
| bif | OpenSlide | 156 | 173 | 202 | 153 | 186 | 231 | 1631 |
| bif | fastslide | 535 | 67.5 | 83.1 | 472 | 82.3 | 102 | 1220 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| bif | **lamelle, local file** | 3246 | 6.57 | 8.41 | 2454 | 9.54 | 10.4 | 358 |
| bif | lamelle, S3 | 1092 | 35.6 | 43.7 | 987 | 34.6 | 48.6 | 394 |
| bif | lamelle, S3 + disk cache | 3191 | 6.63 | 8.47 | 980 | 35.5 | 51.3 | 397 |
| bif | OpenSlide | 751 | 12.5 | 17.1 | 691 | 15.1 | 22.8 | 412 |
| bif | fastslide | 2207 | 8.19 | 9.69 | 1604 | 11.6 | 15.0 | 308 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| bif | **lamelle, local file** | 1999 | 7.01 | 7.89 | 1583 | 8.75 | 9.60 | 223 |
| bif | lamelle, S3 | 1260 | 10.8 | 33.5 | 989 | 13.1 | 51.8 | 225 |
| bif | lamelle, S3 + disk cache | 1903 | 7.24 | 8.10 | 979 | 13.5 | 45.3 | 221 |
| bif | OpenSlide | 254 | 27.8 | 29.9 | 244 | 30.3 | 31.8 | 280 |
| bif | fastslide | 874 | 12.8 | 15.1 | 745 | 15.7 | 19.4 | 174 |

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
    x-axis ["viewer lamelle 27607", "viewer lamelle S3 2098", "viewer lamelle S3 + disk cache 7576", "viewer OpenSlide 919", "viewer fastslide 5924", "random lamelle 15629", "random lamelle S3 1487", "random lamelle S3 + disk cache 4116", "random OpenSlide 496", "random fastslide 3429", "scan224@0.5 lamelle 51604", "scan224@0.5 lamelle S3 589", "scan224@0.5 lamelle S3 + disk cache 15568", "scan224@0.5 OpenSlide 1873", "scan224@0.5 fastslide 7493", "scan512@4 lamelle 123784", "scan512@4 lamelle S3 1902", "scan512@4 lamelle S3 + disk cache 6764", "scan512@4 OpenSlide 4631", "scan512@4 fastslide 26977"]
    y-axis "tiles/s, linear scale" 0 --> 150000
    bar [27607, 0, 0, 0, 0, 15629, 0, 0, 0, 0, 51604, 0, 0, 0, 0, 123784, 0, 0, 0, 0]
    bar [0, 2098, 0, 0, 0, 0, 1487, 0, 0, 0, 0, 589, 0, 0, 0, 0, 1902, 0, 0, 0]
    bar [0, 0, 7576, 0, 0, 0, 0, 4116, 0, 0, 0, 0, 15568, 0, 0, 0, 0, 6764, 0, 0]
    bar [0, 0, 0, 919, 0, 0, 0, 0, 496, 0, 0, 0, 0, 1873, 0, 0, 0, 0, 4631, 0]
    bar [0, 0, 0, 0, 5924, 0, 0, 0, 0, 3429, 0, 0, 0, 0, 7493, 0, 0, 0, 0, 26977]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| mrxs | **lamelle, local file** | 27607 | 4.50 | 6.44 | 4004 | 49.2 | 91.6 | 1128 |
| mrxs | lamelle, S3 | 2098 | 70.7 | 108 | 1874 | 81.8 | 118 | 1306 |
| mrxs | lamelle, S3 + disk cache | 7576 | 36.2 | 41.4 | 1876 | 99.2 | 143 | 800 |
| mrxs | OpenSlide | 919 | 126 | 180 | 885 | 147 | 205 | 698 |
| mrxs | fastslide | 5924 | 15.5 | 23.3 | 2215 | 56.8 | 73.7 | 595 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| mrxs | **lamelle, local file** | 15629 | 4.45 | 7.35 | 1535 | 63.0 | 87.5 | 1033 |
| mrxs | lamelle, S3 | 1487 | 52.1 | 85.4 | 1084 | 82.3 | 116 | 1362 |
| mrxs | lamelle, S3 + disk cache | 4116 | 22.5 | 67.3 | 1204 | 65.3 | 161 | 824 |
| mrxs | OpenSlide | 496 | 82.0 | 112 | 473 | 95.5 | 125 | 582 |
| mrxs | fastslide | 3429 | 11.1 | 15.9 | 847 | 42.6 | 66.6 | 467 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| mrxs | **lamelle, local file** | 51604 | 0.20 | 0.24 | 4110 | 2.01 | 2.34 | 349 |
| mrxs | lamelle, S3 | 589 | 36.5 | 43.7 | 577 | 37.2 | 45.0 | 427 |
| mrxs | lamelle, S3 + disk cache | 15568 | 0.34 | 0.59 | 751 | 30.2 | 41.9 | 358 |
| mrxs | OpenSlide | 1873 | 4.37 | 5.25 | 1040 | 8.41 | 11.0 | 226 |
| mrxs | fastslide | 7493 | 1.14 | 1.45 | 1801 | 8.43 | 10.5 | 177 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| mrxs | **lamelle, local file** | 123784 | 0.09 | 0.38 | 25859 | 1.51 | 2.12 | 47.2 |
| mrxs | lamelle, S3 | 1902 | 6.25 | 63.0 | 1677 | 5.25 | 84.4 | 89.4 |
| mrxs | lamelle, S3 + disk cache | 6764 | 0.54 | 27.5 | 1981 | 0.49 | 70.9 | 104 |
| mrxs | OpenSlide | 4631 | 0.86 | 21.4 | 3219 | 2.84 | 30.0 | 38.8 |
| mrxs | fastslide | 26977 | 0.63 | 2.83 | 8793 | 2.76 | 9.62 | 37.0 |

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
    x-axis ["viewer lamelle 5206", "viewer lamelle S3 2090", "viewer lamelle S3 + disk cache 4283", "viewer OpenSlide 754", "viewer fastslide 3679", "random lamelle 3409", "random lamelle S3 1365", "random lamelle S3 + disk cache 2424", "random OpenSlide 746", "random fastslide 2615", "scan224@0.5 lamelle 4637", "scan224@0.5 lamelle S3 3777", "scan224@0.5 lamelle S3 + disk cache 4381", "scan224@0.5 OpenSlide 2364", "scan224@0.5 fastslide 3414", "scan512@4 lamelle 2609", "scan512@4 lamelle S3 2515", "scan512@4 lamelle S3 + disk cache 2492", "scan512@4 OpenSlide 759", "scan512@4 fastslide 1519"]
    y-axis "tiles/s, linear scale" 0 --> 6000
    bar [5206, 0, 0, 0, 0, 3409, 0, 0, 0, 0, 4637, 0, 0, 0, 0, 2609, 0, 0, 0, 0]
    bar [0, 2090, 0, 0, 0, 0, 1365, 0, 0, 0, 0, 3777, 0, 0, 0, 0, 2515, 0, 0, 0]
    bar [0, 0, 4283, 0, 0, 0, 0, 2424, 0, 0, 0, 0, 4381, 0, 0, 0, 0, 2492, 0, 0]
    bar [0, 0, 0, 754, 0, 0, 0, 0, 746, 0, 0, 0, 0, 2364, 0, 0, 0, 0, 759, 0]
    bar [0, 0, 0, 0, 3679, 0, 0, 0, 0, 2615, 0, 0, 0, 0, 3414, 0, 0, 0, 0, 1519]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| dicom | **lamelle, local file** | 5206 | 18.2 | 22.0 | 1517 | 66.3 | 871 | 1267 |
| dicom | lamelle, S3 | 2090 | 70.1 | 528 | 2007 | 74.1 | 443 | 1548 |
| dicom | lamelle, S3 + disk cache | 4283 | 24.1 | 69.5 | 1918 | 42.9 | 649 | 1547 |
| dicom | OpenSlide | 754 | 84.0 | 115 | 371 | 267 | 2991 | 1524 |
| dicom | fastslide | 3679 | 25.3 | 42.8 | 879 | 113 | 1544 | 1414 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| dicom | **lamelle, local file** | 3409 | 15.1 | 17.6 | 850 | 21.0 | 642 | 1102 |
| dicom | lamelle, S3 | 1365 | 18.9 | 262 | 1190 | 24.0 | 302 | 1511 |
| dicom | lamelle, S3 + disk cache | 2424 | 17.1 | 125 | 1179 | 25.5 | 280 | 1458 |
| dicom | OpenSlide | 746 | 41.3 | 66.7 | 252 | 93.7 | 2147 | 1179 |
| dicom | fastslide | 2615 | 34.8 | 45.0 | 513 | 51.8 | 1134 | 1012 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| dicom | **lamelle, local file** | 4637 | 4.26 | 5.55 | 3416 | 4.54 | 5.94 | 276 |
| dicom | lamelle, S3 | 3777 | 4.38 | 5.73 | 2760 | 5.88 | 6.36 | 333 |
| dicom | lamelle, S3 + disk cache | 4381 | 4.36 | 4.63 | 2821 | 5.91 | 6.36 | 356 |
| dicom | OpenSlide | 2364 | 6.25 | 7.00 | 1559 | 6.67 | 8.54 | 299 |
| dicom | fastslide | 3414 | 5.62 | 6.03 | 1908 | 8.51 | 10.5 | 220 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| dicom | **lamelle, local file** | 2609 | 3.55 | 3.64 | 1870 | 6.03 | 6.39 | 45.4 |
| dicom | lamelle, S3 | 2515 | 3.63 | 3.63 | 1512 | 6.20 | 6.20 | 68.6 |
| dicom | lamelle, S3 + disk cache | 2492 | 3.55 | 3.55 | 1353 | 6.41 | 6.41 | 86.0 |
| dicom | OpenSlide | 759 | 9.12 | 9.51 | 600 | 15.0 | 15.7 | 53.3 |
| dicom | fastslide | 1519 | 5.92 | 6.26 | 941 | 12.0 | 13.0 | 50.1 |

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
    x-axis ["viewer lamelle 3400", "viewer lamelle S3 2919", "viewer lamelle S3 + disk cache 3688", "viewer OpenSlide 485", "random lamelle 2453", "random lamelle S3 1793", "random lamelle S3 + disk cache 2481", "random OpenSlide 411", "scan224@0.5 lamelle 9199", "scan224@0.5 lamelle S3 2710", "scan224@0.5 lamelle S3 + disk cache 8567", "scan224@0.5 OpenSlide 3053", "scan512@4 lamelle 1974", "scan512@4 lamelle S3 1054", "scan512@4 lamelle S3 + disk cache 2000", "scan512@4 OpenSlide 434"]
    y-axis "tiles/s, linear scale" 0 --> 10000
    bar [3400, 0, 0, 0, 2453, 0, 0, 0, 9199, 0, 0, 0, 1974, 0, 0, 0]
    bar [0, 2919, 0, 0, 0, 1793, 0, 0, 0, 2710, 0, 0, 0, 1054, 0, 0]
    bar [0, 0, 3688, 0, 0, 0, 2481, 0, 0, 0, 8567, 0, 0, 0, 2000, 0]
    bar [0, 0, 0, 485, 0, 0, 0, 411, 0, 0, 0, 3053, 0, 0, 0, 434]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| scn | **lamelle, local file** | 3400 | 35.4 | 45.9 | 3192 | 39.9 | 55.8 | 1325 |
| scn | lamelle, S3 | 2919 | 52.3 | 72.3 | 2455 | 68.9 | 98.4 | 1436 |
| scn | lamelle, S3 + disk cache | 3688 | 34.2 | 43.5 | 2479 | 67.2 | 90.5 | 1407 |
| scn | OpenSlide | 485 | 169 | 228 | 473 | 174 | 355 | 1620 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| scn | **lamelle, local file** | 2453 | 25.0 | 31.0 | 2241 | 27.9 | 34.9 | 1237 |
| scn | lamelle, S3 | 1793 | 44.4 | 59.4 | 1397 | 49.1 | 83.7 | 1485 |
| scn | lamelle, S3 + disk cache | 2481 | 23.9 | 29.8 | 1359 | 53.6 | 82.9 | 1433 |
| scn | OpenSlide | 411 | 116 | 130 | 400 | 132 | 169 | 1315 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| scn | **lamelle, local file** | 9199 | 1.31 | 1.65 | 6990 | 2.24 | 2.86 | 232 |
| scn | lamelle, S3 | 2710 | 1.68 | 31.0 | 2398 | 2.23 | 32.9 | 292 |
| scn | lamelle, S3 + disk cache | 8567 | 1.37 | 1.66 | 2413 | 2.65 | 34.1 | 306 |
| scn | OpenSlide | 3053 | 2.55 | 3.40 | 2651 | 3.47 | 6.58 | 268 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| scn | **lamelle, local file** | 1974 | 6.70 | 9.43 | 1709 | 8.24 | 10.4 | 405 |
| scn | lamelle, S3 | 1054 | 21.2 | 38.7 | 821 | 23.6 | 53.8 | 385 |
| scn | lamelle, S3 + disk cache | 2000 | 6.16 | 7.44 | 852 | 28.4 | 51.0 | 376 |
| scn | OpenSlide | 434 | 24.3 | 24.9 | 385 | 28.7 | 31.7 | 380 |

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
    x-axis ["viewer lamelle 926", "viewer lamelle S3 793", "viewer lamelle S3 + disk cache 902", "viewer fastslide 702", "random lamelle 1285", "random lamelle S3 1081", "random lamelle S3 + disk cache 1157", "random fastslide 968", "scan224@0.5 lamelle 1380", "scan224@0.5 lamelle S3 1122", "scan224@0.5 lamelle S3 + disk cache 1379", "scan224@0.5 fastslide 942", "scan512@4 lamelle 606", "scan512@4 lamelle S3 143", "scan512@4 lamelle S3 + disk cache 588", "scan512@4 fastslide 463"]
    y-axis "tiles/s, linear scale" 0 --> 1500
    bar [926, 0, 0, 0, 1285, 0, 0, 0, 1380, 0, 0, 0, 606, 0, 0, 0]
    bar [0, 793, 0, 0, 0, 1081, 0, 0, 0, 1122, 0, 0, 0, 143, 0, 0]
    bar [0, 0, 902, 0, 0, 0, 1157, 0, 0, 0, 1379, 0, 0, 0, 588, 0]
    bar [0, 0, 0, 702, 0, 0, 0, 968, 0, 0, 0, 942, 0, 0, 0, 463]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vsi | **lamelle, local file** | 926 | 63.3 | 68.3 | 902 | 65.2 | 70.6 | 1085 |
| vsi | lamelle, S3 | 793 | 67.1 | 73.9 | 754 | 69.5 | 76.6 | 1122 |
| vsi | lamelle, S3 + disk cache | 902 | 66.2 | 73.2 | 762 | 71.4 | 93.0 | 1111 |
| vsi | fastslide | 702 | 91.0 | 134 | 691 | 95.1 | 128 | 1145 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vsi | **lamelle, local file** | 1285 | 29.4 | 31.1 | 1253 | 30.1 | 32.8 | 454 |
| vsi | lamelle, S3 | 1081 | 40.9 | 45.8 | 1037 | 42.8 | 54.9 | 494 |
| vsi | lamelle, S3 + disk cache | 1157 | 34.5 | 42.6 | 1034 | 45.9 | 60.4 | 563 |
| vsi | fastslide | 968 | 40.9 | 53.0 | 953 | 52.7 | 66.0 | 426 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vsi | **lamelle, local file** | 1380 | 7.68 | 10.5 | 1211 | 9.02 | 9.96 | 238 |
| vsi | lamelle, S3 | 1122 | 8.09 | 34.9 | 1056 | 8.43 | 37.0 | 276 |
| vsi | lamelle, S3 + disk cache | 1379 | 7.61 | 8.74 | 1060 | 8.61 | 37.5 | 315 |
| vsi | fastslide | 942 | 10.5 | 18.8 | 861 | 11.5 | 21.3 | 206 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| vsi | **lamelle, local file** | 606 | 7.93 | 8.48 | 515 | 9.47 | 9.93 | 91.6 |
| vsi | lamelle, S3 | 143 | 39.1 | 43.1 | 138 | 46.4 | 57.2 | 137 |
| vsi | lamelle, S3 + disk cache | 588 | 8.17 | 8.53 | 156 | 42.1 | 47.8 | 188 |
| vsi | fastslide | 463 | 10.2 | 11.3 | 397 | 11.8 | 13.0 | 82.9 |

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
    x-axis ["viewer lamelle 20400", "viewer lamelle S3 7045", "viewer lamelle S3 + disk cache 19871", "viewer OpenSlide 803", "random lamelle 17537", "random lamelle S3 6075", "random lamelle S3 + disk cache 16066", "random OpenSlide 404", "scan224@0.5 lamelle 19178", "scan224@0.5 lamelle S3 5609", "scan224@0.5 lamelle S3 + disk cache 17522", "scan224@0.5 OpenSlide 5480", "scan512@4 lamelle 24034", "scan512@4 lamelle S3 5697", "scan512@4 lamelle S3 + disk cache 16768", "scan512@4 OpenSlide 1099"]
    y-axis "tiles/s, linear scale" 0 --> 25000
    bar [20400, 0, 0, 0, 17537, 0, 0, 0, 19178, 0, 0, 0, 24034, 0, 0, 0]
    bar [0, 7045, 0, 0, 0, 6075, 0, 0, 0, 5609, 0, 0, 0, 5697, 0, 0]
    bar [0, 0, 19871, 0, 0, 0, 16066, 0, 0, 0, 17522, 0, 0, 0, 16768, 0]
    bar [0, 0, 0, 803, 0, 0, 0, 404, 0, 0, 0, 5480, 0, 0, 0, 1099]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| avs | **lamelle, local file** | 20400 | 5.46 | 7.02 | 18093 | 5.78 | 7.89 | 566 |
| avs | lamelle, S3 | 7045 | 26.3 | 32.9 | 6360 | 24.7 | 39.7 | 580 |
| avs | lamelle, S3 + disk cache | 19871 | 5.48 | 8.12 | 7087 | 24.6 | 39.0 | 572 |
| avs | OpenSlide | 803 | 123 | 165 | 799 | 127 | 161 | 668 |
| avs-stack | **lamelle, local file** | 20294 | 5.47 | 7.03 | 17337 | 5.93 | 8.17 | 573 |
| avs-stack | lamelle, S3 | 4574 | 28.9 | 35.2 | 4442 | 32.0 | 40.8 | 626 |
| avs-stack | lamelle, S3 + disk cache | 20248 | 5.44 | 7.56 | 4146 | 31.2 | 45.3 | 654 |
| avs-stack | OpenSlide | 801 | 122 | 166 | 797 | 124 | 165 | 657 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| avs | **lamelle, local file** | 17537 | 4.37 | 6.32 | 16657 | 4.72 | 6.92 | 336 |
| avs | lamelle, S3 | 6075 | 25.2 | 37.3 | 4925 | 29.1 | 43.1 | 404 |
| avs | lamelle, S3 + disk cache | 16066 | 4.96 | 7.04 | 4844 | 27.7 | 42.4 | 396 |
| avs | OpenSlide | 404 | 77.8 | 88.4 | 401 | 85.4 | 102 | 375 |
| avs-stack | **lamelle, local file** | 17522 | 4.41 | 6.30 | 16470 | 4.84 | 6.81 | 338 |
| avs-stack | lamelle, S3 | 5620 | 28.6 | 34.5 | 5227 | 26.6 | 40.0 | 420 |
| avs-stack | lamelle, S3 + disk cache | 15737 | 4.58 | 6.05 | 5080 | 28.3 | 40.3 | 411 |
| avs-stack | OpenSlide | 404 | 77.6 | 87.5 | 403 | 83.5 | 104 | 374 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| avs | **lamelle, local file** | 19178 | 0.88 | 0.98 | 13277 | 1.86 | 2.45 | 142 |
| avs | lamelle, S3 | 5609 | 1.10 | 22.8 | 4662 | 1.47 | 23.5 | 154 |
| avs | lamelle, S3 + disk cache | 17522 | 0.90 | 1.15 | 6189 | 1.42 | 8.40 | 151 |
| avs | OpenSlide | 5480 | 2.08 | 2.22 | 4115 | 3.74 | 4.34 | 152 |
| avs-stack | **lamelle, local file** | 19146 | 0.88 | 0.98 | 7302 | 2.54 | 2.90 | 148 |
| avs-stack | lamelle, S3 | 1971 | 24.0 | 32.5 | 1986 | 25.0 | 32.2 | 184 |
| avs-stack | lamelle, S3 + disk cache | 17195 | 0.90 | 1.22 | 2549 | 8.15 | 31.0 | 191 |
| avs-stack | OpenSlide | 5509 | 2.08 | 2.22 | 3303 | 4.17 | 4.63 | 151 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| avs | **lamelle, local file** | 24034 | 0.67 | 1.29 | 17129 | 1.31 | 2.47 | 71.8 |
| avs | lamelle, S3 | 5697 | 1.28 | 28.5 | 4002 | 1.75 | 37.3 | 81.5 |
| avs | lamelle, S3 + disk cache | 16768 | 0.89 | 1.40 | 4147 | 1.60 | 34.8 | 81.8 |
| avs | OpenSlide | 1099 | 16.7 | 18.0 | 1081 | 16.9 | 19.9 | 81.9 |
| avs-stack | **lamelle, local file** | 23843 | 0.66 | 1.30 | 14362 | 1.93 | 2.56 | 71.2 |
| avs-stack | lamelle, S3 | 4714 | 1.32 | 35.2 | 4783 | 1.75 | 28.8 | 89.9 |
| avs-stack | lamelle, S3 + disk cache | 15573 | 0.98 | 1.78 | 4695 | 1.62 | 29.6 | 98.1 |
| avs-stack | OpenSlide | 1096 | 16.7 | 17.5 | 1068 | 17.3 | 20.4 | 80.8 |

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
    x-axis ["viewer lamelle 4091", "viewer lamelle S3 3198", "viewer lamelle S3 + disk cache 4484", "viewer OpenSlide 292", "random lamelle 8392", "random lamelle S3 6668", "random lamelle S3 + disk cache 8683", "random OpenSlide 371", "scan224@0.5 lamelle 10913", "scan224@0.5 lamelle S3 2037", "scan224@0.5 lamelle S3 + disk cache 8132", "scan224@0.5 OpenSlide 3249", "scan224@0.5 fastslide 4966", "scan512@4 lamelle 648", "scan512@4 lamelle S3 766", "scan512@4 lamelle S3 + disk cache 548", "scan512@4 OpenSlide 80"]
    y-axis "tiles/s, linear scale" 0 --> 15000
    bar [4091, 0, 0, 0, 8392, 0, 0, 0, 10913, 0, 0, 0, 0, 648, 0, 0, 0]
    bar [0, 3198, 0, 0, 0, 6668, 0, 0, 0, 2037, 0, 0, 0, 0, 766, 0, 0]
    bar [0, 0, 4484, 0, 0, 0, 8683, 0, 0, 0, 8132, 0, 0, 0, 0, 548, 0]
    bar [0, 0, 0, 292, 0, 0, 0, 371, 0, 0, 0, 3249, 0, 0, 0, 0, 80]
    bar [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4966, 0, 0, 0, 0]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| huron | **lamelle, local file** | 4091 | 41.9 | 58.4 | 3942 | 43.6 | 61.6 | 472 |
| huron | lamelle, S3 | 3198 | 61.9 | 92.1 | 2591 | 80.6 | 119 | 356 |
| huron | lamelle, S3 + disk cache | 4484 | 40.4 | 57.2 | 3506 | 54.3 | 75.4 | 324 |
| huron | OpenSlide | 292 | 222 | 307 | 287 | 273 | 392 | 500 |
| huron-raw | **lamelle, local file** | 9224 | 11.0 | 18.6 | 2547 | 63.6 | 235 | 722 |
| huron-raw | lamelle, S3 | 2085 | 116 | 158 | 1827 | 136 | 165 | 633 |
| huron-raw | lamelle, S3 + disk cache | 10621 | 15.8 | 23.1 | 1726 | 167 | 208 | 580 |
| huron-raw | OpenSlide | 315 | 190 | 273 | 310 | 216 | 319 | 521 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| huron | **lamelle, local file** | 8392 | 13.8 | 19.7 | 8144 | 14.3 | 20.5 | 351 |
| huron | lamelle, S3 | 6668 | 15.3 | 44.9 | 5036 | 20.6 | 62.8 | 322 |
| huron | lamelle, S3 + disk cache | 8683 | 14.2 | 21.4 | 6411 | 18.6 | 29.3 | 305 |
| huron | OpenSlide | 371 | 127 | 253 | 367 | 137 | 257 | 347 |
| huron-raw | **lamelle, local file** | 17487 | 5.91 | 12.3 | 4366 | 34.4 | 58.6 | 529 |
| huron-raw | lamelle, S3 | 3624 | 35.8 | 71.8 | 3154 | 38.2 | 99.7 | 544 |
| huron-raw | lamelle, S3 + disk cache | 18217 | 6.24 | 10.6 | 3288 | 36.5 | 114 | 533 |
| huron-raw | OpenSlide | 376 | 126 | 273 | 370 | 133 | 254 | 352 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| huron | **lamelle, local file** | 10913 | 0.48 | 0.56 | 7669 | 1.59 | 2.05 | 189 |
| huron | lamelle, S3 | 2037 | 15.8 | 29.3 | 1890 | 19.5 | 31.1 | 227 |
| huron | lamelle, S3 + disk cache | 8132 | 0.83 | 1.04 | 6361 | 1.14 | 1.37 | 217 |
| huron | OpenSlide | 3249 | 1.40 | 1.62 | 2654 | 2.93 | 3.30 | 195 |
| huron | fastslide | 4966 | 1.19 | 1.48 | 2662 | 2.86 | 3.35 | 151 |
| huron-raw | **lamelle, local file** | 65563 | 0.09 | 0.12 | 4967 | 1.65 | 1.99 | 301 |
| huron-raw | lamelle, S3 | 922 | 30.0 | 37.9 | 900 | 29.5 | 37.3 | 330 |
| huron-raw | lamelle, S3 + disk cache | 31817 | 0.22 | 0.32 | 1036 | 28.0 | 39.5 | 346 |
| huron-raw | OpenSlide | 4470 | 1.00 | 1.18 | 2222 | 2.98 | 3.29 | 198 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| huron | **lamelle, local file** | 648 | 10.1 | 10.3 | 575 | 11.4 | 12.8 | 56.1 |
| huron | lamelle, S3 | 766 | 7.75 | 7.75 | 562 | 9.90 | 9.90 | 70.9 |
| huron | lamelle, S3 + disk cache | 548 | 10.9 | 10.9 | 499 | 10.8 | 10.8 | 90.8 |
| huron | OpenSlide | 80.4 | 74.4 | 77.1 | 60.2 | 102 | 104 | 59.1 |
| huron-raw | **lamelle, local file** | 5109 | 1.09 | 1.24 | 1533 | 4.51 | 5.44 | 62.2 |
| huron-raw | lamelle, S3 | 127 | 46.9 | 46.9 | 94.9 | 63.1 | 63.1 | 98.7 |
| huron-raw | lamelle, S3 + disk cache | 1692 | 3.49 | 3.49 | 111 | 53.9 | 53.9 | 93.3 |
| huron-raw | OpenSlide | 87.6 | 68.4 | 71.4 | 55.6 | 108 | 110 | 60.3 |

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
    x-axis ["viewer lamelle 6652", "viewer lamelle S3 3637", "viewer lamelle S3 + disk cache 6693", "viewer OpenSlide 519", "random lamelle 6708", "random lamelle S3 3504", "random lamelle S3 + disk cache 6345", "random OpenSlide 583", "scan224@0.5 lamelle 15682", "scan224@0.5 lamelle S3 3558", "scan224@0.5 lamelle S3 + disk cache 11837", "scan224@0.5 OpenSlide 2852", "scan512@4 lamelle 5441", "scan512@4 lamelle S3 166", "scan512@4 lamelle S3 + disk cache 5294", "scan512@4 OpenSlide 271"]
    y-axis "tiles/s, linear scale" 0 --> 20000
    bar [6652, 0, 0, 0, 6708, 0, 0, 0, 15682, 0, 0, 0, 5441, 0, 0, 0]
    bar [0, 3637, 0, 0, 0, 3504, 0, 0, 0, 3558, 0, 0, 0, 166, 0, 0]
    bar [0, 0, 6693, 0, 0, 0, 6345, 0, 0, 0, 11837, 0, 0, 0, 5294, 0]
    bar [0, 0, 0, 519, 0, 0, 0, 583, 0, 0, 0, 2852, 0, 0, 0, 271]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| trestle | **lamelle, local file** | 6652 | 10.2 | 12.0 | 6020 | 11.6 | 15.5 | 1133 |
| trestle | lamelle, S3 | 3637 | 40.1 | 45.3 | 2649 | 51.7 | 62.0 | 1256 |
| trestle | lamelle, S3 + disk cache | 6693 | 11.1 | 15.7 | 2690 | 53.3 | 61.4 | 1237 |
| trestle | OpenSlide | 519 | 113 | 158 | 508 | 124 | 179 | 1261 |
| trestle-cmu3 | **lamelle, local file** | 6578 | 10.4 | 12.1 | 5839 | 12.4 | 16.2 | 1293 |
| trestle-cmu3 | lamelle, S3 | 3247 | 44.5 | 72.1 | 2485 | 52.3 | 75.8 | 1455 |
| trestle-cmu3 | lamelle, S3 + disk cache | 6609 | 12.3 | 15.9 | 2868 | 53.2 | 73.4 | 1438 |
| trestle-cmu3 | OpenSlide | 441 | 154 | 201 | 431 | 159 | 214 | 1465 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| trestle | **lamelle, local file** | 6708 | 7.69 | 9.40 | 6147 | 8.55 | 11.2 | 769 |
| trestle | lamelle, S3 | 3504 | 34.0 | 51.9 | 2709 | 35.0 | 66.6 | 907 |
| trestle | lamelle, S3 + disk cache | 6345 | 8.55 | 11.4 | 2645 | 29.6 | 80.3 | 902 |
| trestle | OpenSlide | 583 | 75.7 | 84.0 | 566 | 73.1 | 91.5 | 980 |
| trestle-cmu3 | **lamelle, local file** | 6374 | 7.27 | 8.90 | 5725 | 8.43 | 10.9 | 858 |
| trestle-cmu3 | lamelle, S3 | 3009 | 34.4 | 50.2 | 2310 | 40.7 | 67.1 | 1076 |
| trestle-cmu3 | lamelle, S3 + disk cache | 5954 | 8.27 | 11.2 | 2146 | 46.6 | 84.1 | 1058 |
| trestle-cmu3 | OpenSlide | 421 | 76.5 | 86.7 | 412 | 92.8 | 124 | 1114 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| trestle | **lamelle, local file** | 15682 | 0.53 | 0.85 | 9368 | 1.67 | 2.15 | 280 |
| trestle | lamelle, S3 | 3558 | 0.96 | 30.5 | 3025 | 1.40 | 30.3 | 319 |
| trestle | lamelle, S3 + disk cache | 11837 | 0.85 | 1.01 | 3093 | 1.46 | 27.6 | 324 |
| trestle | OpenSlide | 2852 | 2.08 | 2.48 | 2426 | 3.26 | 4.50 | 337 |
| trestle-cmu3 | **lamelle, local file** | 12735 | 0.72 | 1.03 | 7402 | 1.92 | 2.35 | 287 |
| trestle-cmu3 | lamelle, S3 | 2300 | 7.04 | 33.2 | 2155 | 3.65 | 34.3 | 336 |
| trestle-cmu3 | lamelle, S3 + disk cache | 9901 | 1.01 | 1.21 | 2406 | 1.57 | 37.6 | 342 |
| trestle-cmu3 | OpenSlide | 2620 | 2.29 | 2.84 | 2219 | 3.62 | 5.49 | 337 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| trestle | **lamelle, local file** | 5441 | 1.02 | 1.33 | 2144 | 2.68 | 3.42 | 99.0 |
| trestle | lamelle, S3 | 166 | 41.7 | 44.3 | 160 | 42.7 | 52.4 | 253 |
| trestle | lamelle, S3 + disk cache | 5294 | 1.14 | 1.52 | 154 | 45.6 | 48.6 | 250 |
| trestle | OpenSlide | 271 | 17.3 | 18.9 | 210 | 23.0 | 24.6 | 97.9 |
| trestle-cmu3 | **lamelle, local file** | 6507 | 0.96 | 1.17 | 2240 | 2.49 | 2.98 | 183 |
| trestle-cmu3 | lamelle, S3 | 190 | 38.4 | 45.1 | 179 | 39.5 | 52.5 | 360 |
| trestle-cmu3 | lamelle, S3 + disk cache | 5636 | 1.13 | 1.31 | 196 | 41.8 | 50.5 | 361 |
| trestle-cmu3 | OpenSlide | 256 | 17.4 | 19.8 | 201 | 22.7 | 23.8 | 162 |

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
    x-axis ["viewer lamelle 12219", "viewer lamelle S3 798", "viewer lamelle S3 + disk cache 6824", "viewer OpenSlide 682", "random lamelle 4919", "random lamelle S3 692", "random lamelle S3 + disk cache 2875", "random OpenSlide 178", "scan224@0.5 lamelle 43968", "scan224@0.5 lamelle S3 734", "scan224@0.5 lamelle S3 + disk cache 40250", "scan224@0.5 OpenSlide 5400", "scan512@4 lamelle 19466", "scan512@4 lamelle S3 237", "scan512@4 lamelle S3 + disk cache 8414", "scan512@4 OpenSlide 598"]
    y-axis "tiles/s, linear scale" 0 --> 50000
    bar [12219, 0, 0, 0, 4919, 0, 0, 0, 43968, 0, 0, 0, 19466, 0, 0, 0]
    bar [0, 798, 0, 0, 0, 692, 0, 0, 0, 734, 0, 0, 0, 237, 0, 0]
    bar [0, 0, 6824, 0, 0, 0, 2875, 0, 0, 0, 40250, 0, 0, 0, 8414, 0]
    bar [0, 0, 0, 682, 0, 0, 0, 178, 0, 0, 0, 5400, 0, 0, 0, 598]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| czi | **lamelle, local file** | 12219 | 8.94 | 15.2 | 1606 | 88.0 | 269 | 1244 |
| czi | lamelle, S3 | 798 | 158 | 163 | 784 | 159 | 166 | 777 |
| czi | lamelle, S3 + disk cache | 6824 | 19.2 | 33.1 | 1159 | 156 | 169 | 744 |
| czi | OpenSlide | 682 | 114 | 171 | 593 | 172 | 301 | 1761 |
| czi-zstd0 | **lamelle, local file** | 7778 | 6.34 | 7.85 | 5590 | 10.2 | 11.3 | 108 |
| czi-zstd0 | lamelle, S3 | 7075 | 6.67 | 6.69 | 4525 | 10.2 | 10.5 | 47.5 |
| czi-zstd0 | lamelle, S3 + disk cache | 6843 | 6.84 | 6.90 | 4488 | 10.4 | 10.5 | 48.3 |
| czi-zstd0 | OpenSlide | 1136 | 37.2 | 45.7 | 321 | 147 | 178 | 323 |
| czi-zstd1 | **lamelle, local file** | 7104 | 6.89 | 10.0 | 5235 | 11.9 | 12.5 | 135 |
| czi-zstd1 | lamelle, S3 | 5203 | 9.09 | 9.13 | 4058 | 11.5 | 11.6 | 54.2 |
| czi-zstd1 | lamelle, S3 + disk cache | 5000 | 9.41 | 9.44 | 4060 | 11.4 | 11.5 | 53.4 |
| czi-zstd1 | OpenSlide | 1088 | 40.3 | 46.5 | 350 | 135 | 159 | 326 |
| czi-jxr | **lamelle, local file** | 320 | 356 | 559 | 338 | 338 | 525 | 530 |
| czi-jxr | lamelle, S3 | 349 | 351 | 484 | 342 | 373 | 442 | 562 |
| czi-jxr | lamelle, S3 + disk cache | 364 | 346 | 497 | 348 | 346 | 484 | 516 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| czi | **lamelle, local file** | 4919 | 18.3 | 28.1 | 775 | 138 | 375 | 1651 |
| czi | lamelle, S3 | 692 | 168 | 243 | 682 | 164 | 246 | 955 |
| czi | lamelle, S3 + disk cache | 2875 | 34.3 | 49.2 | 1022 | 104 | 180 | 901 |
| czi | OpenSlide | 178 | 241 | 271 | 174 | 242 | 273 | 1729 |
| czi-zstd0 | **lamelle, local file** | 45675 | 0.08 | 13.3 | 41551 | 0.08 | 14.1 | 95.6 |
| czi-zstd0 | lamelle, S3 | 43632 | 0.12 | 22.7 | 34846 | 0.17 | 28.3 | 56.3 |
| czi-zstd0 | lamelle, S3 + disk cache | 42089 | 0.17 | 23.5 | 35952 | 0.14 | 27.5 | 55.2 |
| czi-zstd0 | OpenSlide | 384 | 71.6 | 82.1 | 381 | 71.6 | 112 | 172 |
| czi-zstd1 | **lamelle, local file** | 44101 | 0.08 | 13.9 | 40171 | 0.08 | 16.2 | 100 |
| czi-zstd1 | lamelle, S3 | 38712 | 0.14 | 25.6 | 34153 | 0.17 | 28.9 | 59.2 |
| czi-zstd1 | lamelle, S3 + disk cache | 38190 | 0.16 | 25.9 | 33435 | 0.16 | 29.5 | 63.9 |
| czi-zstd1 | OpenSlide | 388 | 71.5 | 72.5 | 381 | 71.6 | 92.7 | 221 |
| czi-jxr | **lamelle, local file** | 180 | 596 | 839 | 180 | 590 | 846 | 646 |
| czi-jxr | lamelle, S3 | 175 | 596 | 846 | 174 | 594 | 846 | 586 |
| czi-jxr | lamelle, S3 + disk cache | 177 | 610 | 827 | 175 | 600 | 841 | 537 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| czi | **lamelle, local file** | 43968 | 0.54 | 0.59 | 8683 | 2.71 | 5.13 | 254 |
| czi | lamelle, S3 | 734 | 37.7 | 41.6 | 704 | 37.9 | 44.0 | 196 |
| czi | lamelle, S3 + disk cache | 40250 | 0.58 | 0.79 | 1009 | 36.0 | 39.7 | 222 |
| czi | OpenSlide | 5400 | 1.88 | 3.50 | 1563 | 15.4 | 17.4 | 249 |
| czi-zstd0 | **lamelle, local file** | 3395 | 5.17 | 5.46 | 2457 | 7.25 | 9.07 | 39.2 |
| czi-zstd0 | lamelle, S3 | 2825 | 6.16 | 6.16 | 1858 | 9.53 | 9.53 | 42.6 |
| czi-zstd0 | lamelle, S3 + disk cache | 2904 | 6.06 | 6.06 | 1821 | 9.67 | 9.67 | 44.3 |
| czi-zstd0 | OpenSlide | 1182 | 11.5 | 13.0 | 867 | 18.6 | 21.3 | 59.5 |
| czi-zstd1 | **lamelle, local file** | 3127 | 5.59 | 6.40 | 2304 | 7.55 | 11.1 | 54.4 |
| czi-zstd1 | lamelle, S3 | 2098 | 8.45 | 8.45 | 1672 | 10.6 | 10.6 | 48.9 |
| czi-zstd1 | lamelle, S3 + disk cache | 2114 | 8.39 | 8.39 | 1666 | 10.6 | 10.6 | 49.8 |
| czi-zstd1 | OpenSlide | 1341 | 10.4 | 10.8 | 953 | 17.1 | 18.4 | 76.7 |
| czi-jxr | **lamelle, local file** | 976 | 32.3 | 34.5 | 928 | 33.9 | 36.7 | 136 |
| czi-jxr | lamelle, S3 | 668 | 50.6 | 60.5 | 655 | 51.8 | 61.9 | 148 |
| czi-jxr | lamelle, S3 + disk cache | 975 | 32.1 | 34.2 | 738 | 36.1 | 61.0 | 168 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| czi | **lamelle, local file** | 19466 | 0.37 | 0.41 | 3053 | 2.79 | 3.44 | 35.4 |
| czi | lamelle, S3 | 237 | 31.4 | 31.4 | 228 | 34.3 | 34.3 | 52.7 |
| czi | lamelle, S3 + disk cache | 8414 | 1.17 | 1.17 | 241 | 35.2 | 35.2 | 52.6 |
| czi | OpenSlide | 598 | 16.1 | 16.8 | 389 | 23.4 | 25.6 | 50.6 |
| czi-zstd0 | **lamelle, local file** | 1127 | 5.66 | 7.56 | 819 | 8.51 | 10.2 | 44.7 |
| czi-zstd0 | lamelle, S3 | 926 | 6.41 | 6.41 | 593 | 10.0 | 10.0 | 45.3 |
| czi-zstd0 | lamelle, S3 + disk cache | 893 | 6.65 | 6.65 | 613 | 9.68 | 9.68 | 46.5 |
| czi-zstd0 | OpenSlide | 377 | 15.3 | 23.8 | 282 | 22.1 | 24.4 | 63.5 |
| czi-zstd1 | **lamelle, local file** | 1035 | 6.09 | 9.33 | 765 | 9.29 | 11.5 | 65.5 |
| czi-zstd1 | lamelle, S3 | 685 | 8.69 | 8.69 | 543 | 10.9 | 10.9 | 51.5 |
| czi-zstd1 | lamelle, S3 + disk cache | 684 | 8.72 | 8.72 | 544 | 11.0 | 11.0 | 52.6 |
| czi-zstd1 | OpenSlide | 422 | 13.7 | 21.5 | 307 | 20.6 | 21.9 | 80.4 |
| czi-jxr | **lamelle, local file** | 458 | 15.5 | 16.7 | 410 | 17.7 | 18.9 | 37.2 |
| czi-jxr | lamelle, S3 | 175 | 41.0 | 41.0 | 164 | 44.7 | 44.7 | 51.0 |
| czi-jxr | lamelle, S3 + disk cache | 457 | 15.3 | 15.3 | 160 | 45.3 | 45.3 | 52.3 |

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
    x-axis ["viewer lamelle 1362", "viewer lamelle S3 1107", "viewer lamelle S3 + disk cache 1579", "random lamelle 1676", "random lamelle S3 1255", "random lamelle S3 + disk cache 1741", "scan224@0.5 lamelle 4515", "scan224@0.5 lamelle S3 1888", "scan224@0.5 lamelle S3 + disk cache 4281", "scan512@4 lamelle 447", "scan512@4 lamelle S3 304", "scan512@4 lamelle S3 + disk cache 442"]
    y-axis "tiles/s, linear scale" 0 --> 5000
    bar [1362, 0, 0, 1676, 0, 0, 4515, 0, 0, 447, 0, 0]
    bar [0, 1107, 0, 0, 1255, 0, 0, 1888, 0, 0, 304, 0]
    bar [0, 0, 1579, 0, 0, 1741, 0, 0, 4281, 0, 0, 442]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ome | **lamelle, local file** | 1362 | 66.4 | 94.8 | 1303 | 73.0 | 103 | 1468 |
| ome | lamelle, S3 | 1107 | 84.1 | 109 | 1072 | 93.1 | 118 | 1578 |
| ome | lamelle, S3 + disk cache | 1579 | 61.2 | 69.1 | 1089 | 95.9 | 122 | 1638 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ome | **lamelle, local file** | 1676 | 34.1 | 51.1 | 1601 | 36.2 | 54.0 | 921 |
| ome | lamelle, S3 | 1255 | 52.8 | 77.2 | 1111 | 57.3 | 88.1 | 1201 |
| ome | lamelle, S3 + disk cache | 1741 | 31.6 | 63.2 | 1053 | 65.4 | 86.1 | 1208 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ome | **lamelle, local file** | 4515 | 2.61 | 2.98 | 3889 | 3.36 | 4.00 | 251 |
| ome | lamelle, S3 | 1888 | 3.81 | 34.6 | 1793 | 4.01 | 36.2 | 324 |
| ome | lamelle, S3 + disk cache | 4281 | 2.72 | 3.72 | 1727 | 3.88 | 38.2 | 328 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| ome | **lamelle, local file** | 447 | 15.9 | 21.5 | 421 | 17.5 | 21.0 | 406 |
| ome | lamelle, S3 | 304 | 35.1 | 39.5 | 266 | 39.0 | 51.7 | 432 |
| ome | lamelle, S3 + disk cache | 442 | 14.3 | 16.7 | 260 | 47.6 | 65.6 | 440 |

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
    x-axis ["viewer lamelle 2236", "viewer lamelle S3 901", "viewer lamelle S3 + disk cache 3266", "viewer fastslide 1986", "random lamelle 9854", "random lamelle S3 5496", "random lamelle S3 + disk cache 10533", "scan224@0.5 lamelle 6938", "scan224@0.5 lamelle S3 1689", "scan224@0.5 lamelle S3 + disk cache 7447", "scan224@0.5 fastslide 4931", "scan512@4 lamelle 919", "scan512@4 lamelle S3 546", "scan512@4 lamelle S3 + disk cache 455"]
    y-axis "tiles/s, linear scale" 0 --> 15000
    bar [2236, 0, 0, 0, 9854, 0, 0, 6938, 0, 0, 0, 919, 0, 0]
    bar [0, 901, 0, 0, 0, 5496, 0, 0, 1689, 0, 0, 0, 546, 0]
    bar [0, 0, 3266, 0, 0, 0, 10533, 0, 0, 7447, 0, 0, 0, 455]
    bar [0, 0, 0, 1986, 0, 0, 0, 0, 0, 0, 4931, 0, 0, 0]
```

**read_region, viewer**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| tiff-strips | **lamelle, local file** | 2236 | 36.9 | 47.6 | 2094 | 39.3 | 50.8 | 299 |
| tiff-strips | lamelle, S3 | 901 | 96.7 | 105 | 848 | 106 | 114 | 242 |
| tiff-strips | lamelle, S3 + disk cache | 3266 | 24.8 | 30.3 | 1863 | 50.2 | 50.9 | 208 |
| tiff-strips | fastslide | 1986 | 42.3 | 45.5 | 1084 | 77.1 | 89.8 | 177 |
| tiff-strip-deflate | **lamelle, local file** | 1875 | 138 | 152 | 1826 | 145 | 157 | 383 |
| tiff-strip-deflate | lamelle, S3 | 1289 | 227 | 240 | 1072 | 274 | 288 | 284 |
| tiff-strip-deflate | lamelle, S3 + disk cache | 2014 | 134 | 148 | 1192 | 246 | 261 | 296 |
| tiff-strip-deflate | fastslide | 977 | 262 | 285 | 742 | 352 | 444 | 1277 |
| tiff-strip-lzw | **lamelle, local file** | 1835 | 141 | 160 | 1810 | 145 | 159 | 426 |
| tiff-strip-lzw | lamelle, S3 | 1253 | 233 | 246 | 1120 | 263 | 279 | 323 |
| tiff-strip-lzw | lamelle, S3 + disk cache | 1928 | 144 | 153 | 1123 | 260 | 275 | 324 |
| tiff-strip-lzw | fastslide | 778 | 347 | 488 | 658 | 428 | 532 | 1212 |

**read_region, random**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| tiff-strips | **lamelle, local file** | 9854 | 8.89 | 41.0 | 9497 | 9.27 | 43.0 | 270 |
| tiff-strips | lamelle, S3 | 5496 | 8.86 | 83.7 | 4720 | 10.4 | 97.9 | 282 |
| tiff-strips | lamelle, S3 + disk cache | 10533 | 12.9 | 36.3 | 7708 | 8.58 | 50.5 | 243 |
| tiff-strip-deflate | **lamelle, local file** | 380 | 78.3 | 186 | 372 | 85.6 | 220 | 1487 |
| tiff-strip-deflate | lamelle, S3 | 370 | 17.7 | 2646 | 364 | 17.7 | 2718 | 565 |
| tiff-strip-deflate | lamelle, S3 + disk cache | 388 | 17.8 | 2554 | 369 | 17.6 | 2476 | 616 |
| tiff-strip-deflate | fastslide | 97.4 | 345 | 395 | 96.0 | 355 | 422 | 1936 |
| tiff-strip-lzw | **lamelle, local file** | 384 | 79.3 | 184 | 379 | 84.6 | 203 | 1546 |
| tiff-strip-lzw | lamelle, S3 | 371 | 17.4 | 2471 | 364 | 17.7 | 2517 | 475 |
| tiff-strip-lzw | lamelle, S3 + disk cache | 384 | 17.5 | 2475 | 365 | 17.7 | 2525 | 530 |
| tiff-strip-lzw | fastslide | 97.4 | 330 | 383 | 96.1 | 336 | 404 | 1792 |

**read_region, scan224@0.5**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| tiff-strips | **lamelle, local file** | 6938 | 5.65 | 9.07 | 6072 | 6.61 | 10.9 | 68.0 |
| tiff-strips | lamelle, S3 | 1689 | 25.2 | 42.3 | 1623 | 22.4 | 47.5 | 87.2 |
| tiff-strips | lamelle, S3 + disk cache | 7447 | 6.16 | 7.80 | 2225 | 7.93 | 45.3 | 105 |
| tiff-strips | fastslide | 4931 | 7.69 | 10.7 | 2613 | 16.3 | 21.6 | 42.5 |
| tiff-strip-deflate | **lamelle, local file** | 540 | 102 | 127 | 519 | 105 | 132 | 134 |
| tiff-strip-deflate | lamelle, S3 | 304 | 194 | 218 | 271 | 210 | 252 | 204 |
| tiff-strip-deflate | lamelle, S3 + disk cache | 541 | 103 | 128 | 373 | 116 | 219 | 199 |
| tiff-strip-deflate | fastslide | 317 | 184 | 206 | 231 | 246 | 293 | 331 |
| tiff-strip-lzw | **lamelle, local file** | 545 | 111 | 117 | 533 | 114 | 120 | 144 |
| tiff-strip-lzw | lamelle, S3 | 307 | 199 | 209 | 295 | 191 | 235 | 250 |
| tiff-strip-lzw | lamelle, S3 + disk cache | 543 | 109 | 119 | 408 | 84.7 | 221 | 249 |
| tiff-strip-lzw | fastslide | 398 | 151 | 159 | 314 | 190 | 207 | 276 |

**read_region, scan512@4**, 4 threads

| slide | library | warm tiles/s | p95 ms | p99 ms | cold tiles/s | p95 ms | p99 ms | warm peak MiB |
|---|---|--:|--:|--:|--:|--:|--:|--:|
| tiff-strips | **lamelle, local file** | 919 | 1.20 | 1.83 | 690 | 1.81 | 2.12 | 27.3 |
| tiff-strips | lamelle, S3 | 546 | 1.78 | 1.78 | 457 | 2.13 | 2.13 | 41.5 |
| tiff-strips | lamelle, S3 + disk cache | 455 | 2.14 | 2.14 | 461 | 2.11 | 2.11 | 70.2 |
| tiff-strip-deflate | **lamelle, local file** | 7.25 | 162 | 162 | 6.82 | 183 | 183 | 196 |
| tiff-strip-deflate | lamelle, S3 | 4.39 | 228 | 228 | 3.34 | 299 | 299 | 304 |
| tiff-strip-deflate | lamelle, S3 + disk cache | 7.25 | 138 | 138 | 3.38 | 296 | 296 | 309 |
| tiff-strip-deflate | fastslide | 3.92 | 257 | 257 | 2.95 | 357 | 357 | 445 |
| tiff-strip-lzw | **lamelle, local file** | 7.73 | 158 | 158 | 7.06 | 163 | 163 | 207 |
| tiff-strip-lzw | lamelle, S3 | 4.48 | 223 | 223 | 3.44 | 291 | 291 | 321 |
| tiff-strip-lzw | lamelle, S3 + disk cache | 7.59 | 132 | 132 | 3.50 | 286 | 286 | 326 |
| tiff-strip-lzw | fastslide | 4.78 | 225 | 225 | 3.84 | 277 | 277 | 306 |

¹ Not comparable: fastslide reads another image than lamelle there (or pixels that cannot be compared), so the cell is not timed and is left out of every ratio ([the same-image check](#how-we-benchmark)).

- tiff-strips (random, scan512@4): fastslide lists the file's separate 500 x 300 and 250 x 250 images as levels 4 and 5 and reads them where lamelle reads its 750 x 500 last level.

## Where lamelle is slower

Every cell where lamelle on local files reads fewer tiles per second than OpenSlide or fastslide. [ROADMAP.md](ROADMAP.md) says why and what we plan.

| slide | read | scenario | pass | threads | lamelle | other | other tiles/s | lamelle ÷ other |
|---|---|---|---|--:|--:|---|--:|--:|
| vmu | read_region | scan512@4 | cold | 1 | 470 | OpenSlide | 616 | 0.76 |
| vmu | read_region | scan512@4 | cold | 4 | 493 | OpenSlide | 562 | 0.88 |
| vmu-fract | read_region | scan512@4 | cold | 1 | 431 | OpenSlide | 564 | 0.77 |
| vmu-fract | read_region | scan512@4 | cold | 4 | 411 | OpenSlide | 506 | 0.81 |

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
setup of each scenario). The reference numbers above were made with 16 and with as many as threads: do not
compare the two. That pass reads the same scenarios at the same thread counts,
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
it reads the same image as lamelle. Each planned read must be the same rectangle of the same
level (the same index in both libraries), whatever size each library gives that level, or else
a read of a level of the same size (sides within 1 %). Then the pixels must be close to
lamelle's on six reads (more, up to 64, until one shows detail): 16 px block means at most 8
apart on average, at their best alignment (within 32 px, widened by the difference of the two
levels' sides, at most 160 px). JPEG decoders and OpenSlide's resampling pass; another level or
another image fails. A cell that fails is "not comparable": not timed, shown as `n/c`, left out
of every ratio, with its reason; a check that cannot run (a library that cannot open the slide,
crashes or takes more than 15 minutes) makes the cell an error, never a timed cell. In the
reference run ([Summary](#summary)) it found fastslide 0.8.6 reading another image or level than lamelle on
the strip TIFF pyramid (random and scan512@4), Huron (all but scan224@0.5; there, fastslide cannot
decode the tiles of the uncompressed Huron slide), both Trestle slides (fastslide ignores Trestle's tile
overlaps: its level 0 is 46592 px wide where lamelle's and OpenSlide's is 40000), one scene of
the CZI and another image of the OME-TIFF; on the zstd CZI it returns samples that are not 8-bit.
The cells left out on this page are those of the reference run.

### The runs on AWS

The [benchmark site](https://azavalon.github.io/lamelle/) also shows runs made by hand on AWS, for the
releases and for some commits: choose "AWS" as the machine. All were made under these conditions:

| | |
|---|---|
| Machine | EC2 `m6a.2xlarge`: AMD EPYC 7R13, 4 cores (8 vCPU), 32 GiB of memory (26 GiB for the benchmark), used by one benchmark at a time. Each slide is read by every library on the same machine |
| Disk | EBS `gp3` volume, 90 GiB, provisioned with **6,000 IOPS and 500 MB/s**. It holds the slides and lamelle's disk cache |
| Limit of the machine | 312.5 MB/s and 12,000 IOPS with EBS over time, more only in bursts: a long run that reads from the disk can get less than the 500 MB/s of the volume |
| S3 | a bucket in the same region (`eu-west-3`); the network of the machine gives 3.125 Gbit/s, up to 12.5 in bursts |
| Libraries | OpenSlide 4.0.1, fastslide 0.8.6 and lamelle, each with a tile cache of 1 GiB and as many threads as the run: 1 or 4, on as many cores |
| Reads at once | local files: `viewer` 48, `random` 16, the scans as many as threads; S3: `viewer` 48, `random` and the scans 32 |
| Cold | local files: the slide is dropped from the page cache before each repetition of the workload; S3: the first pass, with an empty disk cache |
| Warm | local files: the slide is in the page cache; S3: the second pass, where the disk cache holds what the first one fetched. Its files are still in the page cache, so the disk is not read |
| Numbers | the median of 3 repetitions |

Each version ran in the benchmark program of its own release, started with the same options; the code
that chooses and times the reads is the same in all of them. To know when comparing versions:

- 0.1.0 was measured with the C decoders (libjpeg-turbo, OpenJPEG), as its benchmark chose them. Later
  versions use lamelle's default decoders.
- The program that reads with lamelle is built without fastslide for every version. Loading that library, even
  unused, moves the stacks of the threads, which alone changed the speed of a slide by up to 15 %.
- Every version read a slide on the same machine, but for ten slides of 195372f, read on another machine of the
  same type: `philips`, `avs-stack`, `vmu-odd`, `isyntax`, `isyntax-v2`, `czi-zstd1`, `czi-jxr`, `tiff-strips`,
  `ome` and `huron-raw`. OpenSlide has the same speed in all runs on average (within 0.5 %); fastslide
  was 2 % slower in the run of 195372f. Single cells differ more, most of all cold ones.
- lamelle reads the `bif` slide at slightly different places in 195372f and in the releases.
- Cold reads of the VMU slides in S3 change by several times from one repetition to the next.

The AWS limits come from Amazon's pages on [EBS-optimized
instances](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/ebs-optimized.html) and [general purpose
instances](https://docs.aws.amazon.com/ec2/latest/instancetypes/gp.html).
[bench/README.md](bench/README.md#a-run-on-aws-for-the-site) says how to add a run.

## Run it again

In the CI image (`docker run --rm -it -v "$PWD:/w" -w /w ghcr.io/azavalon/base:0.5.1-lamelle-debian-dev`,
with the OpenSlide and fastslide of the reference run), with the slides downloaded
(`make pull-slides`) and the AWS_* variables of the bucket set:

```sh
make bench-compare BENCH_SLIDES=svs                          # lamelle, OpenSlide, fastslide
make bench-self BASE=origin/develop BENCH_SLIDES=svs          # this tree against develop
```

Results go to `target/bench`: `fs/` (local files) and `bucket/` for `bench-compare`, each with
its `README.md`, `summary.json` and `results.jsonl`; `ab.md` and `ab.json` for `bench-self`.
`lamelle-bench` itself has more options ([bench/README.md](bench/README.md)).
