// lamelle in a web page: whole-slide images read in the browser.
//
//   import { createEngine } from "./pkg/lamelle.js";
//   const engine = await createEngine({ workers: 4, memoryMiB: 512 });
//   const slide = await engine.open({ url: "https://bucket/slide.svs" });   // or { files }, { blob }
//   slide.info;                                                              // levels, properties...
//   const bmp = await slide.read({ level, location: [x, y], size: [width, height], signal });
//   viewer.addTiledImage({ tileSource: slide.tileSource({ tileSize: 254 }) });
//   const dz = await slide.deepZoom({ tileSize: 254, limitBounds: true }); await dz.tile(level, col, row);
//   const thumb = await slide.thumbnail(512, 512);
//   slide.close(); await engine.stats(); engine.dispose();
//
// Underneath, a few Web Workers (pool.js, worker.js) each run the module with an engine of its
// own: its caches, its store, its decoding (WebAssembly has no threads here: workers decode side
// by side). Every read is asynchronous, so a worker serves several at once while their bytes
// arrive.
//
// * A slide opens in one worker first. What that open fetched is handed to the others, which
//   open it without a request.
// * Reads wait here, not in the workers: each worker has at most `inFlight` of them, so a read
//   cancelled with its `signal` before it is sent is never decoded; one cancelled after has its
//   future dropped and its requests aborted. A read goes to the worker that owns its first
//   tile (a hash of the slide, level and tile), so a tile read again is in that worker's caches.
// * `memoryMiB` (default a quarter of the device's memory, 512 to 2048) is shared by the
//   workers' caches, whatever their number.
// * Parsed state that is costly to build (a DICOM frame index) is built by one worker and given
//   to the others through the page.
// * A worker that stops (a WebAssembly trap: a bug) is started again with the slides open, and
//   the read it was running is sent once more; one that keeps stopping leaves the pool.

import { abortError, LamelleError } from "./errors.js";
import { Pool } from "./pool.js";

function outputBytes({ size, as }) {
  const [w, h] = Array.isArray(size) ? size : [size, size];
  // Leave invalid dimensions to read(), as an error at this position.
  if (!positiveDimension(w) || !positiveDimension(h)) return 0;
  const bytes = as === "gray" ? 1 : as === "gray16" ? 2 : as === "rgb" ? 3 : as === "rgb16" ? 6 : 4;
  return w * h * bytes;
}

function streamReads(slide, requests, { concurrency = 8, maxOutputBytes = 64 * 1024 ** 2, signal } = {}, indexed) {
  for (const [name, n] of Object.entries({ concurrency, maxOutputBytes })) {
    if (!Number.isSafeInteger(n) || n < 1) {
      throw new LamelleError({ kind: "InvalidArgument", message: `${name} must be a positive safe integer` });
    }
  }
  const controller = new AbortController();
  const pending = new Map();
  const ready = [];
  let source, wake;

  function stop() {
    if (controller.signal.aborted) return;
    controller.abort();
    wake?.();
    for (const slot of pending.values()) slot.result?.value?.close?.();
    pending.clear();
    ready.length = 0;
    source?.return?.();
  }

  async function start(request, index, bytes) {
    const slot = { index, bytes };
    pending.set(index, slot);
    try {
      const signal = request.signal ? AbortSignal.any([controller.signal, request.signal]) : controller.signal;
      const value = await slide.read({ ...request, signal });
      if (controller.signal.aborted) return value.close?.();
      slot.result = { status: "fulfilled", value };
    } catch (reason) {
      if (controller.signal.aborted) return;
      slot.result = { status: "rejected", reason };
    }
    if (indexed) ready.push(slot);
    wake?.();
  }

  async function* run() {
    let next, bytes = 0, index = 0;
    signal?.addEventListener("abort", stop, { once: true });
    try {
      if (signal?.aborted) throw abortError();
      source = requests[Symbol.iterator]();
      while (!controller.signal.aborted) {
        // Only refill on demand. Finished slots still own their bytes until yielded.
        while (source && pending.size < concurrency && bytes < maxOutputBytes) {
          if (!next) {
            const item = source.next();
            if (item.done) {
              source = undefined;
              break;
            }
            const request = { ...item.value };
            // The staged descriptor can outlive this pull, even when the
            // producer reuses a mutable coordinate pair between requests.
            for (const key of ["size", "location", "locationLevel0"]) {
              if (Array.isArray(request[key])) request[key] = request[key].slice();
            }
            next = { request, bytes: outputBytes(request) };
          }
          if (controller.signal.aborted || (pending.size && next.bytes > maxOutputBytes - bytes)) break;
          bytes += next.bytes;
          start(next.request, index++, next.bytes);
          next = undefined;
        }
        if (!pending.size) break;
        // A single waiter, not repeated Promise.race subscriptions to a slow first read.
        const first = pending.values().next().value;
        while (!controller.signal.aborted && !(indexed ? ready.length : first.result)) {
          await new Promise((resolve) => { wake = resolve; });
        }
        if (controller.signal.aborted) break;
        const slot = indexed ? ready.shift() : first;
        pending.delete(slot.index);
        bytes -= slot.bytes;
        yield indexed ? { index: slot.index, ...slot.result } : slot.result;
      }
      if (signal?.aborted) throw abortError();
    } finally {
      signal?.removeEventListener("abort", stop);
      stop();
    }
  }

  const stream = run();
  // Native generator return() queues behind a pending next(). Interrupt that wait first.
  const finish = stream.return.bind(stream);
  stream.return = (value) => {
    stop();
    return finish(value);
  };
  return stream;
}

