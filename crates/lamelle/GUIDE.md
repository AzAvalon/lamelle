# Guide

This guide shows how to use lamelle from Rust. The API docs (`cargo doc --open -p lamelle
--all-features`) describe every item. Every example here is compiled by the doc tests with
`--all-features`: the object-storage example needs the feature `s3` and the Deep Zoom example
`deepzoom`.

## Open a slide and read a window

Every request needs a level, a size and exactly one origin: `location` in the
selected level or `location_level0` in full-resolution pixels. Specify zero
explicitly for the first level or the top-left corner. Size is always in the
selected level's pixels. Requests are copyable and independent of the slide.

```rust no_run
use lamelle::{PixelFormat, ReadRequest, blocking::Slide};

fn main() -> lamelle::Result<()> {
    let slide = Slide::open("slide.svs")?;

    // a 512 x 512 window of level 1, its top-left at (1024, 2048) in level-1 pixels
    let request = ReadRequest::builder()
        .location(1024, 2048)
        .level(1)
        .size(512, 512)
        .build();
    let rgb = slide.read(request)?;
    assert_eq!((rgb.width(), rgb.height()), (512, 512));

    // the same window with its origin in level-0 pixels, as OpenSlide's read_region takes it
    let ds = slide.levels()[1].downsample;
    let x0 = (1024.0 * ds) as i64;
    let y0 = (2048.0 * ds) as i64;
    let _same = slide.read(ReadRequest::builder()
        .location_level0(x0, y0)
        .level(1)
        .size(512, 512)
        .build())?;

    // RGBA: areas without data are transparent instead of the background colour
    let rgba = slide.read(ReadRequest::builder()
        .location(1024, 2048)
        .level(1)
        .size(512, 512)
        .pixel_format(PixelFormat::Rgba8)
        .build())?;
    assert_eq!(rgba.as_bytes().len(), 512 * 512 * 4);
    Ok(())
}
```

A read never resamples: it returns the stored pixels of one level. Pixels outside the level
are the slide's background colour in RGB, and transparent in RGBA. `best_level(downsample)`
picks a level as OpenSlide does.

`Slide` is cheap to clone, and every thread can share one.

## What the slide is

```rust no_run
use lamelle::{PixelFormat, blocking::Slide};

fn main() -> lamelle::Result<()> {
    let slide = Slide::open("slide.svs")?;
    let info = slide.info();
    println!("{} {:?} {}", info.container, info.vendor, info.flavor);
    println!("microns per pixel: {:?}, objective: {:?}", info.mpp, info.objective_power);
    for (i, level) in slide.levels().iter().enumerate() {
        println!("level {i}: {} x {}, downsample {}", level.width, level.height, level.downsample);
    }
    // OpenSlide's property names: "openslide.mpp-x", "aperio.AppMag", ...
    for (key, value) in slide.properties() {
        println!("{key} = {value}");
    }
    for a in slide.associated() {
        // RGB; `into_format` turns it into RGBA or BGRA
        let image = slide.read_associated(&a.name)?.into_format(PixelFormat::Rgba8)?;
        println!("{}: {} x {}", a.name, image.width(), image.height());
    }
    let _icc = slide.icc_profile()?; // read from the file only when asked
    let _where = slide.data_regions(0)?; // the areas of level 0 that hold data
    let _tissue = slide.has_data(0, 0, 0, 4096, 4096)?; // false: the window is background only
    Ok(())
}
```

`info().flavor` names the variant of the format, as OpenSlide's vendor names do: `"aperio"`,
`"generic-tiff"`, `"ome-tiff"` and so on.

## Engines and settings

Use `ByteSize::mib(512)` for 512 MiB or `ByteSize::bytes(n)` for an exact
byte count. These units apply to `tile_cache`, `metadata_cache` and
`deepzoom_cache`. Omitting the setters preserves the engine defaults.

Every slide is opened on an engine. An engine owns the tile cache, the decode threads, the
limits and the storage settings. `Slide::open` uses the global engine, made on first use with
the defaults. Build your own to choose the settings:

```rust no_run
use lamelle::{ByteSize, Engine, config::{Limits, LocalOptions}};

fn main() -> lamelle::Result<()> {
    let mut limits = Limits::DEFAULT;
    limits.read_bytes = 256 << 20; // no read larger than 256 MiB

    let engine = Engine::builder()
        .tile_cache(ByteSize::mib(1024)) // 1 GiB of decoded tiles
        .threads(8) // decode threads
        .limits(limits)
        .local(LocalOptions::default().map(true)) // map local files
        .build()?;

    let slide = engine.open_blocking("slide.svs")?;
    let _ = slide.levels();

    let stats = engine.stats();
    println!("tile cache: {} of {} bytes", stats.tiles.bytes, stats.tiles.budget);
    engine.clear(); // empties the caches; the slides stay open
    Ok(())
}
```

