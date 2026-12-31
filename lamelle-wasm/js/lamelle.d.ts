// Types of lamelle.js: whole-slide images read in the browser.
//
// A call given an option it does not know is an `InvalidArgument` error naming the option. An index
// (a level, an image, a column, a row) that is negative or past the last one is an `OutOfRange`
// error.
//
// These types need TypeScript 5.7 or later (`Uint8Array<ArrayBuffer>`).

/** What went wrong, as `LamelleError.kind`. */
export type ErrorKind =
  | "NotFound"
  | "UnknownFormat"
  | "Unsupported"
  | "Corrupt"
  | "Decode"
  | "Storage"
  /** The file was replaced since the slide was opened: open it again. */
  | "Changed"
  | "OutOfRange"
  | "TooLarge"
  | "InvalidArgument"
  | "Panic"
  | "Other";

/** Every error of the library. A call cancelled with its `signal` rejects with the signal's
 *  `reason` instead: an `AbortError` by default, a `TimeoutError` for `AbortSignal.timeout`. */
export declare class LamelleError extends Error {
  constructor(error: { message: string; kind: ErrorKind; fatal?: boolean });
  kind: ErrorKind;
  /** Whether the worker stopped (a bug of the library). The pool starts it again. */
  fatal: boolean;
}

/** The settings of an engine. Each one left out, or `null`, keeps its default. */
export interface EngineOptions {
  /** Workers, each with an engine of its own: a positive integer (default cores - 1, within
   *  the memory). Another value rejects `createEngine` with an `InvalidArgument`. */
  workers?: number | null;
  /** Every worker's caches together, a positive number (default a quarter of the device's
   *  memory, 512 to 2048; 1024 where the browser does not say it: Firefox, Safari). */
  memoryMiB?: number | null;
  /** Reads per worker at once, a positive integer (default 4). */
  inFlight?: number | null;
  /** Where the worker script is (default the package's `worker.js`). */
  workerUrl?: string | URL | null;
  /** How slides on HTTP servers are fetched. */
  store?: StoreOptions | null;
  /** lamelle's records on the console (default "warn"). */
  logLevel?: "off" | "error" | "warn" | "info" | "debug" | null;
  /** The codec that decodes the Zarr chunks stored under a name of your own, by that name:
   *  `{ "example.webp": "webp" }`. A name that already has a meaning in Zarr is refused. */
  zarrCodecs?: Record<string, "jpeg" | "png" | "webp" | "zstd" | "gzip" | "crc32c"> | null;
  /** The largest read, MiB (default 1024). */
  maxRegionMiB?: number | null;
  /** Decoded tiles, per worker, MiB (default a share of `memoryMiB`, as the next two). */
  tileCacheMiB?: number | null;
  /** Parsed tile tables and headers, per worker, MiB. */
  metadataCacheMiB?: number | null;
  /** Composed Deep Zoom levels, per worker, MiB. */
  deepZoomCacheMiB?: number | null;
}

/** How slides on HTTP servers are fetched and kept. Each setting left out, or `null`, keeps its
 *  default. */
export interface StoreOptions {
  /** Ranges of files on HTTP servers kept across visits in the origin private file system
   *  (default 1024; 0 turns it off). Files whose responses carry no strong ETag (exposed to
   *  CORS) are not kept. */
  diskCacheMiB?: number | null;
  /** Longest wait for one request, ms: more than 0, at most 120000 (default 30000). */
  requestTimeoutMs?: number | null;
  /** Tries again of a request that got no answer, 429 or 5xx (default 3, at most 10). No time limit
   *  covers the tries together: a server that does not answer fails after 4 tries of
   *  `requestTimeoutMs` by default, about 120 s, and after 11 with 10, about 370 s with the pauses.
   *  A worker may first wait up to `requestTimeoutMs` for a range another worker is fetching. */
  maxRetries?: number | null;
  /** Requests in flight at once, every worker's and slide's together (default 64, or 8 per
   *  worker with more than 8 workers). Each worker sends an equal part of them, 1 at least. */
  maxRequests?: number | null;
  /** A second request for a slow one (default true). */
  hedge?: boolean | null;
  /** The largest block a read fetches, KiB, 4 to 65536, rounded down to a power of two (default
   *  0: each format's own, 1 MiB for most). Smaller blocks fetch less on a slow link, in more requests. */
  maxBlockKiB?: number | null;
  /** The most bytes asked for ahead of a slide's reads, MiB (default 8; 0: none): a read that
   *  continues the last ones fetches the next bytes of the file in the background. More than 8
   *  changes nothing in a browser, and more than 256 is refused. */
  readaheadMiB?: number | null;
  /** Fetched blocks kept in memory, per worker, MiB (default a share of `memoryMiB`). */
  blockCacheMiB?: number | null;
}

