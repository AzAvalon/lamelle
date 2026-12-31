# lamelle architecture

This document explains how the implementation in `crates/lamelle-core` is built, for someone who wants
to change it. It describes the design as it is in the code. The reasons behind the main
choices are in `specs/design-notes.md`; each file format is described in `specs/<format>.md`.

## What the library does

lamelle reads whole-slide images: very large microscopy images stored as pyramids of tiles.

- It opens a slide from a local path, a URL (S3, GCS, Azure, HTTP), or a source the caller
  supplies, and finds out which of its 19 formats it is.
- It reads any rectangle of any level as RGB8, RGBA8 or BGRA8 pixels, and gives the metadata, the OpenSlide-style properties, the associated
  images and the ICC profile.
- It reads hostile files safely: every size, offset and count taken from a file is checked
  before it is used.
- The same code runs in a blocking API, in an async API, and in the browser (WebAssembly).

Expected answers are kept as stored references: the golden corpus and the per-format tables
of `lamelle-testkit`, which the tests replay.

## Crate layout

`crates/lamelle` exports shared values explicitly and wraps the handles of exactly
one version of `lamelle-core`. A single `Engine` opens async slides with `open`
and native blocking slides with `open_blocking`. The same distinction applies
to `open_with` and `open_store`. Only `Slide` and `DeepZoom` have separate
`blocking` handles. They use the existing calling-thread path and share the
selected engine's resources with async handles, whether that engine is global
or application-owned. The bindings and benchmarks depend on core
directly so their configuration hooks stay out of the Rust application API.
The table describes the implementation crate.

| Module | Holds |
| --- | --- |
| `core` | The vocabulary (geometry, pixels, chunks, errors, limits, the `Cursor`), the I/O traits `Blob` and `Dir`, the planner, the executor, the chunk cache, the decode pool, the canvas, and `Core`, which owns them for one engine. |
| `codecs` | The decoders: JPEG, JPEG 2000, JPEG XR, WebP, TIFF sample codecs, PNG, BMP, DICOM RLE, raw samples. `CodecSet` decodes every codec. |
| `formats` | Detection and the drivers: the shared TIFF parser and its vendors (Aperio, NDPI, Trestle, Leica SCN, Huron, BIF, Philips, ARGOS, OME-TIFF, generic), DICOM, MIRAX, CZI, VSI, VMS, iSyntax, KFB, OME-Zarr. |
| `store` | The store logic, with no runtime and no HTTP client: flights, the limiter, the fetch policy, the block cache, readahead, open traces. |
| `store::adapter` | Feature `object-store`: `object_store` clients, a private tokio runtime, the disk tier, hedging. |
| `local` | Local files: one descriptor per file, positional reads, a read-only file map. |
| `api` | `Engine`, `Slide`, `ReadRequest`, `Location`, the default engine, the blocking wrappers and binding hooks. |

The `deepzoom` module (feature `deepzoom`, public as `lamelle::deepzoom`) builds Deep Zoom
pyramids over a slide with the geometry of OpenSlide's `deepzoom.py`. Its handle reads native
windows through the public `Slide` and resizes them (`fast_image_resize`); with composed
levels, the overview levels are made from the next finer level through cached blocks.

Next to the library, `crates/lamelle-testkit` (not published) builds synthetic slides byte by
byte, damages them on purpose, and holds the golden corpus format and its checker.
The internal benchmarks and some integration tests use the core's `testing` feature.

### Module rules

| Module | May use | Must not use |
| --- | --- | --- |
| `core` | `bytes`, `quick_cache`, `smallvec`, `futures-util`, `rayon` (native only) | tokio, `object_store`, `codecs`, `formats`, `store`, `api` |
| `codecs` | `core` and the decoder crates | `formats`, `store`, `api` |
| `formats` | `core`, `codecs`, the XML and JSON parsers | `store`, `api`, tokio |
| `store` (logic) | `core`, `quick_cache`, `futures-util` | tokio, `object_store`, `codecs`, `formats` |
| `store::adapter` | `store`, `core`, `object_store`, tokio | `codecs`, `formats` |
| `deepzoom` | `core`, `fast_image_resize`; `api` (`Slide`, `Image`) in its handle only | `formats`, `store` |
| `local` | `core`, `libc`, `memmap2` | `codecs`, `formats`, `store` |
| `api` | everything | a dependency's type in a public signature |

