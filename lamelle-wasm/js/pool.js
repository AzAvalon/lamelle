// The workers behind lamelle.js (private): started within the memory budget, each running the
// module with an engine of its own (worker.js); reads queued here and sent to the worker that
// owns their first stored chunk (others to the least busy one); a slide opened in one worker
// first and in the others from what it fetched; a worker that traps started again, and given
// reads once its slides are open again; parsed state one worker built at a high cost (a DICOM
// frame index) given to the others; byte ranges one worker fetched given to the others.

import { LamelleError } from "./errors.js";

/** Parsed state the workers gave (each a few bytes a frame), the newest kept. */
const MAX_SHARED = 256;

/** Bytes of that parsed state at most, the page's copy (each worker keeps as much). */
const MAX_SHARED_BYTES = 64 << 20;

/** Byte ranges of files the workers fetched, kept for the others: a share of `memoryMiB`. */
const BYTES_SHARE = 0.1;

/**
 * The default `store.requestTimeoutMs`. Also how long a worker waits for another fetching the same
 * range before it fetches it too: as long as that request may take, so that a slow link does not
 * carry the same range twice.
 */
const REQUEST_TIMEOUT_MS = 30000;

/** Bytes an open hands to the other workers at most, MiB, and the share of `memoryMiB` they take. */
const MAX_SEED_MIB = 128;
const SEED_SHARE = 1 / 8;

/** Restarts of a worker in a row, without an answer between them, before it leaves the pool. */
const MAX_RESTARTS = 3;

/** The disk cache's default budget, MiB: every worker's ranges together. */
const DISK_CACHE_MIB = 1024;

/** Memory per worker at least, MiB: its caches, and the open slide's headers it reads itself. */
const MIN_WORKER_MIB = 128;

/** Images of a stream read and not taken yet: this share of `memoryMiB`. */
const STREAM_SHARE = 1 / 4;

/** The default `memoryMiB`: a quarter of the device's memory (browsers say up to 8 GB). */
function defaultMemoryMiB() {
  const gib = globalThis.navigator?.deviceMemory;
  if (!gib) return 1024;
  return Math.min(2048, Math.max(512, Math.floor((gib * 1024) / 4)));
}

/** The default number of workers: one per core but the page's, each with its share of memory. */
function defaultWorkers(memoryMiB) {
  const cores = globalThis.navigator?.hardwareConcurrency || 2;
  return Math.max(1, Math.min(cores - 1, Math.floor(memoryMiB / MIN_WORKER_MIB)));
}

/** Each worker's share of `memoryMiB`, over its engine's caches. */
function budget(memoryMiB, workers) {
  const per = Math.max(32, Math.floor(memoryMiB / workers));
  const part = (f) => Math.max(1, Math.floor(per * f));
  return {
    tileCacheMiB: part(0.45),
    metadataCacheMiB: part(0.15),
    blockCacheMiB: part(0.25),
    // the blocks of Deep Zoom's composed levels
    deepZoomCacheMiB: part(0.15),
  };
}

/** The failure of calls running at `dispose`, or made after it. */
const disposed = () => new LamelleError({ kind: "InvalidArgument", message: "the engine is disposed" });

/** The failure of reads once every worker left the pool. */
const stopped = () =>
  new LamelleError({ kind: "Panic", message: `every lamelle worker stopped ${MAX_RESTARTS + 1} times in a row`, fatal: true });

