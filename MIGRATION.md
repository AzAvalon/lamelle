# Migrating to 0.4

If you use 0.3, read only [From 0.3 to 0.4](#from-03-to-04). If you use 0.2, read the whole page.

0.3 changes how reads are described in all three APIs. Each read now names its level, its size
and exactly one origin (`location` in the level's pixels, or `location_level0` in level-0
pixels). Deep Zoom needs an explicit tile size. Settings are grouped. This page lists every
change that breaks 0.2 code, by API, with the replacement.

- [From 0.3 to 0.4](#from-03-to-04)
- [Rust (`lamelle`)](#rust-lamelle)
- [Python (`lamelle` on PyPI)](#python-lamelle-on-pypi)
- [JavaScript (`lamelle` on npm)](#javascript-lamelle-on-npm)
- [Behaviour change: a level-0 origin with `reduce`](#behaviour-change-a-level-0-origin-with-reduce-rust)
- [Behaviour changes in every API: which slides open, and Deep Zoom edges](#behaviour-changes-in-every-api-which-slides-open-and-deep-zoom-edges)
- [New in 0.3](#new-in-03)

## Rust (`lamelle`)

### Crates and features

- The implementation moved to a new crate, `lamelle-core`, which the Python and browser
  bindings use. Applications keep depending on `lamelle` only.
- The `fuzzing` feature is gone.

### Async and blocking handles

0.2 had one `Slide` with blocking methods and `_async` twins. 0.3 has two handle types:

| 0.2 | 0.3 |
|---|---|
| `slide.read_async(r).await` | `lamelle::Slide`: `slide.read(r).await` |
| `slide.read(r)` (blocking) | `lamelle::blocking::Slide`: `slide.read(r)` |
| `engine.open(path)` (blocking) | `engine.open_blocking(path)` |
| `engine.open_with(path, o)` (blocking) | `engine.open_with_blocking(path, o)` |
| `engine.open_async(path).await` | `engine.open(path).await` |
| `engine.open_with_async(path, o).await` | `engine.open_with(path, o).await` |
| `Slide::open(path)` (blocking) | `lamelle::blocking::Slide::open(path)` |
| `Slide::open_async(path).await` | `lamelle::Slide::open(path).await` |
| `Slide::open_store(store, path)` (blocking) | `lamelle::blocking::Slide::open_store(store, path)` |
| `DeepZoom` with `_async` methods | `lamelle::DeepZoom` (async), `lamelle::blocking::DeepZoom` |

`Slide::open` and `Slide::open_store` of the crate root are now async: a call without `.await`
opens nothing.

The blocking handles are not available on `wasm32`.

`Engine::global()` returns an `Engine` instead of a `&'static Engine`, and `slide.engine()` an
`Engine` instead of a reference: an engine is a handle, cheap to clone. `Slide::open` returns an
error when the global engine cannot start its threads; it panicked in 0.2, and `Engine::global`
still does.

### What opens a slide

`open`, `open_with` and their blocking forms take `impl lamelle::Source`:

- A `&Path`, `PathBuf` or `&PathBuf` is always a local file, as in 0.2.
- A `&str`, `String` or `&String` is a URL when it starts with `scheme://` and a local path
  otherwise.

`Location`, `slide_path`, the in-memory sources (`MemDir`, `MemBlob`, `ReadAtBlob`) and the
file-system traits and types (`Dir`, `Blob`, `Entry`, `ReadAt`, `Access`, `Advice`, `Version`,
`BoxFut`, `MaybeSend`, `MaybeSync`) are no longer public. To read
bytes you hold, or a source of your own, put them behind an `ObjectStore` of
`lamelle::object_store`, then open it with `Engine::open_store` or `Slide::open_store` (feature
`object-store`). For bytes in memory, use its `InMemory` store:

```rust
use std::sync::Arc;
use lamelle::object_store::{ObjectStoreExt, PutPayload, memory::InMemory, path::Path};

let store = Arc::new(InMemory::new());
store.put(&Path::from("slide.svs"), PutPayload::from(bytes)).await?;
let slide = lamelle::Engine::global().open_store(store, "slide.svs").await?;
```

`lamelle::object_store` is the `object_store` crate that lamelle uses (feature `object-store`), so
you no longer need a dependency of your own with the same version. Its types are part of the API of
`open_store`: a new incompatible version of it comes only with an incompatible version of lamelle.

### URLs and keys

- The key in an `s3://`, `gs://` or `az://` URL, and the path given to `open_store`, is the name of
  the object as it is: `s3://bucket/slide [1].svs`. 0.2 encoded some characters twice and did not
  find such an object. A key with an empty part (`a//b.svs`) is refused; 0.2 read `a/b.svs`.
- The path of an `http://` or `https://` URL is percent-encoded, as in a browser. A URL with a
  query or a fragment, such as a presigned URL, is refused: 0.2 took the query for a part of the
  file's name.

### Reads

| 0.2 | 0.3 |
|---|---|
| `Region::level(level, x, y, w, h)` | `ReadRequest::builder().level(level).location(x, y).size(w, h).build()` |
| `Region::level0(level, x0, y0, w, h)` | `ReadRequest::builder().level(level).location_level0(x0, y0).size(w, h).build()` |
| `.format(f)` | `.pixel_format(f)` |
| `slide.has_data(level, x, y, w, h)` | `slide.has_data(request)`, with a `ReadRequest` |

- The builder checks at compile time that `level`, `size` and exactly one of `location` /
  `location_level0` are set.
- `pixel_format`, `image` and `reduce` are optional.
- A `location_level0` origin is rounded down to a whole pixel of the level. 0.2 rounded toward
  zero: only negative origins change, by one pixel at most.
- `read_into` with a buffer of another pixel format than the request fails with
  `InvalidRequest::BufferFormat` (0.2: `Format`), and with a buffer of another width or height
  with `InvalidRequest::BufferShape` (0.2: `BufferSize`).
- `TileGrid::rect`, `index` and `valid_size` take the column and the row as `u64`, the type that
  `cols` and `rows` return. They took `u32`.
- `Region` is still the rectangle type that `data_regions` returns.
- The builder types can be named from `lamelle::builders`, so a partial builder can be stored
  or passed around. They derive `Clone` and `Debug`.

### Deep Zoom

```rust
// 0.2
let options = DeepZoomOptions::default();
// 0.3: the tile size is required and there is no Default
let options = lamelle::DeepZoomOptions::builder().tile_size(254).build();
```

`DeepZoomOptions` is imported from the crate root. Its public fields are now getters of the same
name (`options.overlap()`), and its `with_*` setters are setters of the builder without `with_`:
`.with_overlap(1)` becomes `.overlap(1)`. `dz.slide()` and `dz.options()` return a value instead of
a reference.

A thumbnail of more than `MAX_THUMBNAIL_PIXELS` fails with `Limit::ThumbnailPixels`; 0.2 named
`Limit::ReadBytes`, which was not the limit passed.

### Sizes in bytes: `ByteSize`

Every byte-valued setting is a `lamelle::ByteSize`:

- `EngineBuilder::tile_cache`, `metadata_cache` and `deepzoom_cache`
- `Limits::read_bytes`, `tile_bytes`, `image_bytes`, `j2k_decoder_bytes`, `tag_bytes` and
  `tile_table_bytes`
- `StoreOptions::block_cache_bytes` and `max_block_bytes`
- `DiskCache::max_bytes`

The other limits are counts and remain `u64`.

```rust
use lamelle::{ByteSize, Engine, config::{Limits, StoreOptions}};

let mut limits = Limits::default();
limits.tile_bytes = ByteSize::mib(64);          // was: 64 << 20
let engine = Engine::builder()
    .tile_cache(ByteSize::gib(1))               // was: .tile_cache(1 << 30)
    .limits(limits)
    .store(StoreOptions::default().block_cache_bytes(ByteSize::mib(256)))
    .build()?;
let bytes: u64 = engine.limits().read_bytes.as_bytes();
```

Constructors are `ByteSize::bytes(u64)`, `kib(u32)`, `mib(u32)` and `gib(u32)`. Read the value
with `.as_bytes()` or `u64::from(size)`.

### Open options and memory mapping

| 0.2 | 0.3 |
|---|---|
| `OpenOptions::default().limits(l).mmap(false)` | `OpenOptions::builder().limits(l).mmap(false).build()` |
| `LocalOptions::default().map(false)`, field `map` | `LocalOptions::default().mmap(false)`, field `mmap` |

`OpenOptions` is no longer `Copy`, so a later version can hold values it owns. The functions that
take it still take it by value: write `options.clone()` to use the same options for several opens.

`OpenOptions` has getters `limits() -> Option<Limits>` and `mmap() -> Option<bool>`;
`ReadRequest` has `level()`, `size()`, `location()`, `location_level0()`, `pixel_format()`,
`image()` and `reduce()`.

### Types you can no longer build or match exhaustively

`ErrorKind`, `CacheStats`, `StorageError`, `Plane`, `SampleLayout`, `SampleType` and `Color`
are `#[non_exhaustive]`, so later releases can add variants or fields without breaking you. So are
the variants of `Error` and `InvalidRequest` that have named fields:

- a pattern on such a variant needs `..`: `Error::LimitExceeded { limit, value, max, .. }`;
- a `match` on `ErrorKind`, `SampleType` or `Color` needs a `_ =>` arm;
- struct literals of `Plane` or `SampleLayout` become `Plane::new(scene, z, channel, time)` and
  `SampleLayout::new(channels, sample, color)`; fields stay readable.

`lamelle::output::Size` names the type of `OutLayout::size`.

`Stats`, `CacheStats`, `PoolStats` and `StoreStats` are no longer `Copy`: write `.clone()` where
you used one twice.

### Errors

- A read of an object that was replaced since the slide was opened has the kind
  `ErrorKind::Changed`, which was `Retryable` in 0.2. Trying the read again never succeeds: open
  the slide again.
- `StorageError::retryable` follows from the class of the error, and is true exactly when the kind
  is `Retryable`. 0.2 left it false for every failure of a real store.
- `StorageError::new(class, location, retryable)` is now `StorageError::of(class, location)`.
- Match on `e.root()` instead of `e`: it is the error itself, out of the `Error::Shared` that
  several reads of the same tile get.

`Limits::values`, `get` and `within` are no longer public (they mixed byte and pixel counts as
`u64`): read the fields of `Limits`.

### Modules

Specialized types moved out of the crate root:

| module | types |
|---|---|
| `lamelle::metadata` | `Metadata`, `Level`, `ImageInfo`, `TileGrid`, `AssociatedInfo`, `Container`, `Vendor`, `Plane`, `SampleLayout`, `SampleType`, `Color` |
| `lamelle::config` | `Limits`, `LocalOptions`, `StoreOptions`, `DiskCache` |
| `lamelle::stats` | `Stats`, `SlideStats`, `ReadStats`, `CacheStats`, `PoolStats`, `StoreStats`, `Histogram` |
| `lamelle::error` | `ErrorKind`, `Corrupt`, `CorruptKind`, `InvalidRequest`, `Limit`, `StorageError`, `StorageClass`, `CodecName`, `Feature`, `ChunkAt` |
| `lamelle::output` | `Sink`, `OutLayout`, `Size` |
| `lamelle::builders` | `ReadRequestBuilder`, `OpenOptionsBuilder`, `DeepZoomOptionsBuilder` and their type states |
| `lamelle::deepzoom` | `LevelSelection`, `ResizeFilter`, `TileRegion`, `MAX_THUMBNAIL_PIXELS` |

`Engine`, `EngineBuilder`, `ByteSize`, `Source`, `Slide`, `ReadRequest`, `DeepZoom`,
`DeepZoomOptions`, `Image`, `OpenOptions`, `PixelFormat`, `Region`, `Error`, `Result` and
`Bytes` stay at the root.

## Python (`lamelle` on PyPI)

### `Slide.read`

`read` takes keyword arguments only.

```python
# 0.2
a = s.read(level, x, y, (w, h))
b = s.read(level, x0, y0, 512, coords="level0", format="rgba")
# 0.3
a = s.read(level=level, location=(x, y), size=(w, h))
b = s.read(level=level, location_level0=(x0, y0), size=512, pixel_format="rgba")
```

- `level`, `size` and exactly one of `location` / `location_level0` are required.
- A point is any pair of ints: a tuple, a list or a NumPy row.
- `pixel_format=` replaces `format=`, here and in `lamelle.torch.PatchDataset`.

### Deep Zoom

`DeepZoom(slide, tile_size=...)`: the tile size is required (0.2 used 254 by default).

`lamelle.compat.openslide.DeepZoomGenerator` now takes all of OpenSlide's defaults: 254-pixel
tiles and an overlap of 1. In 0.2 its overlap defaulted to 0, so its tiles differed from
OpenSlide's. Pass `overlap=0` to keep the 0.2 tiles.

### `Engine` settings

`Engine()` no longer takes the storage settings as top-level keywords.

| 0.2 `Engine(...)` keyword | 0.3 |
|---|---|
| `mmap` | `local=LocalOptions(mmap=...)` |
| `io_threads`, `max_requests`, `max_requests_per_backend`, `request_timeout`, `retries`, `retry_timeout`, `block_cache`, `max_block`, `hedge`, `readahead`, `open_traces_dir` | `store=StoreOptions(...)`, same names |
| `disk_cache_dir`, `disk_cache_max`, `disk_cache_keep` | `store=StoreOptions(disk_cache=DiskCache(directory=..., max_size=..., keep=...))` |
| `tile_cache`, `metadata_cache`, `deepzoom_cache`, `threads`, `limits` | unchanged |

```python
from lamelle import Engine, StoreOptions, DiskCache, LocalOptions

engine = Engine(
    tile_cache="1GiB",
    local=LocalOptions(mmap=False),
    store=StoreOptions(io_threads=8, disk_cache=DiskCache(directory="/var/cache/slides", max_size="50GiB")),
)
```

`Engine.config()` still returns the settings flat, under their 0.2 names. It is a read-out
only: `Engine(**engine.config())` raises `TypeError`.

### URLs and keys

- The key in an `s3://`, `gs://` or `az://` URL is the name of the object as it is:
  `s3://bucket/slide [1].svs`. 0.2 encoded some characters twice and did not find such an object.
  A key with an empty part (`a//b.svs`) is refused; 0.2 read `a/b.svs`.
- The path of an `http://` or `https://` URL is percent-encoded, as in a browser. A URL with a
  query or a fragment, such as a presigned URL, is refused: 0.2 took the query for a part of the
  file's name.
- A refused location raises `InvalidLocationError`.

### Closed slides

- `slide.close()` also closes the Deep Zoom pyramids over the slide. Every call of such a `DeepZoom`
  but `slide` raises `ValueError`. In 0.2 the pyramid went on reading, and kept the slide's
  files open.
- Pickling a closed slide raises `ValueError`; 0.2 opened it again. A slide opened with `mmap=` is
  now opened again with the same `mmap`.

### Level-0 origins

`location_level0` is divided by the level's downsample and rounded down. 0.2 rounded toward zero, so
a negative origin that is not a multiple of the downsample now starts one pixel further left or up.
`lamelle.compat.openslide.OpenSlide.read_region` follows the same rule.

### Values

- `Level`, `Info`, `ImageInfo`, `TileGrid` and `TileRegion` compare and hash by value; 0.2 compared
  them by identity. Two levels of the same size are now one entry of a `set`.
- `SlideNotFoundError` and `StorageError` have an `errno` and a `filename` when they are known. Both
  were always `None`.
- A read of a file replaced since the open raises `SlideChangedError`, a `StorageError`.

### `lamelle.torch.PatchDataset`

In each process, a dataset keeps at most `max_open` slides open, 32 by default; 0.2 kept every slide
it read. Pass a larger `max_open` to keep more. `engine=` takes a function that makes an engine: it is
called once per dataset in each process that reads.

### Errors for bad arguments

One rule now: a wrong type or shape raises `TypeError`, a bad value raises `ValueError`, an
index out of range raises `IndexError`.

| Input | 0.2 | 0.3 |
|---|---|---|
| `size` of the wrong type or shape (`8.0`, `(8,)`) | `ValueError` | `TypeError` |
| negative `level`, Deep Zoom `level`/`col`/`row` | `OverflowError` | `IndexError` |
| negative `tile_size`, `overlap`, `threads`, thumbnail sizes, store counts | `OverflowError` | `ValueError` |
| a read coordinate past 64 bits | `OverflowError` | `ValueError` |
| negative byte size (`tile_cache=-1`, `limits`, `max_size`, ...) | `TypeError` | `ValueError` |
| `DeepZoom.composed(level)` past the last level | `False` | `IndexError` |
| `Slide.best_level(float("nan"))` | the last level | `ValueError` |

`lamelle.open(location, *, mmap=None)` now takes `mmap`, like `Engine.open`.

### `Engine.stats()`

The dictionary gained `reads` (counts and a latency histogram) and histogram fields in `pool`
and `store`. Durations are in seconds. Code that read `tiles`, `metadata` or `deepzoom` hits and
misses keeps working. Code that iterated over every value expecting a flat
`dict[str, int]` must handle the nested histograms.

## JavaScript (`lamelle` on npm)

### `slide.read`

```js
// 0.2
await slide.read({ level: 0, x: 1024, y: 2048, width: 512, height: 512 });
await slide.read({ level: 2, x: 4096, y: 4096, width: 256, height: 256, coords: "level0" });
// 0.3
await slide.read({ level: 0, location: [1024, 2048], size: 512 });
await slide.read({ level: 2, locationLevel0: [4096, 4096], size: [256, 256] });
```

- `level` is required.
- `size` is a square side or `[width, height]`.
- Exactly one of `location` and `locationLevel0` is required.
- The 0.2 keys `x`, `y`, `width`, `height` and `coords` now throw a `LamelleError`
  (`InvalidArgument`) whose message names the replacement.

### Deep Zoom

`slide.deepZoom(options)` and `slide.tileSource(options)` require `options`, and
`options.tileSize` is required (0.2 used 254 by default). `overlap` must be a non-negative
integer.

```js
const dz = await slide.deepZoom({ tileSize: 254, overlap: 1 });
viewer.open(slide.tileSource({ tileSize: 254 }));
```

### Engine options

The storage settings moved under `store`:

```js
// 0.2
await createEngine({ diskCacheMiB: 2048, maxRequests: 32, blockCacheMiB: 128 });
// 0.3
await createEngine({ store: { diskCacheMiB: 2048, maxRequests: 32, blockCacheMiB: 128 } });
```

- The keys that moved are `diskCacheMiB`, `requestTimeoutMs`, `maxRetries`, `maxRequests`,
  `hedge`, `maxBlockKiB` and `blockCacheMiB`. Passing any of them at the top level throws, and
  the error says `use store.<key>`.
- `workers`, `memoryMiB`, `inFlight`, `workerUrl`, `logLevel`, `maxRegionMiB`, `tileCacheMiB`,
  `metadataCacheMiB` and `deepZoomCacheMiB` stay at the top level.

### Stricter checks

- `createEngine` rejects `workers` or `inFlight` that are not positive integers and a
  `memoryMiB` that is not a positive number (0.2 started an empty pool or hung every read).
  `null` is the default. A failed `createEngine` stops the workers it started.
- Every call rejects options it doesn't know with an `InvalidArgument` error naming the option,
  even when its value is `null` or `undefined`: `createEngine`, `engine.open`, `read`, `hasData`,
  `readAssociated`, `thumbnail`, `dataRegions`, `iccProfile`, `deepZoom`, `tileSource`, and the
  pyramid's `tile`, `tileRegion` and `thumbnail`. `slide.tiles` throws it. `hasData` doesn't take
  `as`.
- `createEngine` rejects settings of a wrong type, such as `store: { hedge: "no" }`,
  `store: { diskCacheMiB: "2048" }`, `NaN` or a negative number. Sizes in MiB and KiB, counts and
  times are whole numbers, except `memoryMiB`.
- `null` and `undefined` keep the default of every optional setting and option.
- `slide.thumbnail` takes positive integers only.
- `deepZoom.tile(..., { as })` accepts `"bitmap"` and the pyramid's `pixelFormat` only; 0.2
  returned RGBA for any other value.
- Calls after `engine.dispose()`, and those still running when it is called, reject with an
  `InvalidArgument` error. In 0.2 the running ones rejected with an `AbortError`.
- A `source` given to `engine.open` with a key its form does not have, such as
  `{ url, headers }`, is an `InvalidArgument` error. The entries of `manifest` and `files` follow
  the same rule. 0.2 ignored such keys.
- `as: null` means the default (`"bitmap"`), as `undefined` does; 0.2 returned RGBA pixels.
- `store.maxRetries` must be 0 to 3 (0 to 10 since 0.4), and now defaults to 3, as in Rust and
  Python. 0.2 defaulted to 2 and quietly lowered larger values to 10.
- `store.requestTimeoutMs` must be more than 0 and at most 120000. 0.2 took any value.
- A `read` of size 0 returns empty pixels with a sample format (`as: "rgba"`, ...), as in Rust
  and Python. With `as: "bitmap"` it throws, because an `ImageBitmap` can't be empty.

### Errors

- A call cancelled with a signal rejects with the signal's `reason`. That is still an `AbortError`
  for `controller.abort()`, but a `TimeoutError` for `AbortSignal.timeout(ms)`, and your own value
  for `controller.abort(value)`. 0.2 always rejected with an `AbortError`: test `signal.aborted`
  instead of the error's name.
- A negative `level`, `image`, `col` or `row` is an `OutOfRange` error, as one past the last. It was
  an `InvalidArgument` in some calls.
- The new kind `"Changed"` tells that the file was replaced since the slide was opened. It was
  `"Storage"`.

### Level-0 origins

`locationLevel0` is divided by the level's downsample and rounded down. 0.2 rounded toward zero, so a
negative origin that is not a multiple of the downsample now starts one pixel further left or up.

### Types

`lamelle.d.ts` needs TypeScript 5.7 or later: the pixels are typed `Uint8ClampedArray<ArrayBuffer>`, as
`ImageData` takes them.

### Renamed values

- `slide.info.vendor` is `"3dhistech"` for MIRAX slides, as in Python. 0.2 returned
  `"threedhistech"`.
- `slide.iccProfile()` is the new name of `slide.icc()`, matching Python's `icc_profile()`.
  `icc()` still works but is deprecated.

### `engine.stats()`

The result gained `reads`, histograms in `pool` and `store`, and pixel-buffer gauges. Durations
are in milliseconds. `store`, `requests` and `disk` are `null` when they don't apply.

## Behaviour change: a level-0 origin with `reduce` (Rust)

A `location_level0` origin is now divided by the level's downsample times `2^reduce`, the grid
the read is made in. In 0.2, `Region::level0(...).reduce(n)` divided by the downsample only, so
a reduced read landed `2^n` times too far. Without `reduce`, only negative origins change
(they round down). Python
(`read(reduce=n)`) and JavaScript (`read({ reduce: n })`) follow the same rule.

## Behaviour changes in every API: which slides open, and Deep Zoom edges

These need no change in your code, but the same call can now give another result.

**An incomplete slide is refused instead of read in part.** 0.2 showed the missing part as
background, or opened a smaller image as the slide:

- DICOM: a level that is an incomplete concatenation fails the open. The parts of two
  concatenations are never mixed in one level, and a whole instance is preferred to parts.
- VSI: a slide whose main image stack is damaged or not supported fails to open. 0.2 opened the
  overview in its place.
- iSyntax: a block of pixels that ends early is a decode error. 0.2 read the rest as zeros.
- TIFF formats and VSI: when the storage refuses or loses the file in the middle of the open, the
  open fails. 0.2 could leave out a level or an associated image.
- OME-TIFF: a level or an associated image stored turned or mirrored (`Orientation` other than 1)
  is left out.

**More slides open.** An OME-TIFF image in RGB no longer needs `SamplesPerPixel` in its XML.

**Metadata.** The pixel size accepts a decimal comma (`0,4990`). The objective power of a BIF, Leica
or Trestle slide is absent when the file states zero or less.

**Deep Zoom.** With an overlap of 2 or more, a tile now ends at the edge of its level, as in
OpenSeadragon. 0.2 could return a tile that went past it when the last column or row was narrower
than the overlap. Tiles with an overlap of 0 or 1 are the same as before.

**Storage.** Storage errors are classed by the server's answer (denied, client, server, timeout,
changed) instead of `Other`, and no longer show the body of the reply, only its code and message.
Reads that wait for the same request all fail with its error. The disk cache turns off when its
`.lock` file is removed, and keeps less when the disk is full. In a browser, the cached bytes of a
URL with a query are fetched again once.

**Files that cost far more than they show.** A read is refused with a `decode_pixels` limit error
when the chunks under its window hold far more pixels than the window: more than about 540 million
at once, or about 4.3 billion in all, plus a share of the window. So is an associated image stored
in chunks far larger than itself. 0.2 decoded them, and a file of a few KiB could take gigabytes.
A very tall window over strips as wide as a very large slide can pass these bounds too: read it in
several windows.

**Slow links.** A read takes its bytes from requests of up to 8 MiB. When such a request fails, the
read fails; 0.2 then asked for the exact bytes of the read. Each request must end within the request
timeout (30 seconds by default): on a link slower than about 3 Mbit/s, raise it with `request_timeout`
in Rust and Python, `store.requestTimeoutMs` in JavaScript.

**Errors.** Reading an associated image whose pixels are not 8-bit RGB is an error of the request's
format. A defect in lamelle met during an async read is reported as an internal error; 0.2 reported
a cancelled read.

## New in 0.3

You don't need these to migrate, but they are now available:

| | Rust | Python | JavaScript |
|---|---|---|---|
| The images of a slide (every format gives one today) | already in 0.2 | `s.images` | `slide.info.images` |
| Read another image | already in 0.2 | `read(image=i)` | `read({ image })` |
| Stored tile grid of a level | already in 0.2 | `s.tiles(level)` | `slide.tiles(level)` |
| Does a window hold data | already in 0.2, with other arguments | `s.has_data(level=, location=, size=)` | `await slide.hasData({ level, location, size })` |
| Tile grid and data regions of another image | `image_tiles`, `image_data_regions` | `tiles(level, image=)`, `data_regions(level, image=)` | `tiles(level, { image })`, `dataRegions(level, { image })` |
| Every Deep Zoom option | already in 0.2 | already in 0.2 | `slide.deepZoom({ ... })`, with `tileRegion`, `composed`, `thumbnail` |
| Options of one slide in a store of yours | `open_store_with`, `open_store_with_blocking` | — | — |
| Empty the caches | already in 0.2 | already in 0.2 | `await engine.clear()` |
| Statistics of one slide | `slide.stats()` | `s.stats()` | `await slide.stats()` |
| Read latency and storage histograms | `engine.stats()` | `engine.stats()` | `await engine.stats()` |
| Byte sizes | `ByteSize` | — (ints or `"1GiB"`) | — (`*MiB` numbers) |
| `Debug` on handles and builders | yes | — | — |

## From 0.3 to 0.4

**JavaScript: `store.maxRequests` is the total of the workers.** In 0.2 and 0.3.0 it was the number
of requests each worker sends at once: with the default 64 and 4 workers, an engine could send 256.
It is now the number for the whole engine, shared by its workers. If you set it, multiply your value
by the number of workers to keep exactly what you had. If you do not, an engine sends 64, or 8 per
worker with more than 8 workers.

```js
// 0.3: 16 requests for each of the 4 workers
await createEngine({ workers: 4, store: { maxRequests: 16 } });
// 0.4
await createEngine({ workers: 4, store: { maxRequests: 64 } });
```

**A request without an answer is tried again for longer.** These defaults and bounds of the storage
settings changed, in Rust (`StoreOptions`) and Python (`lamelle.StoreOptions`):

| | 0.3 | 0.4 |
|---|---|---|
| `retry_timeout`, default | 30 seconds | twice `request_timeout`, at least 30 seconds: 60 seconds by default |
| `retry_timeout`, at most | 120 seconds | 240 seconds |
| `max_retries` (`retries` in Python), at most | 3 | 10 |

The number of retries is still 3 by default. With the default settings, a request that ran into its
30-second deadline was not sent again; now it is, so a read of a store that does not answer fails
after 60 to 90 seconds instead of 30. To keep the times of 0.3.0, set `retry_timeout` to 30 seconds:

```rust
let store = StoreOptions::default().retries(3, Duration::from_secs(30));
```

```python
store = lamelle.StoreOptions(retries=3, retry_timeout=30)
```

In JavaScript, `store.maxRetries` also goes up to 10.

**The largest file a disk cache downloads whole is a setting:** `DiskCache::whole_object_bytes` in Rust,
`DiskCache(whole_object_size=...)` in Python. It is 64 MiB by default, as before, and 0 for none.

**Python: the engine of `lamelle.torch.PatchDataset` in a `DataLoader` worker.** In 0.3.0 each
worker read on `lamelle.default_engine()`, with the whole default caches and threads. A worker now
has an engine of its own, shared by all its datasets, with the default caches and threads divided by
the number of workers (the caches by 8 at most). Outside a worker, a dataset still reads on
`lamelle.default_engine()`. To read on the default engine in the workers too, pass
`engine=lamelle.default_engine`.

**`readahead` of a store is an amount.** It was a switch. It is now the most bytes one slide asks for ahead
of its reads, 8 MiB by default.

| | 0.3 | 0.4 |
|---|---|---|
| Rust | `StoreOptions::default().readahead(false)` | `.readahead(ByteSize::ZERO)` |
| Rust | `StoreOptions::default().readahead(true)` | leave it out, or `.readahead(ByteSize::mib(8))` |
| Python | `StoreOptions(readahead=False)` | `StoreOptions(readahead=0)` |
| Python | `StoreOptions(readahead=True)` | leave it out, or `StoreOptions(readahead="8MiB")` |
| JavaScript | (new) | `store: { readaheadMiB: 0 }` |

In Python, `True` and `False` raise a `TypeError`, and `Engine.config()["readahead"]` is a number of
bytes.

Scans are also read ahead by default, except in a browser: the tiles of the windows that reads in rows
or columns come to next are fetched and decoded before they are asked for. A scan of a slide in a store
is faster, and can send more requests than with 0.3. An amount of 0 turns that off too
for slides in stores; local files are still read ahead.

**BIF: level-0 pixels move, and annotations with them (every API).** Ventana BIF slides store tiles
that overlap, with the measured offset of each pair of neighbours. In 0.3.0 and before, the error of
one offset was carried on to every tile after it, and rows of tiles could sit up to 52 px off the row
above. Tiles are now placed so that they meet. On such a slide:

- Level-0 coordinates change. On the OpenSlide test slide `OS-2.bif` every tile moves, half of them
  by more than 87 px and at most 203 px, mostly down. Annotations, tile coordinates and crops made
  with an earlier version no longer point at exactly the same tissue: make them again, or check them.
- Level sizes can change: `OS-2.bif` goes from 115055 x 76369 to 115047 x 76556 pixels. Read them
  from the slide; do not keep the values of an earlier version.
- Deep Zoom tiles, thumbnails and caches made from these slides are out of date.

On a slide whose offsets all agree, such as `Ventana-1.bif` (DP 200), no tile moves. The pixels of other
formats do not change.

Each column and each row of tiles is placed as a whole. On a slide whose true offsets vary along one row
or one column, tiles are off by that variation.

The padding of the tiles at the right and bottom edges, which could show, mostly at the lower levels, is
now background. This can change any BIF slide, even one whose offsets all agree.

**More memory with a disk cache.** With a disk cache, MIRAX slides now keep the blocks they fetch in the
block cache, as most other formats do. Reading random tiles or a viewer of a large slide takes about 1.2 to
1.3 GiB at its peak with the default settings, and the blocks stay in memory after the slide is closed.
[Lower the block cache](TUNING.md#memory) if memory is short.

**Rust: the default `retry_timeout` reads as 0.** `StoreOptions::default().retry_timeout` is now
`Duration::ZERO`, which means twice `request_timeout`, at least 30 seconds. Call `retry_window()` for the
time in use.

**Rust: a new Cargo feature, `avx512`.** It is off by default, and is not in the Python wheels or the npm
package. It does not change the pixels.

**Limits count more.** `tile_table_bytes`, `tag_bytes` and `open_requests` now cover more of what an open
builds and asks for. If you lowered them, a slide that opened before can now be refused. A property whose
name is longer than 1024 bytes is left out. A slide with a piece of metadata of more than 256 MiB is
refused, whatever the settings: in Rust, the error has a new value, `Limit::MetadataBytes`.

**Which slides open.** An iSyntax slide whose image is not larger than its padding is refused. An NDPI slide
whose macro image has a damaged table of strips now opens, and so does a Leica slide that does not say which
image is its macro: only the read of the macro fails.

**Damaged JPEG tiles.** A read that needs a small part of a large JPEG tile (a quarter or less of a tile of
one megapixel or more) can now decode only that part, and checks less than a read of the whole tile. When
the tile is damaged, it can return wrong pixels where 0.3 returned an error.

**Local files are read ahead too**, on engines of two threads or more, except in a browser.
