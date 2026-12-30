# Design notes for a whole-slide image reader

General principles for reading whole-slide images (WSI) in a server: many slides open in one
process, many threads reading regions, files on local disks or in object storage. Each principle
comes with its reason and, where one was taken, the measurement behind it. lamelle follows them;
[`../ARCHITECTURE.md`](../ARCHITECTURE.md) says how, module by module. The format specifications
in this directory say what is in the files; this note says how to read them.

Contents:

1. [API surface](#1-api-surface)
2. [Opening a slide and metadata](#2-opening-a-slide-and-metadata)
3. [File I/O](#3-file-io)
4. [Object storage](#4-object-storage)
5. [Caching decoded tiles](#5-caching-decoded-tiles)
6. [Concurrency](#6-concurrency)
7. [Decoding](#7-decoding)
8. [Geometry, rounding and painting](#8-geometry-rounding-and-painting)
9. [Memory](#9-memory)
10. [Testing for pixel parity](#10-testing-for-pixel-parity)
11. [Measuring](#11-measuring)

---

## 1. API surface

**Keep it small.** What callers of a slide reader need: open (format detected for them), the
levels (sizes, downsamples, tile sizes), the best level for a downsample, a region read, the
properties (vendor, pixel size, objective power, bounds, background colour, raw vendor values),
the associated images and the ICC profile, and one process-wide cache budget. Everything else
(per-handle cache objects, integer-width variants of each call, NULL-terminated lists) is the
shape of a C API, not a need.

**One handle, shared.** A slide handle is cheap to clone, `Send + Sync`, and every method takes
`&self`. A handle that needs `&mut` to attach a cache, or that keeps per-read state, cannot be
shared between the threads of a server, and every caller ends up building its own pool of
handles.

**Errors are values.** Each call returns its own `Result`. A sticky error state on the handle
(after the first error every call fails) turns one damaged tile into a dead slide. Error variants
are the decisions a caller makes: retry, not found, unsupported format, corrupt data, bad request.

**Region coordinates are in the pixels of the level read** (lamelle's choice; OpenSlide uses
level-0 coordinates). Downsamples are often not integers (4.0001, 3.9999, 16.0005 on real
scanners), so a level-0 origin maps to a fractional position in the level, which forces either
resampling or a rounding the caller cannot see. With level coordinates a read is an exact copy of
stored pixels. Callers converting from level 0 do the rounding themselves, once, where they can
see it.

**Output RGB8, background where there is no data.** Three bytes per pixel, row-packed, ready for
an encoder or an array library. RGBA (alpha 0 where there is no data) is an option, not the
default path. Premultiplied ARGB is a 2D graphics library's internal format; converting to and
from it costs full-size passes per read. A `read_into` variant writes into the caller's buffer:
a server reading tiles in a loop allocates nothing per read.

**No chunking of large regions.** Splitting a read into 4096-pixel pieces exists only to respect
a graphics library's surface limits. Without one, a read is one plan.

**Best level with a tolerance.** "The finest level whose downsample is at most the requested
one" picks the level above when a native level is 16.0005× for a 16× request, and then reads 16
times the pixels. A relative tolerance (1 %) picks the intended level for 16.0005 and 3.9999
alike. lamelle keeps OpenSlide's strict rule in `Slide::best_level` (compatibility) and
selects Deep Zoom levels with the 1 % tolerance by default (`LevelSelection::FinerWithin(0.01)`;
[ARCHITECTURE, Crate layout](../ARCHITECTURE.md#crate-layout)).

**No per-channel core.** A brightfield region is RGB. An API whose backends return one channel
at a time reads every region three times, or forces a fallback path that does. Multi-channel and
Z planes, when supported, are an extra parameter, outside the brightfield fast path.

## 2. Opening a slide and metadata

**Parse once.** Detection reads a fixed header (and at most the first directory) and hands what
it parsed to the format's reader. Detectors that each parse the whole file, followed by an open
that parses it again, multiply the cost of opening (three full parses of every directory, every
tag value included, were seen in one design), and on an object store every parse is a chain of
round trips. Parsing a TIFF twice to tell its variants apart is the same mistake.

**Lazy values.** A directory parse keeps `(tag, type, count, offset)`. Small values are decoded
on the spot; a large value (ICC profile, XML description, tile offsets) is a reference
`(offset, length)` read when something asks for it. Reason: a GT450 scan stores a 13 MB ICC
profile in every directory. Reading every tag value at open and keeping the parsed directories
cost 93 MiB per open slide (7 directories × 13 MB); with lazy values an open slide costs about
1 MiB. At 50 open slides that is 4.5 GiB against 50 MiB.

**Do not keep the parse.** Once the levels are built, the directory list is dropped; what reads
need (tile tables, JPEG tables, positions) lives in per-level structures. Do not store the same
table twice (raw bytes in the directory and decoded arrays).

**Tile tables loaded once per level, in one go.** The whole offset and byte-count arrays of a
level are fetched together on first use, parsed once, and kept in the metadata cache, where
every later read finds them without a lock. A lookup per tile under an index-wide lock,
with small reads when the table was not loaded yet, puts every read of the slide behind one
lock.

**Large indexes in pieces.** When a level's index is huge (NDPI restart offsets: 370k entries,
3 MB on one level 0), a read loads only the entries it needs. Parsing the whole table on the
first read held three of four threads for the length of the parse on every newly opened slide;
reading per block gave +23 % on 256 px scans at 4 threads.

**No lock during open, no registry lock.** A process-wide lock held while a format factory opens
and parses a file serialises every open in the process. Format detection is a static list.

**No global mutable state but the cache.** Per-slide indexes live in the slide. A process-global
map keyed by path is stale when the file is replaced and, without eviction, grows with every
file the process ever opened.

**Check sample layouts at open.** Compression, bits per sample, samples per pixel and sample
format are checked when a level is built, so a slide whose tiles cannot be decoded fails once
with `Unsupported` instead of on every tile.

**Validate every size from the file before allocating.** Directory chains bounded, entry counts
bounded, value ranges checked against the file length with overflow checks, tile and block sizes
capped. A damaged file returns an error; it never panics and never allocates gigabytes.

## 3. File I/O

**One descriptor per file, positional reads.** Open each physical file once and read it with
`pread` (`read_exact_at`) from any thread: no cursor, no seek, no mutex, no buffered reader, no
handle pool. `pread` on one descriptor is thread-safe.

**Never open a file per read or per tile.** Reopening by path costs an `open`, an `fstat` and a
`close` per call; done per out-of-line tag value or per tile it multiplies, and in multi-file
formats it was the default path of every tile. Measured at 0.1 to 3 % of a read where the file is
small and cached; the cost grows with metadata-heavy files and network file systems. Multi-file
formats (MRXS data files, VMS JPEGs, DICOM series) open each data file once, at open, or (MRXS
data files on object stores) on its first read.

**Read exactly the bytes needed.** One positional read of `[offset, offset + length)` per tile.
Reading "from the tile to the end of the file" is a latent bug on data files of hundreds of MB.

**Map local files.** With a read-only memory map, the bytes of a tile are a zero-copy slice of
the page cache, decoded in place. On MRXS, whose reduced levels hold large, often uncompressed
tiles, the kernel's copy into a buffer was 30 % of the CPU; with the map 12 % was left, +7-15 %
tiles per second. Other formats, whose compressed tiles are small next to their decode, are
unchanged. The cost: a file truncated while mapped kills the process with SIGBUS, so the map is a
setting ([ARCHITECTURE, Local files](../ARCHITECTURE.md#local-files)).

## 4. Object storage

On an object store a read costs round trips first, bytes second, and there is no page cache.
Every principle below follows from that ([ARCHITECTURE, I/O](../ARCHITECTURE.md#io)).

**Opening is a chain of dependent reads: shorten it.**
- No HEAD: open with one ranged GET of the first block; the response gives size and ETag.
- Small whole files (INI, index files) in one plain GET.
- No existence checks that the next read makes anyway.
- Independent reads concurrently (the other files of a DICOM series, batches of index ranges).
- Speculate where writers are predictable: fetch the first TIFF directory together with the last
  MiB of the file (small levels, label and macro are often written last), then every small
  out-of-line value of every directory in one batch. NDPI 111 → 68 ms, Philips TIFF 290 → 181,
  BIF 274 → 210 at 20 ms per request.

**Plan before fetching.** A reader that lists every byte range of a region before sending
anything can sort them, merge neighbours (gap ≤ 32 KiB, 64 KiB for iSyntax, or wasted bytes below
the useful ones; merged requests under 8 MiB) and send the merged requests concurrently. Against
tile-by-tile reads: ×2-9 throughput and ÷8-14 bytes per read
([ARCHITECTURE, The store](../ARCHITECTURE.md#the-store)).

**Cap requests in flight.** Stores answer overload with errors (HTTP 500 from a test server at 64
concurrent readers, 503 SlowDown on AWS), and more requests do not add throughput. One cap for
each engine (64 by default).

**Small reads through a block cache.** Headers, directories, tile tables and codeblocks come in
bursts of neighbours; aligned blocks (1 MiB, 256 KiB for formats of many small tiles) let one GET
serve the burst.

**Adaptive readahead.** Scans read neighbouring tiles, which neighbour in the file. Readahead
must detect a walk from a long history of requests (a Deep Zoom scan down columns continues a row
about 100 requests later; column-major files need thousands), follow it in either direction (some
formats store rows bottom to top: BIF 256 px scan GETs 4,758 → 1,328, p95 31 → 16 ms), and turn
itself off when its chunks go unused. Chunk sizes are per format: large tiles want large chunks
(SVS GETs 1,261 → 647), many small tiles want small ones (Philips TIFF +35 % tiles/s at 256 KiB)
([ARCHITECTURE, The store](../ARCHITECTURE.md#the-store)).

**Give object stores a page cache on local disk.** Without one, a full scan downloaded 1.3 to 3.2
times each file (72 times for iSyntax, whose codeblocks thrashed the memory caches); bigger
memory caches only moved the problem. A sparse file per object, keyed by path, size and ETag,
with claims so that concurrent readers of the same bytes fetch them once, brings re-fetching to 0
and object-store scans within -5 … +6 % of a block volume on six formats
([ARCHITECTURE, The store](../ARCHITECTURE.md#the-store)).

**Requests cost CPU too.** About 0.3 ms and 140 allocations per GET in a typical HTTP client
stack: formats with many small requests per read feel it. Merging and caching cut CPU as well as
latency.

## 5. Caching decoded tiles

**One cache for the process, with a byte budget.** Per-slide caches make memory grow with the
number of open slides (50 slides × 32 MiB = 1.6 GiB per process) and keep a busy slide from using
the room of idle ones. A single 1 GiB budget matched per-slide caches in speed on a mixed
workload. A cache that is opt-in, or created per handle by default, is a cache most callers do
not get.

**Every reader goes through it, by construction.** When each reader has to remember to call the
cache, some do not: whole formats decoded every tile on every read. With a 1 GiB cache, a format
without caching stayed at 190 reads/s where a cached one went from 1,340 to 4,054. The shared
read path does the lookup; a format only says how to decode one tile.

**Single flight.** Concurrent misses on one key wait for one decode. Without it, every reader
that needs a tile decodes it: −35..55 % wall time at 8-20 callers with it, −31 % wall and −66 %
CPU on DICOM with 8 threads, and iSyntax with 16 threads decoded the same wavelet blocks 16 times.
Regions smaller than the stored tiles (Deep Zoom 256 px over 512 px tiles, NDPI blocks) make
these collisions the common case. A reader waiting for another's decode must hold no claim of its
own (no deadlock), and must take the claim over if the other read failed.

**Values are shared pointers to the decoder's buffer.** The decoder writes into the buffer the
cache keeps (`Arc<Chunk>`): no copy on insert, none on hit, and a tile evicted while a read paints
it stays valid. Removing a copy on insert cut CPU by 23-31 % on DICOM and 23 % on MRXS.

**Sharded, read lock on hits.** A cache behind one mutex, taken even on hits (strict LRU splices a
list on every hit), is one contended lock for the process: 23× more context switches and −25 %
on NDPI and MRXS. Shards must still be large enough for many of the largest tiles (a 1024² RGB
tile is 3 MiB): tiles fall on the shards at random, and a shard with room for few of them drops
some while others have room. One shard per 128 MiB: tiles of 3 MiB that fill 80 % of a cache of
1 GiB lose 2 % of them at each pass, against 23 % with shards of 16 MiB. The price is on bare
lookups from 16 threads: 52 million a second against 86 at 1 GiB (8 shards, not 64), and 26 against
65 at 256 MiB (2 shards, not 16). Reads do far more than look tiles up: those that only hit, of
64 or 512 pixels, are as fast in both.

**Scan resistance.** A bulk scan (an analysis job reading every tile, say) must not flush a
viewer's working set. A CLOCK-Pro-like
policy does that, but its share of "hot" entries matters: with 97 % of the room for hot entries,
a scan (each tile read about twice) kept stale hot tiles while new cold ones were evicted before
their second use, and large tiles thrashed. Half the room for hot entries measured best on scans
and mixed workloads ([ARCHITECTURE, Claims and the chunk cache](../ARCHITECTURE.md#claims-and-the-chunk-cache)).
The large tiles, kept apart, follow the same rule: they take room from the others only once they
are read again after they were dropped.

**Integer keys with a per-content id.** `(slide id, image, level, kind, index)`, the slide id a
small integer the engine gives each slide content (its place, its driver and the version of
each of its files): two opens of one file share cached chunks, a replaced file gets a new id.
String keys (file paths) cost a hash of a string per lookup, alias when a file is replaced, and
store the key twice in list-plus-map designs.

**Cache the unit of decode.** The key is what one decode produces: a stored image whose
sub-tiles are painted separately (MRXS), a block of restart segments (NDPI), a codeblock
(iSyntax). Caching the sub-tile instead decodes the same image once per sub-tile.

**Store RGB, 3 bytes per pixel.** A 4-byte ARGB cache holds a third fewer tiles in the same
budget.

## 6. Concurrency

**No thread per tile, no pool per slide, no pool per read.** Threads spawned per tile on every
read, or a pool per slide, multiply: 100 slides × 8 threads, 64 requests × 20 threads,
oversubscribe the machine and context switches eat the gain.

**Do not fan out every read.** Sending every tile of every read to a process-wide pool and
blocking the caller makes one read fast, but on a loaded server every read pays hand-offs and
idle-thread spinning: decoding on the calling thread instead cut CPU per tile by 25-40 %, and CPU
per read by 36 % with 8 threads on one slide.

**Decide per read.** One CPU pool (one thread per core) for the process, and a cheap decision per
read from a counter of reads in progress: a lone read with several heavy tiles fans out to idle
cores; a loaded server decodes on the callers' threads; an overloaded one queues decodes on the
pool so that no more decodes run than cores (p99 latency ÷3-4, memory ÷2 at 64-256 readers)
([ARCHITECTURE, The decode pool](../ARCHITECTURE.md#the-decode-pool)).

**"Heavy" depends on the codec.** Hand-off pays from about 256K pixels for JPEG, 64K for JPEG
2000 (a 256² J2K tile takes 0.7-1.6 ms). A single large J2K tile on an idle machine can use the
codec's own threads (6.55 → 3.49 ms with 4), never under concurrent load (-15 % at 20 readers).

**Light tiles are shared, not sent.** A window of 1024 px of a slide with 256 px tiles is 25 light
tiles, a few milliseconds of work: a lone read shares them with the idle cores. A job a tile costs a
wake and a wait each, and groups made in advance wait for the slowest thread; one list that the read and
its helpers take from has neither cost. A lone caller reads such windows 1.4 to 3.5 times faster (8
threads on 4 cores) for up to twice the CPU time, as two threads then share a core. A helper that kept
its core until the list was empty would hold back the reads that come meanwhile: it leaves between two
tiles once more is in progress than there are threads, or once a decode waits for a slot (else a read of
heavy tiles that began beside it ran them all on its own thread). A caller between two reads looks idle
for an instant: with one caller per thread, helpers took such cores, and the slowest reads of a scan by
8 callers took 12 to 20 % longer. So the reads count as many as lately.

**Only decodes go to the pool.** Waits, I/O and painting stay on the caller. Running whole reads
on the pool was up to 2.5× slower: pool threads blocked in waits and the pool ran dry. A pool
thread must never wait on the pool while holding a claim: it may steal a task that waits for that
claim (a deadlock seen in testing).

**Paint order never depends on completion order.** Decode in any order, paint in a fixed order.
Painting overlapping tiles from pool tasks onto a first-writer-wins map gives pixels that differ
from run to run.

**No global lock in the decode path.** A codec library with a process-wide cache lock made
threaded reads of one format 2.2× slower than they should be. A parser that is not thread-safe is
used under a lock for the read only, never for the decode.

**Separate I/O threads from CPU threads.** Object-store requests run on a small async runtime (4
threads were enough at 20 ms per request) so that network replies never queue behind decodes.
An async API pays off where storage has latency (S3, 64 readers: p99 0.7 s instead of 2.8 s,
760 MiB instead of 1.4 GiB); on local disks a blocking API on a fixed pool is as fast.

## 7. Decoding

**Decode straight into the tile buffer.** No intermediate RGBA, BGRA or ARGB image, no
conversion pass; each copy of a full tile is a full pass over memory.

**One decoder call per unit, not per segment.** NDPI and VMS levels are JPEGs cut by restart
markers. Joining a block of segments into one stream (size patched in the frame header, restart
markers renumbered, last one replaced by EOI) decodes it in one call; per-call setup dominated
when each segment was decoded alone. Abbreviated TIFF tiles are joined to their `JPEGTables` in
one buffer the same way.

**Make sure fast paths are taken.** A DCT-scaled decode (1/2, 1/4, 1/8 in the IDCT) makes NDPI
reduced levels cheap, but a decoder that silently disables scaling when the stream has restart
markers falls back to a full decode plus downscale: 11 reads/s against 230 for a scaled decode at
4 µm/px, and pixels that differ (mean 10, max 210). Test that the scaled path runs on the streams
the format produces.

**Accurate decoding.** Use the codec's accurate integer IDCT and fancy upsampling. Fast-IDCT,
no-upsampling modes are quicker but give pixels that differ from OpenSlide's; pixel parity
(section 10) wins.

**Check decoded geometry.** A decoded tile is compared with the size its directory or header
declares before it is painted: a mismatched tile is an error (or paints only what it has), never
an out-of-bounds copy.

**Per-thread decoder contexts and scratch buffers.** A decompressor and its buffers per thread,
reused, avoid setup and allocations per tile.

**Rust codecs only.** One decoder per format, all Rust (lamelle-jpeg, lamelle-j2k,
lamelle-jxr, lamelle-zstd). On the benchmark (x86-64 and arm64, every slide) they read as fast as
libjpeg-turbo, OpenJPEG and libzstd or faster (JPEG ×1.3 to ×1.7, JPEG 2000 ×1.04 to ×1.5,
Zstandard CZI ×1.17), so the C decoders were removed: no build tool for C codecs, and no
setting that changes pixels ([ARCHITECTURE, Codecs](../ARCHITECTURE.md#codecs)).

**Compiler flags change pixels.** With FMA contraction allowed, the 9/7 wavelet inverse and the
colour transform of JPEG 2000 round differently from a baseline build: about 3 bytes in 100,000
off by 1. The golden corpus is therefore recorded for one CPU level, x86-64-v3, and no other native
build is compared with it.

**Colour conversions by table.** YCbCr to RGB through 256-entry tables, chroma terms once per
pixel pair, nearly doubled 4:2:2 JPEG 2000 throughput against a per-pixel floating-point loop.

## 8. Geometry, rounding and painting

**Geometry is a contract.** Level sizes, downsamples and placements decide which pixel is where;
annotations and regions of interest depend on them. Two readers of the same BIF file disagreeing
on level 0 (86,673 against 114,943 pixels wide) cannot share coordinates. Follow OpenSlide's
geometry wherever OpenSlide reads the format, including its rounding.

**Nominal downsamples where the format defines them.** Pyramids built by halving with rounding up
(`ceil(w / 2)`) have power-of-two downsamples; `size[i] × 2^i` is not `size[0]`, and a downsample
computed from sizes is not what the format means. Where the format gives no downsample, OpenSlide
computes the mean of the width and height ratios, and requires downsamples to increase.

**Compute positions in the coordinates of the level read.** Deep Zoom tile regions computed
through level 0 (round the level-0 origin, then divide by a non-integer downsample) start one
pixel off their neighbour's end; computed in native-level coordinates, tiles neither overlap nor
leave gaps.

**Integer offsets: copy rows.** When a tile's origin in the output is integral (every tiled TIFF,
NDPI or DICOM level), painting is a clipped `memcpy` per row. A general compositor (per-pixel
blending, saturation emulation) for that case is pure cost: replacing it with an integer-offset
copy took one region from 11.5 to 0.4 ms with byte-identical output.

**Fractional offsets: round, do not resample.** MRXS and BIF tiles sit at measured, fractional
positions. Placing them at the nearest whole pixel, in OpenSlide's paint order (bottom-right on
top), gives the same data a sub-pixel shift away from a bilinear composite; the bilinear
compositor (per-pixel `f64` sampling, up to 64 multiply-adds per channel-pixel in its general
branch) was 94 % of the CPU on MRXS. Rounding cut MRXS CPU tenfold. If resampling is ever
needed, compute the weights once per tile (the fraction is constant across it) in fixed point.

**Deterministic overlaps.** Overlapping tiles are painted in an explicit order (the format's or
OpenSlide's), never in decode-completion order.

**Edge tiles are padded.** Tiles at the right and bottom are stored at full size; crop them to
the level, which may be smaller than the grid (true sizes from vendor metadata).

**Fill the background once, only where nothing was painted.** Allocate the output uninitialised;
record painted rectangles; fill the gaps between them (one `memset` per run when the background
bytes are equal). Filling first and painting over writes most bytes twice; a per-pixel fill after
painting made MRXS 8× slower. Levels of tiny tiles (thousands of rectangles) fill first instead
([ARCHITECTURE, Bands and the canvas](../ARCHITECTURE.md#bands-and-the-canvas)).

## 9. Memory

**Bound everything by bytes, not counts.** Open slides (a few MiB each), decoded tiles (one
budget), object-store blocks, readahead chunks and the disk cache each have a byte budget; none
grows with the number of slides or threads ([ARCHITECTURE, Limits](../ARCHITECTURE.md#limits)).

**Recycle tile buffers.** Freed large buffers often go back to the kernel, and the next decode
takes a page fault for every 4 KiB page it writes: 17-50 % of a read's CPU was kernel time on cold
scans. A small pool of freed buffers, reused by size, took faults from 150-190 per tile to 0-30
and throughput up 10-34 %.

**Count allocations.** Allocator traffic is shared by every thread of a server. Per-thread
scratch buffers and one owner per mapped file took NDPI from 156 to 41 allocations per tile.

**Expect the warm-up cost; do not fight it.** A growing cache lands every new tile in fresh pages
the kernel must fault in and zero (about 1.5 µs per page): a 1 GiB cache read 19 % fewer tiles
per second than a 32 MiB one on a short scan, 10 % on a scan four times longer, nothing once
full. Pre-faulting (`MADV_POPULATE_WRITE`) cost 8 % once the cache was full; transparent huge
pages were 2× slower. Benchmarks with short scans and big caches overstate this cost.

## 10. Testing for pixel parity

**Byte-identical is the target.** Downstream systems (models, caches, hashes) notice any change.
Where a reference reader exists (OpenSlide), its pixels are the specification; where the reference
resamples (fractional positions), the difference is documented and bounded (sub-pixel shifts).

**Hash or dump every region of a scan.** Compare whole levels, not a few tiles: interior tiles,
the right and bottom edges of level 0, the smallest level, levels built by DCT scaling, regions
straddling tile and block boundaries. Edges are where readers disagree (padding, clamping, the
background).

**Pin what decides pixels.** Codec versions, their build flags (floating-point contraction),
their modes (accurate IDCT, fancy upsampling), the colour conversion and its rounding. A parity
failure of one count in 100,000 bytes is a build flag, not a format bug.

**Test the same pixels everywhere.** Reads from object stores, with or without the disk cache and
with any fetch profile, must hash identically to local reads. Planned and tile-by-tile reads must
agree.

**Stress concurrency against a serial reference.** Many threads reading random regions with a
small cache, each result compared with a single-threaded, uncached read of the same region: 0
mismatches. A unit test for single flight (16 concurrent misses, one decode).

**Damaged input never panics.** Truncated files, sizes past the end, cyclic directory chains:
errors, checked before allocation.

## 11. Measuring

**Measure the server's cost.** CPU time per read and throughput at the concurrency a server
runs, not only one read's latency: a design that makes one read fast by burning idle cores loses
under load.

**Compare on equal terms.** Cap every library's decode threads at the benchmark's thread count;
run cold and warm; report bytes and requests per tile on object stores, not only time.

**Add latency to object-store tests.** A local server's sub-millisecond requests understate what
merging and readahead save; 20 ms per request (real S3 has 20-50 ms) shows it.

**Keep what was measured, drop what was not.** Many plausible ideas measured worse (always fanning
out, whole reads on the pool, large readahead chunks, codec threads on every decode, huge pages)
and were dropped.
