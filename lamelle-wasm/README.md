<p align="center"><img src="https://raw.githubusercontent.com/AzAvalon/lamelle/main/assets/lamelle.svg" alt="lamelle" width="360"></p>

# `lamelle-wasm`: lamelle in the browser

lamelle compiled to WebAssembly (`wasm32-unknown-unknown`), with a small JavaScript API. A web
page can open whole-slide images from the user's own files or from HTTP servers (public buckets,
presigned S3 or R2 URLs, any server that answers range requests). It reads regions, associated
images and Deep Zoom tiles. Nothing is uploaded: the slide is read where it is.

```js
import { createEngine } from "./pkg/lamelle.js";

const engine = await createEngine({ workers: 4, memoryMiB: 512 });   // both optional
const slide = await engine.open({ url: "https://bucket.example.org/slide.svs?X-Amz-Signature=..." });
// or { files: input.files }, { files: [{ file, path }] } (a dropped folder),
//    { manifest: { "s.mrxs": url, "s/Index.dat": url, ... }, path: "s.mrxs" },
//    { blob, name }, { name, bytes }
slide.info.flavor;        // "aperio"
slide.info.levels;        // [{ width, height, downsample, tileWidth, tileHeight }, ...]
slide.info.properties;    // { "openslide.mpp-x": "0.2527", ... }
slide.info.associated;    // [{ name: "label", width, height }, ...]

const bitmap = await slide.read({ level: 0, location: [10000, 8000], size: 512, signal });
const { data } = await slide.read({ level: 0, location: [10000, 8000], size: [512, 512], as: "rgba" });
const px = await slide.read({ level: 2, locationLevel0: [40000, 32000], size: 512, as: "rgb" });
const label = await slide.readAssociated("label");    // or { as: "rgb" }, any format of read
const thumb = await slide.thumbnail(512, 512);       // within 512 x 512, aspect kept
const regions = await slide.dataRegions(0);          // [[x, y, width, height], ...]
const icc = await slide.icc();                       // Uint8Array or null
viewer.addTiledImage({ tileSource: slide.tileSource({ tileSize: 254 }) });
const dz = await slide.deepZoom({ tileSize: 254, limitBounds: true }); // dz.levels, dz.tiles, dz.tile(level, col, row), dz.tileSource()
slide.close();
await engine.stats();
engine.dispose();
```

The calls are those of the Rust and Python APIs, in camelCase:

- Supply `level`, `size` (a square side or `[width, height]`) and exactly one origin.
  `location: [x, y]` uses pixels of the selected level. `locationLevel0: [x, y]` uses level-0
  pixels, as in OpenSlide's `read_region`; the size stays in the level's pixels. The origin
  is divided by the level's downsample and truncated to a whole level pixel. OpenSlide
  resamples at the fractional position instead, so when it is not a multiple of the
  downsample the window is shifted by a fraction of a pixel and the pixels differ.
- `as` is `"bitmap"` (an `ImageBitmap`, the default; close it once drawn) or one of lamelle's
  pixel formats, which give `{ width, height, data }`: `"rgba"`, `"rgb"`, `"bgra"`, `"gray"`
  (`data` a `Uint8ClampedArray`), or `"gray16"` and `"rgb16"` for slides stored in 16 bits
  (`data` a `Uint16Array`). Areas outside the slide are transparent in RGBA and BGRA and the
  background colour in RGB. A format the slide's pixels cannot give (grey of a colour slide) is
  an `InvalidArgument` error. `read`, `readAssociated` and `thumbnail` take the same formats.
- `slide.deepZoom` and `slide.tileSource` require `tileSize`. Overlap defaults to zero.
  Use `{ tileSize: 254, overlap: 1 }` for OpenSlide's `deepzoom.py` geometry.

The types are in `lamelle.d.ts`. Errors are `LamelleError`s with a `kind` (`"NotFound"`,
`"UnknownFormat"`, `"Storage"`, `"Corrupt"`, ...). A cancelled read rejects with an
`AbortError`. [examples/wasm](../examples/wasm/README.md) is a slide viewer built on this API.