export class Pool {
  constructor({ workers, memoryMiB = defaultMemoryMiB(), inFlight = 4, workerUrl, ...rest }) {
    this.size = workers ?? defaultWorkers(memoryMiB);
    this.inFlight = inFlight;
    // ranges of URLs fetched by one worker answer the others' (several workers only)
    // ranges of URLs kept across visits in the browser's private storage (`diskCacheMiB`, 0: off):
    // every worker gets the whole budget, not a share, as every worker's sweep lists the one
    // directory all of them write (opfs.js), so the budget bounds their ranges together
    // `workers`: each worker sends its part of `maxRequests`
    this.options = {
      ...budget(memoryMiB, this.size),
      seedMiB: Math.max(1, Math.min(MAX_SEED_MIB, Math.floor(memoryMiB * SEED_SHARE))),
      workers: this.size,
      shareBytes: this.size > 1,
      diskCacheMiB: DISK_CACHE_MIB,
      requestTimeoutMs: REQUEST_TIMEOUT_MS,
      ...rest,
    };
    /** Per file of the workers' ranges: pieces kept, ranges being fetched, asks waiting. */
    this.files = new Map();
    this.bytesSize = 0;
    this.bytesTick = 0;
    this.bytesBudget = Math.floor(memoryMiB * BYTES_SHARE) * (1 << 20);
    this.streamBytes = Math.floor(memoryMiB * STREAM_SHARE) * (1 << 20);
    this.workerUrl = workerUrl;
    this.nextId = 0;
    this.nextSlide = 0;
    this.queue = [];
    /** Open slides: their open message, sent again to a restarted worker. */
    this.slides = new Map();
    /** Shared parsed state by key: the bytes a worker gave, the newest last. */
    this.shared = new Map();
    /** Bytes of `shared`, within `MAX_SHARED_BYTES`. */
    this.sharedBytes = 0;
    /** Messages sent outside the queue and not answered yet: `dispose` fails them. */
    this.direct = new Set();
    this.workers = [];
    this.disposed = false;
    try {
      for (let i = 0; i < this.size; i++) this.workers.push(this.#start());
    } catch (err) {
      // a worker that could not start (a bad `workerUrl`): those started stop, their init
      // failed unheard
      for (const w of this.workers) w.ready.catch(() => {});
      this.dispose();
      throw err;
    }
  }

  #start() {
    // `new Worker(new URL("./worker.js", import.meta.url))` written out in one expression: the
    // form bundlers (Vite, webpack, esbuild's plugins) recognise, so the worker and its module
    // are bundled with the page's code
    const worker = this.workerUrl
      ? new Worker(this.workerUrl, { type: "module" })
      : new Worker(new URL("./worker.js", import.meta.url), { type: "module" });
    // `unopened`: the slides this worker could not open again after a restart, and why
    const w = { worker, busy: new Map(), unopened: new Map() };
    w.worker.onmessage = (e) => {
      const type = String(e.data?.type);
      if (type.startsWith("shared-")) this.#shared(w, e.data);
      else if (type.startsWith("bytes-")) this.#bytes(w, e.data);
      else this.#reply(w, e.data);
    };
    // a trap outside a reply (in a fetch the worker was running): the same as a fatal reply,
    // or the reads it holds would wait forever
    w.worker.onerror = (e) => {
      e.preventDefault?.();
      void this.#restart(w, null, { kind: "Panic", message: e.message || "the worker stopped", fatal: true });
    };
    // the parsed state given so far: a worker started late (or again) has it too
    const shared = [...this.shared].map(([key, bytes]) => ({ key, bytes: bytes.slice() }));
    w.ready = this.#send(w, { type: "init", options: this.options, shared }, shared.map((s) => s.bytes.buffer));
    return w;
  }