The rules hold for library code. Tests may cross them (a driver test opens a slide through
`api`, for example). The script `tools/ci/module_rules.py` checks the table in CI by reading the
`crate::` paths each module names.

The module `core` shadows the language's `core` crate inside this crate. Code that needs the
language crate writes `::core`.

## One read, end to end

```
Slide::read(request)
   |  validate against Limits, pick image and level
   v
plan(rect)  ---------------------->  steps (which chunks)  +  paints (where they go)
   |                                 no table, no I/O
   v
claim every step in the chunk cache:   Hit | Mine | Theirs
   |
   |  for Mine only:
   |    locate   -> locate bytes; may return Need(table bytes) -> fetch -> call again
   |    fetch    -> Blob::try_get, else one Blob::get batch per blob
   |    decode   -> Codec on this thread or on the decode pool; publish at once
   |    compose  -> derived pieces once their inputs are present; publish at once
   |
   |  for Theirs: wait, holding no claim that could be published
   v
paint band by band, in plan order, into the Sink; fill the gaps with the background
```

`plan` is in `core/plan/window.rs`, `locate` in `core/plan/locate.rs`, and the loop is
`Read::run` in `core/exec/produce.rs`. When table bytes are missing, `locate` returns one
`PlanError::Need` naming all of them; the executor fetches them and calls again
(`core/exec/need.rs`). Claiming comes before locating, so a read whose chunks are all cached
never calls `locate`, and a warm read on a store fetches no table.

Each read has a `Meter` (`core/exec/meter.rs`), shared by its bands, its nested reads and its
producer. It counts the pixels of a chunk before the chunk is decoded, those the read decodes in
all and those it holds at once, and refuses the read past its budget. The budget depends on the
window asked for and on `Limits`, never on what the file declares. A refusal is private to the
read: its claims are abandoned, and the reads that wait for them claim them again. An associated
image has the same kind of budget, from its own size.

## Formats are data

A driver does not read pixels. It detects a family of files and returns a description of the
slide: a `SlideParts` that `formats::open` completes into a `SlideDesc` (`core/source.rs`).
Everything a read does afterwards is the core's job. A driver contains no fetch, cache, pool or
paint code.

A `SlideDesc` holds the typed `Metadata`, the property map, the images, the associated images,
the ICC profile source, the list of blobs, the fetch profile and the slide's identity. It never
changes after the open and is shared through `Arc`.

Each image is a list of `LevelSource` values. A level says its size, its downsample, the codecs
its chunks use, what to do with missing chunks, and how its chunks are laid out:

| Layout | Used by | Meaning |
| --- | --- | --- |
| `Layout::Grid` | TIFF tiles and strips, DICOM frames, VSI, NDPI blocks, KFB tiles, Zarr chunks | A regular grid of chunks and a `ChunkIndex` that locates them. |
| `Layout::Placed` | MIRAX, CZI, VMS, BIF, Leica SCN, Trestle | Positioned chunks that may overlap, in paint order (later is on top), with a spatial index. |
| `Layout::Derived` | iSyntax | Pixels computed from other chunks by a `Synthesize`. |

The pieces a driver supplies are pure functions:

- `ChunkIndex::locate_many` finds the bytes of many chunks in one call. It reads tables
  through `Tables` and returns one `Need` when table bytes are missing, so the number of
  rounds equals the depth of the tables, not the number of chunks. It returns `None` for a
  chunk the file does not store.
- `Missing` says what a chunk that is not stored becomes: `Background` (it paints nothing),
  `BackgroundNoReduce` (the same, and a reduced read of it is refused) or `Derive` (Aperio
  rebuilds it from the next finer level).
- `Synthesize` cuts a rectangle into pieces, names their inputs (stored chunks, or rectangles
  of another level read by a nested read) and composes them. iSyntax uses it for its wavelet
  regions, Aperio for its rebuilt tiles, and Deep Zoom for its composed levels.
- `DataRegions` lists the parts of a level that hold data.

`Tables` is a read's view of lazily loaded tables. `Tables::parsed` builds a parsed table once
per slide and keeps it in the metadata cache; one read builds while others wait. A driver never
builds a cache key: the core makes `ChunkKey` values from the image, the level, the kind and the
index.

