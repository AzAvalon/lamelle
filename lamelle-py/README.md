<p align="center"><img src="https://raw.githubusercontent.com/AzAvalon/lamelle/main/assets/lamelle.svg" alt="lamelle" width="360"></p>

# lamelle for Python

lamelle reads whole-slide images: the very large image pyramids of digital pathology. It reads
local files, and files in object storage (S3, GCS, Azure, HTTP) without downloading them first.
This package is the Python binding of the Rust library
[lamelle](https://github.com/AzAvalon/lamelle).

It reads Aperio SVS, generic, Philips, Huron, Trestle and OME TIFF, ARGOS, Leica SCN, Roche
BIF, Hamamatsu NDPI, VMS and VMU, 3DHISTECH MIRAX, DICOM WSI, Olympus VSI, Zeiss CZI, Philips
iSyntax and KFBio KFB.

## Install

```sh
pip install lamelle
```

Wheels exist for Linux (x86-64 and aarch64), macOS (Apple silicon) and Windows (x86-64), for
CPython 3.11 and later. The only dependency is NumPy. The x86-64 wheels need an x86-64-v3 CPU
(AVX2: Intel Haswell from 2013, AMD Zen, every x86 cloud instance); on an older one,
`import lamelle` raises `ImportError`, and `pip install --no-binary lamelle lamelle` builds
lamelle for it from source.

## Quick start

```python
import lamelle

with lamelle.open("CMU-1.svs") as s:               # or "s3://bucket/CMU-1.svs"
    print(s.info.vendor, s.info.mpp, s.dimensions)
    level = s.best_level(4.0)
    a = s.read(level=level, location=(1024, 2048), size=512)  # (512, 512, 3) uint8
```

The [examples](https://github.com/AzAvalon/lamelle/blob/main/examples/README.md#python-python)
are small programs you can run.

## Reading

`s.read(level=level, location=(x, y), size=size)` returns a NumPy array of shape
`(height, width, channels)`. Arguments are keyword-only. Level, size and one origin are required.
`size` is `(width, height)`, or one number for a square.

- `location=(x, y)` uses pixels of the level read. Use `location_level0=(x, y)` instead for level-0
  pixels, as in OpenSlide's `read_region`; the size stays in the level's pixels. The origin
  is divided by the level's downsample and truncated to a whole level pixel. OpenSlide
  resamples at the fractional position instead, so when it is not a multiple of the
  downsample the window is shifted by a fraction of a pixel and the pixels differ.
- `pixel_format` replaces `format`: `"rgb"` (default), `"rgba"`, `"bgra"` or `"gray"`.
  The output dtype is `numpy.uint8`. Areas outside the slide
  are the background colour in RGB and transparent in RGBA.
- `out=array` writes into your writable C-contiguous array of matching shape and dtype and returns it.
- `image=0` selects the main image. Inspect `s.images` for other planes. `s.tiles(level)` and
  `s.has_data(level=level, location=(x, y), size=224)` describe the main image.
- `s.read_associated("label")`, `s.icc_profile()`, `s.data_regions(level)`, `s.properties`
  (OpenSlide's property names) and `s.levels` give the rest.

NumPy arrays export DLPack, so `torch.from_dlpack(a)` takes a window without a copy.

## Batches and streams

Pass an iterable of dictionaries with the keyword arguments of `slide.read`
except `out`. Keep the slide open until consumption ends. For finite input,
`slide.read_batch(requests)` returns a list in input order (including duplicates)
or raises the first read error in **input order**. Use a stream instead when
the whole list would be too large.

```python
from contextlib import closing

requests = (dict(level=0, location=(x, 0), size=256) for x in range(0, 4096, 256))
with closing(slide.read_stream(requests, max_in_flight=4)) as stream:
    for result in stream:
        if isinstance(result, Exception):
            print("read failed:", result)
            continue
        print(result.shape)
```

`read_stream` yields one array or exception **value** per request in order.
`read_stream_unordered` yields `(zero_based_index, result)` so ready items
can pass a slow predecessor; no particular completion order is guaranteed.
Errors raised by the iterable itself propagate and end iteration.

For asyncio, `await slide.read_batch_async(requests)` or use `async for` with
`read_stream_async` or `read_stream_unordered_async`. Input is still a regular
iterable, pulled on the event loop, so keep its `next()` cheap.

```python
from contextlib import aclosing

async def first_ready(slide, requests):
    async with aclosing(slide.read_stream_unordered_async(requests)) as stream:
        async for index, result in stream:
            if not isinstance(result, Exception):
                return index, result
```

All six methods accept `max_in_flight=8` and `max_output_bytes=67108864`
(64 MiB). Zero clamps to one. Running and ready reads share these limits;
one extra descriptor can wait for space. An oversized output runs alone.
Delivered arrays, including those collected by a batch, no longer count.
Each stream uses up to `max_in_flight` Python worker threads to wait for native
reads with the GIL released. The engine still limits decoding. Streams pull only on
demand. On early exit use `close()` or `await aclose()` as above: queued
reads are cancelled and workers drop pending read futures at their next
cancellation check. Cancelling an awaiting consumer also closes its stream.

## Deep Zoom

```python
dz = lamelle.DeepZoom(s, tile_size=254)               # required; overlap defaults to zero
tile = dz.tile(dz.level_count - 1, 0, 0)             # (h, w, 3) uint8
thumb = s.thumbnail(512, 512)
```

`composed_levels=True` makes the overview levels from the next finer level, in bounded memory
whatever the slide.
`lamelle.compat.openslide.DeepZoomGenerator` gives OpenSlide's interface over it.

## Engines

An engine holds the tile cache, the decode threads, the limits and the storage settings.
`lamelle.open` uses the module's engine. Make your own to choose the settings:

```python
engine = lamelle.Engine(
    tile_cache="1GiB",
    threads=8,
    local=lamelle.LocalOptions(mmap=True),
    store=lamelle.StoreOptions(
        max_requests=32,
        disk_cache=lamelle.DiskCache(directory="/tmp/slides", max_size="1GiB"),
    ),
)
s = engine.open("slide.svs")
engine.stats()      # cache bytes, hits and misses, store requests
```

JPEG is decoded byte for byte as libjpeg-turbo (and so OpenSlide) decodes it, by a decoder
written in Rust, as are the other codecs: the wheel holds no C decoder.

Two engines share nothing. Each has its own threads, so several engines in one process may use
more cores than you have unless you set `threads`.

## Statistics

`engine.stats()` returns a detached dictionary covering all slides, even closed ones.
`slide.stats()` covers just that open; reopening the path starts fresh. A successful
region read (including `out=`) or Deep Zoom tile counts once, with its returned pixels
and elapsed time. Failures and cancellations count separately. Snapshots do no I/O;
fields can change independently while workers run. `clear()` does not reset counters.

Durations are seconds and sizes are bytes. Histograms report `count`, `sum`, `mean`,
observed `max`, estimated `p50`, `p90`, `p95`, `p99` and nonempty `buckets` as
`(lower bound, count)` pairs. Estimates use four buckets per doubling between 1,024
and 2^40 nanoseconds or bytes; the first and overflow buckets are coarser. For intervals,
subtract cumulative counters or matching bucket counts on the same instance, not
percentiles, lifetime peaks or current gauges.

`pixel_bytes` includes pooled buffers held by cached tiles. `peak_pixel_bytes` is its
lifetime peak and `idle_pixel_bytes` counts reusable buffers separately. `pinned_slide_ids`
and `retained_slide_ids` count versioned identities in use and kept after close.
`pool.busy_seconds` sums decode and composition job times, including `caller_seconds`;
parallel jobs overlap. Cache hits count ready reuse, misses count producer claims,
and `uncached_regions` counts unkeyable regions. `store` is `None` until a remote
store exists. Its `bytes_asked` includes cache hits, `bytes_requested` counts GET
bytes including prefetch and hedges, and `bytes_refetched` estimates overlap per open.

```python
before = engine.stats()
# ... reads ...
after = engine.stats()
reads = after["reads"]["reads"] - before["reads"]["reads"]
after["reads"]["latency"]["p99"]  # reads and Deep Zoom tiles, call to result
busy = after["pool"]["busy_seconds"] - before["pool"]["busy_seconds"]  # decode time
s = after["store"]  # object storage: service, slot_wait, sizes, bytes_asked, bytes_refetched,
                    # prefetched_bytes, prefetch_used_bytes, retries, throttled, ...
slide.stats()       # this slide's reads, read_seconds, pixels, failed, cancelled
```

## Threads and processes

- A slide is shared by every thread. Reads release the GIL and run in parallel. For
  many regions use `read_stream` or `read_stream_async` rather than submitting
  the whole input to a thread pool.
- Ctrl-C interrupts an open and the reads of a slide in object storage: they wait on the
  network. A read of a local file and `Engine()` run to their end (bounded by
  the engine's limits).
- After a `fork`, an engine or a slide of the parent raises `lamelle.ForkError` in the child:
  its threads do not exist there. Open slides in the worker process. A slide pickles as its
  location and is opened again where it is unpickled, on that process's default engine (the
  settings of an engine of yours are not pickled). On macOS, use the `spawn` start method
  (Python's default there): a forked child that opens a slide can hang, as with any library
  that runs threads.
- Before Python 3.14, a program that ends while a daemon thread still waits on a read may abort
  (`FATAL: exception not rethrown`): CPython ends such threads in a way native code cannot
  survive. Join your threads, or wait for their reads, before the program ends.
- `lamelle.torch.PatchDataset` is a dataset of patches for PyTorch's `DataLoader`. It holds
  locations and opens the slides in each worker.

## Object storage

Credentials and endpoints come from the usual environment variables (`AWS_ACCESS_KEY_ID`,
`AWS_REGION`, `AWS_ENDPOINT`, `GOOGLE_APPLICATION_CREDENTIALS`, `AZURE_STORAGE_*` and so on).
`StoreOptions` groups `io_threads`, `block_cache`, `max_block`, `readahead`, `hedge`,
`request_timeout`, `retries` and `disk_cache`. Reads fetch whole blocks,
1 MiB for most formats, which suits a store close by. On a slow link with random reads,
`max_block="64KiB"` fetches much less. `request_timeout` and `retry_timeout` default to
30 seconds and go up to 120 for large reads on a slow link.

## Coming from openslide-python

```python
from lamelle.compat.openslide import OpenSlide    # needs Pillow

s = OpenSlide("CMU-1.svs")
tile = s.read_region((1000, 2000), 1, (512, 512))   # PIL image, RGBA, level-0 origin
```

## Errors

Errors about a slide raise subclasses of `lamelle.LamelleError`: `SlideNotFoundError` (also a
`FileNotFoundError`), `InvalidLocationError` (also a `ValueError`: an unknown URL scheme, a bad
store configuration), `StorageError` (also an `OSError`), `UnknownFormatError`,
`UnsupportedError`, `CorruptSlideError`, `DecodeError`, `LimitExceededError`, `ForkError`.
Bad arguments raise `IndexError` (a level out of range), `KeyError` (no such associated image)
or `ValueError`.

## Logging

The library logs to the `lamelle` logger, silent until `logging` is configured. Its own
events arrive from DEBUG, those of the libraries under it (object storage, HTTP) from WARN.

## Development

```sh
uv venv && uv pip install -e ".[test]" && uv run --no-sync pytest
```

## License

MIT or Apache-2.0, at your choice.
