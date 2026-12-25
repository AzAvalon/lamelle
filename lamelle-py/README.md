<p align="center"><img src="https://raw.githubusercontent.com/AzAvalon/lamelle/main/assets/lamelle.svg" alt="lamelle" width="360"></p>

# lamelle for Python

lamelle reads whole-slide images: the very large image pyramids of digital pathology. It reads
local files, and files in object storage (S3, GCS, Azure, HTTP) without downloading them first.
This package is the Python binding of the Rust library
[lamelle](https://github.com/AzAvalon/lamelle).

It reads Aperio SVS, generic, Philips, Huron, Trestle and OME TIFF, ARGOS, Leica SCN, Roche
BIF, Hamamatsu NDPI, VMS and VMU, 3DHISTECH MIRAX, DICOM WSI, Olympus VSI, Zeiss CZI, Philips
iSyntax, KFBio KFB and OME-Zarr 0.5.

## Install

```sh
pip install lamelle
```

Wheels exist for Linux (x86-64 and aarch64), macOS (Apple silicon) and Windows (x86-64), for
CPython 3.11 and later. The only dependency is NumPy. The x86-64 wheels need an x86-64-v3 CPU
(AVX2: Intel Haswell from 2013, AMD Zen, every x86 cloud instance) and use AVX2 at most; on an older one,
`import lamelle` raises `ImportError`, and `pip install --no-binary lamelle lamelle` builds
lamelle for it from source (it needs Rust 1.99 or later and a C compiler). There is no wheel for the
free-threaded builds of CPython (`3.13t`, `3.14t`): use the standard build.

## Quick start

```python
import lamelle

with lamelle.open("CMU-1.svs") as s:               # or "s3://bucket/CMU-1.svs"
    print(s.info.vendor, s.info.mpp, s.dimensions)
    level = s.best_level(4.0)
    a = s.read(level=level, location=(1024, 2048), size=512)  # (512, 512, 3) uint8
```

Some slides are several files. Open the `.mrxs`, `.vsi`, `.vms` or `.vmu` file, and keep its companion
files beside it under their own names. Open a DICOM series by one of its files, or by the directory that
holds it, and an OME-Zarr image by its directory or by the `zarr.json` in it.
On a server that answers the address of a directory with an HTML index, give that of the `zarr.json`.

The [examples](https://github.com/AzAvalon/lamelle/blob/main/examples/README.md#python-python)
are small programs you can run.

## Reading

`s.read(level=level, location=(x, y), size=size)` returns a NumPy array of shape
`(height, width, channels)`. Arguments are keyword-only. Level, size and one origin are required.
`size` is `(width, height)`, or one int for a square. A location or size pair may be a
tuple, a list or a NumPy array of two integers.

- `location=(x, y)` uses pixels of the level read. Use `location_level0=(x, y)` instead for level-0
  pixels, as in OpenSlide's `read_region`; the size stays in the level's pixels. The origin
  is divided by the level's downsample and rounded down to a whole level pixel (a negative one
  too). OpenSlide resamples at the fractional position instead, so when it is not a multiple of
  the downsample the window is shifted by a fraction of a pixel and the pixels differ.
- `pixel_format` is `"rgb"` (default), `"rgba"` or `"bgra"`. Areas the slide does not have are the
  background colour in RGB, and transparent in RGBA and BGRA. The array is `uint8`: every format
  is read as 8-bit RGB today, so `"gray"`, `"gray16"` and `"rgb16"` raise `ValueError`.
- `reduce=n` reads the level at 1/2^n of its resolution, decoded smaller where the codec can; a
  codec that cannot raises `ValueError`. `size` and `location` are then in those reduced pixels.
  The pixels differ from a full decode scaled down.
- `out=array` writes into your writable C-contiguous array of matching shape and type, and returns
  it.

The slide also has:

- `s.has_data(level=level, location=(x, y), size=size)`: whether that window holds anything but
  background, to skip empty patches.
- `s.tiles(level)`: the stored tile grid, or `None` when the level is not stored in tiles.
- `s.data_regions(level)`: the areas that hold data.
- `s.levels`, `s.properties` (OpenSlide's property names), `s.associated` (the names),
  `s.associated_sizes`, `s.read_associated("label")` and `s.icc_profile()`.
- `s.images`: the image planes (scene, z, channel, time). Every format gives one today; `read`,
  `has_data`, `tiles` and `data_regions` take its index as `image=`.

The package is typed. The names its signatures use (`Pixels`, `Location`, `Size`, `Format`...) can
be imported from `lamelle`.

NumPy arrays export DLPack, so `torch.from_dlpack(a)` takes a window without a copy.

## Many windows

`s.read_stream(requests)` reads a list of windows known in advance and gives the images one by one. It
reads several at once, so one loop is enough: no pool of threads.

```python
requests = [lamelle.ReadRequest(level=0, location=(x, y), size=224) for x, y in patches]
for read in s.read_stream(requests):
    batch[read.index] = read.image
```

A `ReadRequest` has the arguments of `read` but `out`. Each request gives exactly one item, with its
`index` in the list and its `request`. When a window cannot be read, `read.error` is the exception and
`read.image` raises it; the others go on. `close()` cancels what is left.

If your loop is slow, the stream waits for it: no new window starts, and memory stops growing. Each
stream has memory of its own beside the tile cache, about 320 MiB at most with the default cache, and
more for windows of several thousand pixels. On object storage the store's block cache, up to 1 GiB by
default, comes on top. The whole list is taken at the call, so it must have an end.

The images come as they are ready. Windows over the same tiles are read together, so a random list may
come out as neighbouring images. Training code that needs the random order must ask for
`order="ordered"`.

## Deep Zoom

```python
s = lamelle.open("CMU-1.svs")
dz = lamelle.DeepZoom(s, tile_size=254)               # required; overlap defaults to zero
tile = dz.tile(dz.level_count - 1, 0, 0)             # (h, w, 3) uint8
thumb = s.thumbnail(512, 512)
```

The pyramid reads the slide it is given: keep the slide open while you use it. Once the slide is
closed, its files are closed and every call of the pyramid but `slide` raises `ValueError`.

`composed_levels=True` makes the overview levels from the next finer level, in bounded memory
whatever the slide. Turn it on for slides without small levels: without it, their overview tiles and
`s.thumbnail` read the full resolution at once, and fail past the read limit (1 GiB). For the
thumbnail of such a slide, call `thumbnail` on a `DeepZoom` made with it.

`lamelle.compat.openslide.DeepZoomGenerator` gives OpenSlide's interface over a pyramid.

## Engines

An engine holds the tile cache, the decode threads, the limits and the storage settings.
`lamelle.open` uses the module's engine. Make your own to choose the settings:

```python
engine = lamelle.Engine(
    tile_cache="1GiB",
    threads=8,
    local=lamelle.LocalOptions(mmap=True),
    store=lamelle.StoreOptions(
        disk_cache=lamelle.DiskCache(directory="/var/cache/lamelle", max_size="50GiB"),
    ),
)
s = engine.open("slide.svs")
engine.stats()      # cache bytes, hits and misses, store requests
```

JPEG is decoded byte for byte as libjpeg-turbo (and so OpenSlide) decodes it, by a decoder
written in Rust, as are the other codecs: the wheel holds no C decoder.

An OME-Zarr image names the codec of its chunks. When a writer used a name of its own for an ordinary
codec, say which one it is:

```python
engine = lamelle.Engine(zarr_codecs={"example.webp": "webp"})
s = engine.open("slide.zarr")
```

The codecs are `"jpeg"`, `"png"`, `"webp"`, `"zstd"`, `"gzip"` and `"crc32c"`. Without this, the
open fails with an error that names the unknown codec. A name that already has a meaning in Zarr,
such as `"webp"` or `"bytes"`, cannot be given another.

Two engines share nothing. Each has its own threads, so several engines in one process may use
more cores than you have unless you set `threads`.

## Threads and processes

- A slide is shared by every thread. Reads release the GIL and run in parallel. To read many
  regions at once, read them from a thread pool (`concurrent.futures.ThreadPoolExecutor`).
  From asyncio, hand the calls to threads with `asyncio.to_thread`.
- Ctrl-C interrupts an open and the reads of a slide in object storage: they wait on the
  network. A read of a local file and `Engine()` run to their end (bounded by
  the engine's limits).
- After a `fork`, an engine or a slide of the parent raises `lamelle.ForkError` in the child:
  its threads do not exist there. Open slides in the worker process. A slide pickles as its
  location and the `mmap` it was opened with, and is opened again where it is unpickled, on that
  process's default engine (the settings of an engine of yours are not pickled). A closed slide
  raises `ValueError` instead. On macOS, use the `spawn` start method
  (Python's default there): a forked child that opens a slide can hang, as with any library
  that runs threads.
- Before Python 3.14, a program that ends while a daemon thread still waits on a read may abort
  (`FATAL: exception not rethrown`): CPython ends such threads in a way native code cannot
  survive. Join your threads, or wait for their reads, before the program ends.
- `lamelle.torch.PatchDataset` is a dataset of patches for PyTorch's `DataLoader`. It holds
  locations and opens the slides in each worker. In each worker, each dataset keeps the last
  `max_open` slides it read open (32 by default). A worker has an engine of its own, with the default
  caches and threads divided by the number of workers (the caches by 8 at most). `engine=` takes a
  function that makes an engine, called once per dataset in each worker.

## Object storage

```python
lamelle.open("s3://bucket/slide [1].svs")                       # the object's key, as it is
lamelle.open("https://example.org/slides/slide%20%5B1%5D.svs")    # percent-encoded, as in a browser
```

- The key in an `s3://`, `gs://` or `az://` URL is the object's name as it is: do not
  percent-encode it. A key with an empty part (`a//b.svs`) is refused.
- The path of an `http://` or `https://` URL is percent-encoded. A URL with a query or a fragment is
  refused, so a presigned URL cannot be read: open the object by its `s3://` URL, with
  credentials.

A location that is refused raises `InvalidLocationError`.

Credentials and endpoints come from the usual environment variables (`AWS_ACCESS_KEY_ID`,
`AWS_REGION`, `AWS_ENDPOINT`, `GOOGLE_APPLICATION_CREDENTIALS`, `AZURE_STORAGE_*` and so on).
For an S3 server on plain HTTP, such as a local MinIO, also set `AWS_ALLOW_HTTP=true`. The files of the
AWS CLI (`~/.aws/credentials`, profiles, SSO) are not read: export the keys as variables, for example
with `eval "$(aws configure export-credentials --format env)"`.

`StoreOptions` groups `io_threads`, `max_requests`, `max_requests_per_backend`, `block_cache`,
`max_block`, `readahead`, `hedge`, `request_timeout`, `retries`, `retry_timeout`, `disk_cache`
(a `DiskCache`) and `open_traces_dir`. Reads fetch whole blocks,
1 MiB for most formats, which suits a store close by. On a slow link with random reads,
`max_block="64KiB"` fetches much less. `request_timeout` defaults to 30 seconds and goes up to 120
for large reads on a slow link. A request is not tried again once `retry_timeout` is over, twice
`request_timeout` by default and at most 240: by default, an open or a read of a store that does not
answer fails after 60 to 90 seconds. `retries` defaults to 3 and goes up to 10, for a store that refuses
requests when it is busy. Give `retries` too when you set `retry_timeout`.

[TUNING.md](https://github.com/AzAvalon/lamelle/blob/main/TUNING.md) says which settings to change for
your link and your way of reading, with measured figures.

With a disk cache, a file of 64 MiB or less is downloaded whole, in the background, when it is
opened. `DiskCache(whole_object_size=...)` changes that size. With 0, only what is read is
downloaded: use it on a slow or a paid link. The size is for each file, not for the slide: a slide
of many small files (DICOM, MIRAX) can be downloaded in full. A file larger than the cache
(`max_size`) never is.

`readahead` is the most bytes one slide asks for ahead of its reads: `"8MiB"` by default, 0 for
none, `"256MiB"` at most. The tiles that a scan in rows or columns comes to next are fetched, and
decoded on idle cores. Local slides prepare such tiles whatever it is, 32 MiB ahead or `readahead` if
that is more. The [guide](https://github.com/AzAvalon/lamelle/blob/main/crates/lamelle/GUIDE.md#reading-ahead)
says more.

## Statistics

`engine.stats()` returns a dictionary of counters for all the slides of the engine, even closed ones.
`slide.stats()` counts the reads of one open slide: open it again, and it starts from zero. Both
return a copy, send no request, and are not reset by `engine.clear()`.

```python
before = engine.stats()
s.read(level=0, location=(0, 0), size=512)
after = engine.stats()
reads = after["reads"]["reads"] - before["reads"]["reads"]
after["reads"]["latency"]["p99"]  # seconds, from the call to the result
busy = after["pool"]["busy_seconds"] - before["pool"]["busy_seconds"]  # decode time
s.stats()  # this slide's reads, read_seconds, pixels, failed, cancelled
```

| Key of `engine.stats()` | What it holds |
|---|---|
| `reads` | `reads`: region reads and Deep Zoom tiles that returned pixels. `pixels`: how many pixels they returned. `latency`: how long each took. `failed`, `cancelled`: the others |
| `tiles`, `metadata`, `deepzoom` | the three caches. `hits`: found ready in the cache. `misses`: had to be made (a tile decoded, a table parsed). `uncached_regions`: made, but could not be kept |
| `pixel_bytes` | memory of the pixel buffers in use, those of cached tiles included. `peak_pixel_bytes`: the most so far. `idle_pixel_bytes`: buffers kept for the next reads, not counted in the other two |
| `pinned_slide_ids`, `retained_slide_ids` | slides open now, and closed slides whose data is still kept. A file replaced by another counts as another slide |
| `pool` | the decode jobs. `decode`: how long each took. `busy_seconds`: their total, where jobs that run at the same time all count. `caller_seconds`: the part done by the threads that read. `wait`: how long jobs waited to start |
| `store` | object storage, `None` until a slide in a store is opened. `bytes_asked`: what the reads needed, from a cache or not. `bytes_requested`: what the requests asked for, those sent ahead included. `bytes_refetched`: about how much was fetched more than once. Also `requests`, `retries`, `throttled`, `service` (time of each request), `slot_wait`, `sizes` and others |

Times are in seconds and sizes in bytes. `latency`, `decode`, `wait`, `service`, `slot_wait` and `sizes`
are histograms: `count`, `sum`, `mean`, `max`, the estimates `p50`, `p90`, `p95` and `p99`, and `buckets`, a
list of `(lower bound, count)`. To measure a period, subtract the counters of two calls, as above.
Percentiles, peaks and present sizes cannot be subtracted. The
[guide](https://github.com/AzAvalon/lamelle/blob/main/crates/lamelle/GUIDE.md#statistics) says more.

## Coming from openslide-python

```python
from lamelle.compat.openslide import OpenSlide    # needs Pillow

s = OpenSlide("CMU-1.svs")
tile = s.read_region((1000, 2000), 1, (512, 512))   # PIL image, RGBA, level-0 origin
```

## Migrating from an earlier version

[MIGRATION.md](https://github.com/AzAvalon/lamelle/blob/main/MIGRATION.md) lists every change, with
examples, for Rust, Python and JavaScript.

## Errors

Errors about a slide raise subclasses of `lamelle.LamelleError`: `SlideNotFoundError` (also a
`FileNotFoundError`), `InvalidLocationError` (also a `ValueError`: an unknown URL scheme, a bad
store configuration), `StorageError` (also an `OSError`), `SlideChangedError` (a `StorageError`:
the file was replaced since the open; open the slide again), `UnknownFormatError`,
`UnsupportedError`, `CorruptSlideError`, `DecodeError`, `LimitExceededError`, `ForkError`.
`SlideNotFoundError` and `StorageError` have the `errno` and `filename` of an `OSError`, each `None`
when it is not known.

A damaged JPEG tile may give wrong pixels without an error. A read that needs a small part of a
large tile decodes only that part, and so checks less than a read of the whole tile.

Bad arguments raise Python's own exceptions: `TypeError` for the wrong type or shape (a `size`
that is neither an int nor a pair of ints, a float where an int is expected),
`IndexError` for an index negative or out of range (`level`, `image`, a Deep Zoom `col` or
`row`), `KeyError` for an associated image the slide does not have, `ValueError` for a value of
the right type that is not allowed (a negative size, count or number of bytes, a coordinate past
64 bits, a read larger than the limits, invalid settings, a closed slide).

## Logging

The library logs to the `lamelle` logger, silent until `logging` is configured. Its own
events arrive from DEBUG, those of the libraries under it (object storage, HTTP) from WARN.
Configure `logging` before you open slides: a level lowered later applies from the next open.

## Development

In a clone of the repository, `make python` builds the extension in `.venv`, checks the types and
runs the tests. See [CONTRIBUTING.md](https://github.com/AzAvalon/lamelle/blob/main/CONTRIBUTING.md).

## License

MIT or Apache-2.0, at your option.