### Detection and open

`formats::drivers()` lists the drivers in a fixed order, which is OpenSlide's precedence (KFB,
which OpenSlide does not read, comes before the TIFF formats):

1. a directory: an OME-Zarr image (it has a `zarr.json` and no DICOM file), else a DICOM series;
2. MIRAX (path and companion directory);
3. VSI (extension);
4. DICOM (Part 10 magic);
5. VMS (key file);
6. iSyntax;
7. CZI;
8. KFB;
9. TIFF: NDPI, Trestle, Leica SCN, Aperio, Huron, BIF, Philips, ARGOS, OME-TIFF, generic TIFF.

Each driver first probes (`Format::probe`) what the registry already read: the path, the first
64 KiB, and the TIFF directories, parsed once and shared by every TIFF driver. The first hit
opens the slide (`Format::open`) through an `OpenCtx`. The context opens companion files inside
the slide's directory only, counts every awaited read against `Limits::open_requests`, and hands
out `BlobId` values. Before the open reads further, every blob is advised the driver's fetch
profile.

An OME-Zarr image is thousands of files, and only an attempt to open one tells whether it is there.
Its driver makes one blob for all of them (`formats/zarr/files.rs`): each file has a window of the
blob's addresses, and is opened by the first read that needs it. The window starts with a small record,
the file's length and the index of its shard, which the chunk index asks for as any table. So the
planner, the memory budget and the merged requests work on it as on one file.

Parsers are `async fn` over a `Blob`. On a local file every read is ready at once, so an open
completes without yielding. On a store, independent reads are joined into one batch. A driver
never blocks, never starts a thread and never tests the target.

## Codecs

`Codec` (`core/source.rs`) is plain data: the codec and its parameters, for example JPEG with
its shared tables, restart-marker JPEG for NDPI and VMS, TIFF sample codecs, DICOM items, or
`Custom` for a decoder a format owns (the iSyntax Hulsken decoder). `Codec::Packed` puts byte codecs
(Zstandard, gzip, a CRC-32C) around another codec, as Zarr does. A level lists its codecs and
each located chunk picks one. What a codec can do (reduced sizes, parts of a chunk, the largest frame
its stream may declare, what a chunk costs) is one table, `Codec::ability` (`core/ability.rs`).

`codecs::CodecSet` implements the core's `Decoders` trait for every variant. It checks every
size in a stream header before it allocates, and checks the decoded size against what the plan
expects. Each codec has one decoder, written in Rust: lamelle-jpeg (JPEG of every precision,
lossless included), lamelle-j2k (JPEG 2000), lamelle-jxr (JPEG XR), lamelle-zstd (Zstandard), and the
crate's own code or small crates for the others. No Cargo feature changes the pixels.
`src/codecs/README.md` lists the files.

## The executor

### Claims and the chunk cache

The chunk cache (`core/cache.rs`) keeps decoded chunks under one byte budget. A lookup returns
`Claimed::Hit`, `Claimed::Mine(Claim)` or `Claimed::Theirs(Waiter)`. This gives single flight:
when many reads miss the same chunk, one decodes it and the others wait for it.

A `Claim` always resolves. It is published with a chunk, published with an error, or reported
`Abandoned` when it is dropped, including when a decode panics or a read is dropped half way. A
waiter that sees a failure claims the key again, at most twice, then returns the error as
`Error::Shared`. A waiter that sees an abandon claims it again, without counting. Errors are not
cached. Because every claim resolves and every store request has a deadline, a wait needs no timeout.

A read never waits while it holds a claim it could publish. It first runs every step it can
(expand derived pieces, locate, fetch, decode, compose) and only then awaits other reads.

