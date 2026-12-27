# Roadmap

On local slides, lamelle 0.4.0 (measured at commit a781fe5, before its last small fixes) read on
average 11.40 times as fast as OpenSlide (geometric mean over 320 compared cells) and 3.27 times as
fast as fastslide (188 cells). It was slower in 4 of those cells, all against OpenSlide. This page
lists the work planned to close those gaps and the other cases where lamelle is slower than it could
be. Numbers are tiles per second from [BENCH.md](BENCH.md): "t1" and "t4" are 1 and 4 threads, "cold"
and "warm" are an empty and a full page cache. Nothing here changes pixels.

## Performance (local files)

### Cold scans of Hamamatsu VMU slides (4 cells slower than OpenSlide)

Cold 512-pixel scans (`scan512@4`) of VMU and VMU-fract are at 0.78 to 0.96 of OpenSlide.
Worst: VMU-fract t1, 424 vs 545. Warm scans of the same slides are 4.8 to 6.9 times as fast as
OpenSlide, so the loss is in reading from disk.

### Copy-free reads of uncompressed tiles

Warm reads of uncompressed slides (VMU, raw CZI, raw DICOM) decode each tile into a new cached
buffer, then copy it to the output: the copy is done twice and new buffers cost page faults.
Idea: when a read owns its output, copy uncompressed tiles straight from the file into it, with
no cache entry. About 20 % less CPU per tile.

### Page-cache advice once per slide

Each open asks the kernel to read ahead the file windows it touches, even when they are already
in memory, so a program that opens one slide many times pays it each time. Idea: remember the
advice per file across opens, with bounded memory. (Asking the kernel first is slower.)

### iSyntax reopen

Opening an iSyntax slide again parses the header again. Idea: reuse the first parse.

### Not measured by the benchmark: Deep Zoom on VMU

The benchmark reads Deep Zoom tiles as regions; it does not time lamelle's Deep Zoom layer. When
an early version did, Deep Zoom reads of VMU slides were at 0.48 to 0.99 of OpenSlide where
plain reads of the same slides were 2 to 11 times as fast. The layer has changed since.
Idea: profile a Deep Zoom tile on VMU; tiles are uncompressed, so it should cost about as much
as a plain read.

## Performance (S3 / HTTP)

### MIRAX from S3 with a full disk cache

With the disk cache, the warm pass finds on disk what it reads. MIRAX still reaches only 0.51 of the
local file's speed there, where 17 of the 28 slides reach 0.9 or more (geometric mean over scenarios
and thread counts).
Idea: profile one warm pass.

## Performance (browser)

Measured on a laptop with Firefox, 1 and 4 workers, and slides on a local HTTP server. Over that
server, the WebAssembly module reads at 0.31 of the native library's speed. On local files, it
reads at 0.19.

### JPEG decoding in the browser

lamelle-jpeg has WebAssembly SIMD kernels (simd128, relaxed-simd optional), about 0.4 of its
native AVX2 speed in Node. To measure in the browser.

### One new buffer per read

Each read copies its result (3 MiB for a 1024 px region) out of the module's memory into a new
array: 10 to 17 % of a worker's time. Idea: let the page hand buffers it has finished with back
to the worker, or read into a buffer the caller gives.

### Four workers, twice one

Four workers read about twice as fast as one, not four times: the time of a read in a worker
grows from 7 ms to 10 to 14 ms, and workers wait 30 to 40 % of the time. Sending reads to an idle
worker when the owner is busy did not help. Idea: measure each worker's CPU time against its wall
time, the garbage collection of results, and memory bandwidth.

## Platforms

### Pixel references on aarch64

Linux aarch64 is tested, but the stored pixel references (golden set) are x86-64 only. Idea: add
an aarch64 golden set.

## Bindings

### Node.js

The npm package runs in browsers only: it needs Web Workers, `ImageBitmap` and the browser's
private file storage, which Node.js does not have. A server in Node.js has no binding today.
Idea: a native Node.js addon (napi-rs) over the Rust crate, with real threads and local files, as
the Python binding does. A Node.js build of the WebAssembly module would be
less work but keeps its speed, about a fifth of the native crate's.
