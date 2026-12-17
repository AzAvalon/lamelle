// Types of lamelle.js: whole-slide images read in the browser.

export declare class LamelleError extends Error {
  /** "NotFound", "UnknownFormat", "Unsupported", "Corrupt", "Decode", "Storage", "OutOfRange",
   *  "TooLarge", "InvalidArgument", "Panic" or "Other". */
  kind: string;
  fatal: boolean;
}

export interface EngineOptions {
  /** Workers, each with an engine of its own (default cores - 1, within the memory). */
  workers?: number;
  /** Every worker's caches together (default a quarter of the device's memory, 512 to 2048). */
  memoryMiB?: number;
  /** Reads per worker at once (default 4). */
  inFlight?: number;
  workerUrl?: string | URL;
  store?: StoreOptions;
  /** lamelle's records on the console (default "warn"). */
  logLevel?: "off" | "error" | "warn" | "info" | "debug";
  /** The largest read, MiB (default 1024). */
  maxRegionMiB?: number;
  /** Overrides of the budget's share of one cache, per worker, MiB. */
  tileCacheMiB?: number;
  metadataCacheMiB?: number;
  deepZoomCacheMiB?: number;
}

export interface StoreOptions {
  /** Ranges of files on HTTP servers kept across visits in the origin private file system
   *  (default 1024; 0 turns it off). Files whose responses carry no strong ETag (exposed to
   *  CORS) are not kept. */
  diskCacheMiB?: number;
  /** Longest wait for one request, ms (default 30000). */
  requestTimeoutMs?: number;
  /** Tries again of a request that got no answer, 429 or 5xx (default 2, at most 10: a larger value is 10). */
  maxRetries?: number;
  /** Requests in flight at once per worker, every slide's together (default 64). */
  maxRequests?: number;
  /** A second request for a slow one (default true). */
  hedge?: boolean;
  /** The largest block a read fetches, KiB, 4 to 65536, rounded down to a power of two (default
   *  0: each format's own, 1 MiB for most). Smaller blocks fetch less on a slow link, in more requests. */
  maxBlockKiB?: number;
  /** Block cache per worker, MiB. */
  blockCacheMiB?: number;
}

export interface DeepZoomOptions {
  tileSize: number;
  /** Pixels each tile shares with each neighbour. Default 0 (OpenSlide's `deepzoom.py` has 1). */
  overlap?: number;
  /** The slide's non-empty rectangle only (`openslide.bounds-*`). Default false. */
  limitBounds?: boolean;
  /** Levels below the slide's smallest made from finer ones in blocks (slides of one level or
   *  few). Default false. */
  composedLevels?: boolean;
}

/** A Deep Zoom pyramid: level 0 is 1 x 1 pixel, the last the slide's full resolution. */
export declare class DeepZoom {
  readonly tileSize: number;
  readonly overlap: number;
  readonly limitBounds: boolean;
  readonly composedLevels: boolean;
  /** `[width, height]` of each level, 1 x 1 first. */
  readonly levels: [number, number][];
  /** `[columns, rows]` of tiles of each level. */
  readonly tiles: [number, number][];
  /** The tile (`col`, `row`) of `level`, with its overlap. */
  tile(level: number, col: number, row: number, options?: { as?: "bitmap"; signal?: AbortSignal }): Promise<ImageBitmap>;
  tile(level: number, col: number, row: number, options: { as: "rgba"; signal?: AbortSignal }): Promise<Pixels>;
  /** An OpenSeadragon tile source of this pyramid. */
  tileSource(): object;
}

export type Source =
  | { url: string }
  | { manifest: Record<string, string | { url: string }>; path?: string }
  | { files: (File | { file: Blob; path: string })[]; path?: string }
  | { blob: Blob; name: string }
  | { name: string; bytes: Uint8Array };

export interface Level {
  width: number;
  height: number;
  downsample: number;
  tileWidth: number;
  tileHeight: number;
}

export interface SlideInfo {
  container: string;
  vendor: string | null;
  flavor: string;
  mpp: [number, number] | null;
  objectivePower: number | null;
  bounds: [number, number, number, number] | null;
  background: [number, number, number];
  levels: Level[];
  properties: Record<string, string>;
  associated: { name: string; width: number; height: number }[];
}

/** Pixels of 8 bits, rows packed: `"rgba"` and `"bgra"` (4 bytes, alpha 0 where the slide has
 *  no data), `"rgb"` (3), `"gray"` (1). */
export interface Pixels {
  width: number;
  height: number;
  data: Uint8ClampedArray;
}

/** Pixels of 16 bits, rows packed: `"rgb16"` (3 samples) or `"gray16"` (1). */
export interface Pixels16 {
  width: number;
  height: number;
  data: Uint16Array;
}