A read may decode only the part of a chunk it paints, with the codecs that decode a region with
the pixels of the whole decode (`Decoders::decodes_regions`: JPEG, JPEG 2000, JPEG XR, and the
restart JPEG of NDPI and VMS). The part is the box of the step's paints cut to the window
(`DecodeReq::region`, in the chunk's pixels at the read's resolution), and the decoded part is
painted from its corner. A part takes no claim and is never cached: the cache holds whole
chunks only, and a read painting from a chunk the cache holds paints from it.
`Tuning::region_decode` says when: `Large`, the default, decodes a part of a chunk worth it by
its codec's `Decoders::region_worth` (by default a chunk of at least 1 Mpx at the read's
resolution of which the read paints a quarter or less; a restart JPEG block from 2^15 pixels,
half or less), the first time a read needs it (`Core::first_part`), unless the read is near the
last ones: a read within one of its own sizes of a window of the last 16 reads of the same
slide, image, level and reduction (`Core::near_recent`: a viewer panning or a scan) decodes its
chunks whole and caches them, as the reads after it will want the chunks around it, and a read
far from them all (a random access) decodes a part. A far read is a viewer's jump, and decodes
its chunks whole too, when more than half of those 16 reads were near the ones before them. The
first reads of a level decode whole chunks when the codec asks for it (`RegionWorth::after`: four
for JPEG tiles, whose part costs a third of the tile or more). A chunk a read decoded a part of is decoded
whole and cached the next time a read needs it. `Always` (the tests) decodes a part every time;
`Off` never. The boxes are worked out only when
a step misses the cache, so a read the cache serves pays nothing for them. A read that would
decode a part of a chunk another read is decoding whole waits for that decode instead. A chunk
of a level's codec that decodes no region (a level of several codecs) is claimed and decoded
whole, and a chunk with a paint from before its corner (a placed item's negative source, which
no format makes) is decoded whole, as a part would paint pixels the whole decode does not. A
part is neither a hit nor a miss in `CacheStats` (it never meets the cache), so `misses` counts
the whole decodes only; `CacheStats` is a public struct of named fields, and the parts are not
counted there to keep it as it is.

There are three caches per engine, each with its own budget: decoded chunks (stored tiles and
the pieces a format synthesises), Deep Zoom composed levels (`CacheClass::Derived`, so a pyramid
never evicts stored tiles), and the metadata cache for parsed tables (`MetaCache` in
`core/plan/meta.rs`).

### Modes

| Mode | Who produces | Used by |
| --- | --- | --- |
| `Mode::Caller` | The read future itself, on the calling thread. No hand-off. | The blocking API. |
| `Mode::Pool` | A detached producer task that owns the claims. The read only awaits. | The async API on a store, and the browser. On any slide, the async calls that read into a buffer, or that give an associated image, a Deep Zoom tile or a thumbnail. |
| `Mode::Lane` | The whole read, as one task on a local-I/O lane. It decodes as `Caller` does and waits for other reads' claims by awaiting. | The async API on a local file. |
| `Mode::Here` | As `Lane`, but on the caller's executor; a decode never waits for a slot and never fans out. | The async API on a local file, for a small window of small uncompressed chunks of a mapped file. |

An async caller may stop polling its future. In `Pool` and `Lane` mode the claims do not depend
on it, so a stalled future never blocks another read.

### The decode pool

The decode pool (`core/exec/pool.rs`) takes only `DecodeJob` values: a stored chunk to decode,
or a piece to compose. A job is pure CPU. It cannot fetch, wait, or touch a cache. The pool has
no `install` and no `scope`, and never runs a whole read. Natively it is a private rayon pool
(`core/exec/native.rs`); in the browser a job runs on the calling thread
(`core/exec/browser.rs`).

In `Caller` mode a read decodes on its own thread under load, and sends its heavy chunks to the pool
while cores are idle. Light chunks that are enough work together (64 Ki pixels of JPEG when most
threads are idle, else twice that) are shared: the read and as many pool threads as cores have
nothing to do take them one at a time. Nobody waits for a pool thread that has not begun, and one
gives its core back between two chunks when other reads need it, or when a decode waits for its
slot: a read of heavy chunks beside it still has them decoded on several threads. A caller between
two reads still counts as reading for a few of them. Idle cores are those of the engine's own
threads: what other engines and other processes do is not seen. Pool threads and callers share one
set of slots, so they never run more decodes than the pool has threads. In `Pool` mode every decode
is a pool job.

### Ahead of a scan

`core/ahead/` recognises the reads that walk a level in rows or columns and says what to prepare.
It is two plain state machines, without I/O, clock or lock. The predictor (`predictor.rs`, with
`walk.rs` and `depth.rs`) names the next windows, in runs of up to 8, and says whether each run is
sure to be read or a guess. The ledger (`ledger.rs`) knows runs by their numbers only. It decides
which may fetch its bytes and which may be decoded, in the order they will be read. It bounds the
bytes held ahead of the reads, the pixels decoded ahead (about a quarter of the tile cache for all
the slides being read) and the bytes fetched for nothing (10 % of what is read). A run over one of
the first two waits: a window left out would cost its read a request, and the scan its lead.

