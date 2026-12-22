# Migrating from 0.2 to 0.3

0.3 changes how reads are described in all three APIs. Each read now names its level, its size
and exactly one origin (`location` in the level's pixels, or `location_level0` in level-0
pixels). Deep Zoom needs an explicit tile size. Settings are grouped. This page lists every
change that breaks 0.2 code, by API, with the replacement.

- [Rust (`lamelle`)](#rust-lamelle)
- [Python (`lamelle` on PyPI)](#python-lamelle-on-pypi)
- [JavaScript (`lamelle` on npm)](#javascript-lamelle-on-npm)
- [Behaviour change: a level-0 origin with `reduce`](#behaviour-change-a-level-0-origin-with-reduce-rust)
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
| `DeepZoom` with `_async` methods | `lamelle::DeepZoom` (async), `lamelle::blocking::DeepZoom` |

The blocking handles are not available on `wasm32`.

### What opens a slide

`open`, `open_with` and their blocking forms take `impl lamelle::Source`:

- A `&Path`, `PathBuf` or `&PathBuf` is always a local file, as in 0.2.
- A `&str`, `String` or `&String` is a URL when it starts with `scheme://` and a local path
  otherwise.

`Location`, `slide_path`, the in-memory sources (`MemDir`, `MemBlob`, `ReadAtBlob`) and the
file-system traits (`Dir`, `Blob`, `Entry`, `ReadAt`, `Access`) are no longer public. To read
bytes you hold, or a source of your own, put them behind an `object_store::ObjectStore`, then
open it with `Engine::open_store` or `Slide::open_store` (feature `object-store`). For bytes in
memory, use `object_store::memory::InMemory`:

```rust
use std::sync::Arc;
use object_store::{ObjectStore, PutPayload, memory::InMemory, path::Path};

let store = Arc::new(InMemory::new());
store.put(&Path::from("slide.svs"), PutPayload::from(bytes)).await?;
let slide = lamelle::Engine::global().open_store(store, "slide.svs").await?;
```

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

`DeepZoomOptions` is imported from the crate root. It has getters for every setting.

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

`OpenOptions` has getters `limits() -> Option<Limits>` and `mmap() -> Option<bool>`;
`ReadRequest` has `level()`, `size()`, `location()`, `location_level0()`, `pixel_format()`,
`image()` and `reduce()`.

### Types you can no longer build or match exhaustively

`ErrorKind`, `CacheStats`, `StorageError`, `Plane`, `SampleLayout`, `SampleType` and `Color`
are `#[non_exhaustive]`, so later releases can add variants or fields without breaking you:

- a `match` on `ErrorKind`, `SampleType` or `Color` needs a `_ =>` arm;
- struct literals of `Plane` or `SampleLayout` become `Plane::new(scene, z, channel, time)` and
  `SampleLayout::new(channels, sample, color)`; fields stay readable.

`lamelle::output::Size` names the type of `OutLayout::size`.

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

### Errors for bad arguments

One rule now: a wrong type or shape raises `TypeError`, a bad value raises `ValueError`, an
index out of range raises `IndexError`.

| Input | 0.2 | 0.3 |
|---|---|---|
| `size` of the wrong type or shape (`8.0`, `(8,)`) | `ValueError` | `TypeError` |
| negative `level`, `image`, Deep Zoom `level`/`col`/`row` | `OverflowError` | `IndexError` |
| negative `size`, `tile_size`, `overlap`, `threads`, thumbnail sizes, store counts | `OverflowError` | `ValueError` |
| negative byte size (`tile_cache=-1`, `limits`, `max_size`, ...) | `TypeError` | `ValueError` |
| `DeepZoom.composed(level)` past the last level | `False` | `IndexError` |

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
- `createEngine`, `deepZoom` and `tileSource` reject options they don't know.
- `slide.thumbnail` takes positive integers only; 0.2 truncated fractions.
- `deepZoom.tile(..., { as })` accepts `"bitmap"` and the pyramid's `pixelFormat` only; 0.2
  returned RGBA for any other value.
- Calls after `engine.dispose()` reject with an `InvalidArgument` error.
- `as: null` means the default (`"bitmap"`), as `undefined` does; 0.2 returned RGBA pixels.
- `store.maxRetries` must be 0 to 3, and now defaults to 3, as in Rust and Python. 0.2 defaulted
  to 2 and quietly lowered larger values to 10.
- `store.requestTimeoutMs` must be more than 0 and at most 120000. 0.2 took any value.
- A `read` of size 0 returns empty pixels with a sample format (`as: "rgba"`, ...), as in Rust
  and Python. With `as: "bitmap"` it throws, because an `ImageBitmap` can't be empty.

### Renamed values

- `slide.info().vendor` is `"3dhistech"` for MIRAX slides, as in Python. 0.2 returned
  `"threedhistech"`.
- `slide.iccProfile()` is the new name of `slide.icc()`, matching Python's `icc_profile()`.
  `icc()` still works but is deprecated.

### `engine.stats()`

The result gained `reads`, histograms in `pool` and `store`, and pixel-buffer gauges. Durations
are in milliseconds. `store`, `requests` and `disk` are `null` when they don't apply.

## Behaviour change: a level-0 origin with `reduce` (Rust)

A `location_level0` origin is now divided by the level's downsample times `2^reduce`, the grid
the read is made in. In 0.2, `Region::level0(...).reduce(n)` divided by the downsample only, so
a reduced read landed `2^n` times too far. Reads without `reduce` are unchanged. Python
(`read(reduce=n)`) and JavaScript (`read({ reduce: n })`) follow the same rule.

## New in 0.3

You don't need these to migrate, but they are now available:

| | Rust | Python | JavaScript |
|---|---|---|---|
| The images of a slide (every format gives one today) | already in 0.2 | `s.images` | `slide.info.images` |
| Read another image | already in 0.2 | `read(image=i)` | `read({ image })` |
| Stored tile grid of a level | already in 0.2 | `s.tiles(level)` | `slide.tiles(level)` |
| Does a window hold data | `slide.has_data(request)` | `s.has_data(level=, location=, size=)` | `await slide.hasData({ level, location, size })` |
| Tile grid and data regions of another image | `image_tiles`, `image_data_regions` | `tiles(level, image=)`, `data_regions(level, image=)` | `tiles(level, { image })`, `dataRegions(level, { image })` |
| Every Deep Zoom option | `DeepZoomOptions` | `DeepZoom(...)` | `slide.deepZoom({ ... })`, with `tileRegion`, `composed`, `thumbnail` |
| Options of one slide in a store of yours | `open_store_with`, `open_store_with_blocking` | — | — |
| Empty the caches | `engine.clear()` | `engine.clear()` | `await engine.clear()` |
| Statistics of one slide | `slide.stats()` | `s.stats()` | `await slide.stats()` |
| Read latency and storage histograms | `engine.stats()` | `engine.stats()` | `await engine.stats()` |
| Byte sizes | `ByteSize` | — (ints or `"1GiB"`) | — (`*MiB` numbers) |
| `Debug` on handles and builders | yes | — | — |