## Batches and streams

Pass a synchronous iterable of `read` requests (including duplicates). `await
slide.readBatch(requests, options)` takes finite input and returns the images in input order.
The first failure in **input order** rejects the batch and cancels outstanding reads.
For large or infinite inputs use a lazy stream instead:

```js
const requests = [0, 512, 1024].map(x => ({ level: 0, location: [x, 0], size: 512 }));
for await (const result of slide.readStreamUnordered(requests, { concurrency: 3 })) {
  if (result.status === "rejected") {
    console.warn(result.index, result.reason);
    continue;
  }
  try {
    drawAt(result.index, result.value);
  } finally {
    result.value.close(); // bitmap ownership passes to you
  }
}
```

`readStream` yields the same settled outcomes in input order without `index`.
`readStreamUnordered` lets ready items pass slower ones; `index` is the original zero-based
position, not a completion rank. An individual request's `signal` cancels just that item.
Pass `{ signal }` as the second argument to cancel the operation (`AbortError`).
Breaking the loop or calling `await stream.return()` cancels remaining work and closes
undelivered bitmaps. Don't simply abandon a partially consumed iterator.

All three methods accept optional positive integer limits: `concurrency` (default 8) counts
running and ready reads together; `maxOutputBytes` (default 64 MiB) counts their packed
output sizes (4 bytes/pixel for bitmaps). A larger read runs alone. Streams pull only on
demand, with at most one extra descriptor waiting for space. These are per-operation limits,
not a cap on worker memory, images already handed to you or the batch's growing result array.

## Install

```sh
npm install lamelle
```

Then `import { createEngine } from "lamelle"`. Bundlers such as Vite and webpack pick up the
worker and the WebAssembly module on their own. Without a bundler, serve the package's folder
and import its `lamelle.js`. The package has the same version as the Rust crate.