`core/exec/prepare.rs` tells them what each read found and runs what they allow through the read
path. The bytes come through `Blob::get_spare`, in requests of 2 MiB at most, and a run is decoded
only on a core no read needs. Nothing more is prepared for slides in stores while the reads in
progress are more than three quarters of the request slots. Slides on local files prepare windows
when the engine has two threads or more. Once their readers take more than two thirds of the cores,
only the time reads wait, for one another or for the disk, counts as lost, and it has to be half of
their time: scans go on being prepared where the readers meet on the same large tiles, not where
each decodes its own. A scan that was prepared before is judged again over the next 256 reads, and
what is still under way then ends if they did not wait enough. For a slide in a store, a read that
the disk cache serves waited for nothing: only a wait during which something had to come from the
store is lost, and so is the wait for a tile another read makes while the slide needs its store, or
when a third of the cores are idle. A slide does not need its store any more after 2,048 reads
during which nothing was asked for there: its scans are then judged again too. A slow disk cache is
not told from a fast one: with as many readers as cores, the time it takes is not counted. Reads
that find everything in the cache are not followed after 4,096 in a row. Slides in a store are
prepared unless `StoreOptions::readahead` is 0 or fewer than 2 requests may be in flight. With one
thread, or with a disk cache and steps of 2 MiB or more, a file does not read ahead by itself while
windows of it are prepared. Else it does until 1,024 windows are announced, the most there ever are:
it would then only bring more than the scan reads. A browser prepares nothing.

### Dropped reads of a store

A read of a store that is dropped stops waiting for its requests: those for its tiles, for the tables
that say where these are, and those sent ahead for its later bands or by readahead. The requests that
have no slot yet leave the queue. The read goes on only when another read waits for one of its chunks.

A request on its way of at most 4 MiB, whose bytes the store keeps (in the block cache or on disk), is
left to end: to cut it closes its connection, and a new one costs more than the bytes that are left
(`landing`, `store/flights.rs`). It has one second, and is not sent again when it fails or is slow: the
requests of a stalled store give their slots back to the next reads. A read that waits for one that did
not end sends its own. Any other request is cut: a longer one, one for an exact range without the disk
tier (iSyntax, VSI), whose bytes nothing would keep, and all of them once the slide is dropped. In a
browser they are all cut: `fetch` keeps the connection.

A large read whose caller has not come back for its next band is not counted as a read in progress.

### Streams of reads

`Slide::read_stream` (`api/stream.rs`) reads a list of windows known in advance. Each window is read as
`Slide::read_async` reads it: the predictor, the ledger and the executor know nothing of streams, and a
slide without one does no work for them. The only difference is for a local slide: its windows are
always read whole on a local-I/O lane, those in the cache too, since the one task that takes the images
would otherwise paint them all, one after the other.

The stream only chooses how many windows are read at once and in which order. The images not given yet
take a quarter of the tile cache's budget at most, and the distinct tiles under the windows being read
the whole of it, beside the cache. A window over more than 256 tiles counts for those of one band. The
images of the first windows, one more than the engine has threads, may take the whole budget too, so
that large windows keep every thread busy. One window is read whatever it takes. Within these, 8 windows
are read at once for each request slot of a store, or 16 for each thread for a local slide: their
requests go out together, and the store merges those that wait.

When no order is asked for and a window in eight shares a tile with the next one, the list is read along
the rows of tiles, so that a tile is decoded once. Reads start only while the caller polls the stream.
In order, the first image not given is always started before the others, so it never waits for them.

### Bands and the canvas

A large read is cut into bands: runs of whole chunk rows whose decoded bytes fit
`Tuning::band_bytes` (half the tile cache, between 16 and 128 MiB; at 128 MiB, two 37 MB strips
of a 6,000 px wide image are one band, so they decode at once). The read produces one band,
paints it, and drops its chunks, so it never holds much more than one band. Later bands are
announced with `Blob::fetch_ahead`, so that a store fetches them while the read is there.