Two engines share nothing: each has its own cache and its own threads. A process with several
engines may use more threads than it has cores, unless it sets `threads` on each.

To give `Slide::open` your settings, install your engine as the global one before the first
open: `Engine::set_global(engine)`. It fails once the global engine exists.

## Your own buffer

`read_into` writes into a buffer you own, through the `Sink` trait: the window's layout, and
the rows the read writes.

```rust no_run
use lamelle::{output::OutLayout, PixelFormat, ReadRequest, output::Sink, blocking::Slide};

/// Packed RGB rows in a caller's buffer.
struct Rows<'a> {
    width: u32,
    height: u32,
    data: &'a mut [u8],
}

impl Sink for Rows<'_> {
    fn layout(&self) -> OutLayout {
        let stride = self.width as usize * 3;
        OutLayout::new(PixelFormat::Rgb8, self.width, self.height, stride)
    }

    fn rows(&mut self, y: u32, n: u32) -> &mut [u8] {
        let stride = self.width as usize * 3;
        &mut self.data[y as usize * stride..(y + n) as usize * stride]
    }
}

fn main() -> lamelle::Result<()> {
    let slide = Slide::open("slide.svs")?;
    let mut buf = vec![0u8; 256 * 256 * 3];
    let mut out = Rows { width: 256, height: 256, data: &mut buf };
    slide.read_into(ReadRequest::builder().location(0, 0).level(0).size(256, 256).build(), &mut out)?;
    Ok(())
}
```

## Async

Migrating from 0.2.0: use `lamelle::Engine` for both calling conventions.
For async code import `Slide` and `DeepZoom` from `lamelle`, drop the `_async`
suffix and keep `.await`. On native targets, import synchronous `Slide` and
`DeepZoom` from `lamelle::blocking` and use `engine.open_blocking(path)` or
`engine.open_with_blocking(path, options)`. Both modes share the engine's
resources, requests, images and errors. Browser WASM exposes only async I/O.

The async API never blocks the caller's executor: a local
slide is read on the engine's own threads.

```rust no_run
use lamelle::{ReadRequest, Slide};

async fn first_tile() -> lamelle::Result<Vec<u8>> {
    let slide = Slide::open("slide.svs").await?;
    let image = slide.read(ReadRequest::builder().location(0, 0).level(0).size(256, 256).build()).await?;
    Ok(image.into_bytes())
}
```

The futures run on any executor: lamelle does not need tokio to be running.

## Batches and lazy streams

Use `slide.read_batch(requests).await?` for a finite input when all images
fit in memory. It returns a vector in input order or the first error in that
order. Use a stream to process results incrementally, including from an
infinite iterator. Construction does not pull requests. Only call `next`
when ready for another result; drop the stream to cancel remaining interest.

```rust no_run
use lamelle::{ByteSize, ReadRequest, Slide, StreamOptions};

async fn patches(slide: &Slide) -> lamelle::Result<()> {
    let requests = (0..100).map(|i| ReadRequest::builder()
        .level(0).location(i * 256, 0).size(256, 256).build());
    let options = StreamOptions::builder()
        .max_in_flight(4)
        .max_output_bytes(ByteSize::mib(16))
        .build();
    let mut stream = slide.read_stream_unordered_with(requests, options);
    while let Some((index, result)) = stream.next().await {
        match result {
            Ok(image) => println!("{index}: {} bytes", image.as_bytes().len()),
            Err(error) => eprintln!("{index}: {error}"),
        }
    }
    Ok(())
}
```

`read_stream` yields `Result<Image>` in input order. `read_stream_unordered`
lets ready results pass slower reads; it doesn't guarantee completion order.
Each input position, including duplicates and errors, gets one result with
its original zero-based index in unordered mode. Errors don't stop either
stream. On `blocking::Slide`, omit `.await` for batches and use ordinary
iterators, e.g. `for result in slide.read_stream(requests) { ... }`.

All three operations accept `_with(requests, options)`. The default window
allows 8 outstanding reads and 64 MiB of outstanding output, including
results waiting for delivery. Zero clamps to one in either setting. A larger
image runs alone. These limits don't cover images you keep or the collected
batch vector.

## Object storage

With the feature `s3` (or `gcs`, `azure`, `http`), a URL opens a slide in a store. Only the
bytes a read needs are fetched.

```rust no_run
use std::time::Duration;

use lamelle::{config::DiskCache, Engine, config::StoreOptions};

fn main() -> lamelle::Result<()> {
    let store = StoreOptions::default()
        .block_cache_bytes(512 << 20) // fetched bytes kept in memory
        .max_block_bytes(0) // each format's block size; 64 << 10 on a slow link
        .request_timeout(Duration::from_secs(10))
        .retries(3, Duration::from_secs(30))
        .disk_cache(Some(DiskCache::new("/var/cache/lamelle").max_bytes(50 << 30)));
    let engine = Engine::builder().store(store).build()?;
    let slide = engine.open_blocking("s3://bucket/slides/CMU-1.svs")?;
    let _ = slide.levels();
    Ok(())
}
```

