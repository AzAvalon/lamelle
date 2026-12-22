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

import { LamelleError } from "./errors.js";
import { Pool } from "./pool.js";

export { LamelleError };

/** `createEngine`'s options but `store`. */
const ENGINE_OPTIONS = [
  "workers", "memoryMiB", "inFlight", "workerUrl", "logLevel", "maxRegionMiB",
  "tileCacheMiB", "metadataCacheMiB", "deepZoomCacheMiB",
];

/**
 * A set of workers and their engines. `options`: `workers` (a positive integer, default cores - 1,
 * as many as get 128 MiB of `memoryMiB` each), `memoryMiB` (a positive number: every worker's
 * caches together; default a quarter of the device's memory, within 512 to 2048), `inFlight`
 * (a positive integer: reads per worker at once, default 4),
 * `workerUrl`, `store.diskCacheMiB` (ranges of files on HTTP servers kept across visits in the
 * origin private file system, default 1024, 0 turns it off; only files whose responses carry a
 * strong ETag exposed to CORS are kept), and overrides of a worker's cache budgets
 * (`tileCacheMiB`, `metadataCacheMiB`, `store.blockCacheMiB`, `deepZoomCacheMiB`); requests under `store`:
 * `requestTimeoutMs` (1 to 120000, default 30000), `maxRetries` (0 to 3, default 3), `maxRequests`
 * (per worker, default 64), `hedge` (a twin for a slow request, default true); engine `maxRegionMiB`
 * (the largest read, default 1024); `store.maxBlockKiB` (the largest block a read fetches, 4 to 65536, rounded down to a power of two,
 * default each format's own, 1 MiB for most); `logLevel` (lamelle's records on the console: "off", "error", "warn"
 * (default), "info", "debug"). A setting out of range rejects with an `InvalidArgument`
 * `LamelleError`, and no worker is left running.
 */
export async function createEngine({ store, ...options } = {}) {
  store ??= {};
  for (const key of Object.keys(options)) {
    // `null` is the default, as absent
    if (options[key] === null) delete options[key];
  }
  const keys = ["diskCacheMiB", "blockCacheMiB", "requestTimeoutMs", "maxRetries", "maxRequests", "hedge", "maxBlockKiB"];
  for (const key of keys) {
    if (key in options) throw new LamelleError({ kind: "InvalidArgument", message: `use store.${key}` });
  }
  for (const key of Object.keys(store)) {
    if (!keys.includes(key)) throw new LamelleError({ kind: "InvalidArgument", message: `unknown store option: ${key}` });
  }
  for (const key of Object.keys(options)) {
    if (!ENGINE_OPTIONS.includes(key)) throw new LamelleError({ kind: "InvalidArgument", message: `unknown option: ${key}` });
  }
  for (const key of ["workers", "inFlight"]) {
    const n = options[key];
    if (n !== undefined && !(Number.isSafeInteger(n) && n > 0)) {
      throw new LamelleError({ kind: "InvalidArgument", message: `${key} must be a positive integer` });
    }
  }
  const memoryMiB = options.memoryMiB;
  if (memoryMiB !== undefined && !(typeof memoryMiB === "number" && Number.isFinite(memoryMiB) && memoryMiB > 0)) {
    throw new LamelleError({ kind: "InvalidArgument", message: "memoryMiB must be a positive number" });
  }
  const pool = new Pool({ ...options, ...store });
  try {
    await pool.ready();
  } catch (err) {
    // a worker refused its settings (a bad `logLevel`, `store.maxRequests: 0`): none left running
    pool.dispose();
    throw err;
  }
  return new Engine(pool);
}

/** `as` of a read: `undefined` and `null` are the default, an ImageBitmap. */
const imageAs = (as) => as ?? "bitmap";

/** `url` against the page's address; as is when not a URL. */
function absolute(url) {
  try {
    return new URL(url, globalThis.location?.href).href;
  } catch {
    return url;
  }
}

