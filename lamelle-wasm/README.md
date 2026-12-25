<p align="center"><img src="https://raw.githubusercontent.com/AzAvalon/lamelle/main/assets/lamelle.svg" alt="lamelle" width="360"></p>

# `lamelle-wasm`: lamelle in the browser

lamelle compiled to WebAssembly (`wasm32-unknown-unknown`), with a small JavaScript API. A web
page can open whole-slide images from the user's own files or from HTTP servers (public buckets,
presigned S3 or R2 URLs, any server that answers range requests). It reads regions, associated
images and Deep Zoom tiles. Nothing is uploaded: the slide is read where it is.

```js
import { createEngine } from "lamelle";

const engine = await createEngine({ workers: 4, memoryMiB: 512 });   // both optional
const slide = await engine.open({ url: "https://bucket.example.org/slide.svs?X-Amz-Signature=..." });
// or { files: input.files }, { files: [{ file, path }] } (a dropped folder),
//    { url: "https://example.org/slide.zarr" } (the folder of an OME-Zarr image),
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
const icc = await slide.iccProfile();                // Uint8Array or null
for await (const { index, image, error } of slide.readStream(windows, { order: "unordered" })) { /* ... */ }
const has = await slide.hasData({ level: 0, location: [0, 0], size: 512 });
slide.tiles(0);                                      // { cols, rows, tileWidth, tileHeight } or null
slide.bestLevel(8);                                  // OpenSlide's best level for a downsample
slide.info.images;                                   // scenes, z, channels: read({ image })
viewer.addTiledImage({ tileSource: slide.tileSource({ tileSize: 254 }) });
const dz = await slide.deepZoom({ tileSize: 254, limitBounds: true }); // dz.levels, dz.tiles, dz.tile(level, col, row), dz.tileSource()
slide.close();
await engine.stats();
await engine.clear();                                // empties the caches in memory
engine.dispose();
```

The calls are those of the Rust and Python APIs, in camelCase:

- Supply `level`, `size` (a square side or `[width, height]`) and exactly one origin.
  `location: [x, y]` uses pixels of the selected level. `locationLevel0: [x, y]` uses level-0
  pixels, as in OpenSlide's `read_region`; the size stays in the level's pixels. The origin
  is divided by the level's downsample and rounded down to a whole level pixel (a negative one
  too). OpenSlide resamples at the fractional position instead, so when it is not a multiple of
  the downsample the window is shifted by a fraction of a pixel and the pixels differ.
  The earlier arguments `x`, `y`, `width`, `height` and `coords` are rejected with an
  `InvalidArgument` error naming their replacement.
- `reduce: n` reads the level at 1/2^n of its resolution, decoded smaller where the codec can.
  `size` and `location` are then in those reduced pixels. The pixels differ from a full decode
  scaled down.
- `as` is `"bitmap"` (an `ImageBitmap`, the default; close it once drawn) or one of lamelle's
  pixel formats, which give `{ width, height, data }`: `"rgba"`, `"rgb"` or `"bgra"` (`data` a
  `Uint8ClampedArray`). Areas outside the slide are transparent in RGBA and BGRA and the
  background colour in RGB. Every format is read as 8-bit RGB today, so `"gray"`, `"gray16"` and
  `"rgb16"` are an `InvalidArgument` error. `read`, `readAssociated` and `thumbnail` take the same formats.
- `slide.readStream(requests, { order, as, signal })` reads a list of windows known in advance,
  several at once, and gives `{ index, request, image }` for each, or `{ index, request, error }` when
  it cannot be read. A request has `read`'s arguments but `as` and `signal`, which are the stream's.
  `order` is `"unordered"` (as they are ready, the default) or `"ordered"` (as in the list). The images
  come in about the order of the list even when `"unordered"`: the stream never sorts the list by
  tile, as Rust and Python do. Leaving the loop cancels what is left. Code that calls `next()` itself
  and stops before the end must call `return()`, which does the same. Images read and not taken yet
  use up to a quarter of `memoryMiB`, beside it (up to the whole of it for a few large ones).
- `slide.deepZoom` and `slide.tileSource` require `tileSize` (a positive integer). `overlap`
  (a non-negative integer) defaults to zero.
  Use `{ tileSize: 254, overlap: 1 }` for OpenSlide's `deepzoom.py` geometry.
  `tileSource` is for OpenSeadragon 4 and 5; version 6 is not tested.
- The other Deep Zoom options are Rust's and Python's: `limitBounds`, `composedLevels`,
  `levelSelection` (`"finer_within"`, the default, with `tolerance`; `"finer"`; `"closest"`),
  `resizeFilter` (default `"lanczos3"`), `reducedDecode` and `pixelFormat`. Tiles are `"rgba"`
  by default here (RGB in Rust and Python), or `"rgb"`. A tile's or `thumbnail`'s `as` is
  `"bitmap"` or the pyramid's `pixelFormat`. `dz.tileRegion(level, col, row)` and
  `dz.composed(level)` say where a tile comes from.