## Build and test

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version <the wasm-bindgen version of Cargo.lock>
make wasm-build    # the module and its JavaScript in examples/wasm/pkg
make wasm-test     # the module in headless Firefox (needs node, Firefox and uv; SLIDES=0 skips the real slides)
make wasm-pack     # the npm package in target/npm/lamelle, checked (needs cargo-about)
```

## Settings

Group storage settings under `store`, e.g. `createEngine({ workers: 2, store: { diskCacheMiB: 0 } })`.

| Setting | Default | Meaning |
|---|---|---|
| `workers` | one per core except one, as many as get 128 MiB each | Web Workers that read side by side |
| `memoryMiB` | a quarter of the device's memory, 512 to 2048 | the caches of all workers together |
| `inFlight` | 4 | reads sent to one worker at once |
| `workerUrl` | the package's `worker.js` | where the worker script is |
| `store.diskCacheMiB` | 1024 | ranges of files on HTTP servers kept across visits in the browser's private storage (files with a strong `ETag` only); 0 turns it off |
| `store.requestTimeoutMs` | 30000 | the longest wait for one request |
| `store.maxRetries` | 2 (at most 10) | tries again of a request that got no answer, a 429 or a 5xx |
| `store.maxRequests` | 64 | requests in flight at once, per worker |
| `store.hedge` | true | a second request for a slow one |
| `maxRegionMiB` | 1024 | the largest read |
| `store.maxBlockKiB` | 0: each format's own (1024 for most) | the largest block a read fetches, 4 to 65536, rounded down to a power of two; smaller blocks fetch less on a slow link, in more requests |
| `logLevel` | `"warn"` | lamelle's records on the console: `"off"`, `"error"`, `"warn"`, `"info"` or `"debug"` |
| `tileCacheMiB`, `metadataCacheMiB`, `store.blockCacheMiB`, `deepZoomCacheMiB` | shares of `memoryMiB` | one worker's cache budgets, set by hand |

An engine is a JavaScript object: a page may have several, and each has its own workers and
caches.

`await slide.stats()` sums successful `reads` (including Deep Zoom tiles), `readMs`, `pixels`,
`failed` and `cancelled` for one open across its current worker replicas. Call before closing.
`await engine.stats()` includes closed slides, cache activity (`tiles`, `metadata`, `deepzoom`),
`pool` jobs and `store` work. `store`, browser hedge counters (`requests`) and `disk` are
`null` when absent. Browser fetch retries are not reported. Snapshots are detached but not
atomic; a restarted worker loses its history. Subtract cumulative counts and buckets only
between snapshots of the same workers, not gauges, percentiles or peaks. `store.peakInFlight`
and `peakInFlightBytes`, like `pixels.peakBytes`, are the highest individual worker peaks,
not simultaneous pool peaks. `pixels.bytes` includes cached tiles; `pixels.idleBytes` counts
reusable idle capacity separately. `pinnedSlideIds` and `retainedSlideIds` sum worker-local
identity counts, so the same slide can count once per replica.

`reads.latency`, `pool.decode`, `pool.wait`, `store.service` and `store.slotWait` report
`count`, `sumMs`, `meanMs`, `p50Ms`, `p90Ms`, `p95Ms`, `p99Ms`, `maxMs` and `buckets`.
`store.sizes` uses bytes without the `Ms` suffix. Maxima come from actual samples; percentile
estimates interpolate within merged buckets (below 1024 ns or bytes, four per power of two,
then capped at 2^40). Browser clock precision may be coarser than a bucket.

## How it works

- Each worker runs the module with an engine of its own: its caches, its store over `fetch`,
  its decoding. WebAssembly has no threads here, so the workers decode side by side.
- A slide opens in one worker first. What that open fetched is handed to the others, which
  open it without a request.
- Reads wait on the page, not in the workers: each worker has at most `inFlight` of them. A read
  cancelled with its `signal` before it is sent is never decoded; one cancelled after has its
  future dropped and its requests aborted.
- A read goes to the worker that owns its first tile (a hash of the slide, level and tile), so a
  tile read again is in that worker's caches.
- Parsed state that is costly to build (a DICOM frame index) is built by one worker and given to
  the others through the page; each checks it as untrusted input before using it.
- A worker that stops (a WebAssembly trap, which is a bug: its message is on the console) is
  started again with its slides open, and the read it was running is sent once more. A worker
  that keeps stopping leaves the pool.
- The binding is a plain user of the library: a store back-end over `fetch`, the browser's event
  loop as spawner, and the library's own store logic (merged requests, the block cache).

## Slides on servers

- The server must answer `Range` requests with `206`. For a page on another origin, its CORS
  rules must allow `GET` and `HEAD`, the request header `Range`, and expose `Content-Range`,
  `Content-Length` and `ETag`.
- Slides of several files (MRXS, VMS, VSI, a DICOM series) need a `manifest`: each path of the
  slide and its URL, since a server cannot list a directory.
- Serve slides over HTTP/2 or later. Over HTTP/1.1 a browser opens at most 6 connections to one
  server for the whole page, whatever the number of workers, and a range request costs 1 to 3
  ms even on the same machine. A slide the user has on disk reads faster opened as `{ files }`
  than through a local HTTP server.

## Limits

- Each worker has its own memory and caches. One engine shared by threads needs WebAssembly
  threads, a nightly standard library and a cross-origin-isolated page: not yet.
- An open takes one round trip per chain of dependent reads, so a slide whose open reads many
  tables one after another (iSyntax, a long DICOM series) opens more slowly over a slow link
  than natively.
- On one thread, reads run at about a third of the native library's speed. Each result is
  copied out of the module's memory. Four workers read up to about twice as fast as one,
  depending on the slide.
- JPEG 2000 with the irreversible colour transform can decode one level apart from the native
  x86-64 build (WebAssembly rounds floats differently).