export { LamelleError };

/**
 * A set of workers and their engines. `options`: `workers` (default cores - 1, as many as get
 * 128 MiB of `memoryMiB` each), `memoryMiB` (every worker's caches together; default a quarter
 * of the device's memory, within 512 to 2048), `inFlight` (reads per worker at once, default 4),
 * `workerUrl`, `store.diskCacheMiB` (ranges of files on HTTP servers kept across visits in the
 * origin private file system, default 1024, 0 turns it off; only files whose responses carry a
 * strong ETag exposed to CORS are kept), and overrides of a worker's cache budgets
 * (`tileCacheMiB`, `metadataCacheMiB`, `store.blockCacheMiB`, `deepZoomCacheMiB`); requests under `store`:
 * `requestTimeoutMs` (default 30000), `maxRetries` (default 2, at most 10), `maxRequests`
 * (per worker, default 64), `hedge` (a twin for a slow request, default true); engine `maxRegionMiB`
 * (the largest read, default 1024); `store.maxBlockKiB` (the largest block a read fetches, 4 to 65536, rounded down to a power of two,
 * default each format's own, 1 MiB for most); `logLevel` (lamelle's records on the console: "off", "error", "warn"
 * (default), "info", "debug").
 */
export async function createEngine({ store = {}, ...options } = {}) {
  const keys = ["diskCacheMiB", "blockCacheMiB", "requestTimeoutMs", "maxRetries", "maxRequests", "hedge", "maxBlockKiB"];
  for (const key of keys) {
    if (key in options) throw new LamelleError({ kind: "InvalidArgument", message: `use store.${key}` });
  }
  for (const key of Object.keys(store)) {
    if (!keys.includes(key)) throw new LamelleError({ kind: "InvalidArgument", message: `unknown store option: ${key}` });
  }
  const pool = new Pool({ ...options, ...store });
  await pool.ready();
  return new Engine(pool);
}

/** `url` against the page's address; as is when not a URL. */
function absolute(url) {
  try {
    return new URL(url, globalThis.location?.href).href;
  } catch {
    return url;
  }
}

/** `source` with its URLs (`url`, a manifest's) relative to the page made absolute. */
function withAbsoluteUrls(source) {
  if (typeof source?.url === "string") return { ...source, url: absolute(source.url) };
  if (source?.manifest && typeof source.manifest === "object") {
    const manifest = {};
    for (const [path, e] of Object.entries(source.manifest)) {
      if (typeof e === "string") manifest[path] = absolute(e);
      else if (typeof e?.url === "string") manifest[path] = { ...e, url: absolute(e.url) };
      else manifest[path] = e;
    }
    return { ...source, manifest };
  }
  return source;
}