The canvas (`core/exec/canvas.rs`) paints in plan order; a later paint is on top. Each output
byte is written once, by the paint on top or by the background, and nothing is zeroed first. A
caller's `Sink` is written in place and only its gaps are filled. Pixels are converted to the
output format once, at paint. In `Rgba8` and `Bgra8` output, a pixel with no data is `[0, 0, 0,
0]`.

### Tasks

The core has no runtime. `core::task::block_on` runs a future on the calling thread (native
only). The `Spawn` trait starts futures nobody awaits, in two lanes: `spawn` for futures that
only await (producers of store slides), and `spawn_blocking` for futures that may block their
thread (producers and opens of local slides, whose `pread` or page faults block). Natively the
engine supplies one helper thread and a few local-I/O threads, at most as many as the decode
pool (`api/lanes/`). A browser binding supplies its own spawner.

## I/O

### Blob and Dir

Every byte reaches the library through two traits in `core/io/blob.rs`:

- `Blob` is one immutable version of one file or object. `try_get` answers at once with bytes
  already in memory, or `None`. `get` fetches a batch of ranges together. `advise` is a hint.
  `version` names the version (an ETag, or device, inode, length and time for a local file).
- `Dir` is a place that holds the files of one slide: `open`, `list`, `is_dir`.

Neither trait blocks. Parsers read through `io::read` and `io::read_many`, which try `try_get`
first and await `get` only for what is missing, so a local file or a warm cache never yields.
Paths are `/`-separated and relative to the `Dir`; `io::path` refuses `..`, absolute paths and
empty segments. `MemBlob` and `MemDir` hold bytes in memory for tests and fuzzing.

On native targets futures are `Send`; in the browser they are not. `MaybeSend`, `MaybeSync` and
`BoxFut` are defined twice, in `core/io/native.rs` and `core/io/browser.rs`, so the rest of the
code is written once.

### Local files

`local/native.rs` opens each file once (a file another file names through a symbolic link is
refused with `O_NOFOLLOW`), reads with `pread` on the shared descriptor, and maps the whole file
read-only (`LocalOptions::mmap`, on by default on 64-bit targets). With the map, `try_get`
answers every range as a slice of the map, without a copy. The blob also asks the kernel to read
ahead (`MADV_WILLNEED`) in 128 KiB windows, following readers that go forward, backward or at a
stride through the file. A slide opened from a path is marked `blocking_io`, so its async reads
run on a local-I/O lane, not on the caller's async runtime. Two cheap cases stay on the caller's
executor: a small window whose chunks are all cached, and a small window of small uncompressed
chunks of a mapped file (`Mode::Here`). Async opens and the async calls that read a slide's
tables (data regions, the ICC profile, associated images) run on that lane for every slide, on a
store too: they claim tables that other calls wait for, so the engine must drive them.

### The store

One `Store` per engine (`store/state.rs`) owns all remote state, made on the first URL or the
first back-end a binding hands in. The logic has no runtime and no HTTP client, so the browser
uses the same code. A `Backend` sends the requests to one bucket or host; the store makes a
`Dir` over it with `Store::dir`.

Every read looks, in order, in the memory tier (the block cache), the disk tier, the flights
already in the air, and only then sends a request. A file's fetch profile (`store/policy.rs`,
one row per format profile) says how it is read: whole aligned blocks kept in the block cache
(most formats), or exact ranges (iSyntax, VSI and CZI, whose decoded chunks are cached instead,
and VMS when the disk tier is on).
Metadata reads up to 64 KiB always go through blocks.

`dir/` opens and lists the objects of a slide, `blob.rs` is one of them, and `fetch/` answers its
reads. `flights.rs` shares fetches in the air, `limiter/` holds the request slots and merges queued
requests for nearby bytes, `blocks/` is the block cache, `readahead/` fetches ahead of reads that
walk a file, and `trace.rs` records what an open read so the next open fetches it at once.
Every GET of a versioned object carries `If-Match`.

Speculation goes through `Blob::get_spare` (`fetch/spare/`): it sends a request only when no read
waits for a slot, on three quarters of the slots at most, and is not in the table of flights before
it has its slot, so no read waits behind it.