/** lamelle's pixel formats of 8 bits (Rust's `PixelFormat`, Python's `pixel_format`). */
export type Format8 = "rgba" | "rgb" | "bgra" | "gray";
/** The native 16-bit formats, for slides stored in 16 bits. */
export type Format16 = "gray16" | "rgb16";

type Point = readonly [x: number, y: number];
export type ReadOptions = {
  level: number;
  /** Square side or dimensions in the selected level's pixels. */
  size: number | readonly [width: number, height: number];
  signal?: AbortSignal;
} & (
  | { location: Point; locationLevel0?: never }
  /** Level-0 origin, truncated toward zero after conversion to level pixels. */
  | { locationLevel0: Point; location?: never }
);

export type ReadRequest = ReadOptions & { as?: "bitmap" | Format8 | Format16 };
export interface ReadStreamOptions {
  /** Running plus ready reads, default 8. */
  concurrency?: number;
  /** Outstanding output bytes, default 64 MiB. Larger outputs run alone. */
  maxOutputBytes?: number;
  /** Cancel the whole operation rather than a single position. */
  signal?: AbortSignal;
}
type ReadImage<F> = F extends Format8 ? Pixels : F extends Format16 ? Pixels16 : ImageBitmap;
type RequestImage<R extends ReadRequest> = R extends ReadRequest ? ReadImage<R["as"]> : never;
export type ReadOutcome<T = ImageBitmap | Pixels | Pixels16> =
  | { status: "fulfilled"; value: T }
  | { status: "rejected"; reason: unknown };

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

export interface SlideStats {
  reads: number;
  readMs: number;
  pixels: number;
  failed: number;
  cancelled: number;
}

export interface CacheStats {
  bytes: number;
  budget: number;
  entries: number;
  hits: number;
  misses: number;
  uncachedRegions: number;
}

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

export declare function createEngine(options?: EngineOptions): Promise<Engine>;

export declare class Engine {
  readonly workers: number;
  open(source: Source, options?: { signal?: AbortSignal }): Promise<Slide>;
  /** Detached snapshot across current workers, including reads of closed slides. */
  stats(): Promise<EngineStats>;
  dispose(): void;
}

export declare class Slide {
  readonly info: SlideInfo;
  /** Read outcomes for this open across current workers, available until close. */
  stats(): Promise<SlideStats>;
  read(r: ReadOptions & { as?: "bitmap" }): Promise<ImageBitmap>;
  read(r: ReadOptions & { as: Format8 }): Promise<Pixels>;
  read(r: ReadOptions & { as: Format16 }): Promise<Pixels16>;
  /** Finite input; rejects on the first failure in input order. */
  readBatch<const R extends ReadRequest>(requests: Iterable<R>, options?: ReadStreamOptions): Promise<RequestImage<R>[]>;
  /** Lazy settled outcomes in input order. Break or return() to cancel. */
  readStream<const R extends ReadRequest>(requests: Iterable<R>, options?: ReadStreamOptions): AsyncGenerator<ReadOutcome<RequestImage<R>>, void>;
  /** As ready, with zero-based input indices. */
  readStreamUnordered<const R extends ReadRequest>(requests: Iterable<R>, options?: ReadStreamOptions): AsyncGenerator<ReadOutcome<RequestImage<R>> & { index: number }, void>;
  /** An associated image (`info.associated`), in `read`'s formats (opaque). */
  readAssociated(name: string, options?: ImageOptions & { as?: "bitmap" }): Promise<ImageBitmap>;
  readAssociated(name: string, options: ImageOptions & { as: Format8 }): Promise<Pixels>;
  readAssociated(name: string, options: ImageOptions & { as: Format16 }): Promise<Pixels16>;
  dataRegions(level: number, options?: { signal?: AbortSignal }): Promise<[number, number, number, number][]>;
  icc(options?: { signal?: AbortSignal }): Promise<Uint8Array | null>;
  /** The Deep Zoom pyramid of the slide. */
  deepZoom(options: DeepZoomOptions, call?: { signal?: AbortSignal }): Promise<DeepZoom>;
  /** An OpenSeadragon tile source of Deep Zoom tiles, at once (not with `limitBounds`: use
   *  `deepZoom(options)` then its `tileSource()`). */
  tileSource(options: DeepZoomOptions): object;
  /** The whole slide within `maxWidth` x `maxHeight`, aspect kept, in `read`'s formats (opaque). */
  thumbnail(maxWidth: number, maxHeight: number, options?: ImageOptions & { as?: "bitmap" }): Promise<ImageBitmap>;
  thumbnail(maxWidth: number, maxHeight: number, options: ImageOptions & { as: Format8 }): Promise<Pixels>;
  thumbnail(maxWidth: number, maxHeight: number, options: ImageOptions & { as: Format16 }): Promise<Pixels16>;
  close(): void;
}