/** `a` plus `b`, field by field, through nested objects of counters; arrays (a histogram's
 * buckets) element by element. */
function add(a, b) {
  for (const [k, v] of Object.entries(b ?? {})) {
    if (v === null) a[k] ??= null;
    else if (["max", "maxMs", "peakBytes", "peakInFlight", "peakInFlightBytes"].includes(k)) {
      a[k] = Math.max(a[k] ?? 0, v);
    } else if (typeof v === "number") a[k] = (a[k] ?? 0) + v;
    else if (Array.isArray(v)) a[k] = v.map((x, i) => (a[k]?.[i] ?? 0) + x);
    else if (v && typeof v === "object") a[k] = add(a[k] ?? {}, v);
  }
  return a;
}

/** The values of bucket `i` of lamelle's histograms (nanoseconds or bytes): under 1024, four
 * per power of two up to 2^40, then the rest. */
function bucketBounds(i) {
  if (i === 0) return [0, 1024];
  if (i >= 121) return [2 ** 40, 2 ** 40];
  const k = i - 1;
  const base = 2 ** (10 + (k >> 2));
  const step = base / 4;
  return [base + (k & 3) * step, base + ((k & 3) + 1) * step];
}

/** An estimate of the `q` quantile of the histogram of `counts` (0 without samples): the
 * rank's place in its bucket, as lamelle's `Histogram::quantile`. */
function quantile(counts, q) {
  const n = counts.reduce((s, c) => s + c, 0);
  if (n === 0) return 0;
  const rank = Math.min(n, Math.max(1, Math.ceil(q * n)));
  let below = 0;
  for (let i = 0; i < counts.length; i++) {
    const c = counts[i];
    if (c === 0 || below + c < rank) {
      below += c;
      continue;
    }
    const [lo, hi] = bucketBounds(i);
    if (hi === lo) return lo;
    return lo + Math.min(Math.floor(((hi - lo) * (rank - below - 0.5)) / c), hi - lo - 1);
  }
  return 0;
}

/** `s` with the estimates of each histogram it holds (`{ count, sum | sumMs, buckets }`):
 * `mean`, `p50`, `p90`, `p95`, `p99`, in milliseconds (`...Ms`) for durations. */
function withQuantiles(s) {
  for (const v of Object.values(s ?? {})) {
    if (!v || typeof v !== "object" || Array.isArray(v)) continue;
    if (!Array.isArray(v.buckets)) {
      withQuantiles(v);
      continue;
    }
    const ms = "sumMs" in v;
    const unit = ms ? 1e-6 : 1;
    const name = (k) => (ms ? `${k}Ms` : k);
    v[name("mean")] = v.count ? (ms ? v.sumMs : v.sum) / v.count : 0;
    for (const [k, q] of [["p50", 0.5], ["p90", 0.9], ["p95", 0.95], ["p99", 0.99]]) {
      v[name(k)] = quantile(v.buckets, q) * unit;
    }
  }
  return s;
}

export class Engine {
  #pool;

  constructor(pool) {
    this.#pool = pool;
    /** The workers reading the slides. */
    this.workers = pool.size;
  }