  /**
   * `msg` to worker `w` now, outside the queue (init, open, close, stats); `signal` cancels it.
   * A worker that stopped answers nothing: the message is refused at once. `replayed`: an open
   * of a slide the pool keeps open, so a restart of `w` (which opens the pool's slides again)
   * answers it.
   */
  #send(w, msg, transfer = [], signal, replayed = false) {
    if (w.stopped) return Promise.reject(new LamelleError({ kind: "Panic", message: "the worker stopped", fatal: true }));
    const id = ++this.nextId;
    return new Promise((resolve, reject) => {
      const p = { msg, direct: true, signal, replayed };
      const settle = (f) => (v) => {
        this.direct.delete(p);
        f(v);
      };
      p.resolve = settle(resolve);
      p.reject = settle(reject);
      if (signal) {
        // the worker aborts its requests, then answers
        p.onAbort = () => w.worker.postMessage({ type: "cancel", target: id });
        signal.addEventListener("abort", p.onAbort, { once: true });
      }
      this.direct.add(p);
      w.busy.set(id, p);
      try {
        w.worker.postMessage({ ...msg, id }, transfer);
      } catch (err) {
        // the browser cannot copy the message (a DataCloneError): no answer will come
        w.busy.delete(id);
        signal?.removeEventListener("abort", p.onAbort);
        p.reject(err);
      }
    });
  }

  #reply(w, { id, result, error }) {
    const p = w.busy.get(id);
    if (!p) return;
    w.busy.delete(id);
    p.signal?.removeEventListener("abort", p.onAbort);
    if (error?.fatal) {
      void this.#restart(w, p, error);
    } else if (p.signal?.aborted) {
      result?.close?.();
      p.reject(p.signal.reason);
    } else if (error) {
      p.reject(new LamelleError(error));
    } else {
      // a read answered: the worker works again
      if (!p.direct) w.restarts = 0;
      p.resolve(result);
    }
    this.#pump();
  }

  /**
   * Parsed state a worker built (`shared-give`, src/binding/shared.rs): kept, the newest
   * `MAX_SHARED`, and given to every other worker, which uses it instead of building it.
   */
  #shared(w, msg) {
    if (msg.type !== "shared-give" || !(msg.bytes instanceof Uint8Array)) return;
    // one table past the budget is not kept nor given: the others build it themselves
    if (msg.bytes.length > MAX_SHARED_BYTES) return;
    this.sharedBytes -= this.shared.get(msg.key)?.length ?? 0;
    this.shared.delete(msg.key);
    this.shared.set(msg.key, msg.bytes);
    this.sharedBytes += msg.bytes.length;
    // the oldest given out (a Map keeps its insertion order)
    for (const [k, b] of this.shared) {
      if (this.shared.size <= MAX_SHARED && this.sharedBytes <= MAX_SHARED_BYTES) break;
      this.shared.delete(k);
      this.sharedBytes -= b.length;
    }
    for (const other of this.workers) {
      if (other === w) continue;
      const copy = msg.bytes.slice();
      other.worker.postMessage({ type: "shared-put", key: msg.key, bytes: copy }, [copy.buffer]);
    }
  }

  /**
   * Byte ranges shared between the workers (src/binding/page_bytes.rs, bytes.js). Per file: the
   * pieces kept, the ranges being fetched (by which worker), the asks waiting. An ask is
   * answered with the bytes when kept pieces cover its range; it waits while a range being
   * fetched overlaps it (at most `requestTimeoutMs`); else the asker fetches it (answer `null`).
   */
  #bytes(w, msg) {
    const f = this.#file(msg.file);
    switch (msg.type) {
      case "bytes-ask":
        this.#ask(f, { w, req: msg.req, start: msg.start, end: msg.end });
        break;
      case "bytes-give": {
        f.fetching = f.fetching.filter((x) => !(x.w === w && x.start === msg.start && x.end === msg.end));
        // bytes of another length than their range: not kept, as a release
        if (msg.bytes instanceof Uint8Array && msg.bytes.length === msg.end - msg.start) {
          this.#keep(f, msg.start, msg.end, msg.bytes);
        }
        this.#retry(f);
        break;
      }
      case "bytes-release":
        f.fetching = f.fetching.filter((x) => !(x.w === w && x.start === msg.start && x.end === msg.end));
        this.#retry(f);
        break;
      case "bytes-cancel": {
        // asks are numbered per worker (bytes.js): this worker's ask `req` of this file only
        const mine = (x) => x.w === w && x.req === msg.req;
        f.waiting = f.waiting.filter((x) => {
          if (!mine(x)) return true;
          clearTimeout(x.timer);
          return false;
        });
        // the asker made to fetch dropped its ask: another may fetch the range
        const before = f.fetching.length;
        f.fetching = f.fetching.filter((x) => !mine(x));
        if (f.fetching.length !== before) this.#retry(f);
        break;
      }
    }
    this.#drop(msg.file);
  }

  #file(key) {
    let f = this.files.get(key);
    if (!f) {
      f = { pieces: [], fetching: [], waiting: [] };
      this.files.set(key, f);
    }
    return f;
  }

  /** Forgets file `key` once nothing of it is kept, being fetched or waited for. */
  #drop(key) {
    const f = this.files.get(key);
    if (f && f.pieces.length + f.fetching.length + f.waiting.length === 0) this.files.delete(key);
  }

  /** The bytes of `start..end` from the pieces of `f` that cover it, or `null`. */
  #covered(f, start, end) {
    // pieces by start; overlapping ones may cover the same bytes (same file version: same bytes)
    const pieces = f.pieces.filter((p) => p.start < end && p.end > start).sort((a, b) => a.start - b.start);
    // covered first: the range (tens of MiB for an iSyntax open) is allocated only when it is
    let at = start;
    for (const p of pieces) {
      if (p.start > at) return null;
      at = Math.max(at, p.end);
      if (at >= end) break;
    }
    if (at < end) return null;
    const out = new Uint8Array(end - start);
    at = start;
    for (const p of pieces) {
      if (p.end <= at) continue;
      const n = Math.min(p.end, end) - at;
      out.set(p.bytes.subarray(at - p.start, at - p.start + n), at - start);
      at += n;
      p.used = ++this.bytesTick;
      if (at >= end) break;
    }
    return out;
  }

  #answer(a, bytes) {
    a.w.worker.postMessage({ type: "bytes-answer", req: a.req, bytes }, bytes ? [bytes.buffer] : []);
  }

  /**
   * Answers ask `a` of file `f`: covered, waiting behind an overlapping fetch, or to fetch. A
   * worker that holds a fetch (of any file) never waits: it fetches once every ask of its batch
   * is answered (page_bytes.rs), so another worker waiting for that fetch while it waits for the
   * other's would stall both until `requestTimeoutMs`. Only a worker that holds none waits, and a
   * fetch it takes later started after the one it waits for: no cycle of waits.
   */
  #ask(f, a) {
    const got = this.#covered(f, a.start, a.end);
    if (got) return this.#answer(a, got);
    if (!this.#fetches(a.w) && f.fetching.some((x) => x.w !== a.w && x.start < a.end && a.start < x.end)) {
      a.timer = setTimeout(() => {
        f.waiting = f.waiting.filter((x) => x !== a);
        this.#answer(a, null);
      }, this.options.requestTimeoutMs);
      f.waiting.push(a);
      return;
    }
    f.fetching.push(a);
    this.#answer(a, null);
  }

  /** Whether worker `w` holds a fetch of any file. */
  #fetches(w) {
    for (const g of this.files.values()) if (g.fetching.some((x) => x.w === w)) return true;
    return false;
  }

  /** The asks of `f` waiting, asked again: a fetch they waited for ended. */
  #retry(f) {
    const waiting = f.waiting;
    f.waiting = [];
    for (const a of waiting) {
      clearTimeout(a.timer);
      this.#ask(f, a);
    }
  }

  /** Keeps `bytes` of `start..end` of `f`, within the budget: the least recently used go. */
  #keep(f, start, end, bytes) {
    if (bytes.length > this.bytesBudget) return;
    f.pieces.push({ start, end, bytes, used: ++this.bytesTick });
    this.bytesSize += bytes.length;
    while (this.bytesSize > this.bytesBudget) {
      let oldest = null;
      for (const [key, g] of this.files) {
        for (const p of g.pieces) if (!oldest || p.used < oldest.p.used) oldest = { key, g, p };
      }
      if (!oldest) break;
      oldest.g.pieces = oldest.g.pieces.filter((p) => p !== oldest.p);
      this.bytesSize -= oldest.p.bytes.length;
      this.#drop(oldest.key);
    }
  }

  /** What worker `w` was fetching or waiting for: forgotten, the waiting asks asked again. */
  #releaseBytes(w) {
    for (const [key, f] of this.files) {
      f.fetching = f.fetching.filter((x) => x.w !== w);
      f.waiting = f.waiting.filter((x) => {
        if (x.w !== w) return true;
        clearTimeout(x.timer);
        return false;
      });
      this.#retry(f);
      this.#drop(key);
    }
  }

  /**
   * A worker that trapped (a fatal reply, or an error outside any reply): a new one, given no
   * read until the slides are open in it again, then its reads sent once more. A slide that does
   * not open again is left out of this worker only (`unopened`). Once per worker (a trap reports
   * itself both ways). After `MAX_RESTARTS` restarts in a row without an answer, it
   * leaves the pool and its reads fail; the other workers go on, and with none left reads fail.
   */
  async #restart(w, failed, error) {
    const i = this.workers.indexOf(w);
    if (w.stopped || i < 0) {
      failed?.reject(new LamelleError(error));
      return;
    }
    w.stopped = true;
    this.#releaseBytes(w);
    console.error("lamelle worker stopped:", error.message);
    const pending = [failed, ...w.busy.values()].filter(Boolean);
    // their cancellation went to this worker; sent again, they get a new one. Cancelled in
    // between, they do not wait for the slides to be open again
    for (const p of pending) {
      p.signal?.removeEventListener("abort", p.onAbort);
      if (p.signal?.aborted) p.reject(p.signal.reason);
      p.onAbort = () => p.reject(p.signal.reason);
      p.signal?.addEventListener("abort", p.onAbort, { once: true });
    }
    w.busy.clear();
    w.worker.terminate();
    const restarts = (w.restarts ?? 0) + 1;
    if (restarts > MAX_RESTARTS) {
      this.workers.splice(i, 1);
      console.error(`lamelle worker stopped ${restarts} times in a row: ${this.workers.length} left`);
      for (const p of pending) p.reject(new LamelleError(error));
      this.#pump();
      return;
    }
    const fresh = this.#start();
    fresh.restarts = restarts;
    // in the pool (opens and closes reach it), but no read before its slides are open
    fresh.opening = true;
    this.workers[i] = fresh;
    try {
      fresh.reopening = fresh.ready.then(async () => {
        for (const [id, msg] of this.slides) {
          try {
            await this.#send(fresh, msg);
            // closed meanwhile: that message came before the slide was open there
            if (!this.slides.has(id)) this.#send(fresh, { type: "close", slide: id }).catch(() => {});
          } catch (err) {
            if (fresh.stopped) throw err;
            // an expired URL, a file that is gone: the worker still serves the other slides
            fresh.unopened.set(id, err);
            console.error("lamelle slide not opened again in a restarted worker:", err.message);
          }
        }
      });
      await fresh.reopening;
    } catch (err) {
      for (const p of pending) p.reject(err instanceof LamelleError ? err : new LamelleError(error));
      // the new worker did not start: started once more (a trap meanwhile already did)
      if (!fresh.stopped) {
        void this.#restart(fresh, null, { kind: err?.kind ?? "Other", message: `not started again: ${err?.message ?? err}`, fatal: true });
      }
      return;
    }
    fresh.opening = false;
    for (const p of pending) {
      p.signal?.removeEventListener("abort", p.onAbort);
      // rejected when it was cancelled
      if (p.signal?.aborted) continue;
      if (p.replayed && fresh.unopened.has(p.msg.slide)) {
        p.reject(fresh.unopened.get(p.msg.slide));
      } else if (p.replayed && this.slides.has(p.msg.slide)) {
        // the fresh worker opened the slide again (above)
        p.resolve(null);
      } else if (p.direct || p.retried) {
        p.reject(new LamelleError(error));
      } else {
        p.retried = true;
        this.queue.unshift(p);
      }
    }
    this.#pump();
  }

  /** Sends queued reads to their owner, or to the least busy worker, while they have room. */
  #pump() {
    if (this.workers.length === 0) {
      for (const p of this.queue.splice(0)) p.reject(stopped());
      return;
    }
    // in order, but a read waiting for its own worker does not hold back the reads after it
    for (let k = 0; k < this.queue.length; ) {
      const p = this.queue[k];
      if (p.signal?.aborted) {
        this.queue.splice(k, 1);
        p.reject(p.signal.reason);
        continue;
      }
      const holders = this.workers.filter((w) => !w.unopened.has(p.msg.slide));
      if (holders.length === 0) {
        this.queue.splice(k, 1);
        p.reject(this.workers[0].unopened.get(p.msg.slide));
        continue;
      }
      const w = p.route === undefined ? this.#pick(holders) : this.#owner(holders, p.route);
      if (w === null) {
        k++;
        continue;
      }
      this.queue.splice(k, 1);
      const id = ++this.nextId;
      w.busy.set(id, p);
      // cancelled once sent: the worker aborts its requests
      if (p.signal) {
        p.onAbort = () => w.worker.postMessage({ type: "cancel", target: id });
        p.signal.addEventListener("abort", p.onAbort, { once: true });
      }
      try {
        w.worker.postMessage({ ...p.msg, id }, p.transfer ?? []);
      } catch (err) {
        // the browser cannot copy the message (a DataCloneError): no answer will come
        w.busy.delete(id);
        p.signal?.removeEventListener("abort", p.onAbort);
        p.reject(err);
      }
    }
  }

  /**
   * The worker of `holders` (those with the slide open) that owns route `key` (a slide's tile):
   * always the same one while the holders stay the same, so the tile's bytes and pixels stay in that worker's caches and a read of
   * it again hits them. `null` while that worker is full (or reopening its slides).
   */
  #owner(holders, key) {
    const w = holders[key % holders.length];
    return w && !w.opening && w.busy.size < this.inFlight ? w : null;
  }

  /**
   * The least busy worker of `holders` (those with the slide open), the first one on ties;
   * `null` when all are full or reopening their slides. For what has no tile (associated images, regions).
   */
  #pick(holders) {
    let best = null;
    for (const w of holders) {
      if (!w.opening && (best === null || w.busy.size < best.busy.size)) best = w;
    }
    return best !== null && best.busy.size < this.inFlight ? best : null;
  }

  /** `msg` to a worker: the owner of `route` (a number, see `#owner`) when given, else the
   *  least busy one. */
  request(msg, signal, route) {
    if (this.disposed) return Promise.reject(disposed());
    if (signal?.aborted) return Promise.reject(signal.reason);
    return new Promise((resolve, reject) => {
      // cancelled while queued; the listener goes once the read settles (a signal may outlive it)
      const queued = () => {
        const i = this.queue.indexOf(p);
        if (i >= 0) {
          this.queue.splice(i, 1);
          p.reject(signal.reason);
        }
      };
      const done = () => signal?.removeEventListener("abort", queued);
      const p = {
        msg,
        signal,
        route,
        resolve: (v) => (done(), resolve(v)),
        reject: (e) => (done(), reject(e)),
      };
      this.queue.push(p);
      signal?.addEventListener("abort", queued, { once: true });
      this.#pump();
    });
  }

  /**
   * How many windows a stream of reads has started and not given: one whatever its image takes, `few`
   * while their images fit in `room` bytes, `most` while they fit in `share` bytes. `few` keeps every
   * worker busy; `most` is twice what the workers take at once: the next reads wait in the queue while
   * the page takes the images.
   */
  streamLimits() {
    const share = this.streamBytes;
    return { few: this.size + 1, room: share / STREAM_SHARE, most: 2 * this.size * this.inFlight, share };
  }

  /** Resolves once every worker is ready. */
  async ready() {
    await Promise.all(this.workers.map((w) => w.ready));
    if (this.disposed) throw disposed();
    if (this.workers.length === 0) throw stopped();
  }

  /**
   * Opens `source` in every worker, cancelled by `signal`: in one first, then in the others
   * from what it fetched. An open that fails or is cancelled in one worker is cancelled and
   * closed in all. Once the first open answered, the slide is one of the pool's: a worker that
   * restarts from then on opens it again itself (without the seed).
   */
  async open(source, { signal }) {
    if (this.disposed) throw disposed();
    if (signal?.aborted) throw signal.reason;
    await this.ready();
    const id = ++this.nextSlide;
    const msg = { type: "open", slide: id, source };
    // the opens' own signal: the caller's, or the failure of one of them
    const opens = new AbortController();
    const aborted = new Promise((_, reject) => {
      opens.signal.addEventListener("abort", () => reject(opens.signal.reason), { once: true });
    });
    aborted.catch(() => {});
    const abort = () => opens.abort(signal.reason);
    signal?.addEventListener("abort", abort, { once: true });
    try {
      // one open fetches, the others start from what it fetched
      const first = this.workers.find((w) => !w.opening && !w.stopped) ?? this.workers[0];
      const many = this.workers.length > 1;
      const info = await Promise.race([this.#send(first, { ...msg, keepSeed: many }, [], opens.signal), aborted]);
      const seed = info.seed;
      delete info.seed;
      // from here a restarted worker opens it again with the pool's other slides
      this.slides.set(id, msg);
      // the workers as they are now: one that restarted meanwhile replaced its old self
      const rest = this.workers.filter((w) => w !== first && !w.opening && !w.stopped);
      await Promise.race([
        Promise.all(
          rest.map((w) => {
            // each worker gets its own copy: transferred buffers are gone from here
            const copy = seed ? { metas: seed.metas, pieces: seed.pieces.map((p) => ({ ...p, bytes: p.bytes.slice() })) } : null;
            return this.#send(w, { ...msg, seed: copy }, copy ? copy.pieces.map((p) => p.bytes.buffer) : [], opens.signal, true);
          }),
        ),
        aborted,
      ]);
      if (signal?.aborted) throw signal.reason;
      return { id, info };
    } catch (err) {
      // the opens still running cancelled, and the slide closed where it opened
      opens.abort();
      this.slides.delete(id);
      for (const w of this.workers) {
        w.unopened.delete(id);
        this.#send(w, { type: "close", slide: id }).catch(() => {});
      }
      throw err;
    } finally {
      signal?.removeEventListener("abort", abort);
    }
  }

  /** Empties every worker's caches, and the byte ranges the page keeps for them. */
  async clear() {
    if (this.disposed) throw disposed();
    await this.ready();
    for (const [key, f] of this.files) {
      f.pieces = [];
      this.#drop(key);
    }
    this.bytesSize = 0;
    await Promise.all(this.workers.map((w) => this.#send(w, { type: "clear" })));
  }

  async stats(slide) {
    if (this.disposed) throw disposed();
    await this.ready();
    const workers = this.workers.slice();
    if (slide !== undefined) await Promise.all(workers.map((w) => w.reopening));
    const holders = workers.filter((w) => !w.unopened.has(slide));
    if (holders.length === 0) throw workers[0].unopened.get(slide);
    return Promise.all(holders.map((w) => this.#send(w, { type: "stats", slide })));
  }

  close(id) {
    if (!this.slides.delete(id)) return;
    for (const w of this.workers) {
      w.unopened.delete(id);
      this.#send(w, { type: "close", slide: id }).catch(() => {});
    }
  }

  /** Stops every worker. The reads and opens waiting or running fail as the calls made later do,
   *  but those already cancelled, which reject with their signal's reason. */
  dispose() {
    this.disposed = true;
    const fail = (p) => p.reject(p.signal?.aborted ? p.signal.reason : disposed());
    for (const w of this.workers) {
      w.stopped = true;
      w.worker.terminate();
      for (const p of w.busy.values()) fail(p);
      w.busy.clear();
    }
    // those sent to a worker that stopped before
    for (const p of [...this.direct]) fail(p);
    this.workers = [];
    for (const p of this.queue.splice(0)) fail(p);
    this.slides.clear();
    this.shared.clear();
    this.sharedBytes = 0;
    for (const f of this.files.values()) for (const x of f.waiting) clearTimeout(x.timer);
    this.files.clear();
    this.bytesSize = 0;
  }
}