/** `source` with its URLs (`url`, a manifest's) relative to the page made absolute, and a
 *  `FileList` of `files` as an array. */
function withAbsoluteUrls(source) {
  if (source?.files && !Array.isArray(source.files)) return { ...source, files: Array.from(source.files) };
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

  /** Empties the caches in memory of every worker (not the disk cache). */
  clear() {
    return this.#pool.clear();
  }

  /** Stops the workers. The engine and its slides cannot be used after: their calls reject
   *  with an `InvalidArgument` `LamelleError`. */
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

/** Whether `n` is a whole number of pixels the engine takes (a u32). */
function dimension(n) {
  return Number.isInteger(n) && n >= 0 && n <= 0xffffffff;
}

/** Whether `n` is a whole number of pixels the engine takes (a u32), above 0. */
function positiveDimension(n) {
  return dimension(n) && n > 0;
}

/** The Deep Zoom options that are one of a few names, the first the default. */
const DEEP_ZOOM_NAMES = {
  levelSelection: ["finer_within", "finer", "closest"],
  resizeFilter: ["lanczos3", "nearest", "box", "bilinear", "hamming", "catmull_rom", "mitchell", "gaussian"],
  pixelFormat: ["rgba", "rgb"],
};

/** The Deep Zoom options, every one set; throws on a bad or unknown one. */
function deepZoomOptions(options = {}) {
  const invalid = (message) => new LamelleError({ kind: "InvalidArgument", message });
  const {
    tileSize,
    overlap = 0,
    limitBounds = false,
    composedLevels = false,
    reducedDecode = false,
    levelSelection = "finer_within",
    tolerance = 0.01,
    resizeFilter = "lanczos3",
    pixelFormat = "rgba",
    ...rest
  } = options;
  const unknown = Object.keys(rest)[0];
  if (unknown !== undefined) throw invalid(`unknown Deep Zoom option: ${unknown}`);
  if (!positiveDimension(tileSize)) throw invalid("tileSize must be a positive integer");
  if (!(overlap === 0 || positiveDimension(overlap))) throw invalid("overlap must be a non-negative integer");
  if (!(typeof tolerance === "number" && Number.isFinite(tolerance) && tolerance >= 0)) {
    throw invalid("tolerance must be a non-negative number");
  }
  const o = { tileSize, overlap, limitBounds, composedLevels, reducedDecode, levelSelection, tolerance, resizeFilter, pixelFormat };
  for (const [key, names] of Object.entries(DEEP_ZOOM_NAMES)) {
    if (!names.includes(o[key])) {
      throw invalid(`${key} must be one of ${names.map((n) => JSON.stringify(n)).join(", ")}, not ${JSON.stringify(o[key])}`);
    }
  }
  return o;
}

/** `read`'s arguments before `location` and `size`, and what replaced each. */
const REPLACED_READ_KEYS = {
  x: "x/y were replaced by location: [x, y]",
  y: "x/y were replaced by location: [x, y]",
  width: "width/height were replaced by size: [width, height]",
  height: "width/height were replaced by size: [width, height]",
};

/** Whether `p` is an origin `[x, y]` of two safe integers. */
function point(p) {
  return Array.isArray(p) && p.length === 2 && Number.isSafeInteger(p[0]) && Number.isSafeInteger(p[1]);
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
  #options;
  #request;
  #route;
  #routes;
  #composed;

  constructor(options, { levels, tiles, routes, composed }, request, route) {
    this.#options = options;
    this.#request = request;
    this.#route = route;
    this.#routes = routes;
    this.#composed = composed;
    /** The tile size, without the overlap. */
    this.tileSize = options.tileSize;
    /** Pixels each tile shares with each neighbour. */
    this.overlap = options.overlap;
    /** The slide's non-empty rectangle only (`openslide.bounds-*`). */
    this.limitBounds = options.limitBounds;
    /** The small levels made from finer ones in blocks. */
    this.composedLevels = options.composedLevels;
    /** How each level picks the native level it reads. */
    this.levelSelection = options.levelSelection;
    /** Of `"finer_within"`: how much coarser than the Deep Zoom level that level may be. */
    this.tolerance = options.tolerance;
    /** The filter that resizes tiles. */
    this.resizeFilter = options.resizeFilter;
    /** The format of the tiles read as samples: `"rgba"` or `"rgb"`. */
    this.pixelFormat = options.pixelFormat;
    /** Decodes at a fraction of the resolution where the codec can. */
    this.reducedDecode = options.reducedDecode;
    /** `[width, height]` of each level, 1 x 1 first. */
    this.levels = levels;
    /** `[columns, rows]` of tiles of each level. */
    this.tiles = tiles;
  }

  /** `as` of a tile or thumbnail: `"bitmap"` or the pyramid's format; else why not. */
  #as(as) {
    as = imageAs(as);
    if (as === "bitmap" || as === this.pixelFormat) return as;
    return new LamelleError({ kind: "InvalidArgument", message: `this Deep Zoom gives "bitmap" or "${this.pixelFormat}", not ${JSON.stringify(as)}` });
  }

  /** Whether `level` is made from the next finer level (`composedLevels`) rather than read. */
  composed(level) {
    if (!Number.isSafeInteger(level) || level < 0 || level >= this.levels.length) {
      throw new LamelleError({ kind: "OutOfRange", message: `level ${level} is out of range: the pyramid has ${this.levels.length} levels` });
    }
    return !!this.#composed[level];
  }

  /** The native region tile (`col`, `row`) of `level` reads: `{ level, x, y, width, height,
   *  tileWidth, tileHeight }`. */
  tileRegion(level, col, row, { signal } = {}) {
    return this.#request({ type: "tileRegion", options: this.#options, level, col, row }, signal);
  }

  /** The pyramid fitting in `maxWidth` x `maxHeight`, aspect ratio kept, `as` as a tile's. */
  thumbnail(maxWidth, maxHeight, { as, signal } = {}) {
    as = this.#as(as);
    if (as instanceof LamelleError) return Promise.reject(as);
    if (!positiveDimension(maxWidth) || !positiveDimension(maxHeight)) {
      return Promise.reject(new LamelleError({ kind: "InvalidArgument", message: "maxWidth and maxHeight must be positive integers" }));
    }
    return this.#request({ type: "pyramidThumbnail", options: this.#options, maxWidth, maxHeight, as }, signal);
  }

  /**
   * The tile (`col`, `row`) of `level`, with its overlap. `as`: `"bitmap"` (an ImageBitmap,
   * the default, also for `undefined` and `null`; close it once drawn) or the pyramid's
   * `pixelFormat` (`{ width, height, data }`); any other `as` rejects with an
   * `InvalidArgument` `LamelleError`. `signal` cancels it.
   */
  tile(level, col, row, { as, signal } = {}) {
    as = this.#as(as);
    if (as instanceof LamelleError) return Promise.reject(as);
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

  #grids;

  constructor(pool, id, info) {
    this.#pool = pool;
    this.#id = id;
    this.#grids = info.grids ?? [];
    delete info.grids;
    /** `{ container, vendor, flavor, mpp, objectivePower, bounds, background, levels,
     *  properties, associated, images }`; levels largest first: `{ width, height, downsample,
     *  tileWidth, tileHeight }`; `images`: `{ scene, z, channel, time, channels,
     *  bytesPerSample, levels }`, the first the one `levels` describes. */
    this.info = info;
  }

  /** The levels of `image`; `OutOfRange` for an image the slide does not have. */
  #levels(image) {
    if (image === 0) return this.info.levels;
    const levels = this.info.images?.[image]?.levels;
    if (!levels) {
      throw new LamelleError({ kind: "OutOfRange", message: `image ${image} is out of range: the slide has ${this.info.images?.length ?? 1} images` });
    }
    return levels;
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
  #route(level, x, y, image = 0) {
    const l = (this.info.images?.[image]?.levels ?? this.info.levels)[level];
    const grid = this.#grids[image]?.[level] ?? l;
    const tw = grid?.tileWidth > 0 ? grid.tileWidth : 256;
    const th = grid?.tileHeight > 0 ? grid.tileHeight : 256;
    let h = 2166136261;
    for (const v of [this.#id + image * 65536, level, Math.floor(Math.max(0, x) / tw), Math.floor(Math.max(0, y) / th)]) {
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
   * The request of the window `read` and `hasData` take: `{ level, x, y, width, height,
   * coords, reduce, image }`, or an `InvalidArgument` thrown.
   */
  #window({ level, location, locationLevel0, size, reduce = 0, image = 0, ...rest }) {
    // the arguments of the API before: an error, not a read of other pixels
    for (const key of Object.keys(rest)) {
      if (key in REPLACED_READ_KEYS) throw new LamelleError({ kind: "InvalidArgument", message: REPLACED_READ_KEYS[key] });
    }
    if ("coords" in rest) {
      const message = rest.coords === "level0"
        ? "coords: 'level0' was replaced by locationLevel0"
        : "coords was replaced by location (level pixels) or locationLevel0 (level-0 pixels)";
      throw new LamelleError({ kind: "InvalidArgument", message });
    }
    if ((location === undefined) === (locationLevel0 === undefined)) {
      throw new LamelleError({ kind: "InvalidArgument", message: "supply exactly one of location or locationLevel0 as [x, y]" });
    }
    const origin = location === undefined ? locationLevel0 : location;
    if (!point(origin)) {
      const name = location === undefined ? "locationLevel0" : "location";
      throw new LamelleError({ kind: "InvalidArgument", message: `${name} must be two safe integers [x, y]` });
    }
    if (!Number.isSafeInteger(level) || level < 0) {
      throw new LamelleError({ kind: "InvalidArgument", message: "level must be a non-negative integer" });
    }
    if (!Number.isSafeInteger(reduce) || reduce < 0 || reduce > 255) {
      throw new LamelleError({ kind: "InvalidArgument", message: "reduce must be an integer from 0 to 255" });
    }
    if (!Number.isSafeInteger(image) || image < 0) {
      throw new LamelleError({ kind: "InvalidArgument", message: "image must be a non-negative integer" });
    }
    const dims = Array.isArray(size) ? size : [size, size];
    if (dims.length !== 2 || !dimension(dims[0]) || !dimension(dims[1])) {
      throw new LamelleError({ kind: "InvalidArgument", message: "size must be a side or [width, height] of whole pixels" });
    }
    const [x, y] = origin;
    const [width, height] = dims;
    const coords = location === undefined ? "level0" : "level";
    return { level, x, y, width, height, coords, reduce, image };
  }

  /** The worker of the window `w`: by its origin in the level's pixels, truncated. */
  #routeOf(w) {
    const d = w.coords === "level0" ? (this.#levels(w.image)[w.level]?.downsample ?? 1) : 2 ** -w.reduce;
    return this.#route(w.level, Math.trunc(w.x / d), Math.trunc(w.y / d), w.image);
  }

  /**
   * Reads a window of a level. `size` is [width, height] or a square side. Supply `level` and one [x, y] pair:
   * `location` in the level's pixels or `locationLevel0` (in level-0 pixels, as OpenSlide's
   * `read_region`; the size stays in the level's pixels). `reduce`: the level read at
   * 1/2^`reduce` of its resolution, where the codec can; the size and `location` are then in
   * those reduced pixels. `image`: an index of `info.images` (default 0, the main one). `as`:
   * `"bitmap"` (an ImageBitmap, the default, also for `undefined` and `null`; close it once
   * drawn), or `{ width, height, data }` in a pixel format of lamelle's: `"rgba"` (alpha 0
   * where the slide has no data), `"rgb"` (the background there) or `"bgra"`. Every format is
   * read as 8-bit RGB today, so `"gray"`, `"gray16"` and `"rgb16"` reject with an
   * `InvalidArgument`.
   * `signal` cancels the read.
   */
  async read({ as, signal, ...options } = {}) {
    const w = this.#window(options);
    as = imageAs(as);
    if (as === "bitmap" && (w.width === 0 || w.height === 0)) {
      // an empty read is empty pixels (as in Rust and Python); an ImageBitmap has a pixel at least
      throw new LamelleError({ kind: "InvalidArgument", message: `an ImageBitmap of ${w.width}x${w.height} pixels: read with as: "rgba"` });
    }
    return this.#request({ type: "read", ...w, as }, signal, this.#routeOf(w));
  }

  /** Whether the window of a `read` with these arguments meets a region holding data. */
  async hasData({ signal, ...options } = {}) {
    const w = this.#window(options);
    return this.#request({ type: "has", ...w }, signal, this.#routeOf(w));
  }

  /**
   * How `level` of `image` is stored: `{ cols, rows, tileWidth, tileHeight }`, `null` when not
   * stored as a grid. `OutOfRange` for a level or image the slide does not have.
   */
  tiles(level, { image = 0 } = {}) {
    const levels = this.#levels(image);
    if (!Number.isSafeInteger(level) || level < 0 || level >= levels.length) {
      throw new LamelleError({ kind: "OutOfRange", message: `level ${level} is out of range: the image has ${levels.length} levels` });
    }
    const grid = this.#grids[image]?.[level];
    return grid ? { ...grid } : null;
  }

  /** OpenSlide's best level for `downsample`: the level before the first one coarser than it,
   *  else the last. */
  bestLevel(downsample) {
    if (typeof downsample !== "number" || Number.isNaN(downsample)) {
      throw new LamelleError({ kind: "InvalidArgument", message: "downsample must be a number" });
    }
    const levels = this.info.levels;
    if (downsample < levels[0].downsample) return 0;
    const coarser = levels.findIndex((l, i) => i > 0 && downsample < l.downsample);
    return coarser < 0 ? levels.length - 1 : coarser - 1;
  }

  /** An associated image (`info.associated`), `as` in `read`'s formats (opaque). */
  readAssociated(name, { as, signal } = {}) {
    return this.#request({ type: "associated", name, as: imageAs(as) }, signal);
  }

  /** The regions of `level` of `image` that hold data: `[[x, y, width, height], ...]`. */
  dataRegions(level, { image = 0, signal } = {}) {
    return this.#request({ type: "regions", level, image }, signal);
  }

  /** The ICC profile's bytes, or `null` (Python's `icc_profile()`, Rust's `icc_profile`). */
  iccProfile({ signal } = {}) {
    return this.#request({ type: "icc" }, signal);
  }

  /** @deprecated Use `iccProfile()`. */
  icc(options) {
    return this.iccProfile(options);
  }

  /**
   * The Deep Zoom pyramid of the slide, for viewers: a promise of a `DeepZoom` (its `levels`,
   * `tiles`, `tile(level, col, row)` and `tileSource()`). `options`: `tileSize` (required),
   * `overlap` (default 0; OpenSlide's `deepzoom.py` has 1), `limitBounds` (the slide's non-empty rectangle only, default false),
   * `composedLevels` (levels below the slide's smallest made from finer ones in blocks: for
   * slides with one level or few, whose overview tiles would otherwise read the whole slide;
   * default false), `levelSelection` (`"finer_within"`, the default, with `tolerance` 0.01;
   * `"finer"`; `"closest"`), `resizeFilter` (default `"lanczos3"`), `pixelFormat` (`"rgba"`,
   * the default, or `"rgb"`), `reducedDecode` (default false).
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
  thumbnail(maxWidth, maxHeight, { as, signal } = {}) {
    if (!positiveDimension(maxWidth) || !positiveDimension(maxHeight)) {
      return Promise.reject(new LamelleError({ kind: "InvalidArgument", message: "maxWidth and maxHeight must be positive integers" }));
    }
    return this.#request({ type: "thumbnail", maxWidth, maxHeight, as: imageAs(as) }, signal);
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