/** How a Deep Zoom pyramid is cut and drawn. Each option but `tileSize` left out, or `null`,
 *  keeps its default. */
export interface DeepZoomOptions {
  /** Tile side without the overlap, a positive integer (required). */
  tileSize: number;
  /** Pixels each tile shares with each neighbour, a non-negative integer. Default 0 (OpenSlide's
   *  `deepzoom.py` has 1). */
  overlap?: number | null;
  /** The slide's non-empty rectangle only (`openslide.bounds-*`). Default false. */
  limitBounds?: boolean | null;
  /** Levels below the slide's smallest made from finer ones in blocks (slides of one level or
   *  few). Default false. */
  composedLevels?: boolean | null;
  /** How each level picks the native level it reads. Default "finer_within". */
  levelSelection?: LevelSelection | null;
  /** Of "finer_within": how much coarser than the Deep Zoom level a native level may be.
   *  Default 0.01. */
  tolerance?: number | null;
  /** The filter that resizes tiles. Default "lanczos3". */
  resizeFilter?: ResizeFilter | null;
  /** The format of tiles read as samples. Default "rgba". */
  pixelFormat?: "rgba" | "rgb" | null;
  /** Decodes at a fraction of the resolution where the codec can: less work, pixels close to
   *  the default's. Default false. */
  reducedDecode?: boolean | null;
}

/** How a Deep Zoom level picks the slide level it reads: `"finer"`, never coarser;
 *  `"finer_within"`, coarser by at most `tolerance`; `"closest"`. */
export type LevelSelection = "finer" | "finer_within" | "closest";
/** A filter that resizes tiles, from the fastest to the sharpest. */
export type ResizeFilter =
  | "nearest"
  | "box"
  | "bilinear"
  | "hamming"
  | "catmull_rom"
  | "mitchell"
  | "gaussian"
  | "lanczos3";

/** The native pixels a Deep Zoom tile is made of: `width` x `height` pixels of native `level`
 *  at (`x`, `y`), resized to `tileWidth` x `tileHeight`. */
export interface TileRegion {
  level: number;
  x: number;
  y: number;
  width: number;
  height: number;
  tileWidth: number;
  tileHeight: number;
}