Credentials and endpoints come from the usual environment variables (`AWS_ACCESS_KEY_ID`,
`AWS_REGION`, `AWS_ENDPOINT`, `GOOGLE_APPLICATION_CREDENTIALS`, `AZURE_STORAGE_*` and so on).
A build without the feature returns `Error::FeatureDisabled` for such a URL.

`Slide::open_store(store, path)` (feature `object-store`) opens a slide in an `object_store`
client you built yourself, with its own credentials, endpoint or middleware. It uses the global
engine. To use your own engine, call `engine.open_store(store, path).await`
or `engine.open_store_blocking(store, path)`.

## Tiles

```rust no_run
use lamelle::{ReadRequest, blocking::Slide};

fn main() -> lamelle::Result<()> {
    let slide = Slide::open("slide.svs")?;

    // the stored tile grid of level 0, and its first tile read whole
    if let Some(grid) = slide.tiles(0) {
        println!("{} x {} tiles", grid.cols(), grid.rows());
        if let (Some(r), Some((w, h))) = (grid.rect(0, 0), grid.valid_size(0, 0)) {
            let tile = slide.read(ReadRequest::builder().location(r.x, r.y).level(0).size(w, h).build())?;
            let _ = tile.as_bytes();
        }
    }
    Ok(())
}
```

A read that matches a stored tile decodes that tile once and copies it out; reading a level tile
by tile in grid order is the fastest way through it.

## Deep Zoom

With the feature `deepzoom`, `lamelle::deepzoom` makes the tiles a Deep Zoom viewer such as
OpenSeadragon asks for. The geometry is OpenSlide's `deepzoom.py`.

```rust no_run
use lamelle::blocking::Slide;
use lamelle::{blocking::DeepZoom, DeepZoomOptions};

fn main() -> lamelle::Result<()> {
    let slide = Slide::open("slide.svs")?;
    // Tile size is required and excludes overlap.
    let options = DeepZoomOptions::builder().tile_size(254).build();
    let dz = DeepZoom::new(&slide, options)?;
    println!("{} levels, {} tiles", dz.level_count(), dz.tile_count());

    let top = dz.level_count() - 1; // the full-resolution level
    let tile = dz.tile(top, 3, 2)?; // RGB, at most 254 x 254
    assert!(tile.width() <= 254);

    let thumb = slide.thumbnail(512, 512)?; // fits in 512 x 512, aspect kept
    assert!(thumb.width() <= 512 && thumb.height() <= 512);
    Ok(())
}
```

A tile is read from the coarsest native level that is not coarser than its Deep Zoom level
(within 1 % by default) and resized (Lanczos3 by default).
`DeepZoomOptions` chooses the tile size, the overlap, `limit_bounds`, how a level is chosen,
the resize filter, RGB or RGBA, and two opt-ins that change pixels: `reduced_decode` and
`composed_levels`. `tile` and `thumbnail` resize on the engine's decode threads.

## Errors

Every call returns `lamelle::Result`. `Error::kind` says what a caller can do about it:

```rust no_run
use lamelle::{error::ErrorKind, ReadRequest, blocking::Slide};

fn main() {
    let read = Slide::open("slide.svs").and_then(|s| s.read(ReadRequest::builder().location(0, 0).level(0).size(256, 256).build()));
    match read {
        Ok(image) => println!("{} bytes", image.as_bytes().len()),
        Err(e) => match e.kind() {
            ErrorKind::NotFound => eprintln!("no such slide: {e}"),
            ErrorKind::Retryable => eprintln!("storage failed, try again: {e}"),
            ErrorKind::BadInput => eprintln!("damaged or hostile file: {e}"),
            ErrorKind::Unsupported => eprintln!("not a slide this build reads: {e}"),
            ErrorKind::Caller => eprintln!("a wrong request: {e}"),
            _ => eprintln!("a bug in lamelle, please report it: {e}"),
        },
    }
}
```

## Slides you do not trust

lamelle treats every file as untrusted. Every size, offset and count read from a file is
checked before it is used, and the `Limits` bound what one file can make the library allocate
or do: the largest read, tile, image and table, the pixels one decode may produce, the number of
tiles one read may plan, the requests one open may make. A file past a limit fails with
`Error::LimitExceeded`; nothing is allocated for it. A server that opens files from users should
keep the defaults or lower them (`Limits::DEFAULT`, `EngineBuilder::limits`), and may lower them
again for one slide with `OpenOptions::limits`. A limit is never raised past its ceiling
(`Limits::CEILING`).