  /**
   * Opens a slide: `{ url }` (a file on an HTTP server answering ranges: a public bucket, a
   * presigned S3 / R2 URL), `{ manifest, path }` (the URLs of a slide's files,
   * `{ "s.mrxs": url, ... }`), `{ files, path }` (the user's `File`s, or `{ file, path }`),
   * `{ blob, name }` or `{ name, bytes }`; URLs relative to the page. `path`: the slide among
   * the files, guessed when absent. `signal` cancels it.
   */
  async open(source, { signal } = {}) {
    const { id, info } = await this.#pool.open(withAbsoluteUrls(source), { signal });
    return new Slide(this.#pool, id, info);
  }

  /** Current workers' totals. Peaks are the largest individual worker peaks. */
  async stats() {
    const all = await this.#pool.stats();
    return withQuantiles(all.reduce(add, {}));
  }

  /** Stops the workers. The engine and its slides cannot be used after. */
  dispose() {
    this.#pool.dispose();
  }
}

/** The Deep Zoom levels of a `width` x `height` image: the last is the image, each one half. */
function deepZoomLevels(width, height) {
  const levels = [];
  let w = width;
  let h = height;
  for (;;) {
    levels.unshift([w, h]);
    if (w <= 1 && h <= 1) break;
    w = Math.max(1, Math.ceil(w / 2));
    h = Math.max(1, Math.ceil(h / 2));
  }
  return levels;
}

/** The Deep Zoom options with their defaults. */
function positiveDimension(n) {
  return Number.isInteger(n) && n > 0 && n <= 0xffffffff;
}

function deepZoomOptions({ tileSize, overlap = 0, limitBounds = false, composedLevels = false } = {}) {
  if (!positiveDimension(tileSize)) {
    throw new LamelleError({ kind: "InvalidArgument", message: "tileSize must be a positive integer" });
  }
  return { tileSize, overlap, limitBounds, composedLevels };
}

/**
 * An OpenSeadragon tile source of a `width` x `height` image in `levels` Deep Zoom levels, its
 * tiles from `tile(level, col, row, signal)` (a promise of an ImageBitmap).
 */
function openSeadragonSource(width, height, levels, { tileSize, overlap }, tile) {
  return {
    width,
    height,
    tileSize,
    tileOverlap: overlap,
    minLevel: 0,
    maxLevel: levels - 1,
    getTileUrl: (level, col, row) => `lamelle:${level}/${col}/${row}`,
    downloadTileStart(job) {
      const [level, col, row] = job.src.slice("lamelle:".length).split("/").map(Number);
      job.abort = new AbortController();
      tile(level, col, row, job.abort.signal).then(
        (bitmap) => job.finish(bitmap),
        (err) => {
          if (err.name !== "AbortError") job.finish(null, null, err.message);
        },
      );
    },
    downloadTileAbort(job) {
      job.abort?.abort();
    },
    createTileCache(cache, bitmap) {
      const canvas = new OffscreenCanvas(bitmap.width, bitmap.height);
      const ctx = canvas.getContext("2d");
      ctx.drawImage(bitmap, 0, 0);
      bitmap.close();
      cache._ctx = ctx;
    },
    destroyTileCache(cache) {
      cache._ctx = null;
    },
    getTileCacheData: (cache) => cache._ctx,
    getTileCacheDataAsImage: (cache) => cache._ctx.canvas,
    getTileCacheDataAsContext2D: (cache) => cache._ctx,
  };
}

/**
 * The Deep Zoom pyramid of a slide (`slide.deepZoom`): level 0 is 1 x 1 pixel, the last the
 * slide's full resolution (OpenSeadragon's numbering). Its tiles are made in the workers from
 * the slide's native levels and resized there, as lamelle's `DeepZoom` makes them.
 */
export class DeepZoom {
  #request;
  #route;
  #routes;

  constructor(options, { levels, tiles, routes }, request, route) {
    this.#request = request;
    this.#route = route;
    this.#routes = routes;
    /** The tile size, without the overlap. */
    this.tileSize = options.tileSize;
    /** Pixels each tile shares with each neighbour. */
    this.overlap = options.overlap;
    /** The slide's non-empty rectangle only (`openslide.bounds-*`). */
    this.limitBounds = options.limitBounds;
    /** The small levels made from finer ones in blocks. */
    this.composedLevels = options.composedLevels;
    /** `[width, height]` of each level, 1 x 1 first. */
    this.levels = levels;
    /** `[columns, rows]` of tiles of each level. */
    this.tiles = tiles;
    this.#options = options;
  }

  #options;

  /**
   * The tile (`col`, `row`) of `level`, with its overlap. `as`: `"bitmap"` (an ImageBitmap,
   * the default; close it once drawn) or `"rgba"` (`{ width, height, data }`). `signal` cancels
   * it.
   */
  tile(level, col, row, { as = "bitmap", signal } = {}) {
    // the worker that owns the first stored chunk the tile reads
    const r = this.#routes[level];
    const route = r ? this.#route(r[0], Math.floor(r[1] + col * this.tileSize * r[3]), Math.floor(r[2] + row * this.tileSize * r[3])) : undefined;
    return this.#request({ type: "tile", options: this.#options, level, col, row, as }, signal, route);
  }