/** A Deep Zoom pyramid: level 0 is 1 x 1 pixel, the last the slide's full resolution. */
export declare class DeepZoom {
  private constructor();
  /** The options the pyramid was made with ({@link DeepZoomOptions}). */
  readonly tileSize: number;
  readonly overlap: number;
  readonly limitBounds: boolean;
  readonly composedLevels: boolean;
  readonly levelSelection: LevelSelection;
  readonly tolerance: number;
  readonly resizeFilter: ResizeFilter;
  readonly pixelFormat: "rgba" | "rgb";
  readonly reducedDecode: boolean;
  /** `[width, height]` of each level, 1 x 1 first. */
  readonly levels: [number, number][];
  /** `[columns, rows]` of tiles of each level. */
  readonly tiles: [number, number][];
  /** The tile (`col`, `row`) of `level`, with its overlap. `as`: `"bitmap"` (the default) or
   *  the pyramid's `pixelFormat`; any other value rejects with an `InvalidArgument`. */
  tile(level: number, col: number, row: number, options?: { as?: "bitmap" | null; signal?: AbortSignal }): Promise<ImageBitmap>;
  tile(level: number, col: number, row: number, options: { as: "rgba" | "rgb"; signal?: AbortSignal }): Promise<Pixels>;
  /** Whether `level` is made from the next finer level (`composedLevels`) rather than read. */
  composed(level: number): boolean;
  /** The region of the slide tile (`col`, `row`) of `level` is made of. */
  tileRegion(level: number, col: number, row: number, options?: { signal?: AbortSignal }): Promise<TileRegion>;
  /** The pyramid fitting in `maxWidth` x `maxHeight`, aspect kept, `as` as a tile's. */
  thumbnail(maxWidth: number, maxHeight: number, options?: { as?: "bitmap" | null; signal?: AbortSignal }): Promise<ImageBitmap>;
  thumbnail(maxWidth: number, maxHeight: number, options: { as: "rgba" | "rgb"; signal?: AbortSignal }): Promise<Pixels>;
  /** An OpenSeadragon tile source of this pyramid, for OpenSeadragon 4 and 5 (version 6 is not
   *  tested). */
  tileSource(): TileSource;
}

/** An OpenSeadragon tile source, for `viewer.open` or `addTiledImage({ tileSource })`. Its other
 *  members are the hooks OpenSeadragon 4 and 5 call to load tiles; version 6 is not tested. */
export interface TileSource {
  width: number;
  height: number;
  tileSize: number;
  tileOverlap: number;
  minLevel: number;
  maxLevel: number;
  getTileUrl(level: number, col: number, row: number): string;
  [hook: string]: unknown;
}

/** What `engine.open` opens: a URL (of a slide of one file, or of the folder of an OME-Zarr image or
 *  its `zarr.json`: its query goes with the request of each file), the URLs of a slide's files by
 *  path, files the user chose, a `Blob`, or bytes. `path` is the slide's own file among the others, found when left out. A key
 *  that the form does not have rejects with an `InvalidArgument`. */
export type Source =
  | { url: string }
  | { manifest: Record<string, string | { url: string }>; path?: string }
  | { files: FileList | (File | { file: Blob; path: string })[]; path?: string }
  | { blob: Blob; name: string }
  | { name: string; bytes: Uint8Array };

/** One resolution of an image. */
export interface Level {
  width: number;
  height: number;
  /** Level-0 pixels per pixel of this level. */
  downsample: number;
  /** Size of the stored tiles. `slide.tiles(level)` gives their grid. */
  tileWidth: number;
  tileHeight: number;
}

/** What the slide is. */
export interface SlideInfo {
  /** The file family: `"TIFF"`, `"DICOM"`, `"MIRAX"`... */
  container: string;
  /** The scanner's vendor in lower case (`"aperio"`, `"3dhistech"`...), when known. */
  vendor: string | null;
  /** The reader's name, as OpenSlide's `openslide.vendor`: `"aperio"`, `"generic-tiff"`... */
  flavor: string;
  /** Microns per level-0 pixel, `[x, y]`, when the file gives them. */
  mpp: [number, number] | null;
  /** Magnification of the objective (20, 40...), when the file gives it. */
  objectivePower: number | null;
  /** The scanned area `[x, y, width, height]` in level-0 pixels, when the file gives it. */
  bounds: [number, number, number, number] | null;
  /** The `[red, green, blue]` colour of areas without data. */
  background: [number, number, number];
  /** The levels of the main image, finest first. */
  levels: Level[];
  /** Every property, under OpenSlide's names. */
  properties: Record<string, string>;
  /** The images beside the pyramid (label, macro...). A size is 0 when the open did not learn
   *  it. */
  associated: { name: string; width: number; height: number }[];
  /** The image planes; `images[0]` is the main image, the one `levels` describes. Every format
   *  gives one plane today. */
  images: ImageInfo[];
}