- Turn `composedLevels` on for slides without small levels. Without it, their overview tiles and
  `slide.thumbnail` read the full resolution at once, and fail past the read limit (`maxRegionMiB`, 1 GiB
  by default). For the thumbnail of such a slide, call `thumbnail` on a pyramid made with it.
- An option or setting given as `null` or `undefined` keeps its default, as when it is left
  out. One that a call does not know is an `InvalidArgument` error naming it.

The types are in `lamelle.d.ts`. Errors are `LamelleError`s with a `kind` (`"NotFound"`,
`"UnknownFormat"`, `"Storage"`, `"Corrupt"`, ...). `"Changed"` means that the file was replaced
since the slide was opened: open it again. An index that is negative or past the last one (a level,
an image, a column, a row) is `"OutOfRange"`; another bad argument is `"InvalidArgument"`. A call
cancelled with a signal rejects with the signal's `reason`: an `AbortError` by default, a
`TimeoutError` for `AbortSignal.timeout`. `engine.dispose()` rejects the calls still running with an
`"InvalidArgument"`, as every later call. [examples/wasm](../examples/wasm/README.md) is a slide viewer built on this API.

[MIGRATION.md](https://github.com/AzAvalon/lamelle/blob/main/MIGRATION.md) lists what changed since
0.2 and 0.3.

## Install

```sh
npm install lamelle
```

Then `import { createEngine } from "lamelle"`. Bundlers such as Vite and webpack pick up the
worker and the WebAssembly module on their own. Vite's development server needs one setting, or it
does not find the worker script: it moves the package's code to a cache folder without the worker
([vitejs/vite#10839](https://github.com/vitejs/vite/issues/10839)).

```js
// vite.config.js
export default { optimizeDeps: { exclude: ["lamelle"] } };
```

Without a bundler, serve the package's folder and import its `lamelle.js`. Serve it from the origin
of your page: a browser refuses to start a worker from a script of another origin, so importing
the package from a CDN (unpkg, jsDelivr) does not work. The package has the same version as the
Rust crate. Its types need TypeScript 5.7 or later.

A page with a Content Security Policy must allow:

| Directive | For |
|---|---|
| `script-src 'self' 'wasm-unsafe-eval'` | the scripts, and compiling the WebAssembly module |
| `worker-src 'self'` | the workers (it falls back to `script-src` when absent) |
| `connect-src 'self' https://bucket.example.org` | the module's file, and each server that holds slides |

The workers follow the policy sent with `worker.js`, when there is one, not the page's: send the same
header with both.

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
| `workers` | one per core except one, as many as get 128 MiB each | Web Workers that read side by side; a positive integer |
| `memoryMiB` | a quarter of the device's memory, 512 to 2048; 1024 where the browser does not say it (Firefox, Safari) | the caches of all workers together; a positive number |
| `inFlight` | 4 | reads sent to one worker at once; a positive integer |
| `workerUrl` | the package's `worker.js` | where the worker script is |
| `store.diskCacheMiB` | 1024 | ranges of files on HTTP servers kept across visits in the browser's private storage (files with a strong `ETag` only); 0 turns it off |
| `store.requestTimeoutMs` | 30000 | the longest wait for one request; more than 0, at most 120000 |
| `store.maxRetries` | 3 (at most 10) | tries again of a request that got no answer, a 429 or a 5xx. No time limit covers the tries together: a store that does not answer fails after 4 tries of `requestTimeoutMs` by default, about 120 s, and after 11 with `maxRetries: 10`, about 370 s with the pauses. A worker may first wait up to `requestTimeoutMs` for a range another worker is fetching: add that to both |
| `store.maxRequests` | 64, or 8 per worker if that is more | requests in flight at once, all workers' together: see below |
| `store.hedge` | true | a second request for a slow one |
| `maxRegionMiB` | 1024 | the largest read |
| `store.maxBlockKiB` | 0: each format's own (1024 for most) | the largest block a read fetches, 4 to 65536, rounded down to a power of two; smaller blocks fetch less on a slow link, in more requests |
| `store.readaheadMiB` | 8 | the most bytes asked for ahead of a slide's reads, once they continue each other; 0 for none, at most 256; more than 8 changes nothing |
| `logLevel` | `"warn"` | lamelle's records on the console: `"off"`, `"error"`, `"warn"`, `"info"` or `"debug"` |
| `zarrCodecs` | none | the codec that decodes the Zarr chunks stored under a name of your own: `{ "example.webp": "webp" }`; a name that already has a meaning in Zarr is refused |
| `tileCacheMiB`, `metadataCacheMiB`, `store.blockCacheMiB`, `deepZoomCacheMiB` | shares of `memoryMiB` | one worker's cache budgets, set by hand |

[TUNING.md](https://github.com/AzAvalon/lamelle/blob/main/TUNING.md) says which settings suit a slow link.

An unknown setting, a setting of a wrong type (`hedge: "no"`, `diskCacheMiB: "2048"`) or one out
of range makes `createEngine` reject with an `InvalidArgument` `LamelleError`; no worker is left
running. Sizes in MiB and KiB, counts and times are whole numbers, except `memoryMiB`.

`store.maxRequests` is the total of the engine's workers. Up to 0.3.0 it was per worker. Each worker
sends an equal part of it, rounded down, and 1 at least: with more workers than requests, each still
sends one. Without it, the total is 64, or 8 per worker with more than 8 workers.

An engine is a JavaScript object: a page may have several, and each has its own workers and
caches.

## Statistics

`await slide.stats()` gives the `reads` of one open slide that returned pixels (Deep Zoom tiles too),
their time `readMs`, their `pixels`, and the reads that `failed` or were `cancelled`. Call it before
`slide.close()`. `await engine.stats()` adds up the counters of all the workers, for every slide, even
closed ones:

| Key of `engine.stats()` | What it holds |
|---|---|
| `reads` | the counts of `slide.stats()` for every slide, with `latency`, how long each read took, in place of `readMs` |
| `tiles`, `metadata`, `deepzoom` | the three caches. `hits`: found ready in the cache. `misses`: had to be made (a tile decoded, a table parsed). `uncachedRegions`: made, but could not be kept |
| `pixels` | `bytes`: memory of the pixel buffers in use, those of cached tiles included. `peakBytes`: the most so far. `idleBytes`: buffers kept for the next reads, not counted in the other two |
| `pinnedSlideIds`, `retainedSlideIds` | slides open now, and closed slides whose data is still kept. A slide counts once in each worker that has it |
| `pool` | the decode jobs. `decode`: how long each took. `wait`: how long jobs waited to start |
| `store` | requests to HTTP servers. `bytesAsked`: what the reads needed, from a cache or not. `bytesRequested`: what the requests asked for, those sent ahead included. `bytesRefetched`: about how much was fetched more than once. `null` when there is no store |
| `requests`, `disk` | second requests sent for slow ones (`hedges`); what the disk cache served and holds. `null` when absent |

- A peak (`pixels.peakBytes`, `store.peakInFlight`, `store.peakInFlightBytes`) is the highest of one
  worker, not of all the workers together.
- `reads.latency`, `pool.decode`, `pool.wait`, `store.service` and `store.slotWait` are histograms in
  milliseconds: `count`, `sumMs`, `meanMs`, `maxMs`, the estimates `p50Ms`, `p90Ms`, `p95Ms` and `p99Ms`,
  and `buckets`. `store.sizes` is one in bytes, without `Ms` in its names.
- To measure a period, subtract the counters of two calls. Percentiles, peaks and present sizes cannot
  be subtracted. A worker that was started again has lost its counts.
- The times are as exact as the clock of the browser. The tries that a browser makes again are not
  counted.

The [guide](https://github.com/AzAvalon/lamelle/blob/main/crates/lamelle/GUIDE.md#statistics) says more.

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
  that keeps stopping leaves the pool. A slide that this worker cannot open again (a presigned
  URL that expired) is read by the other workers; when none has it open, its reads reject with
  the error of that open.
- The binding is a plain user of the library: a store back-end over `fetch`, the browser's event
  loop as spawner, and the library's own store logic (merged requests, the block cache).

## Slides on servers

- The server must answer `Range` requests with `206`. For a page on another origin, its CORS
  rules must allow `GET` and `HEAD`, the request headers `Range`, `If-Match` and
  `If-None-Match`, and expose `Content-Range`, `Content-Length` and `ETag`.
- Slides of several files (MRXS, VMS, VSI, a DICOM series) need a `manifest`: each path of the slide
  and its URL, since a server cannot list a directory.
- An OME-Zarr image needs one URL, that of its folder or of the `zarr.json` in it:
  `engine.open({ url: "https://example.org/slide.zarr/zarr.json" })`. Its documents name all its files.
  The URL of the folder costs a request more, or a few when the server gives that request no CORS
  headers. When the server answers it with a page of its own, such as an HTML index, give the URL of the
  `zarr.json`. The query string of your URL is added to every request, so a signature that covers the
  whole folder works (a CloudFront signed URL with a wildcard policy, an Azure SAS token of the container).
  A presigned S3 URL does not: it signs one file. For those, give a `manifest` with every `zarr.json`
  and every file of chunks, each with its own signature. A chunk whose file is not in the manifest, or
  that the server answers with 404, reads as background. A 403 is an error: let S3 answer 404 for a
  missing file, which takes the right to list the bucket (`s3:ListBucket`).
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
- On one thread, reads run at about a third of the native library's speed over a local HTTP
  server, and at about a fifth on local files. Each result is
  copied out of the module's memory. Four workers read up to about twice as fast as one,
  depending on the slide.
- JPEG 2000 with the irreversible colour transform can decode one level apart from the native
  x86-64 build (WebAssembly rounds floats differently).