The adapter (`store/adapter/`, feature `object-store`) builds `object_store` clients from URLs
and runs their requests on a private tokio runtime (`adapter/remotes/`). Its futures can be polled by any executor,
so a caller never has to be inside tokio. Every request has a deadline. Slow GETs are hedged
(`hedge.rs`). The optional disk tier (`adapter/disk/`) keeps fetched bytes in sparse local
files. The runtime drops with its engine, with `shutdown_background`, so dropping the last slide
inside an async task is safe. Without the feature, a URL fails with `Error::FeatureDisabled`.

### The browser

In the browser there are no local files and no adapter. The binding hands in a `Backend` over
`fetch` and a spawner over the event loop, through hidden hooks (`#[doc(hidden)]`, outside
semver), and uses the async forms of the calls that may read. The flights, merging, limiter
and block cache are the shared store logic.

## Engine, settings and limits

### All state belongs to an engine

`Engine` (`api/engine.rs`) owns a `Core` (limits, caches, decode pool, buffer pool, decoders,
spawner), the local file options, the store, and the registry of slide ids. A `Slide` holds a
clone of its engine. Two engines share nothing: not caches, not threads, not limits. Each one
has its own decode pool and budgets, so several engines in one process oversubscribe the cores
unless the application sizes them.

No static holds state, except the default engine behind `Slide::open` (`Engine::global()`: a
static on native targets, one per thread in a browser). Per-thread decode scratch buffers and
constant tables are the only other statics, listed in an allow-list. The library reads no
environment variable itself. The object-store clients read their credentials and endpoints
from the usual ones (`AWS_*`, `GOOGLE_*`, `AZURE_*`), and the decoders read `LAMELLE_JPEG_SIMD`,
`LAMELLE_J2K_SIMD`, `LAMELLE_JXR_SIMD` and `LAMELLE_ZSTD_SIMD`, which limit the instruction sets
they use.

Each slide's content gets a small `SlideId` (`api/ids.rs`). The engine maps the full identity
(the place, the driver, and the version of every blob) to an id, so two opens of one file share
cached chunks and two different files never do. A local file is named by its device and inode.

### Settings

`EngineBuilder` has `tile_cache`, `metadata_cache`, `deepzoom_cache`, `threads`, `limits`,
`local` and `store`. `StoreOptions` and `DiskCache` hold the store settings. The listing size and
the clients kept can be lowered, never raised past their defaults. Deadlines and retries can be
raised up to a fixed bound (120 s a request, 10 retries, 240 s of retries). `build` refuses a
value outside its bounds. `Engine::stats` returns
one `Stats` for every cache, the pool and the store; `Engine::clear` empties every cache.
`core::tuning::Tuning` holds the switches benchmarks need (fan-out, where a read decodes, band
size, buffer recycling); it is hidden (`#[doc(hidden)]`, outside semver).

### Limits

Every size, offset and count taken from a file is checked before arithmetic or allocation. A
tile of a few hundred bytes must not be able to ask for gigabytes, and a table that points at
itself must not make a read loop forever. Parsers read binary data only through
`core::cursor::Cursor`, which checks bounds and reports the blob and offset of a failure.

`Limits` has one field per bound: the largest read, chunk, image, metadata value and table,
the pixels one decoder writes, the planes of the JPEG 2000 decoder, the TIFF directory entries,
the steps and table rounds of one plan, the depth of derived chunks, the requests of one open.
Each has a default and a ceiling (`Limits::DEFAULT`, `Limits::CEILING`).

`Limits` belongs to the engine, which may raise a limit up to its ceiling. The `limits` of an `OpenOptions`
can tighten it for one slide; a limit can be lowered, never disabled.

A size or offset from a file becomes a `usize` through `core::cursor::to_usize` or
`saturating_usize`, never `as usize`. On a 32-bit target a value past the address space fails
with `Error::LimitExceeded` of `Limit::AddressSpace` instead of being truncated.

## Errors

`Error` (`core/error.rs`) has one variant per cause: `NotFound`, `Io`, `Storage`,
`UnknownFormat`, `Unsupported`, `Corrupt`, `Decode`, `InvalidRequest`, `LimitExceeded`,
`FeatureDisabled`, `NoAssociatedImage`, `Cancelled`, and `Shared` (an error several reads got,
which `Error::root` takes out). `Error::kind` tells a caller what to do:

`NotFound`, `Unsupported`, `BadInput` (damaged or hostile: reading again gives the same error),
`Retryable` (the storage failed), `Changed` (a file was replaced since the open: open the slide
again), `Caller` (the call is wrong) and `Internal` (a bug, such as a caught panic).