  /** An OpenSeadragon tile source of this pyramid. */
  tileSource() {
    const [width, height] = this.levels[this.levels.length - 1];
    return openSeadragonSource(width, height, this.levels.length, this, (level, col, row, signal) => this.tile(level, col, row, { signal }));
  }
}

/** An open slide. */
export class Slide {
  #pool;
  #id;

  #chunks;

  constructor(pool, id, info) {
    this.#pool = pool;
    this.#id = id;
    this.#chunks = info.chunks ?? [];
    delete info.chunks;
    /** `{ container, vendor, flavor, mpp, objectivePower, bounds, background, levels,
     *  properties, associated }`; levels largest first: `{ width, height, downsample,
     *  tileWidth, tileHeight }`. */
    this.info = info;
  }

  #request(msg, signal, route) {
    return this.#pool.request({ ...msg, slide: this.#id }, signal, route);
  }

  /**
   * The route of a read of `level` from (`x`, `y`): its first stored chunk (the slide's, the
   * level's, the chunk's column and row) hashed, so that every read of that chunk goes to the
   * same worker and finds it in that worker's caches: fetched and decoded once. A read over
   * several chunks goes with its first. The stored-chunk grid (an NDPI or VMS block, a whole
   * small JPEG) when the level has one, else the level's tile size.
   */
  #route(level, x, y) {
    const l = this.info.levels[level];
    const [cw, ch] = this.#chunks[level] ?? [l?.tileWidth, l?.tileHeight];
    const tw = cw > 0 ? cw : 256;
    const th = ch > 0 ? ch : 256;
    let h = 2166136261;
    for (const v of [this.#id, level, Math.floor(Math.max(0, x) / tw), Math.floor(Math.max(0, y) / th)]) {
      // FNV-1a over the low 32 bits of each value
      for (let k = 0; k < 4; k++) {
        h ^= (v >>> (8 * k)) & 0xff;
        h = Math.imul(h, 16777619) >>> 0;
      }
    }
    // mixed (MurmurHash3's finaliser): FNV-1a's low bits depend only on the inputs' low bits,
    // and the pool takes the hash modulo the number of workers. Reads every 4 tiles apart (a
    // scan of 1024-pixel regions over 256-pixel tiles) all went to one worker of 4.
    h ^= h >>> 16;
    h = Math.imul(h, 0x85ebca6b);
    h ^= h >>> 13;
    h = Math.imul(h, 0xc2b2ae35);
    h ^= h >>> 16;
    return h >>> 0;
  }

  /**
   * `size` is [width, height] or a square side. Supply `level` and one [x, y] pair:
   * `location` in the level's pixels or `locationLevel0` (in level-0 pixels, as OpenSlide's
   * `read_region`; the size stays in the level's pixels). `as`: `"bitmap"` (an ImageBitmap,
   * the default; close it once drawn), or `{ width, height, data }` in a pixel format of
   * lamelle's: `"rgba"` (alpha 0 where the slide has no data), `"rgb"` (the background there),
   * `"bgra"`, `"gray"` (a grey slide), `"gray16"` or `"rgb16"` (a slide stored in 16 bits;
   * `data` a `Uint16Array`). `signal` cancels the read.
   */
  async read({ level, location, locationLevel0, size, as = "bitmap", signal } = {}) {
    const origin = location === undefined ? locationLevel0 : location;
    if ((location === undefined) === (locationLevel0 === undefined) ||
        !Array.isArray(origin) || origin.length !== 2 ||
        !Number.isSafeInteger(origin[0]) || !Number.isSafeInteger(origin[1])) {
      throw new LamelleError({ kind: "InvalidArgument", message: "supply exactly one of location or locationLevel0 as [x, y]" });
    }
    if (!Number.isSafeInteger(level) || level < 0) {
      throw new LamelleError({ kind: "InvalidArgument", message: "level must be a non-negative integer" });
    }
    const dims = Array.isArray(size) ? size : [size, size];
    if (dims.length !== 2 || !positiveDimension(dims[0]) || !positiveDimension(dims[1])) {
      throw new LamelleError({ kind: "InvalidArgument", message: "size must be a positive side or [width, height]" });
    }
    const [x, y] = origin;
    const [width, height] = dims;
    const coords = location === undefined ? "level0" : "level";
    // Route by the origin in the selected level's pixels, truncating toward zero.
    const d = coords === "level0" ? (this.info.levels[level]?.downsample ?? 1) : 1;
    const route = this.#route(level, Math.trunc(x / d), Math.trunc(y / d));
    return this.#request({ type: "read", level, x, y, width, height, coords, as }, signal, route);
  }

