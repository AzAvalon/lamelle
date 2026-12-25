# Guide

This guide shows how to use lamelle from Rust. The [API docs](https://docs.rs/lamelle)
describe every item. Every example here is compiled by the doc tests with
`--all-features`: the object-storage example needs the feature `s3` and the Deep Zoom example
`deepzoom`.

## Open a slide and read a window

Every request needs a level, a size and exactly one origin: `location` in the pixels of that
level, or `location_level0` in full-resolution pixels. The size is in the pixels of that level too,
whichever origin you give.
A request without one of the three does not compile. It is a small value you can copy, and it does
not depend on a slide.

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
    // (rounded up: a downsample is seldom whole, and the read rounds the origin down)
    let ds = slide.levels()[1].downsample;
    let x0 = (1024.0 * ds).ceil() as i64;
    let y0 = (2048.0 * ds).ceil() as i64;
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

A `location_level0` origin is divided by the level's downsample and rounded down to a whole pixel
of the level, negative origins too. OpenSlide keeps the fraction and resamples there, so its
pixels differ when the origin is not a multiple of the downsample.

`reduce(n)` on the builder reads the level at 1/2^n of its resolution, for less decoding. `size` and
`location` are then in those reduced pixels: to read the same area with `reduce(1)`, halve both. A
`location_level0` origin stays in level-0 pixels.

`reduce` works on levels whose tiles are 8-bit JPEG or JPEG 2000, for n up to 3, when the sides of the
tiles are multiples of 2^n. It does not work on NDPI, VMS and VSI slides, nor on slides whose tiles are
placed one by one: MIRAX, CZI, Trestle and stitched BIF. On any other level the read fails with
`InvalidRequest::Reduce`: read it without `reduce`, and resize the image.

Every format gives one image of 8-bit RGB today, which converts to RGBA and BGRA. The grey and
16-bit values of `PixelFormat`, and the `image` of a request, are there for formats to come.

`Slide` is cheap to clone, and every thread can share one.

Some slides are several files. Open the `.mrxs`, `.vsi`, `.vms` or `.vmu` file, and keep its companion
files beside it under their own names. Open a DICOM series by one of its files, or by the directory that
holds it.

### OME-Zarr

lamelle reads OME-Zarr 0.5 images: the levels of the slide are Zarr version 3
arrays of 8-bit RGB. Open the directory of the image, `slide.zarr`, as you open a file, or the `zarr.json`
in it: a local path, a bucket or an HTTP server. The other files are found by their names, so the server
needs no listing, and the address of the `zarr.json` asks for none. When the server answers the address of
a directory with a page of its own, such as an HTML index, give the address of the `zarr.json`. In a bucket, let the credentials list
it all the same: without that right the slide opens, but a store answers "forbidden" for a chunk that is
not stored, and the read fails.

The chunks may be plain samples, or JPEG, PNG or WebP images; they may be packed with Zstandard or gzip,
and grouped in shards. Prefer shards for slides in a bucket: with one file per chunk, every chunk is a
request of its own.

An array names its codecs. Some writers use a name of their own for an ordinary codec. lamelle refuses a
name it does not know, and the error gives that name. If you know what it stands for, tell the engine.
Names that already have a meaning, such as `webp` or `bytes`, cannot be given another:

```rust no_run
use lamelle::{Engine, config::ZarrCodec};

fn main() -> lamelle::Result<()> {
    let engine = Engine::builder()
        .zarr_codec("example.webp", ZarrCodec::Webp) // these chunks are WebP images
        .build()?;
    let slide = engine.open_blocking("slide.zarr")?;
    let _ = slide.levels();
    Ok(())
}
```

Copy the whole directory. A chunk whose file is not there reads as background, as Zarr has it for a
chunk that was not written, so nothing tells a partial copy from a whole one. On a local disk, a file of
chunks that is a symbolic link is an error; a directory may be a link.

What is read, and what is refused, is in [specs/zarr.md](../../specs/zarr.md).

## What the slide is

```rust no_run
use lamelle::{PixelFormat, ReadRequest, blocking::Slide};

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
    // false when this read would be background only: a tile or a patch to skip
    let window = ReadRequest::builder().level(0).location(0, 0).size(4096, 4096).build();
    let _tissue = slide.has_data(window)?;
    Ok(())
}
```

`info().flavor` names the variant of the format, as OpenSlide's vendor names do: `"aperio"`,
`"generic-tiff"`, `"ome-tiff"` and so on.

## Engines and settings

Every slide is opened on an engine. An engine owns the tile cache, the decode threads, the
limits and the storage settings. `Slide::open` uses the global engine, made on first use with
the defaults. Build your own to choose the settings:

```rust no_run
use lamelle::{ByteSize, Engine, config::{Limits, LocalOptions}};

fn main() -> lamelle::Result<()> {
    let mut limits = Limits::DEFAULT;
    limits.read_bytes = ByteSize::mib(256); // no read larger than 256 MiB

    let engine = Engine::builder()
        .tile_cache(ByteSize::mib(1024)) // 1 GiB of decoded tiles
        .threads(8) // decode threads
        .limits(limits)
        .local(LocalOptions::default().mmap(true)) // map local files
        .build()?;

    let slide = engine.open_blocking("slide.svs")?;
    let _ = slide.levels();

    let stats = engine.stats();
    println!("tile cache: {} of {} bytes", stats.tiles.bytes, stats.tiles.budget);
    engine.clear(); // empties the caches; the slides stay open
    Ok(())
}
```

A setting left out keeps its default. A number of bytes is a `ByteSize`: `ByteSize::mib(512)`, or
`ByteSize::bytes(n)` for an exact count.

Two engines share nothing: each has its own cache and its own threads. A process with several
engines may use more threads than it has cores, unless it sets `threads` on each.

To give `Slide::open` your settings, install your engine as the global one before the first
open: `Engine::set_global(engine)`. It fails once the global engine exists. When the global engine
cannot start its threads, `Slide::open` returns the error, and `Engine::global` panics.

## Your own buffer

`read_into` writes into a buffer you own, through the `Sink` trait: the window's layout, and
the rows the read writes.

```rust no_run
use lamelle::{PixelFormat, ReadRequest, blocking::Slide, output::{OutLayout, Sink}};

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

One `lamelle::Engine` serves both calling conventions. Async code uses `Slide` and `DeepZoom`
from `lamelle`; on native targets, the synchronous `Slide` and `DeepZoom` are in
`lamelle::blocking`, opened with `engine.open_blocking(path)` or
`engine.open_with_blocking(path, options)`. Both modes share the engine's resources, requests,
images and errors. In the browser, use the
[`lamelle`](https://github.com/AzAvalon/lamelle/blob/main/lamelle-wasm/README.md) package of npm:
this crate builds for `wasm32` but cannot start an engine there, since a browser engine needs
the spawner its binding provides.

Async reads do not wait for a disk or a server on the caller's executor, and tiles are decoded on
the engine's threads. A local slide is opened and read on those threads too, but for small windows
whose tiles are uncompressed or already in the cache, which are copied at once. Two kinds of read copy their decoded tiles into
the image on the executor's thread: `read_into`, and the reads of a slide in a store. That is short
for a tile, but takes time in proportion to a large window. If it matters, run those reads on a
thread that may block, with the `blocking` handles.

The first URL an engine opens also starts its storage on the calling thread. That starts the
request threads and, with a disk cache or open traces, prepares their directory: old files are
removed, or read back with `DiskCache::keep`, which can take a while when there are many. The first
URL of each bucket or host also builds its client
there, which may read a credentials file. If that matters, open one slide at start-up, or make
the first open on a thread that may block.

```rust no_run
use lamelle::{ReadRequest, Slide};

async fn first_tile() -> lamelle::Result<Vec<u8>> {
    let slide = Slide::open("slide.svs").await?;
    let image = slide.read(ReadRequest::builder().location(0, 0).level(0).size(256, 256).build()).await?;
    Ok(image.into_bytes())
}
```

The futures run on any executor: lamelle does not need tokio to be running.

## Many windows known in advance

When the list of windows is known, as in inference or training, `Slide::read_stream` reads them all
and gives the images one by one. It chooses how many windows to read at once, so there is no number
of tasks to tune, and one loop takes the images:

```rust no_run
use lamelle::{Order, ReadRequest, Slide};

async fn patches(slide: &Slide) -> lamelle::Result<()> {
    let patch = ReadRequest::builder().level(0).size(224, 224);
    let list = (0..1000).map(|n| patch.clone().location(n % 40 * 224, n / 40 * 224).build());
    let mut reads = slide.read_stream(list, Order::Unordered);
    while let Some(read) = reads.next().await {
        let (index, image) = (read.index, read.image?);
        println!("{index}: {} x {}", image.width(), image.height());
    }
    Ok(())
}
```

Each request gives exactly one image, or its own error, and the others go on. The blocking `Slide`
has the same call, which gives an iterator. Python has
`slide.read_stream(requests, order="unordered")` and JavaScript
`slide.readStream(requests, { order })`.

Dropping the stream cancels what is left: no new request is sent to a store, unless another read waits
for one of its tiles. A failed request is not tried again. Of the requests already sent, those of 4 MiB
at most whose bytes the store keeps have one second to end, so that their connections serve the next
reads. The others are cut. The same goes for any read that is dropped.

If your loop is slow, the stream waits for it. The windows already started end, no other one starts
until you ask for an image, and memory stops growing. Beside the tile cache, one stream holds about:

| What | At most, about | With the default cache |
| --- | --- | --- |
| Images read and not given | A quarter of the tile cache | 64 MiB |
| Images of a few large windows | The whole tile cache | 256 MiB |
| Tiles under the windows being read | The whole tile cache | 256 MiB |

This does not count the compressed bytes on their way or being decoded, nor what a format decodes
beside its tiles (iSyntax units). On object storage, the store's block cache
(`StoreOptions::block_cache_bytes`, 1 GiB by default) comes on top. It is shared by all the slides and
streams of the engine.

One window is always read, whatever it takes. An engine with a cache under 16 MiB counts as one of
16 MiB. Each stream has these amounts for itself, so several streams at once add up. The whole list is
taken at the call: it must have an end.

A stream takes most of the engine. A scan of another slide on the same engine runs at about half its
speed meanwhile: give it an engine of its own if it must not slow down.

`Order::Unordered` gives the images as they are ready. It also reads the windows over the same tiles
together, so a random list may come out as neighbouring images. Training code that needs the random
order must ask for `Order::Ordered`. JavaScript starts the windows in the list's order: put those over
the same tiles next to each other.

Most of the gain is on object storage. The stream hands every image to one task, which is slower for
a scan of a local file already in memory: there, tasks that each read and drop their own images can be
up to twice as fast.

## Object storage

With the feature `s3` (or `gcs`, `azure`, `http`), a URL opens a slide in a store. Without
a disk cache, only the bytes a read needs are fetched, with some read ahead. With one, as below, a
file of 64 MiB or less is also downloaded whole, in the background, when it is opened: a slide of
many small files (DICOM, MIRAX) can be downloaded in full. `DiskCache::whole_object_bytes` changes
that size, and `ByteSize::ZERO` turns it off, for a slow or a paid link.

```rust no_run
use std::time::Duration;

use lamelle::{ByteSize, Engine, config::{DiskCache, StoreOptions}};

fn main() -> lamelle::Result<()> {
    let store = StoreOptions::default()
        .block_cache_bytes(ByteSize::mib(512)) // fetched bytes kept in memory
        .max_block_bytes(ByteSize::ZERO) // each format's own; ByteSize::kib(64) on a slow link
        .request_timeout(Duration::from_secs(10))
        .retries(3, Duration::from_secs(30))
        .disk_cache(Some(DiskCache::new("/var/cache/lamelle").max_bytes(ByteSize::gib(50))));
    let engine = Engine::builder().store(store).build()?;
    let slide = engine.open_blocking("s3://bucket/slides/CMU-1.svs")?;
    let _ = slide.levels();
    Ok(())
}
```

Credentials and endpoints come from the usual environment variables (`AWS_ACCESS_KEY_ID`,
`AWS_REGION`, `AWS_ENDPOINT`, `GOOGLE_APPLICATION_CREDENTIALS`, `AZURE_STORAGE_*` and so on).
Keys given by variables are read once, when the engine first uses the bucket. For credentials that
expire, use a role or a web identity, which are renewed, or make a new engine.
A build without the feature returns `Error::FeatureDisabled` for such a URL.

For an S3 server on plain HTTP, such as a local MinIO, also set `AWS_ALLOW_HTTP=true`. The files of
the AWS CLI (`~/.aws/credentials`, profiles, SSO) are not read: export the keys as variables, for
example with `eval "$(aws configure export-credentials --format env)"`.

What follows the bucket of an `s3`, `gs` or `az` URL is the object's key as it is, not
percent-encoded: `s3://bucket/slide [1].svs`. The path given to `open_store` is a key too, and
any `/` at its start is left out. An
`http` or `https` URL is percent-encoded, as in a browser. It cannot have a query or a fragment,
so a presigned URL is refused: use the store's own scheme with credentials, or `open_store`.

A slide keeps to the version of each object it opened. If an object is replaced while the slide
is open, its reads fail with `ErrorKind::Changed`: open the slide again. This
relies on a strong `ETag`, which S3, Google Cloud Storage and Azure give. Some HTTP servers do
not: replacing a file in place there can make an open slide mix the bytes of both versions.

With `DiskCache::keep(true)`, a later process starts with the bytes already on disk. What is on
disk is recorded at most every 2 seconds, soon after a slide is closed, and when the engine and
its slides are dropped. A process that ends without dropping them, as with the global engine, may
fetch the bytes of its last 2 seconds again.

`Slide::open_store(store, path)` (feature `object-store`) opens a slide in an `object_store`
client you built yourself, with its own credentials, endpoint or middleware. Build it with
`lamelle::object_store`, the version of that crate lamelle uses. Its client modules need the
feature of their store: `lamelle::object_store::aws` needs `s3`, `gcp` needs `gcs`, `azure` needs
`azure` and `http` needs `http`. `Slide::open_store` uses the global
engine. To use your own engine, call `engine.open_store(store, path).await` or
`engine.open_store_blocking(store, path)`. `open_store_with` and `open_store_with_blocking` also
take `OpenOptions`, for example lower limits for a file a user uploaded.

### Reading ahead

[TUNING.md](https://github.com/AzAvalon/lamelle/blob/main/TUNING.md) says which settings to change for
your link and your way of reading, with measured figures.

`StoreOptions::readahead` is the most bytes one slide asks for ahead of its reads: 8 MiB by default,
256 MiB at most. It holds for every slide in a store, opened by its URL or with a client of your own
(`open_store`).

- The engine recognises reads that go over a level in rows or in columns, of 12 windows or more. It
  fetches the tiles of the windows they come to next, and decodes them on the cores that have nothing
  else to do.
- When other reads follow each other in the file, the next bytes of the file are fetched in the
  background, 8 MiB at most.
- `ByteSize::ZERO`: nothing is asked for that no read needs.

```rust no_run
use lamelle::{ByteSize, Engine, config::StoreOptions};

fn main() -> lamelle::Result<()> {
    // no request that no read needs
    let store = StoreOptions::default().readahead(ByteSize::ZERO);
    let _engine = Engine::builder().store(store).build()?;
    Ok(())
}
```

The look-ahead trades some requests for speed. On many formats a scan sends fewer requests than without
it. On some it sends more: a fifth to a third more for SVS, CZI and MIRAX, and two to three times as
many for Philips TIFF with a disk cache. It may also fetch some bytes that nobody reads, a few MiB at
the end of a scan: that shows on short scans of SVS and AVS, up to a third more. A store that bills each
request bills these too: `readahead` 0 turns it off.

With 16 MiB, scans of MIRAX, iSyntax and OME-TIFF slides were faster, and those of other formats were not
([TUNING.md](https://github.com/AzAvalon/lamelle/blob/main/TUNING.md#readahead)). The amount is for each
slide, but all the slides of an engine that are in stores hold at most a quarter of `block_cache_bytes`
together ahead of their scans: 256 MiB needs a block cache of 1 GiB, the default. That quarter
counts the bytes read from the disk cache too, and `readahead` does not: from the disk cache, one slide
may hold more than `readahead` ahead, up to that quarter.

Of these bytes, about a quarter of the tile cache is decoded ahead, for all the slides being read: 64 MiB
of pixels with the default cache, about 340 tiles of 256 pixels. The rest waits as it is stored, and is
decoded when the scan comes closer. A larger `readahead` alone then brings the bytes earlier, and a
larger `tile_cache` lets more of them be decoded. That quarter is a target: many slides scanned at
once, or left in the middle of a scan, may pass it for a while. The tile cache itself is never exceeded.

Many slides scanned at once need most of the requests for their own reads. When the reads in progress
in the engine, those of local files too, pass three quarters of `max_requests` (48 with the default),
lamelle prepares no more windows for the slides in stores, and their scans go as fast as without the
look-ahead. Raise `max_requests` to move that point. When `max_requests_per_backend` is set, it counts instead.

Below that point, a scan can still be slower than without the look-ahead: with few request slots and
large blocks, or with several readers for each decode thread on a format that is fast to read.
`readahead` 0 avoids it.

A reader that goes round many slides in turn, one window of each at a time, gains nothing: it comes
back to a slide too late for the look-ahead to pay. Random reads do not start it either, nor does a
viewer in general. A window of 12 tiles or more in width, read tile by tile in rows, is a scan like any
other: its look-ahead starts.

Local files are scanned with the same look-ahead whatever the amount is, on engines of two threads
or more. When more than two thirds of its threads read, it runs only where the reads wait for one
another or for the disk, as they do on formats with large tiles. All the local files of an engine
hold 32 MiB together ahead of their scans, or `readahead` if that is more.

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
use lamelle::{DeepZoomOptions, blocking::{DeepZoom, Slide}};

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

Turn `composed_levels` on for slides without small levels. Without it, the overview tiles and the
thumbnail of such a slide read a large part of its full resolution at once, or all of it, and fail
with `Error::LimitExceeded` past `Limits::read_bytes` (1 GiB by default), however small the image
asked for. `slide.thumbnail` never uses composed levels: for such a slide, call `thumbnail` on a
`DeepZoom` made with them. A thumbnail has at most `MAX_THUMBNAIL_PIXELS` pixels (4096 x 4096).

## Errors

Every call returns `lamelle::Result`. `Error::kind` says what a caller can do about it:

```rust no_run
use lamelle::{ReadRequest, blocking::Slide, error::ErrorKind};

fn main() {
    let read = Slide::open("slide.svs").and_then(|s| s.read(ReadRequest::builder().location(0, 0).level(0).size(256, 256).build()));
    match read {
        Ok(image) => println!("{} bytes", image.as_bytes().len()),
        Err(e) => match e.kind() {
            ErrorKind::NotFound => eprintln!("no such slide: {e}"),
            ErrorKind::Retryable => eprintln!("storage failed, try again: {e}"),
            ErrorKind::Changed => eprintln!("the slide was replaced, open it again: {e}"),
            ErrorKind::BadInput => eprintln!("damaged or hostile file: {e}"),
            ErrorKind::Unsupported => eprintln!("not a slide this build reads: {e}"),
            ErrorKind::Caller => eprintln!("the request, a setting or the credentials must change: {e}"),
            _ => eprintln!("a bug in lamelle, please report it: {e}"),
        },
    }
}
```

For the details, match on `Error::root`, not on the error itself. When several reads need the same
tile and it fails, they all get the same error inside `Error::Shared`, and `root` takes it out:

```rust
use lamelle::{Error, error::StorageClass};

/// Whether the store refused the credentials.
fn is_denied(e: &Error) -> bool {
    matches!(e.root(), Error::Storage(s) if s.class == StorageClass::Denied)
}
# assert!(!is_denied(&Error::Cancelled));
```

A damaged JPEG tile may give wrong pixels without an error. A read that needs a small part of a
large tile decodes only that part, and so checks less than a read of the whole tile.

## Slides you do not trust

lamelle treats every file as untrusted. Every size, offset and count read from a file is
checked before it is used, and the `Limits` bound what one file can make the library allocate
or do: the largest read, tile, image and table, the pixels one decode may produce, the number of
tiles one read may plan, the requests one open may make. A file past a limit fails with
`Error::LimitExceeded`; nothing is allocated for it. A server that opens files from users should
keep the defaults or lower them (`Limits::DEFAULT`, `EngineBuilder::limits`), and may lower them
again for one slide with `OpenOptions::builder().limits(...)`. A limit is never raised past its
ceiling (`Limits::CEILING`).

```rust no_run
use lamelle::{ByteSize, Engine, OpenOptions, config::Limits};

fn main() -> lamelle::Result<()> {
    let mut limits = Limits::DEFAULT;
    limits.read_bytes = ByteSize::mib(64); // this slide: no read larger than 64 MiB
    let opts = OpenOptions::builder().limits(limits).mmap(false).build();
    let slide = Engine::global().open_with_blocking("upload.svs", opts)?;
    let _ = slide.levels();
    Ok(())
}
```

Local files are mapped into memory by default on 64-bit targets. If another process truncates a
mapped file while it is open, a read of the missing part ends the process with `SIGBUS`. Turn
mapping off (`OpenOptions::builder().mmap(false)`, or `LocalOptions::mmap(false)` for an engine)
when files may change while they are open.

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
- `pool.decode` measures job wall time, including the `caller_jobs` run inline
  (`caller_ns`). `pool.wait` measures submission to start for queued work.
  Concurrent jobs overlap; summed time is not process CPU time.
- `store` is absent until the engine creates a store. For read amplification divide
  the change in `bytes_requested` (GETs including opens, prefetch and hedges) by the
  change in `bytes_asked` (logical ranges including cache hits). A zero denominator
  means unavailable. `bytes_refetched` estimates overlap per open object using at most
  32 KiB of bits and granules of at least 4 KiB. Prefetched blocks count once as used
  or evicted unread; resident unread blocks have neither outcome. A hedge takes a
  request slot of its own, and is sent only when one is free. HTTP attempt counters cover native clients built
  from URLs, not caller-provided clients or browser retries.

Rust durations are nanoseconds and sizes are bytes. Subtract cumulative counters from
the same instance, not gauges, peaks or percentiles. Use `Histogram::since` for bucket
deltas; `max()` remains the lifetime maximum. Quantiles interpolate within 122 buckets
(a later version may have another number):
below 1,024, four per doubling up to 2^40, then a tail reported as 2^40. Counts and
sums wrap at 2^64. Python converts durations to seconds and JavaScript to milliseconds.

## Logs

With the feature `tracing` (on by default), lamelle sends its events to the
[`tracing`](https://docs.rs/tracing) crate; install any subscriber to see them. Each event is a
plain sentence with the values in its message, without fields. `debug` events say what an
open, an engine or a store did once. `trace` events name each request sent to a store.
Problems with the disk cache are `warn` events. Nothing is logged per tile.

## Migrating from an earlier version

[MIGRATION.md](https://github.com/AzAvalon/lamelle/blob/main/MIGRATION.md) lists every change, with
examples, for Rust, Python and JavaScript.
