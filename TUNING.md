# Tuning lamelle

The defaults suit most programs. Two things are worth a look:

1. **How many reads you ask for at once.** This matters most for slides in object storage.
2. **Two storage settings, on a slow link.** They matter when you read random places or serve a viewer.

## Find your case

| What you do | Where the slides are | What to change |
|---|---|---|
| Anything | Local disk | Nothing. Read from about as many threads as you have cores |
| Anything | A bucket in the same region as your machine | Ask for [16 to 32 reads at once](#how-many-reads-at-once). To scan MIRAX, iSyntax or OME-TIFF, also set the [readahead](#readahead) to 16 MiB |
| Random patches, or a viewer | A link of 1 Gbit/s (120 MB/s) or less | [Largest block 64 KiB, readahead 0](#random-patches-or-a-viewer-on-a-slow-link) |
| Scan whole slides, tile after tile | A very slow link, about 40 Mbit/s (5 MB/s) | [Largest block 64 KiB](#scans-on-a-very-slow-link) |
| Scan whole slides, tile after tile | A link of 25 MB/s (200 Mbit/s) or more, outside the region | Nothing |
| Read the same slides again | Any store | Add a [disk cache](#a-disk-cache) |

**How fast is your link?** On the machine that reads the slides, time the download of one large file with a
tool that uses several connections, such as `aws s3 cp`. One connection alone is often much slower than the
link. Divide the size by the time. A machine in the same region as the bucket usually gets several hundred
MB/s: do not use the settings of slow links there.

## How many reads at once

One read waits for the network most of its time. With several reads in progress, lamelle fetches for
some while it decodes others. In Rust and Python, no setting does this for you: your program has to ask
for several reads.

These are speeds on S3 in the same region, with 4 cores, as an average over 9 formats:

| Reads at once | Scan, tiles of 224 px | Scan, tiles of 512 px | Random tiles of 512 px |
|---:|---:|---:|---:|
| 4 | 1 | 1 | 1 |
| 8 | 1.2 times faster | 1.2 times | 1.8 times |
| 16 | 1.4 times | 1.4 times | 2.5 times |
| 32 | 1.6 times | 1.5 times | 2.8 times |

- Start with 16. Try 32 if you have 4 cores or more. 64 gained almost nothing more, and each read took
  longer.
- With one core, ask for 8. Against one read at a time, scans were 1.4 times (224 px) and 1.6 times
  (512 px) faster, and random tiles 3 times. 32 gained little more.
- **The cost:** each read takes longer, because it shares the link and the cores with the others. With 4
  cores and 32 reads instead of 4, the slowest reads took 1.6 to 2.3 times as long. With one core and 8
  reads instead of one, they took 2 to 4 times as long. That does not matter to a batch job. In a viewer,
  ask only for the tiles on the screen.
- The gain depends on the format. With 32 reads, random tiles gained from 1.2 times (DICOM) to 6.9 times
  (Philips TIFF). Scans of 224 px tiles gained most on NDPI, MIRAX and CZI (2.3 times). On SVS, DICOM and
  Philips TIFF, they are already close to their best with 4.

In Python, use threads:

```python
from concurrent.futures import ThreadPoolExecutor

import lamelle

slide = lamelle.open("s3://bucket/slide.svs")
places = [(x, 0) for x in range(0, 22400, 224)]  # the places of your patches
with ThreadPoolExecutor(16) as pool:
    read = lambda place: slide.read(level=0, size=(224, 224), location=place)
    for image in pool.map(read, places):
        ...
```

In Rust, keep 16 reads of the async API in progress, for example with `buffer_unordered(16)` of the
`futures` crate. In JavaScript, start several `slide.read` calls without waiting for each one: each
worker takes 4 at once by default (`inFlight`), so three workers take 12.

**On a local disk, one read at a time already uses several cores.** A read of many small tiles shares
them with the threads of the engine that have nothing to do. The engine sees its own reads only. With
several processes on one machine, each one takes the cores for idle: give each its part with
`EngineBuilder::threads` (`Engine(threads=…)` in Python).

## Random patches, or a viewer, on a slow link

By default, a read fetches a block of up to 1 MiB around its tile, and may fetch what follows. On a fast
link that serves the next reads. On a slow link, most of those bytes are wasted when the next read is
somewhere else.

Set the largest block to 64 KiB and the readahead to 0:

```python
import lamelle

engine = lamelle.Engine(store=lamelle.StoreOptions(max_block="64KiB", readahead=0))
slide = engine.open("s3://bucket/slide.svs")  # lamelle.open would use the default engine
```

```rust ignore
let store = StoreOptions::default()
    .max_block_bytes(ByteSize::kib(64))
    .readahead(ByteSize::ZERO);
let engine = Engine::builder().store(store).build()?;
let slide = engine.open("s3://bucket/slide.svs").await?; // Slide::open would use the default engine
```

```js
const engine = await createEngine({ store: { maxBlockKiB: 64, readaheadMiB: 0 } });
const slide = await engine.open({ url: "https://example.org/slide.svs" });
```

| Link | Random tiles | Viewer | Data fetched for each tile | Requests for each tile |
|---|---:|---:|---:|---:|
| 5 MB/s (40 Mbit/s) | 3.7 times faster | 1.2 times | 40 to 73 % less | 1.6 to 2.6 times as many |
| 25 MB/s (200 Mbit/s) | 2.8 times | 1.8 times | half to two thirds less | 2 to 2.5 times as many |
| 120 MB/s (1 Gbit/s) | 2.4 times | 1.5 times | half to two thirds less | 2 to 2.4 times as many |

- At 5 MB/s, the viewer gained on BIF and Philips TIFF only. It was 10 to 23 % slower on SVS, NDPI and
  MIRAX, in the one run we made. Try it on your slides.
- **Do not keep these settings for scans.** On the link of 120 MB/s they made scans 2.4 times slower
  with tiles of 224 px, and 1.6 times with tiles of 512 px. A program that does both can have an engine for each.
- **Do not use them in the same region as the bucket.** Random reads gain little there, for 1.6 times
  the requests or more, and viewers and scans get slower.

## Scans on a very slow link

At 5 MB/s, a largest block of 64 KiB made scans of 224 px tiles 1.3 to 3.3 times faster, depending on
the format. It sent 2.6 times as many requests for 43 % less data.

With a readahead of 0 as well, NDPI and MIRAX scans were faster still. SVS, Philips TIFF and BIF scans were
slower than with the default readahead: keep it for them.

This does not hold for tiles of 512 px read from a small level, which were a fifth slower. At 25 MB/s
the gain is small (1.2 times), and at 120 MB/s there is none.

## Readahead

When reads go over a slide in rows or columns, lamelle fetches the tiles that come next, and decodes
them on idle cores. `readahead` is how much it may fetch ahead for each slide: 8 MiB by default, 256 MiB
at most.

Scans of 224 px tiles on S3 in the same region, 16 MiB against the default of 8 MiB:

| Format | 4 reads at once | 32 reads at once |
|---|---:|---:|
| MIRAX | 1.40 times | 1.11 times |
| OME-TIFF | 1.12 times | 1.01 times |
| iSyntax | 1.08 times | 1.10 times |
| SVS, DICOM, CZI | 0.99 to 1.03 times | 0.99 to 1.00 times |
| NDPI, Philips TIFF, BIF | 0.86 to 0.96 times | 0.95 to 1.01 times |

- **Set it to 16 MiB if you scan MIRAX, iSyntax or OME-TIFF slides in the same region.** Keep the default for the others.
- More than 16 MiB does not help, except on iSyntax (1.17 times with 32 MiB). On a slow link, 16 MiB does
  not help either: the link is then the limit.
- To ask for several reads at once gains more than a larger readahead.
- Random reads and viewers do not need it. Set it to 0 for them on a slow link, as above.
- Set it to 0 as well when you must not send a request that no read needs.

## A disk cache

A disk cache keeps the fetched bytes on a local disk, so a slide you read again does not come over the
network. It is off by default in Rust and Python. In a browser it is on, with 1 GiB for files on HTTP
servers.

```python
import lamelle

engine = lamelle.Engine(store=lamelle.StoreOptions(
    disk_cache=lamelle.DiskCache(
        directory="/var/cache/lamelle", max_size="50GiB", keep=True, whole_object_size=0,
    ),
))
slide = engine.open("s3://bucket/slide.svs")
```

`keep=True` keeps the files for the next run of your program. Without it, the cache starts empty each
time. One process at a time can use a directory: give each process its own.

`whole_object_size=0` fetches only what you read. By default, a file of 64 MiB or less is downloaded
whole when it is opened. That suits a fast link, not a slow or a paid one.

A disk cache also uses memory: see [Memory](#memory).

## Memory

These are the defaults on a 64-bit machine. In a browser, both caches are shares of `memoryMiB`.

| Setting | Default | When to change it |
|---|---:|---|
| Tile cache | 256 MiB | Raise it when many users look at the same places. Lower it when memory is short |
| Block cache | 1 GiB | Lower it when memory is short. For scans, keep at least 4 times `readahead` for each slide scanned at once: all slides share a quarter of this cache for the readahead. The default is enough for 32 slides, and for fewer when large tiles come from the disk cache: these bytes count there, and may be more than `readahead` for one slide |

A disk cache does not replace the block cache: for most formats, the blocks fetched from the store are kept
in memory too. With a disk cache and the default settings, reading random tiles or a viewer of a large MIRAX
slide takes about 1.2 to 1.3 GiB at its peak.

The block cache keeps its blocks after a slide is closed, up to its size. To use less memory, lower it
(`block_cache_bytes` in Rust, `block_cache` in Python, `store.blockCacheMiB` in JavaScript), or call
`clear()` on the engine to empty the caches.

## The settings in each language

| | Rust | Python | JavaScript |
|---|---|---|---|
| Largest block | `StoreOptions::max_block_bytes` | `StoreOptions(max_block=…)` | `store.maxBlockKiB` |
| Readahead | `StoreOptions::readahead` | `StoreOptions(readahead=…)` | `store.readaheadMiB` |
| Requests at once | `StoreOptions::max_requests` | `StoreOptions(max_requests=…)` | `store.maxRequests` |
| Disk cache | `StoreOptions::disk_cache` | `StoreOptions(disk_cache=…)` | `store.diskCacheMiB` |
| Block cache | `StoreOptions::block_cache_bytes` | `StoreOptions(block_cache=…)` | `store.blockCacheMiB` |
| Tile cache | `EngineBuilder::tile_cache` | `Engine(tile_cache=…)` | `tileCacheMiB` |
| Decode threads | `EngineBuilder::threads` | `Engine(threads=…)` | `workers` |

**Leave `max_requests` alone.** Its default is 64. With 16, random reads were 14 % slower. With 128,
nothing changed for most programs. Lower it only when the store refuses requests because it is busy.

In a browser, more than 8 for `store.readaheadMiB` changes nothing.

## Try it on your slides

Your slides, your link and your machine may differ from ours. Change one setting at a time, read the same
places each time, and use a new engine for each try, so that no cache helps the second one.
`engine.stats()` gives the requests sent and the bytes fetched.

## How these figures were measured

- A build between 0.3.0 and 0.4.0, on an AWS machine with an AMD EPYC processor. Each run had a new process and empty
  caches, and 4 cores unless the text says one.
- On S3 in the same region: SVS, NDPI, MIRAX, BIF, DICOM, Philips TIFF, iSyntax, OME-TIFF and CZI
  (JPEG XR), 3 to 6 runs of each.
- The tables of reads at once and of the readahead were measured with every other setting at its default.
  The figures of slow links and of `max_requests` were measured with a tile cache of 1 GiB.
- On slow links: a server on the same machine that gives a fixed speed, and waits 40, 25 or 10 ms before
  each answer. SVS, NDPI, MIRAX, BIF and Philips TIFF, and iSyntax at 25 and 120 MB/s. One run of each at
  5 MB/s and two or more at the other speeds: expect these figures to vary more.
- At 5 MB/s, opening the iSyntax slide took 12 seconds, and no tile was read in the time of a run.
- The benchmark of the repository uses this advice when it reads slides from a bucket: 32 reads at once
  for random tiles and scans ([its setup](bench/README.md#the-setup-of-each-scenario)).
- An average hides differences between formats. The Rust API was measured, not a browser.