/** One image plane: its index in `info.images` is `read`'s `image`. */
export interface ImageInfo {
  scene: number;
  z: number;
  channel: number;
  time: number;
  /** Samples per pixel as stored (3 for RGB, 1 for grey). */
  channels: number;
  /** 1, or 2 for a depth of 9 to 16 bits. */
  bytesPerSample: number;
  levels: Level[];
}

/** How a level is stored: `cols` x `rows` tiles of `tileWidth` x `tileHeight` pixels. */
export interface TileGrid {
  cols: number;
  rows: number;
  tileWidth: number;
  tileHeight: number;
}

/** Pixels of 8 bits, rows packed: `"rgba"` and `"bgra"` (4 bytes, alpha 0 where the slide has
 *  no data), `"rgb"` (3), `"gray"` (1). */
export interface Pixels {
  width: number;
  height: number;
  data: Uint8ClampedArray<ArrayBuffer>;
}

/** Pixels of 16 bits, rows packed: `"rgb16"` (3 samples) or `"gray16"` (1). */
export interface Pixels16 {
  width: number;
  height: number;
  data: Uint16Array<ArrayBuffer>;
}

/** lamelle's pixel formats of 8 bits (Rust's `PixelFormat`, Python's `pixel_format`). */
export type Format8 = "rgba" | "rgb" | "bgra" | "gray";
/** The 16-bit formats, for images read in 16 bits. None is today: they reject with an
 *  `InvalidArgument`, as `"gray"` does. */
export type Format16 = "gray16" | "rgb16";

/** An origin `[x, y]` of two safe integers. */
export type Point = readonly [x: number, y: number];
/** The window of a read. Exactly one of `location` and `locationLevel0` is required. */
export type ReadOptions = {
  /** The level read, 0 for full resolution. */
  level: number;
  /** Index in `info.images` (default 0, the main image, also for `null`). */
  image?: number | null;
  /** Square side or dimensions in the selected level's pixels. 0 reads no pixels: allowed
   *  with a sample format (`as: "rgba"`...), refused for an `ImageBitmap`. */
  size: number | readonly [width: number, height: number];
  /** Reads the level at 1/2^`reduce` of its resolution, where the codec can (default 0, also for
   *  `null`): `size` and `location` are then in those reduced pixels. */
  reduce?: number | null;
  /** Cancels the read. */
  signal?: AbortSignal;
} & (
  /** Origin in the level's pixels. */
  | { location: Point; locationLevel0?: never }
  /** Level-0 origin, rounded down to a whole pixel of the level (a negative one too). */
  | { locationLevel0: Point; location?: never }
);

/** The order in which `readStream` gives its images: as they are ready, or as in the list. */
export type Order = "unordered" | "ordered";

/** One window of `readStream`: `read`'s arguments. `as` and `signal` are the stream's. */
export type StreamRequest = ReadOptions & { as?: never; signal?: never };

/** One image of `readStream`, or why its window could not be read: exactly one of `image` and
 *  `error` is there. `index` is the place of `request` in the list. */
export type StreamedRead<T> =
  | { index: number; request: StreamRequest; image: T; error?: undefined }
  | { index: number; request: StreamRequest; image?: undefined; error: LamelleError };

/** The images of a list of windows, from {@link Slide.readStream}. */
export interface ReadStream<T> extends AsyncIterableIterator<StreamedRead<T>> {
  /** Cancels what is left and closes the ImageBitmaps not given yet. Leaving a `for await` loop
   *  calls it; code that calls `next()` itself and stops before the end must call it. */
  return(value?: unknown): Promise<IteratorResult<StreamedRead<T>>>;
}

/** Options of {@link Slide.readStream}. */
export interface StreamOptions {
  /** Default "unordered", also for `null`. */
  order?: Order | null;
  /** Cancels what is left: `next()` rejects with its reason. */
  signal?: AbortSignal;
}