  readStream(requests, options) {
    return streamReads(this, requests, options, false);
  }

  readStreamUnordered(requests, options) {
    return streamReads(this, requests, options, true);
  }

  async readBatch(requests, options) {
    const images = [];
    try {
      for await (const result of this.readStream(requests, options)) {
        if (result.status === "rejected") throw result.reason;
        images.push(result.value);
      }
      return images;
    } catch (error) {
      for (const image of images) image.close?.();
      throw error;
    }
  }

  /** An associated image (`info.associated`), `as` in `read`'s formats (opaque). */
  readAssociated(name, { as = "bitmap", signal } = {}) {
    return this.#request({ type: "associated", name, as }, signal);
  }

  /** The regions of `level` that hold data: `[[x, y, width, height], ...]`. */
  dataRegions(level, { signal } = {}) {
    return this.#request({ type: "regions", level }, signal);
  }

  /** The ICC profile's bytes, or `null`. */
  icc({ signal } = {}) {
    return this.#request({ type: "icc" }, signal);
  }

  /**
   * The Deep Zoom pyramid of the slide, for viewers: a promise of a `DeepZoom` (its `levels`,
   * `tiles`, `tile(level, col, row)` and `tileSource()`). `options`: `tileSize` (required),
   * `overlap` (default 0; OpenSlide's `deepzoom.py` has 1), `limitBounds` (the slide's non-empty rectangle only, default false),
   * `composedLevels` (levels below the slide's smallest made from finer ones in blocks: for
   * slides with one level or few, whose overview tiles would otherwise read the whole slide;
   * default false).
   */
  async deepZoom(options = {}, { signal } = {}) {
    const o = deepZoomOptions(options);
    const geometry = await this.#request({ type: "deepzoom", options: o }, signal);
    return new DeepZoom(o, geometry, (msg, sig, route) => this.#request(msg, sig, route), (level, x, y) => this.#route(level, x, y));
  }

  /**
   * An OpenSeadragon tile source of the slide's Deep Zoom tiles, at once: `options` as
   * `deepZoom`'s, but `limitBounds`, whose geometry the workers compute (use
   * `(await slide.deepZoom({ tileSize: 254, limitBounds: true })).tileSource()`).
   */
  tileSource(options = {}) {
    const o = deepZoomOptions(options);
    if (o.limitBounds) {
      throw new LamelleError({ kind: "InvalidArgument", message: "tileSource with limitBounds: use (await slide.deepZoom(options)).tileSource()" });
    }
    const { width, height } = this.info.levels[0];
    const levels = deepZoomLevels(width, height).length;
    let dz = null;
    return openSeadragonSource(width, height, levels, o, async (level, col, row, signal) => {
      dz ??= this.deepZoom(o).catch((err) => {
        dz = null;
        throw err;
      });
      return (await dz).tile(level, col, row, { signal });
    });
  }

  /**
   * The whole slide within `maxWidth` x `maxHeight` pixels, its aspect ratio kept, `as` in
   * `read`'s formats (opaque).
   */
  thumbnail(maxWidth, maxHeight, { as = "bitmap", signal } = {}) {
    if (typeof maxWidth !== "number" || typeof maxHeight !== "number") {
      return Promise.reject(new LamelleError({ kind: "InvalidArgument", message: "thumbnail(maxWidth, maxHeight, { as, signal })" }));
    }
    return this.#request({ type: "thumbnail", maxWidth, maxHeight, as }, signal);
  }

  /** Closes the slide in every worker. */
  close() {
    this.#pool.close(this.#id);
  }

  /** Read outcomes for this open across its current worker replicas. */
  async stats() {
    return (await this.#pool.stats(this.#id)).reduce(add, {});
  }
}