Messages are built from the fields in `Display`, never on a path that succeeds. They never
contain file content, credentials, or a URL query (`core/io/redact.rs`).

## Bindings

The Python and WebAssembly bindings use the core API and its binding hooks,
not the Rust facade or the internal testing and fuzzing features.
`lamelle-py` wraps `Engine` and `Slide`: a local read runs on the calling thread with the GIL
released, a read of a store waits interruptibly (Ctrl-C), and an engine used after a `fork` raises `ForkError`. `lamelle-wasm`
runs one engine per Web Worker and routes each read to the worker that holds its tiles.

## Invariants

| # | Invariant | How it is checked |
| --- | --- | --- |
| I1 | A driver contains no fetch, cache, pool or paint code. | `tools/ci/module_rules.py`, and `tools/ci/invariants.py` (no `claim(`, `submit(` or `Sink` in `formats/`) |
| I2 | `plan` and `locate` do no I/O and never block. | executor tests with a blob that panics on `get` (`warm_read_resolves_nothing`) |
| I3 | A read never waits while holding a claim it could publish. | `cross_claims_do_not_deadlock`, `stalled_future_does_not_block_others` |
| I4 | The decode pool accepts only `DecodeJob` values. | `pool_runs_only_jobs` and a `compile_fail` doc test |
| I5 | Every claim resolves: published, failed, or abandoned on drop. | `abandoned_claim_is_taken_over`, `shared_error_reaches_every_waiter`, `core/exec/claims.rs` |
| I6 | No static holds state except the default engine. | `tests/statics.rs` and `tools/ci/invariants.py` (one allow-list), `two_caches_share_nothing` |
| I7 | No buffer is handed out uninitialised. | `tools/ci/invariants.py`: `set_len` on a buffer only in the disk tier's `pread`, after the read wrote it |
| I8 | Every allocation sized by a file is preceded by a `Limits` check. | hostile-input tests of each driver |
| I9 | A warm local read creates no task and no hand-off. | `local_warm_read_spawns_nothing` |
| I10 | A cache never exceeds its budget by more than one entry. | `cache_budget_holds` |
| I11 | `target_arch` appears only in `browser.rs` / `native.rs` pairs. | `tools/ci/invariants.py` (a gate on a module declaration aside) |
| I12 | `unsafe` only in the file map and the advice on a local file, the disk tier's reads, the run-time choice of AVX2 loops and the NEON loads and stores of the pixel loops, each block with a `SAFETY` comment. | `#![deny(unsafe_code)]` in the library, the test kit and the bindings; `tools/ci/invariants.py` allows `unsafe` in three files: the local files, the disk tier's `pread` and `core/simd/native.rs` |

## Tests

| Layer | Where |
| --- | --- |
| Unit | A `mod tests` at the end of the file under test, table-driven with `rstest`. |
| Executor | `core/exec/{checks,claims,contracts,liveness,more,rest,rules}.rs`, on fake layouts whose pixels name the chunk they came from, with `MemBlob` and fault-injecting blobs. |
| Driver | `formats/<format>/tests.rs`, on synthetic slides from `lamelle-testkit`, compared with stored golden answers (the per-format tables in `crates/lamelle-testkit/golden/units/`). |
| Golden corpus | `api/golden.rs` replays the stored requests and their expected answers (`crates/lamelle-testkit/golden/`: `pure-rust/` for native builds, `wasm32/` for the browser build), from local files and from a store, blocking and async. Approved differences go in `EXCEPTIONS.toml`. |
| Real slides | Ignored by default (`make test-slides`, `make non-regression-pixels`): every real slide read and compared with its stored answers in `crates/lamelle-testkit/golden-real/`. |
| Hostile input | In each driver's tests: truncated files, offsets and counts at their maximum, self-referencing structures, sizes just over each limit. |
| Fuzz | `crates/lamelle-core/fuzz/`, through `lamelle_core::fuzzing` (feature `fuzzing`): one target per driver (`open_and_read` opens files in memory on an engine with low limits, then reads), and one per codec and for XML. A panic, a hang, a large allocation or an `Internal` error is a bug. |

A test that needs an engine builds its own. There is no shared global state between tests.