```rust no_run
use lamelle::{Engine, config::Limits, OpenOptions};

fn main() -> lamelle::Result<()> {
    let mut limits = Limits::DEFAULT;
    limits.read_bytes = 64 << 20; // this slide: no read larger than 64 MiB
    let opts = OpenOptions::default().limits(limits).mmap(false);
    let slide = Engine::global().open_with_blocking("upload.svs", opts)?;
    let _ = slide.levels();
    Ok(())
}
```

Local files are mapped into memory by default on 64-bit targets. If another process truncates a mapped file
while it is open, a read of the missing part ends the process with `SIGBUS`. Turn mapping off
(`OpenOptions::mmap(false)`, or `LocalOptions::map(false)` for an engine) when files may
change while they are open.

## Statistics

`engine.stats()` includes every slide opened on the engine, even after close.
`slide.stats()` covers one open and its clones. Reopening the same path starts fresh
slide counters even when it reuses cached data. Both return detached values without
I/O. Fields can change independently while workers run. `clear()` evicts cache entries,
not counters, lifetime peaks or active claims.

```rust no_run
use lamelle::{Engine, ReadRequest};

fn main() -> lamelle::Result<()> {
    let engine = Engine::builder().build()?;
    let slide = engine.open_blocking("slide.svs")?;
    let before = engine.stats();
    let request = ReadRequest::builder().level(0).location(0, 0).size(512, 512).build();
    let image = slide.read(request)?;
    let after = engine.stats();
    let latency = after.reads.latency.since(&before.reads.latency);
    println!("{} reads, estimated p95 {} ns", latency.count(), latency.quantile(0.95));
    assert_eq!(slide.stats().pixels, u64::from(image.width()) * u64::from(image.height()));
    Ok(())
}
```

- `reads.latency` counts successful region reads (including `read_into`) and Deep Zoom
  tiles once, from entry or first poll to result. `pixels` counts returned pixels.
  Returned errors increment `failed`; dropping a pending read increments `cancelled`.
  An unpolled future does nothing. Internal jobs, thumbnails and associated images
  are not separate reads. `slide.stats()` reports the same outcomes with `reads` and
  `read_ns` instead of a histogram.
- `tiles`, `metadata` and `deepzoom` distinguish ready hits from new producer claims
  (misses). Joining work or bypassing the cache for a partial decode isn't a ready hit
  or a new claim. `pixel_bytes` includes checked-out pooled capacity in cached tiles:
  don't add it to cache bytes. `idle_pixel_bytes` is reusable capacity, not live pixels.
  `pinned_slide_ids` and `retained_slide_ids` count versioned identities, not handles.
- `tasks.active` counts grants for spawned async demand work, up to `tasks.limit`.
  `tasks.waiting` counts callers awaiting a grant. Dropping a caller removes it from
  the wait list, but a producer already serving other readers keeps its grant until
  it exits. These limits don't cover caller-owned futures or output memory.
- `pool.queued` counts admitted jobs not yet started, including jobs within batches,
  up to `pool.queue_limit`. `pool.waiting` counts submissions still awaiting room;
  a batch is one submission. `pool.decode` measures job wall time, including the `caller_jobs` run inline
  (`caller_ns`). `pool.wait` measures submission to start for queued work.
  Concurrent jobs overlap; summed time is not process CPU time.
- `store` is absent until the engine creates a store. For read amplification divide
  the change in `bytes_requested` (GETs including opens, prefetch and hedges) by the
  change in `bytes_asked` (logical ranges including cache hits). A zero denominator
  means unavailable. `bytes_refetched` estimates overlap per open object using at most
  32 KiB of bits and granules of at least 4 KiB. Prefetched blocks count once as used
  or evicted unread; resident unread blocks have neither outcome. A hedge shares a
  request slot with its original. HTTP attempt counters cover native clients built
  from URLs, not caller-provided clients or browser retries.

Rust durations are nanoseconds and sizes are bytes. Subtract cumulative counters from
the same instance, not gauges, peaks or percentiles. Use `Histogram::since` for bucket
deltas; `max()` remains the lifetime maximum. Quantiles interpolate within 122 buckets:
below 1,024, four per doubling up to 2^40, then a tail reported as 2^40. Counts and
sums wrap at 2^64. Python converts durations to seconds and JavaScript to milliseconds.

## Logs

With the feature `tracing` (on by default), lamelle sends its events to the
[`tracing`](https://docs.rs/tracing) crate; install any subscriber to see them. Each event is a
plain sentence with the values in its message, without fields. `debug` events say what an
open, an engine or a store did once. `trace` events name each request sent to a store.
Problems with the disk cache are `warn` events. Nothing is logged per tile.