/** Options of `readAssociated` and `thumbnail`. */
export interface ImageOptions {
  signal?: AbortSignal;
}

/** Bucket counts merged before percentile estimation. Maxima are measured samples. */
export interface DurationHistogram {
  count: number;
  buckets: number[];
  sumMs: number;
  meanMs: number;
  p50Ms: number;
  p90Ms: number;
  p95Ms: number;
  p99Ms: number;
  maxMs: number;
}

/** As {@link DurationHistogram}, in bytes. */
export interface SizeHistogram {
  count: number;
  buckets: number[];
  sum: number;
  mean: number;
  p50: number;
  p90: number;
  p95: number;
  p99: number;
  max: number;
}

export type Histogram = DurationHistogram | SizeHistogram;

/** The reads of one slide: region reads and Deep Zoom tiles. */
export interface SlideStats {
  reads: number;
  readMs: number;
  pixels: number;
  failed: number;
  cancelled: number;
}

/** What a cache holds and served. */
export interface CacheStats {
  bytes: number;
  budget: number;
  entries: number;
  hits: number;
  misses: number;
  uncachedRegions: number;
}

/** Requests to HTTP servers, summed over the workers. */
export interface StoreStats {
  requests: number;
  bytesRequested: number;
  bytesAsked: number;
  bytesRefetched: number;
  merged: number;
  blockCacheBytes: number;
  blockCacheBudget: number;
  blocks: number;
  hedges: number;
  hedgesWon: number;
  prefetches: number;
  prefetchedBytes: number;
  prefetchUsedBytes: number;
  prefetchUnusedBytes: number;
  inFlight: number;
  inFlightBytes: number;
  /** Largest single-worker peak, not simultaneous pool concurrency. */
  peakInFlight: number;
  /** Largest single-worker peak, not simultaneous pool bytes. */
  peakInFlightBytes: number;
  waiting: number;
  failed: number;
  cancelled: number;
  service: DurationHistogram;
  slotWait: DurationHistogram;
  sizes: SizeHistogram;
}

/** What the workers hold and have done. */
export interface EngineStats {
  pixels: {
    bytes: number;
    /** Largest single-worker peak, not simultaneous pool bytes. */
    peakBytes: number;
    idleBytes: number;
  };
  /** Worker-local counts summed across replicas, not distinct slide counts. */
  pinnedSlideIds: number;
  retainedSlideIds: number;
  reads: Omit<SlideStats, "readMs"> & { latency: DurationHistogram };
  tiles: CacheStats;
  metadata: CacheStats;
  deepzoom: CacheStats;
  pool: {
    threads: number;
    queued: number;
    reads: number;
    callerJobs: number;
    callerMs: number;
    decode: DurationHistogram;
    wait: DurationHistogram;
  };
  store: StoreStats | null;
  requests: { hedges: number } | null;
  disk: { hits: number; bytes: number; writes: number } | null;
}

/** Starts an engine and its workers. Rejects with an `InvalidArgument` for an unknown setting, or
 *  one of a wrong type or out of range; no worker is then left running. */
export declare function createEngine(options?: EngineOptions): Promise<Engine>;

/** Workers, their caches and their settings. Made by {@link createEngine}. */
export declare class Engine {
  private constructor();
  /** How many workers read the slides. */
  readonly workers: number;
  /** Opens a slide. */
  open(source: Source, options?: { signal?: AbortSignal }): Promise<Slide>;
  /** Detached snapshot across current workers, including reads of closed slides. */
  stats(): Promise<EngineStats>;
  /** Empties the caches in memory of every worker (not the disk cache). */
  clear(): Promise<void>;
  /** Stops the workers. Calls still running, and later calls on the engine or its slides, reject
   *  with an `InvalidArgument`. */
  dispose(): void;
}

/** An open slide. Made by {@link Engine.open}. */
export declare class Slide {
  private constructor();
  /** What the slide is: its levels, properties, images. */
  readonly info: SlideInfo;
  /** Whether the window of a `read` with these arguments (but `as`) meets a region holding
   *  data. */
  hasData(r: ReadOptions): Promise<boolean>;
  /** How `level` is stored, `null` when not as a grid. */
  tiles(level: number, options?: { image?: number | null }): TileGrid | null;
  /** OpenSlide's best level for `downsample`. */
  bestLevel(downsample: number): number;
  /** Read outcomes for this open across current workers, available until close. */
  stats(): Promise<SlideStats>;
  /** Reads a window of a level: an `ImageBitmap` (close it once drawn), or its samples in the
   *  format `as` names. */
  read(r: ReadOptions & { as?: "bitmap" | null }): Promise<ImageBitmap>;
  read(r: ReadOptions & { as: Format8 }): Promise<Pixels>;
  read(r: ReadOptions & { as: Format16 }): Promise<Pixels16>;
  /** Reads every window of a list known in advance, and gives the images one by one. A window that
   *  cannot be read gives its `error`, and the others go on. Nothing is read before the first
   *  `next()`, several windows are read at once, and none starts while nobody asks for an image. The
   *  images read and not taken yet use up to a quarter of `memoryMiB`, beside it: up to the whole of it
   *  for a few large ones, and one image is read whatever its size. The whole list is taken at the
   *  call. */
  readStream(requests: Iterable<StreamRequest>, options?: StreamOptions & { as?: "bitmap" | null }): ReadStream<ImageBitmap>;
  readStream(requests: Iterable<StreamRequest>, options: StreamOptions & { as: Format8 }): ReadStream<Pixels>;
  readStream(requests: Iterable<StreamRequest>, options: StreamOptions & { as: Format16 }): ReadStream<Pixels16>;
  /** An associated image (`info.associated`), in `read`'s formats (opaque). */
  readAssociated(name: string, options?: ImageOptions & { as?: "bitmap" | null }): Promise<ImageBitmap>;
  readAssociated(name: string, options: ImageOptions & { as: Format8 }): Promise<Pixels>;
  readAssociated(name: string, options: ImageOptions & { as: Format16 }): Promise<Pixels16>;
  /** The areas of `level` that hold data, `[x, y, width, height]` in its pixels. */
  dataRegions(level: number, options?: { image?: number | null; signal?: AbortSignal }): Promise<[number, number, number, number][]>;
  /** The ICC profile's bytes, or `null` (Python's `icc_profile()`). */
  iccProfile(options?: { signal?: AbortSignal }): Promise<Uint8Array<ArrayBuffer> | null>;
  /** @deprecated Use `iccProfile()`. */
  icc(options?: { signal?: AbortSignal }): Promise<Uint8Array<ArrayBuffer> | null>;
  /** The Deep Zoom pyramid of the slide. */
  deepZoom(options: DeepZoomOptions, call?: { signal?: AbortSignal }): Promise<DeepZoom>;
  /** An OpenSeadragon tile source of Deep Zoom tiles, at once (not with `limitBounds`: use
   *  `deepZoom(options)` then its `tileSource()`). For OpenSeadragon 4 and 5; version 6 is not
   *  tested. */
  tileSource(options: DeepZoomOptions): TileSource;
  /** The whole slide within `maxWidth` x `maxHeight`, aspect kept, in `read`'s formats (opaque). On
   *  a large slide without small levels it fails past `maxRegionMiB`: use the `thumbnail` of a
   *  `deepZoom` with `composedLevels` for it. */
  thumbnail(maxWidth: number, maxHeight: number, options?: ImageOptions & { as?: "bitmap" | null }): Promise<ImageBitmap>;
  thumbnail(maxWidth: number, maxHeight: number, options: ImageOptions & { as: Format8 }): Promise<Pixels>;
  thumbnail(maxWidth: number, maxHeight: number, options: ImageOptions & { as: Format16 }): Promise<Pixels16>;
  /** Closes the slide in every worker. */
  close(): void;
}
