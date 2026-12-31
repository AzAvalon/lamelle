// The worker pool (js/pool.js, js/lamelle.js) with a fake Worker: no browser, no module.
// Routing, cancellation, restarts during opens, dispose. Run by `make wasm-test`:
//   node --test lamelle-wasm/tests/browser/pool.test.mjs
import assert from "node:assert/strict";
import { mock, test } from "node:test";

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let made = [];

/** A worker that answers as worker.js does, with knobs: open delay, reads held. */
class FakeWorker {
  constructor() {
    if (FakeWorker.failAt === made.length) throw new TypeError("bad worker URL");
    this.n = made.length;
    this.terminated = false;
    this.slides = new Set();
    this.hold = new Map();
    this.openDelay = FakeWorker.openDelay;
    this.reads = 0;
    this.answers = [];
    made.push(this);
  }
  postMessage(m) {
    structuredClone(m); // a browser copies the message, or throws a DataCloneError
    if (this.terminated) return; // a terminated worker drops messages, as a browser does
    if (m.type === "bytes-answer") {
      this.answers.push(m);
      this.module?.(m);
      return;
    }
    const reply = (d, ms = 0) => setTimeout(() => !this.terminated && this.onmessage?.({ data: d }), ms);
    if (m.type === "init") {
      this.options = m.options;
      if (FakeWorker.initError) reply({ id: m.id, error: FakeWorker.initError });
      else reply({ id: m.id, result: true });
    } else if (m.type === "open") {
      setTimeout(() => {
        if (this.terminated) return;
        if (FakeWorker.badUrl !== undefined && m.source?.url === FakeWorker.badUrl) {
          return this.onmessage?.({ data: { id: m.id, error: { name: "LamelleError", kind: "Storage", message: `${m.source.url} expired` } } });
        }
        this.slides.add(m.slide);
        const info = { levels: [{ width: 4096, height: 4096, downsample: 1, tileWidth: 256, tileHeight: 256 }] };
        if (m.keepSeed) info.seed = { metas: [], pieces: [] };
        this.onmessage?.({ data: { id: m.id, result: info } });
      }, this.openDelay);
    } else if (m.type === "close") {
      this.slides.delete(m.slide);
      reply({ id: m.id, result: true });
    } else if (m.type === "read") {
      this.reads++;
      if (!this.slides.has(m.slide)) {
        return reply({ id: m.id, error: { name: "LamelleError", kind: "InvalidArgument", message: `no slide ${m.slide} open in worker ${this.n}` } });
      }
      const answer = () => {
        setTimeout(() => FakeWorker.answered++, 0);
        reply({ id: m.id, result: { worker: this.n, msg: m, close: () => FakeWorker.closed++ } });
      };
      if (FakeWorker.holdReads) this.hold.set(m.id, answer);
      else answer();
    } else if (m.type === "clear") {
      reply({ id: m.id, result: true });
    } else if (m.type === "cancel") {
      const h = this.hold.get(m.target);
      if (h) {
        this.hold.delete(m.target);
        reply({ id: m.target, error: { name: "AbortError", message: "aborted" } });
      }
    } else if (m.type === "stats") {
      if (m.slide !== undefined && !this.slides.has(m.slide)) {
        return reply({ id: m.id, error: { name: "LamelleError", kind: "InvalidArgument", message: "closed" } });
      }
      reply({ id: m.id, result: this.stats?.(m.slide) ?? {} });
    } else if (m.type === "deepzoom") reply({ id: m.id, result: { levels: [[1, 1]], tiles: [[1, 1]], routes: [], composed: [false], msg: m } });
    else if (m.type === "thumbnail" || m.type === "associated" || m.type === "tile" || m.type === "icc" || m.type === "pyramidThumbnail" || m.type === "has") reply({ id: m.id, result: { worker: this.n, msg: m } });
  }
  release() {
    for (const [k, f] of this.hold) {
      this.hold.delete(k);
      f();
    }
  }
  /** A message of the module to the page (bytes.js). */
  say(m) {
    this.onmessage?.({ data: m });
  }
  /** The page's answer to ask `req`: `undefined` while it waits. */
  answer(req) {
    const a = this.answers.find((x) => x.req === req);
    return a ? a.bytes : undefined;
  }
  trap() {
    this.onerror?.({ message: `worker ${this.n} trapped`, preventDefault() {} });
  }
  terminate() {
    this.terminated = true;
  }
}
globalThis.Worker = FakeWorker;
console.error = () => {};
const { Pool } = await import("../../js/pool.js");
const { createEngine } = await import("../../js/lamelle.js");

const within = (p, ms) => Promise.race([p.then((v) => ({ ok: v }), (e) => ({ err: e })), sleep(ms).then(() => ({ hung: true }))]);

async function pool(n, inFlight = 2) {
  made = [];
  FakeWorker.openDelay = 5;
  FakeWorker.holdReads = false;
  FakeWorker.badUrl = undefined;
  const p = new Pool({ workers: n, workerUrl: "x", inFlight });
  await p.ready();
  return p;
}

test("a route always goes to the same worker, every read answered once", async () => {
  const p = await pool(3);
  const { id } = await p.open({ url: "u" }, {});
  const seen = new Map();
  let answers = 0;
  await Promise.all(
    Array.from({ length: 200 }, (_, i) =>
      p.request({ type: "read", slide: id }, undefined, i % 11).then((v) => {
        answers++;
        if (seen.has(i % 11)) assert.equal(seen.get(i % 11), v.worker);
        seen.set(i % 11, v.worker);
      }),
    ),
  );
  assert.equal(answers, 200);
  assert.ok(new Set(seen.values()).size > 1, "routes spread over the workers");
  p.dispose();
});

test("a full owner holds back only its own reads", async () => {
  const p = await pool(2);
  const { id } = await p.open({ url: "u" }, {});
  FakeWorker.holdReads = true;
  const a = [0, 1, 2, 3].map(() => p.request({ type: "read", slide: id }, undefined, 0));
  const b = p.request({ type: "read", slide: id }, undefined, 1);
  await sleep(20);
  assert.equal(made[0].hold.size, 2, "the owner gets inFlight reads, no more");
  made[1].release();
  assert.ok((await within(b, 200)).ok, "another worker's read is not held back");
  FakeWorker.holdReads = false;
  for (let i = 0; i < 3; i++) {
    made[0].release();
    await sleep(10);
  }
  assert.ok((await within(Promise.all(a), 500)).ok);
  p.dispose();
});

test("reads cancelled queued and in flight reject once with AbortError", async () => {
  const p = await pool(1);
  const { id } = await p.open({ url: "u" }, {});
  FakeWorker.holdReads = true;
  const ac = [new AbortController(), new AbortController(), new AbortController()];
  const settled = [0, 0, 0];
  const pr = ac.map((c, i) =>
    p
      .request({ type: "read", slide: id }, c.signal, 0)
      .then(() => "ok", (e) => e.name)
      .finally(() => settled[i]++),
  );
  await sleep(10); // two in flight, one queued
  ac[2].abort();
  // queued: rejected at once, without waiting for another reply
  assert.equal((await within(pr[2], 50)).ok, "AbortError");
  ac[0].abort();
  assert.equal((await within(pr[0], 200)).ok, "AbortError");
  made[0].release();
  assert.equal((await within(pr[1], 200)).ok, "ok");
  await sleep(20);
  assert.deepEqual(settled, [1, 1, 1]);
  p.dispose();
});

test("a reply that arrives after its read was cancelled rejects", async () => {
  const p = await pool(1);
  const { id } = await p.open({ url: "u" }, {});
  FakeWorker.holdReads = true;
  const ac = new AbortController();
  const r = p.request({ type: "read", slide: id }, ac.signal, 0).then(() => "ok", (e) => e.name);
  await sleep(10);
  // the worker answers before it sees the cancellation
  const held = [...made[0].hold.values()];
  made[0].hold.clear();
  ac.abort();
  for (const f of held) f();
  assert.equal((await within(r, 200)).ok, "AbortError");
  p.dispose();
});

test("a read in flight during a trap is answered by the restarted worker", async () => {
  const p = await pool(2);
  const { id } = await p.open({ url: "u" }, {});
  FakeWorker.holdReads = true;
  const r = p.request({ type: "read", slide: id }, undefined, 0);
  await sleep(10);
  FakeWorker.holdReads = false;
  made[0].trap();
  await p.stats(id); // the replacement must reopen this slide before answering
  const got = await within(r, 500);
  assert.equal(got.ok?.worker, 2);
  p.dispose();
});

test("reads routed to a restarting worker wait until it opened its slides again", async () => {
  const p = await pool(2);
  const { id } = await p.open({ url: "u" }, {});
  FakeWorker.openDelay = 40; // the restarted worker reopens slowly
  made[0].trap();
  const r = await within(Promise.all([0, 2, 4, 6].map((k) => p.request({ type: "read", slide: id }, undefined, k))), 1000);
  assert.ok(r.ok, JSON.stringify(r.err?.message));
  assert.ok(r.ok.every((v) => v.worker === 2));
  p.dispose();
});

test("a slide closed while a restarted worker opens it again is closed there too", async () => {
  const p = await pool(2);
  const { id } = await p.open({ url: "u" }, {});
  FakeWorker.openDelay = 40;
  made[0].trap();
  await sleep(10); // the new worker is opening the slide
  p.close(id);
  await sleep(80);
  assert.deepEqual([...made[2].slides], []);
  p.dispose();
});

test("a read cancelled while its worker restarts rejects at once with the signal's reason", async () => {
  const p = await pool(1);
  const { id } = await p.open({ url: "u" }, {});
  FakeWorker.holdReads = true;
  const ac = new AbortController();
  const r = p.request({ type: "read", slide: id }, ac.signal, 0);
  r.catch(() => {});
  await sleep(10);
  FakeWorker.openDelay = 5000;
  made[0].trap();
  await sleep(10);
  const why = new Error("gone");
  ac.abort(why);
  assert.equal((await within(r, 200)).err, why);
  p.dispose();
});

test("a trap in another worker during an open: the open settles", async () => {
  const p = await pool(2);
  await p.open({ url: "u1" }, {});
  for (const w of made) w.openDelay = 50;
  const opening = p.open({ url: "u2" }, {});
  await sleep(10); // worker 0 opening slide 2; worker 1 not sent yet
  made[1].trap();
  const got = await within(opening, 2000);
  assert.ok(!got.hung, "the open never settles");
  assert.ok(got.ok, `rejected: ${got.err?.message}`);
  // the slide reads on every worker, the restarted one included
  const reads = await within(Promise.all([0, 1, 2, 3].map((k) => p.request({ type: "read", slide: got.ok.id }, undefined, k))), 1000);
  assert.ok(reads.ok, reads.err?.message);
  p.dispose();
});

test("an open caught by a trap rejects when the caller aborts, and when the pool is disposed", async () => {
  for (const how of ["abort", "dispose"]) {
    const p = await pool(2);
    // the first open answers at 50 ms; every other open (the restarted worker's too) takes 300
    FakeWorker.openDelay = 300;
    made[0].openDelay = 50;
    made[1].openDelay = 300;
    const ac = new AbortController();
    const o = p.open({ url: "u" }, { signal: ac.signal }).then(() => "opened", (e) => `rejected ${e.name}`);
    await sleep(10);
    made[1].trap();
    // after the first open answered: the others' opens are under way
    await sleep(100);
    if (how === "abort") ac.abort();
    else p.dispose();
    const got = await within(o, 1000);
    assert.ok(!got.hung, `${how}: still pending`);
    if (how === "abort") assert.equal(got.ok, "rejected AbortError");
    if (how === "abort") p.dispose();
  }
});

test("an open pending in a stopped worker is failed by dispose", async () => {
  const p = await pool(2);
  for (const w of made) w.openDelay = 1000;
  const o = p.open({ url: "u" }, {});
  o.catch(() => {});
  await sleep(10);
  p.dispose();
  const got = await within(o, 500);
  assert.equal(got.err?.kind, "InvalidArgument");
  assert.equal(got.err?.message, "the engine is disposed");
});

test("a trap between two workers' opens: the restarted worker opens the slide too", async () => {
  const p = await pool(3);
  await p.open({ url: "u1" }, {});
  made[2].openDelay = 80; // the third worker opens slowly
  const opening = p.open({ url: "u2" }, {});
  await sleep(30); // workers 0 and 1 opened slide 2; worker 2 still opening
  made[1].trap();
  const s2 = await within(opening, 2000);
  assert.ok(s2.ok, s2.err?.message ?? "hung");
  await sleep(50);
  let failures = 0;
  await within(
    Promise.all(Array.from({ length: 30 }, (_, k) => p.request({ type: "read", slide: s2.ok.id }, undefined, k).catch(() => failures++))),
    1000,
  );
  assert.equal(failures, 0, "reads of the new slide fail on the restarted worker");
  p.dispose();
});

test("engine stats merge buckets before percentiles and preserve measured maxima", async () => {
  made = [];
  const engine = await createEngine({ workers: 3, workerUrl: "x" });
  const buckets = (i, n) => Array.from({ length: 122 }, (_, k) => (k === i ? n : 0));
  // 19 samples at 1.1 ms, one at 2.2 ms: p95 and p99 fall in different buckets.
  const snapshots = [10, 9, 1].map((count, i) => {
    const maxMs = i === 2 ? 2.2 : 1.1;
    return {
      pixels: { bytes: 100, peakBytes: 200 + i, idleBytes: 20 },
      pinnedSlideIds: 1,
      retainedSlideIds: i,
      reads: { reads: count, latency: { count, sumMs: count * maxMs, maxMs, buckets: buckets(i === 2 ? 45 : 41, count) } },
      store: i === 0 ? null : {
        requests: 3, peakInFlight: i, peakInFlightBytes: 3000 / i,
        sizes: { count: 3, sum: 3300, max: 1100, buckets: buckets(1, 3) },
      },
      disk: null,
    };
  });
  for (const w of made) w.stats = () => snapshots[w.n];
  const s = await engine.stats();
  const h = s.reads.latency;
  assert.deepEqual(s.pixels, { bytes: 300, peakBytes: 202, idleBytes: 60 });
  assert.equal(s.pinnedSlideIds, 3);
  assert.equal(s.retainedSlideIds, 3);
  assert.equal(s.reads.reads, 20);
  assert.equal(h.count, 20);
  assert.equal(h.buckets[41], 19);
  assert.equal(h.buckets[45], 1);
  assert.ok(Math.abs(h.meanMs - 1.155) < 1e-9);
  assert.ok(h.p50Ms < h.p90Ms && h.p90Ms < h.p95Ms && h.p95Ms < 1.32 && h.p99Ms > 2);
  assert.equal(h.maxMs, 2.2);
  assert.equal(s.store.sizes.buckets[1], 6);
  assert.equal(s.store.sizes.mean, 1100);
  assert.equal(s.store.sizes.max, 1100);
  assert.equal(s.store.sizes.p95, 1258);
  assert.equal(s.store.peakInFlight, 2);
  assert.equal(s.store.peakInFlightBytes, 3000);
  assert.equal(s.disk, null);
  snapshots.reverse();
  const reversed = (await engine.stats()).reads.latency;
  assert.deepEqual(reversed.buckets, h.buckets);
  for (const key of ["p50Ms", "p90Ms", "p95Ms", "p99Ms", "maxMs"]) assert.equal(reversed[key], h[key]);
  // Worker sums are already floating-point milliseconds.
  assert.ok(Math.abs(reversed.sumMs - h.sumMs) < 1e-9);
  engine.dispose();
});

test("slide stats sum every replica for only the requested open", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  const engine = await createEngine({ workers: 3, workerUrl: "x" });
  const a = await engine.open({ url: "http://h/s.svs" });
  const b = await engine.open({ url: "http://h/s.svs" });
  for (const w of made) {
    w.stats = (id) => ({ reads: id === 1 ? w.n : 0, readMs: 0.5, pixels: w.n * 128, failed: 1, cancelled: w.n });
  }
  const snapshot = await a.stats();
  assert.deepEqual(snapshot, { reads: 3, readMs: 1.5, pixels: 384, failed: 3, cancelled: 3 });
  snapshot.reads = 0;
  assert.equal((await a.stats()).reads, 3);
  assert.equal((await b.stats()).reads, 0);
  a.close();
  await assert.rejects(a.stats(), { kind: "InvalidArgument" });
  engine.dispose();
});

test("lamelle.js routes a read by its first tile, the same worker for every read in it", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  FakeWorker.holdReads = false;
  const engine = await createEngine({ workers: 4, workerUrl: "x" });
  const slide = await engine.open({ url: "http://h/s.svs" });
  const owners = new Map();
  for (let i = 0; i < 64; i++) {
    const col = i % 8;
    const row = Math.floor(i / 8);
    // two reads starting inside the same 256 x 256 tile
    for (const d of [0, 100]) {
      const v = await slide.read({ level: 0, location: [col * 256 + d, row * 256 + d], size: 300, as: "rgba" });
      const k = `${col},${row}`;
      if (owners.has(k)) assert.equal(owners.get(k), v.worker, `tile ${k}`);
      owners.set(k, v.worker);
    }
  }
  assert.ok(new Set(owners.values()).size >= 3, "tiles spread over the workers");
  engine.dispose();
});

test("store settings reach workers without overriding engine settings", async () => {
  made = [];
  await assert.rejects(createEngine({ diskCacheMiB: 0 }), { kind: "InvalidArgument" });
  await assert.rejects(createEngine({ store: { workers: 4 } }), { kind: "InvalidArgument" });
  const store = { diskCacheMiB: 0, maxRequests: 3, hedge: false, blockCacheMiB: 8 };
  const engine = await createEngine({ workers: 1, workerUrl: "x", store });
  for (const [key, value] of Object.entries(store)) assert.equal(made[0].options[key], value);
  engine.dispose();
});

test("every worker is told how many share the requests", async () => {
  for (const workers of [1, 4]) {
    made = [];
    const engine = await createEngine({ workers, workerUrl: "x", store: { maxRequests: 32 } });
    assert.equal(made.length, workers);
    for (const { options } of made) assert.deepEqual([options.workers, options.maxRequests], [workers, 32]);
    engine.dispose();
  }
});

test("what an open hands to the other workers is a part of the memory", async () => {
  for (const [workers, memoryMiB, seedMiB] of [[1, 4, 1], [2, 512, 64], [4, 4096, 128]]) {
    made = [];
    const engine = await createEngine({ workers, memoryMiB, workerUrl: "x" });
    for (const { options } of made) {
      assert.equal(options.seedMiB, seedMiB);
      assert.equal(options.requestTimeoutMs, 30000);
    }
    engine.dispose();
  }
});

test("Deep Zoom requires tile size and defaults to no overlap", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  FakeWorker.holdReads = false;
  const engine = await createEngine({ workers: 2, workerUrl: "x" });
  const slide = await engine.open({ url: "http://h/s.svs" });
  await assert.rejects(slide.deepZoom(), { kind: "InvalidArgument" });
  assert.throws(() => slide.tileSource(), { kind: "InvalidArgument" });
  const dz = await slide.deepZoom({ tileSize: 254 });
  assert.equal(dz.tileSize, 254);
  assert.equal(dz.overlap, 0);
  const t = await dz.tile(0, 0, 0, { as: "rgba" });
  assert.equal(t.msg.options.overlap, 0);
  const ts = slide.tileSource({ tileSize: 254 });
  assert.equal(ts.tileSize, 254);
  assert.equal(ts.tileOverlap, 0);
  assert.equal(slide.tileSource({ tileSize: 256, overlap: 1 }).tileOverlap, 1);
  for (const overlap of [-1, "1", 1.5, NaN, 2 ** 32, 1n]) {
    const message = "overlap must be a non-negative integer";
    await assert.rejects(slide.deepZoom({ tileSize: 254, overlap }), { kind: "InvalidArgument", message });
    assert.throws(() => slide.tileSource({ tileSize: 254, overlap }), { kind: "InvalidArgument", message });
  }
  engine.dispose();
});

test("read, readAssociated and thumbnail take the Rust and Python API's arguments", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  FakeWorker.holdReads = false;
  const engine = await createEngine({ workers: 4, workerUrl: "x" });
  const slide = await engine.open({ url: "http://h/s.svs" });
  for (const invalid of [
    { location: [0, 0], size: 8 },
    { level: 0, size: 8 },
    { level: 0, location: [0, 0] },
    { level: 0, location: [0, 0], locationLevel0: [0, 0], size: 8 },
    { level: 0, location: [0], size: 8 },
    { level: 0, location: [0, 0], size: [8, -1] },
    { level: 0, location: [0, 0], size: [8, 1.5] },
    { level: 0, location: [0, 0], size: [8, 2 ** 32] },
    { level: 0, location: [0, 0], size: 8, reduce: -1 },
    { level: 0, location: [0, 0], size: 8, reduce: 1.5 },
    { level: 0, location: [0, 0], size: 8, reduce: 256 },
  ]) await assert.rejects(slide.read(invalid), { kind: "InvalidArgument" });
  assert.equal((await slide.read({ level: 0, location: [0, 0], size: 8, as: "rgba" })).msg.reduce, 0);
  assert.equal((await slide.read({ level: 0, location: [0, 0], size: 8, reduce: 2, as: "rgba" })).msg.reduce, 2);
  // an empty read is empty pixels, as in Rust and Python; an ImageBitmap cannot be empty
  for (const size of [0, [8, 0], [0, 8]]) {
    const { msg } = await slide.read({ level: 0, location: [0, 0], size, as: "rgba" });
    assert.ok(msg.width === 0 || msg.height === 0);
    await assert.rejects(slide.read({ level: 0, location: [0, 0], size }), { kind: "InvalidArgument", message: /read with as: "rgba"/ });
  }
  // the arguments before location and size: rejected, never read as something else
  const xy = "x/y were replaced by location: [x, y]";
  const wh = "width/height were replaced by size: [width, height]";
  for (const [old, message] of [
    [{ level: 0, x: 1, y: 2, width: 8, height: 8 }, xy],
    [{ level: 0, location: [0, 0], size: 8, x: 5 }, xy],
    [{ level: 0, location: [0, 0], size: 8, y: undefined }, xy],
    [{ level: 0, location: [1, 2], width: 8, height: 8 }, wh],
    [{ level: 0, location: [0, 0], size: 8, height: 8 }, wh],
    [{ level: 1, location: [400, 200], size: 8, coords: "level0" }, "coords: 'level0' was replaced by locationLevel0"],
    [{ level: 0, location: [0, 0], size: 8, coords: "level" }, "coords was replaced by location (level pixels) or locationLevel0 (level-0 pixels)"],
  ]) {
    const p = slide.read(old);
    assert.ok(p instanceof Promise);
    await assert.rejects(p, { kind: "InvalidArgument", message });
  }
  // one origin given but not [x, y] of safe integers: named, not "supply exactly one"
  for (const bad of [[1.5, 0], [NaN, 0], [2 ** 53, 0], [0], [0, 0, 0], [1n, 2n], { x: 1, y: 2 }]) {
    await assert.rejects(slide.read({ level: 0, location: bad, size: 8 }), { kind: "InvalidArgument", message: "location must be two safe integers [x, y]" });
    await assert.rejects(slide.read({ level: 0, locationLevel0: bad, size: 8 }), { kind: "InvalidArgument", message: "locationLevel0 must be two safe integers [x, y]" });
  }
  await assert.rejects(slide.read({ level: 0, location: null, locationLevel0: null, size: 8 }), { message: "supply exactly one of location or locationLevel0 as [x, y]" });
  await assert.rejects(slide.read({ level: 0, size: 8 }), { message: "supply exactly one of location or locationLevel0 as [x, y]" });
  await assert.rejects(slide.read({ level: 0, location: [0, 0], locationLevel0: [0, 0], size: 8 }), { message: "supply exactly one of location or locationLevel0 as [x, y]" });
  const { msg } = await slide.read({ level: 0, location: [-3, 5], size: [8, 4] });
  assert.deepEqual([msg.x, msg.y, msg.width, msg.height, msg.as], [-3, 5, 8, 4, "bitmap"]);
  // the fake slide's one level has a downsample of 1: level-0 coordinates route as level ones
  for (let i = 0; i < 16; i++) {
    const location = [i * 256, 0];
    const a = await slide.read({ level: 0, location, size: 8, as: "gray16" });
    const b = await slide.read({ level: 0, locationLevel0: location, size: 8, as: "bgra" });
    assert.deepEqual([a.msg.width, a.msg.height], [8, 8]);
    assert.equal(a.worker, b.worker, `tile ${i}`);
    assert.equal(a.msg.coords, "level");
    assert.equal(b.msg.coords, "level0");
    assert.equal(b.msg.as, "bgra");
  }
  const t = await slide.thumbnail(300, 200, { as: "rgb" });
  assert.deepEqual([t.msg.maxWidth, t.msg.maxHeight, t.msg.as], [300, 200, "rgb"]);
  await assert.rejects(slide.thumbnail(300), { kind: "InvalidArgument" });
  await assert.rejects(slide.thumbnail(300, { as: "rgb" }), { kind: "InvalidArgument" });
  const label = await slide.readAssociated("label", { as: "gray" });
  assert.deepEqual([label.msg.name, label.msg.as], ["label", "gray"]);
  // iccProfile, as Python's icc_profile; icc stays as its deprecated name
  assert.equal((await slide.iccProfile()).msg.type, "icc");
  assert.equal((await slide.icc()).msg.type, "icc");
  engine.dispose();
});

test("lamelle.js spreads reads a power of two of tiles apart over the workers", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  FakeWorker.holdReads = false;
  const engine = await createEngine({ workers: 4, workerUrl: "x" });
  const slide = await engine.open({ url: "http://h/s.svs" });
  // a scan of 1024 x 1024 regions over 256 x 256 tiles: every 4th column and row
  const count = new Map();
  for (let row = 0; row < 8; row++) {
    for (let col = 0; col < 8; col++) {
      const v = await slide.read({ level: 0, location: [col * 1024, row * 1024], size: 1024, as: "rgba" });
      count.set(v.worker, (count.get(v.worker) ?? 0) + 1);
    }
  }
  assert.equal(count.size, 4, `every worker gets reads: ${[...count]}`);
  for (const [w, n] of count) assert.ok(n >= 8, `worker ${w} gets ${n} reads of 64`);
  engine.dispose();
});

// --- byte ranges shared between the workers (bytes.js, page_bytes.rs) ---

const F = "http://h/s.vms\n\"e\"";
const bytes = (start, end) => Uint8Array.from({ length: end - start }, (_, i) => (start + i) & 0xff);

test("a range another worker fetched is answered from the page, from the pieces that cover it", async () => {
  const p = await pool(2);
  const [a, b] = made;
  a.say({ type: "bytes-ask", req: 1, file: F, start: 0, end: 100 });
  assert.equal(a.answer(1), null, "nobody has it: the asker fetches it");
  a.say({ type: "bytes-give", file: F, start: 0, end: 100, bytes: bytes(0, 100) });
  a.say({ type: "bytes-ask", req: 2, file: F, start: 100, end: 200 });
  a.say({ type: "bytes-give", file: F, start: 100, end: 200, bytes: bytes(100, 200) });
  // another range, covered by two pieces fetched as other ranges
  b.say({ type: "bytes-ask", req: 3, file: F, start: 50, end: 150 });
  assert.deepEqual(b.answer(3), bytes(50, 150));
  // another file, or a range not covered: fetched by the asker
  b.say({ type: "bytes-ask", req: 4, file: "other", start: 50, end: 150 });
  b.say({ type: "bytes-ask", req: 5, file: F, start: 150, end: 250 });
  assert.equal(b.answer(4), null);
  assert.equal(b.answer(5), null);
  p.dispose();
});

test("an ask overlapping a range being fetched waits for it, then is answered", async () => {
  const p = await pool(2);
  const [a, b] = made;
  a.say({ type: "bytes-ask", req: 1, file: F, start: 0, end: 300 });
  b.say({ type: "bytes-ask", req: 2, file: F, start: 100, end: 200 });
  assert.equal(b.answer(2), undefined, "waits for the worker fetching it");
  a.say({ type: "bytes-give", file: F, start: 0, end: 300, bytes: bytes(0, 300) });
  assert.deepEqual(b.answer(2), bytes(100, 200));
  p.dispose();
});

test("a fetch released, cancelled or lost to a trap hands the range to the next asker", async () => {
  for (const how of ["release", "cancel", "trap"]) {
    const p = await pool(2);
    const [a, b] = made;
    a.say({ type: "bytes-ask", req: 1, file: F, start: 0, end: 100 });
    b.say({ type: "bytes-ask", req: 2, file: F, start: 0, end: 100 });
    assert.equal(b.answer(2), undefined, how);
    if (how === "release") a.say({ type: "bytes-release", file: F, start: 0, end: 100 });
    if (how === "cancel") a.say({ type: "bytes-cancel", req: 1, file: F });
    if (how === "trap") a.trap();
    assert.equal(b.answer(2), null, `${how}: the waiting worker fetches it`);
    p.dispose();
  }
});

test("a waiting ask cancelled is never answered; a give of the wrong length is not kept", async () => {
  const p = await pool(2);
  const [a, b] = made;
  a.say({ type: "bytes-ask", req: 1, file: F, start: 0, end: 100 });
  b.say({ type: "bytes-ask", req: 2, file: F, start: 0, end: 100 });
  b.say({ type: "bytes-cancel", req: 2, file: F });
  a.say({ type: "bytes-give", file: F, start: 0, end: 100, bytes: bytes(0, 99) });
  assert.equal(b.answer(2), undefined);
  b.say({ type: "bytes-ask", req: 3, file: F, start: 0, end: 100 });
  assert.equal(b.answer(3), null, "nothing kept from a short give");
  p.dispose();
});

test("the kept pieces stay within the budget, the least recently used out first", async () => {
  made = [];
  const p = new Pool({ workers: 2, workerUrl: "x", memoryMiB: 10 }); // 1 MiB of pieces
  await p.ready();
  const [a, b] = made;
  const half = 600 * 1024;
  for (const [req, start] of [[1, 0], [2, half]]) {
    a.say({ type: "bytes-ask", req, file: F, start, end: start + half });
    a.say({ type: "bytes-give", file: F, start, end: start + half, bytes: new Uint8Array(half) });
  }
  b.say({ type: "bytes-ask", req: 3, file: F, start: 0, end: 10 });
  b.say({ type: "bytes-ask", req: 4, file: F, start: half, end: half + 10 });
  assert.equal(b.answer(3), null, "the oldest piece went");
  assert.ok(b.answer(4) instanceof Uint8Array);
  p.dispose();
});

test("a file is forgotten once nothing of it is kept, being fetched or waited for", async () => {
  made = [];
  const p = new Pool({ workers: 2, workerUrl: "x", memoryMiB: 10 }); // 1 MiB of pieces
  await p.ready();
  const [a, b] = made;
  const known = () => [...p.files.keys()];
  const ask = (w, req, file) => w.say({ type: "bytes-ask", req, file, start: 0, end: 100 });
  const release = (w, file) => w.say({ type: "bytes-release", file, start: 0, end: 100 });
  // released, with another worker waiting for the range, which then fetches it
  ask(a, 1, "x");
  ask(b, 1, "x");
  release(a, "x");
  assert.deepEqual(known(), ["x"], "b fetches it");
  release(b, "x");
  assert.deepEqual(known(), []);
  // cancelled, and a late cancel of a file nobody asked for
  ask(a, 2, "x");
  a.say({ type: "bytes-cancel", req: 2, file: "x" });
  a.say({ type: "bytes-cancel", req: 9, file: "none" });
  assert.deepEqual(known(), []);
  // its last piece left for another file's
  const size = 600 * 1024;
  for (const file of ["x", "y"]) a.say({ type: "bytes-give", file, start: 0, end: size, bytes: new Uint8Array(size) });
  assert.deepEqual(known(), ["y"]);
  // emptied, but for a file being fetched
  ask(a, 3, "z");
  await p.clear();
  assert.deepEqual(known(), ["z"]);
  // its worker trapped
  a.trap();
  assert.deepEqual(known(), []);
  p.dispose();
});

test("a cancel drops only its worker's ask: another worker's ask of the same number is answered", async () => {
  const p = await pool(2);
  const [a, b] = made;
  // each worker numbers its own asks: both have an ask 7
  a.say({ type: "bytes-ask", req: 7, file: F, start: 0, end: 100 });
  b.say({ type: "bytes-ask", req: 7, file: F, start: 0, end: 100 });
  assert.equal(b.answer(7), undefined, "b waits for a");
  // a cancel of another file, then a's own: b's ask stays, and fetches once a dropped its fetch
  a.say({ type: "bytes-cancel", req: 7, file: "other" });
  assert.equal(b.answer(7), undefined);
  a.say({ type: "bytes-cancel", req: 7, file: F });
  assert.equal(b.answer(7), null, "b's ask is answered: it fetches the range");
  p.dispose();
});

test("a range with a gap between the pieces kept is not covered: the asker fetches it", async () => {
  const p = await pool(2);
  const [a, b] = made;
  for (const [req, start] of [[1, 0], [2, 200]]) {
    a.say({ type: "bytes-ask", req, file: F, start, end: start + 100 });
    a.say({ type: "bytes-give", file: F, start, end: start + 100, bytes: bytes(start, start + 100) });
  }
  b.say({ type: "bytes-ask", req: 3, file: F, start: 50, end: 250 });
  assert.equal(b.answer(3), null, "100..200 is in no piece");
  b.say({ type: "bytes-ask", req: 4, file: F, start: 210, end: 290 });
  assert.deepEqual(b.answer(4), bytes(210, 290));
  p.dispose();
});

test("an ask waits for another worker's fetch as long as a request may take, then fetches itself", async () => {
  made = [];
  const p = new Pool({ workers: 2, workerUrl: "x", requestTimeoutMs: 7000 });
  await p.ready();
  const [a, b] = made;
  assert.equal(a.options.requestTimeoutMs, 7000, "the wait is the workers' own deadline");
  mock.timers.enable({ apis: ["setTimeout"] });
  try {
    a.say({ type: "bytes-ask", req: 1, file: F, start: 0, end: 100 });
    b.say({ type: "bytes-ask", req: 1, file: F, start: 0, end: 100 });
    mock.timers.tick(6999);
    assert.equal(b.answer(1), undefined, "still waiting for a");
    mock.timers.tick(1);
    assert.equal(b.answer(1), null, "a never gave it: b fetches it");
  } finally {
    mock.timers.reset();
    p.dispose();
  }
});

test("two workers each asking a batch of the same two ranges do not wait for each other", async () => {
  const p = await pool(2);
  const [a, b] = made;
  // two batches of the same windows: a's batch [x, y] and b's batch [x, y], the page sees a.x, b.x, b.y, a.y;
  // a worker fetches only once every ask of its batch is answered (page_bytes.rs, join_all)
  const x = [0, 100];
  const y = [100, 200];
  const batch = { a: [[1, ...x], [2, ...y]], b: [[1, ...x], [2, ...y]] };
  const ask = (w, [req, start, end]) => w.say({ type: "bytes-ask", req, file: F, start, end });
  ask(a, batch.a[0]);
  ask(b, batch.b[0]);
  ask(b, batch.b[1]);
  ask(a, batch.a[1]);
  const given = new Set();
  for (let round = 0; round < 4; round++) {
    for (const [name, w] of [["a", a], ["b", b]]) {
      if (given.has(name) || !batch[name].every(([req]) => w.answer(req) !== undefined)) continue;
      given.add(name);
      for (const [req, start, end] of batch[name]) {
        if (w.answer(req) === null) w.say({ type: "bytes-give", file: F, start, end, bytes: bytes(start, end) });
      }
    }
  }
  // no timer ran: everything above is synchronous
  assert.deepEqual([...given].sort(), ["a", "b"], "both batches answered at once, without waiting for a timer");
  for (const [w, [req, start, end]] of [[a, batch.a[0]], [a, batch.a[1]], [b, batch.b[0]], [b, batch.b[1]]]) {
    const got = w.answer(req);
    assert.ok(got === null || got.length === end - start, `${req}: ${got}`);
  }
  p.dispose();
});

test("two slides open in one worker: their asks at once each get their own file's answer (bytes.js)", async () => {
  // the worker's module side: bytes.js in this process, wired to worker a
  let listener = null;
  globalThis.addEventListener = (type, f) => type === "message" && (listener = f);
  const { bytesAsk, bytesNext } = await import("../../js/bytes.js");
  const p = await pool(2);
  const [a, b] = made;
  globalThis.postMessage = (m) => a.say(m);
  a.module = (m) => listener?.({ data: m });
  const A = "http://h/a.tif\n\"e\"";
  const B = "http://h/b.tif\n\"e\"";
  // b is fetching 0..100 of A
  b.say({ type: "bytes-ask", req: 1, file: A, start: 0, end: 100 });
  // in a, slide 1 asks 0..100 of A (waits for b), slide 2 asks 0..100 of B (to fetch): both
  // numbered by the worker, as page_bytes.rs numbers them
  const one = bytesAsk(bytesNext(), A, 0, 100);
  const two = bytesAsk(bytesNext(), B, 0, 100);
  b.say({ type: "bytes-give", file: A, start: 0, end: 100, bytes: new Uint8Array(100).fill(0xaa) });
  const pending = sleep(200).then(() => "pending");
  assert.equal(await Promise.race([two, pending]), null, "slide 2 fetches B itself");
  assert.deepEqual(await Promise.race([one, pending]), new Uint8Array(100).fill(0xaa), "slide 1 gets A's bytes");
  delete globalThis.addEventListener;
  delete globalThis.postMessage;
  p.dispose();
});

test("Deep Zoom tiles are bitmap or rgba; any other format rejects before a worker sees it", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  FakeWorker.holdReads = false;
  const engine = await createEngine({ workers: 1, workerUrl: "x" });
  const slide = await engine.open({ url: "http://h/s.svs" });
  const dz = await slide.deepZoom({ tileSize: 254 });
  for (const as of ["rgb", "bgra", "gray", "gray16", "rgb16", "RGBA", "bitmapp", 0]) {
    const sent = made[0].reads;
    await assert.rejects(dz.tile(0, 0, 0, { as }), (e) => e.kind === "InvalidArgument" && /"bitmap" or "rgba"/.test(e.message), `as ${as}`);
    assert.equal(made[0].reads, sent);
  }
  for (const [as, want] of [[undefined, "bitmap"], [null, "bitmap"], ["bitmap", "bitmap"], ["rgba", "rgba"]]) {
    assert.equal((await dz.tile(0, 0, 0, { as })).msg.as, want, `as ${as}`);
  }
  assert.equal((await dz.tile(0, 0, 0)).msg.as, "bitmap");
  engine.dispose();
});

test("as: null reads an ImageBitmap, as when absent", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  FakeWorker.holdReads = false;
  const engine = await createEngine({ workers: 1, workerUrl: "x" });
  const slide = await engine.open({ url: "http://h/s.svs" });
  assert.equal((await slide.read({ level: 0, location: [0, 0], size: 8, as: null })).msg.as, "bitmap");
  assert.equal((await slide.readAssociated("label", { as: null })).msg.as, "bitmap");
  assert.equal((await slide.thumbnail(64, 64, { as: null })).msg.as, "bitmap");
  engine.dispose();
});

test("createEngine refuses workers, inFlight and memoryMiB out of range before starting a worker", async () => {
  for (const [options, message] of [
    [{ workers: 0 }, "workers must be a positive integer"],
    [{ workers: -1 }, "workers must be a positive integer"],
    [{ workers: 1.5 }, "workers must be a positive integer"],
    [{ workers: "2" }, "workers must be a positive integer"],
    [{ workers: NaN }, "workers must be a positive integer"],
    [{ inFlight: 0 }, "inFlight must be a positive integer"],
    [{ inFlight: 2.5 }, "inFlight must be a positive integer"],
    [{ inFlight: Infinity }, "inFlight must be a positive integer"],
    [{ memoryMiB: 0 }, "memoryMiB must be a positive number"],
    [{ memoryMiB: -512 }, "memoryMiB must be a positive number"],
    [{ memoryMiB: Infinity }, "memoryMiB must be a positive number"],
    [{ memoryMiB: "512" }, "memoryMiB must be a positive number"],
  ]) {
    made = [];
    await assert.rejects(createEngine({ workerUrl: "x", ...options }), { kind: "InvalidArgument", message }, JSON.stringify(options));
    assert.equal(made.length, 0, `no worker started for ${JSON.stringify(options)}`);
  }
  made = [];
  FakeWorker.openDelay = 5;
  const engine = await createEngine({ workers: 2, inFlight: 1, memoryMiB: 256.5, workerUrl: "x" });
  assert.equal(engine.workers, 2);
  engine.dispose();
});

test("createEngine stops its workers when one refuses its settings", async () => {
  made = [];
  FakeWorker.initError = { name: "LamelleError", kind: "InvalidArgument", message: "unknown logLevel: loud" };
  try {
    await assert.rejects(createEngine({ workers: 3, workerUrl: "x", logLevel: "loud" }), { kind: "InvalidArgument", message: "unknown logLevel: loud" });
  } finally {
    FakeWorker.initError = undefined;
  }
  assert.equal(made.length, 3);
  assert.ok(made.every((w) => w.terminated), "every worker terminated");
});

test("a worker that cannot start stops those started before it", async () => {
  made = [];
  FakeWorker.failAt = 2;
  try {
    await assert.rejects(createEngine({ workers: 4, workerUrl: "x" }), { name: "TypeError" });
  } finally {
    FakeWorker.failAt = undefined;
  }
  assert.equal(made.length, 2);
  assert.ok(made.every((w) => w.terminated), "every worker started is terminated");
});

test("null options are the defaults, unknown options and names are refused", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  const engine = await createEngine({ workers: null, inFlight: null, memoryMiB: null, store: null, workerUrl: "x" });
  assert.ok(engine.workers >= 1);
  await assert.rejects(createEngine({ worker: 2 }), { kind: "InvalidArgument", message: "unknown option: worker" });
  const slide = await engine.open({ url: "u" });
  await assert.rejects(slide.deepZoom({ tileSize: 254, tile: 1 }), { kind: "InvalidArgument", message: "unknown Deep Zoom option: tile" });
  await assert.rejects(slide.deepZoom({ tileSize: 254, resizeFilter: "cubic" }), { kind: "InvalidArgument" });
  await assert.rejects(slide.deepZoom({ tileSize: 254, tolerance: -1 }), { kind: "InvalidArgument" });
  const dz = await slide.deepZoom({ tileSize: 254, pixelFormat: "rgb" });
  assert.equal((await dz.tile(0, 0, 0, { as: "rgb" })).msg.as, "rgb");
  await assert.rejects(dz.tile(0, 0, 0, { as: "rgba" }), { kind: "InvalidArgument" });
  assert.equal((await dz.thumbnail(8, 8)).msg.type, "pyramidThumbnail");
  await assert.rejects(dz.thumbnail(8.5, 8), { kind: "InvalidArgument" });
  await assert.rejects(slide.thumbnail(8, 0), { kind: "InvalidArgument" });
  assert.equal(dz.composed(0), false);
  assert.throws(() => dz.composed(1), { kind: "OutOfRange" });
  engine.dispose();
});

test("bestLevel, tiles and the image of a window", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  const engine = await createEngine({ workers: 1, workerUrl: "x" });
  const slide = await engine.open({ url: "u" });
  slide.info.levels = [{ downsample: 1 }, { downsample: 4 }, { downsample: 16 }];
  assert.deepEqual([0.5, 1, 3.9, 4, 15, 16, 99].map((d) => slide.bestLevel(d)), [0, 0, 0, 1, 1, 2, 2]);
  assert.equal(slide.tiles(2), null);
  assert.throws(() => slide.tiles(3), { kind: "OutOfRange" });
  assert.throws(() => slide.tiles(0, { image: 1 }), { kind: "OutOfRange" });
  await assert.rejects(slide.read({ level: 0, locationLevel0: [0, 0], size: 8, image: 1 }), { kind: "OutOfRange" });
  await assert.rejects(slide.hasData({ level: 0, size: 8 }), { kind: "InvalidArgument" });
  engine.dispose();
});

test("calls after dispose say the engine is disposed", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  const engine = await createEngine({ workers: 2, workerUrl: "x" });
  const slide = await engine.open({ url: "u" });
  engine.dispose();
  const error = { kind: "InvalidArgument", message: "the engine is disposed" };
  await assert.rejects(slide.read({ level: 0, location: [0, 0], size: 8 }), error);
  await assert.rejects(slide.stats(), error);
  await assert.rejects(engine.open({ url: "u" }), error);
  await assert.rejects(engine.stats(), error);
  await assert.rejects(engine.clear(), error);
  slide.close();
  engine.dispose();
});

test("a message the browser cannot copy rejects, and leaves no place taken nor listener", async () => {
  const p = await pool(1, 1);
  const { id } = await p.open({ url: "u" }, {});
  const listeners = { added: 0, removed: 0 };
  const signal = {
    aborted: false,
    addEventListener: () => listeners.added++,
    removeEventListener: () => listeners.removed++,
  };
  // one read at a time: a place still taken would hold back every later read
  for (let i = 0; i < 3; i++) {
    const got = await within(p.request({ type: "read", slide: id, as: () => {} }, signal, 0), 200);
    assert.equal(got.err?.name, "DataCloneError");
  }
  const opened = await within(p.open({ url: () => {} }, { signal }), 200);
  assert.equal(opened.err?.name, "DataCloneError");
  assert.equal(listeners.added, listeners.removed, "a listener stays on the signal");
  await sleep(10); // the close that follows a failed open is answered
  assert.equal(p.direct.size, 0);
  assert.ok((await within(p.request({ type: "read", slide: id }, undefined, 0), 200)).ok, "the next read is answered");
  p.dispose();
});

test("a slide that does not open again is left out of the restarted worker only", async () => {
  const p = await pool(2);
  const good = await p.open({ url: "good" }, {});
  const bad = await p.open({ url: "bad" }, {});
  FakeWorker.badUrl = "bad";
  made[0].trap();
  await sleep(100);
  assert.equal(made.length, 3, "the worker is started again once");
  // every route of the other slide, on both workers
  const reads = await within(Promise.all([0, 1, 2, 3].map((k) => p.request({ type: "read", slide: good.id }, undefined, k))), 500);
  assert.deepEqual(reads.ok?.map((v) => v.worker), [2, 1, 2, 1]);
  // the slide is read by the worker that still has it open, and its stats are that worker's
  const others = await within(Promise.all([0, 1, undefined].map((k) => p.request({ type: "read", slide: bad.id }, undefined, k))), 500);
  assert.deepEqual(others.ok?.map((v) => v.worker), [1, 1, 1]);
  assert.equal((await p.stats(bad.id)).length, 1);
  // no worker has it open any more: its reads say why, the other slide's go on
  made[1].trap();
  await sleep(100);
  assert.equal(made.length, 4);
  const expired = { kind: "Storage", message: "bad expired" };
  await assert.rejects(p.request({ type: "read", slide: bad.id }, undefined, 0), expired);
  await assert.rejects(p.request({ type: "read", slide: bad.id }), expired);
  await assert.rejects(p.stats(bad.id), expired);
  assert.ok((await within(p.request({ type: "read", slide: good.id }, undefined, 1), 500)).ok);
  p.close(bad.id);
  assert.ok(p.workers.every((w) => w.unopened.size === 0), "nothing kept of a closed slide");
  p.dispose();
});

test("an open and a dispose in the same tick: the open says the engine is disposed", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  const engine = await createEngine({ workers: 2, workerUrl: "x" });
  const opening = engine.open({ url: "u" });
  engine.dispose();
  await assert.rejects(opening, { kind: "InvalidArgument", message: "the engine is disposed" });
});

test("null and undefined settings reach the workers as the defaults", async () => {
  made = [];
  const plain = await createEngine({ workers: 2, memoryMiB: 512, workerUrl: "x" });
  const { options } = made[0];
  plain.dispose();
  for (const none of [null, undefined]) {
    made = [];
    const store = { diskCacheMiB: none, blockCacheMiB: none, maxRequests: none, hedge: none };
    const engine = await createEngine({ workers: 2, memoryMiB: 512, workerUrl: "x", tileCacheMiB: none, inFlight: none, store });
    assert.deepEqual(made[0].options, options, `${none}`);
    assert.equal(store.diskCacheMiB, none, "the caller's object is left as it is");
    engine.dispose();
  }
});

test("null is the default of the optional arguments of read, hasData, tiles and deepZoom", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  FakeWorker.holdReads = false;
  const engine = await createEngine({ workers: 1, workerUrl: "x" });
  const slide = await engine.open({ url: "u" });
  const window = { level: 0, location: [0, 0], size: 8, reduce: null, image: null };
  for (const { msg } of [await slide.read(window), await slide.hasData(window)]) {
    assert.deepEqual([msg.reduce, msg.image], [0, 0]);
  }
  const level0 = { level: 0, location: null, locationLevel0: [4, 8], size: 8 };
  for (const { msg } of [await slide.read(level0), await slide.hasData(level0)]) assert.deepEqual([msg.x, msg.y], [4, 8]);
  assert.equal(slide.tiles(0, { image: null }), null);
  const nulls = {
    overlap: null, limitBounds: null, composedLevels: null, reducedDecode: null,
    levelSelection: null, tolerance: null, resizeFilter: null, pixelFormat: null,
  };
  const defaults = await (await slide.deepZoom({ tileSize: 254 })).tile(0, 0, 0);
  const given = await (await slide.deepZoom({ tileSize: 254, ...nulls })).tile(0, 0, 0);
  assert.deepEqual(given.msg.options, defaults.msg.options);
  assert.equal(slide.tileSource({ tileSize: 254, ...nulls }).tileOverlap, 0);
  await assert.rejects(slide.deepZoom({ tileSize: null }), { kind: "InvalidArgument", message: "tileSize must be a positive integer" });
  engine.dispose();
});

/** A job of OpenSeadragon 4 and 5 (`ImageJob`): `start` replaces `abort`, and a job that times
 *  out is finished without telling the tile source. */
class ImageJob {
  constructor(source, src) {
    Object.assign(this, { source, src, data: null, userData: {}, errorMsg: null, finished: [] });
  }
  start() {
    this.abort = () => this.source.downloadTileAbort(this);
    this.source.downloadTileStart(this);
  }
  timeOut() {
    this.finish(null, null, "Image load exceeded timeout");
  }
  finish(data, request, errorMessage) {
    this.data = data;
    this.errorMsg = errorMessage;
    this.finished.push(data ?? errorMessage);
  }
}

test("the tile source cancels an aborted OpenSeadragon job, and finishes a job once", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  const engine = await createEngine({ workers: 1, workerUrl: "x" });
  const slide = await engine.open({ url: "u" });
  const source = slide.tileSource({ tileSize: 254 });
  const src = source.getTileUrl(0, 0, 0);
  // tiles held by the worker, answered when the test says
  const [w] = made;
  const held = [];
  const cancelled = [];
  const post = w.postMessage.bind(w);
  w.postMessage = (m) => {
    if (m.type === "cancel") {
      cancelled.push(m.target);
      w.say({ id: m.target, error: { name: "AbortError", message: "aborted" } });
    } else if (m.type === "tile") held.push(m.id);
    else post(m);
  };
  let closed = 0;
  const bitmap = () => ({ close: () => closed++ });

  const done = new ImageJob(source, src);
  done.start();
  await sleep(10);
  const drawn = bitmap();
  w.say({ id: held.shift(), result: drawn });
  await sleep(0);
  assert.deepEqual([done.finished, closed], [[drawn], 0]);

  const aborted = new ImageJob(source, src);
  aborted.start();
  await sleep(10);
  aborted.abort();
  await sleep(0);
  assert.deepEqual(cancelled, [held.shift()], "the worker is told");
  assert.deepEqual(aborted.finished, [], "OpenSeadragon expects no finish of an aborted job");

  const late = new ImageJob(source, src);
  late.start();
  await sleep(10);
  late.timeOut();
  w.say({ id: held.shift(), result: bitmap() });
  await sleep(0);
  assert.deepEqual([late.finished, closed], [["Image load exceeded timeout"], 1], "the late tile is freed");

  // `tileRetryMax`: the same job started again after its timeout
  const retried = new ImageJob(source, src);
  retried.start();
  await sleep(10);
  retried.timeOut();
  retried.start();
  await sleep(10);
  assert.equal(cancelled.at(-1), held.shift(), "the read of the first try is cancelled");
  const second = bitmap();
  w.say({ id: held.shift(), result: second });
  await sleep(0);
  assert.deepEqual(retried.finished, ["Image load exceeded timeout", second]);
  engine.dispose();
});

test("createEngine refuses values of a wrong type, naming the option, before starting a worker", async () => {
  const whole = ["maxRegionMiB", "tileCacheMiB", "metadataCacheMiB", "deepZoomCacheMiB"];
  const wholeStore = ["diskCacheMiB", "blockCacheMiB", "requestTimeoutMs", "maxRetries", "maxRequests", "maxBlockKiB", "readaheadMiB"];
  const notWhole = ["2048", NaN, -1, 1.5, Infinity, true, {}, 1n];
  const cases = [
    ...whole.flatMap((key) => notWhole.map((v) => [{ [key]: v }, `${key} must be a non-negative integer`])),
    ...wholeStore.flatMap((key) => notWhole.map((v) => [{ store: { [key]: v } }, `store.${key} must be a non-negative integer`])),
    ...["no", 0, 1, {}].map((hedge) => [{ store: { hedge } }, "store.hedge must be true or false"]),
    [{ logLevel: 3 }, "logLevel must be a string"],
    ...["webp", 3, ["webp"], { "example.webp": 3 }].map((zarrCodecs) => [{ zarrCodecs }, "zarrCodecs must be an object of strings"]),
    [{ workerUrl: 3 }, "workerUrl must be a string or a URL"],
    [{ store: 5 }, "store must be an object"],
    [{ store: { toString: 1 } }, "unknown store option: toString"],
    [{ toString: 1 }, "unknown option: toString"],
  ];
  for (const [options, message] of cases) {
    made = [];
    await assert.rejects(createEngine({ workerUrl: "x", ...options }), { name: "LamelleError", kind: "InvalidArgument", message });
    assert.equal(made.length, 0, `no worker started: ${message}`);
  }
  made = [];
  const store = { diskCacheMiB: 0, blockCacheMiB: 1, requestTimeoutMs: 1, maxRetries: 0, maxRequests: 1, maxBlockKiB: 0, readaheadMiB: 0, hedge: true };
  const engine = await createEngine({ workers: 1, workerUrl: new URL("http://h/w.js"), logLevel: "off", tileCacheMiB: 0, zarrCodecs: { "example.webp": "webp" }, store });
  assert.deepEqual(made[0].options.zarrCodecs, { "example.webp": "webp" });
  for (const [key, value] of Object.entries(store)) assert.equal(made[0].options[key], value);
  engine.dispose();
});

test("every call refuses an option it does not know", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  FakeWorker.holdReads = false;
  const engine = await createEngine({ workers: 1, workerUrl: "x" });
  const slide = await engine.open({ url: "u" });
  const dz = await slide.deepZoom({ tileSize: 254 });
  const window = { level: 0, location: [0, 0], size: 8 };
  const calls = {
    open: (o) => engine.open({ url: "u" }, o),
    read: (o) => slide.read({ ...window, ...o }),
    hasData: (o) => slide.hasData({ ...window, ...o }),
    readAssociated: (o) => slide.readAssociated("label", o),
    thumbnail: (o) => slide.thumbnail(8, 8, o),
    dataRegions: (o) => slide.dataRegions(0, o),
    iccProfile: (o) => slide.iccProfile(o),
    icc: (o) => slide.icc(o),
    deepZoom: (o) => slide.deepZoom({ tileSize: 254 }, o),
    tile: (o) => dz.tile(0, 0, 0, o),
    tileRegion: (o) => dz.tileRegion(0, 0, 0, o),
    pyramidThumbnail: (o) => dz.thumbnail(8, 8, o),
  };
  for (const [name, call] of Object.entries(calls)) {
    for (const value of [1, null, undefined]) {
      const p = call({ sginal: value });
      assert.ok(p instanceof Promise, name);
      await assert.rejects(p, { name: "LamelleError", kind: "InvalidArgument", message: "unknown option: sginal" }, name);
    }
  }
  assert.throws(() => slide.tiles(0, { imgae: 1 }), { kind: "InvalidArgument", message: "unknown option: imgae" });
  await assert.rejects(slide.hasData({ ...window, as: "rgba" }), { kind: "InvalidArgument", message: "unknown option: as" });
  engine.dispose();
});

test("a call cancelled with a signal rejects with the signal's reason", async () => {
  const p = await pool(1);
  const { id } = await p.open({ url: "u" }, {});
  FakeWorker.holdReads = true;
  const reason = new Error("the view moved");
  const read = (signal) => p.request({ type: "read", slide: id }, signal, 0);
  const calls = [new AbortController(), new AbortController(), new AbortController(), new AbortController()];
  // two in flight, one queued, and an open under way
  const running = calls.slice(0, 3).map((c) => read(c.signal));
  made[0].openDelay = 200;
  running.push(p.open({ url: "v" }, { signal: calls[3].signal }));
  for (const call of running) call.catch(() => {}); // awaited below, one by one
  await sleep(10);
  for (const c of calls) c.abort(reason);
  for (const call of running) assert.equal((await within(call, 500)).err, reason);
  // already aborted
  assert.equal((await within(read(calls[0].signal), 50)).err, reason);
  assert.equal((await within(p.open({ url: "v" }, { signal: calls[0].signal }), 50)).err, reason);
  assert.equal((await within(read(AbortSignal.timeout(10)), 500)).err?.name, "TimeoutError");
  p.dispose();
});

test("dispose rejects the reads running and queued as later calls, and those cancelled with their reason", async () => {
  const p = await pool(1);
  const { id } = await p.open({ url: "u" }, {});
  FakeWorker.holdReads = true;
  const cancelled = new AbortController();
  const reads = [cancelled.signal, undefined, undefined].map((signal) => p.request({ type: "read", slide: id }, signal, 0));
  await sleep(10); // two in flight, one queued
  cancelled.abort();
  p.dispose();
  assert.equal((await within(reads[0], 50)).err, cancelled.signal.reason);
  for (const read of reads.slice(1)) {
    const { err } = await within(read, 50);
    assert.deepEqual([err?.kind, err?.message], ["InvalidArgument", "the engine is disposed"]);
  }
});

test("the tiles of two tile sources have different URLs", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  FakeWorker.holdReads = false;
  const engine = await createEngine({ workers: 1, workerUrl: "x" });
  const one = await engine.open({ url: "u1" });
  const two = await engine.open({ url: "u2" });
  // OpenSeadragon keeps the tiles of a viewer's images in one cache, by URL
  const sources = [
    one.tileSource({ tileSize: 254 }),
    two.tileSource({ tileSize: 254 }),
    one.tileSource({ tileSize: 512 }),
    (await one.deepZoom({ tileSize: 254, reducedDecode: true })).tileSource(),
  ];
  assert.equal(new Set(sources.map((s) => s.getTileUrl(0, 0, 0))).size, sources.length);
  // each one still reads the tile its URL names
  const sent = [];
  const post = made[0].postMessage.bind(made[0]);
  made[0].postMessage = (m) => {
    if (m.type === "tile") sent.push([m.slide, m.level, m.col, m.row, m.options.tileSize]);
    post(m);
  };
  for (const source of sources) new ImageJob(source, source.getTileUrl(3, 4, 5)).start();
  await sleep(50);
  assert.deepEqual(sent.sort(), [[1, 3, 4, 5, 254], [1, 3, 4, 5, 254], [1, 3, 4, 5, 512], [2, 3, 4, 5, 254]]);
  engine.dispose();
});

test("an OpenSeadragon job running or started after dispose is finished with an error", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  const engine = await createEngine({ workers: 1, workerUrl: "x" });
  const slide = await engine.open({ url: "u" });
  const source = (await slide.deepZoom({ tileSize: 254 })).tileSource();
  const running = new ImageJob(source, source.getTileUrl(0, 0, 0));
  running.start();
  engine.dispose();
  const later = new ImageJob(source, source.getTileUrl(0, 0, 0));
  later.start();
  await sleep(10);
  assert.deepEqual(running.finished, ["the engine is disposed"]);
  assert.deepEqual(later.finished, ["the engine is disposed"]);
});

test("a source with a key its form does not have is refused before a worker sees it", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  const engine = await createEngine({ workers: 1, workerUrl: "x" });
  const file = new File(["x"], "s.svs");
  const cases = [
    [{ url: "u", headers: {} }, "source { url }: unknown key: headers"],
    [{ url: "u", name: undefined }, "source { url }: unknown key: name"],
    [{ manifest: { "s.svs": "u" }, paht: "s.svs" }, "source { manifest, path }: unknown key: paht"],
    [{ manifest: { "s.svs": { url: "u", etag: "e" } } }, "manifest: s.svs: unknown key: etag"],
    [{ manifest: { "s.svs": { href: "u" } } }, "manifest: s.svs: not a URL nor { url }"],
    [{ files: [file], name: "s.svs" }, "source { files, path }: unknown key: name"],
    [{ files: [{ file, name: "s.svs" }] }, "files: unknown key: name"],
    [{ blob: file, path: "s.svs" }, "source { blob, name }: unknown key: path"],
    [{ bytes: new Uint8Array(1), name: "s.svs", path: "s.svs" }, "source { name, bytes }: unknown key: path"],
    [{ bytes: "II*", name: "s.svs" }, "source { name, bytes }: bytes must be a Uint8Array"],
    [{ uri: "u" }, "source: { url }, { manifest, path }, { files, path }, { blob, name } or { name, bytes }"],
    [undefined, "source: { url }, { manifest, path }, { files, path }, { blob, name } or { name, bytes }"],
  ];
  const sent = [];
  const post = made[0].postMessage.bind(made[0]);
  made[0].postMessage = (m) => {
    if (m.type === "open") sent.push(m.source);
    post(m);
  };
  for (const [source, message] of cases) {
    await assert.rejects(engine.open(source), { name: "LamelleError", kind: "InvalidArgument", message }, message);
  }
  assert.equal(sent.length, 0);
  // every form, as the workers get it
  for (const source of [
    { url: "http://h/s.svs" },
    { manifest: { "s.svs": "http://h/s.svs", "t.svs": { url: "http://h/t.svs" } }, path: "s.svs" },
    { files: [file, { file, path: "d/s.svs" }], path: null },
    { files: { length: 1, 0: file } }, // a FileList
    { blob: file, name: "t.svs" },
  ]) await engine.open(source);
  assert.deepEqual(sent, [
    { url: "http://h/s.svs" },
    { manifest: { "s.svs": "http://h/s.svs", "t.svs": "http://h/t.svs" }, path: "s.svs" },
    { files: [file, { file, path: "d/s.svs" }], path: null },
    { files: [file], path: undefined },
    { blob: file, name: "t.svs" },
  ]);
  engine.dispose();
});

test("a File with properties of the page's own opens", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  const engine = await createEngine({ workers: 1, workerUrl: "x" });
  // as a drop zone gives it
  const file = Object.assign(new File(["x"], "s.svs"), { path: "./s.svs", preview: "blob:1" });
  assert.ok(await engine.open({ files: [file] }));
  engine.dispose();
});

test("bytes reach the workers as one Blob they share", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  const engine = await createEngine({ workers: 2, workerUrl: "x" });
  const sent = [];
  for (const w of made) {
    const post = w.postMessage.bind(w);
    w.postMessage = (m) => {
      if (m.type === "open") sent.push(m.source);
      post(m);
    };
  }
  // a view of a larger buffer: its own bytes only
  await engine.open({ name: "s.svs", bytes: new Uint8Array([9, 1, 2, 3, 9]).subarray(1, 4) });
  assert.equal(sent.length, 2);
  assert.ok(sent[0].blob instanceof Blob);
  assert.equal(sent[1].blob, sent[0].blob);
  assert.equal(sent[0].name, "s.svs");
  assert.deepEqual([...new Uint8Array(await sent[0].blob.arrayBuffer())], [1, 2, 3]);
  engine.dispose();
});

/** A slide on 2 workers of 2 reads each, whose streams hold 8 windows at most. */
async function streamed(memoryMiB) {
  made = [];
  FakeWorker.openDelay = 5;
  FakeWorker.holdReads = false;
  FakeWorker.closed = 0;
  FakeWorker.answered = 0;
  const engine = await createEngine({ workers: 2, inFlight: 2, memoryMiB, workerUrl: "x" });
  const slide = await engine.open({ url: "u" });
  const windows = (n, size = 8) => Array.from({ length: n }, (_, i) => ({ level: 0, location: [(i % 16) * 256, (i >> 4) * 256], size }));
  return { engine, slide, windows };
}
const held = () => made.reduce((n, w) => n + w.hold.size, 0);
const sent = () => made.reduce((n, w) => n + w.reads, 0);
const answered = () => FakeWorker.answered;

/** Waits until `count()` is `n`, on a machine as slow as it may be, and sees that it stays there. */
async function settles(count, n, what) {
  for (const end = Date.now() + 10000; count() !== n && Date.now() < end; ) await sleep(1);
  await sleep(20);
  assert.equal(count(), n, what);
}

for (const order of [undefined, null, "unordered", "ordered"]) {
  test(`readStream gives each request once (order: ${order})`, async () => {
    const { engine, slide, windows } = await streamed();
    const list = windows(50);
    list[7] = { level: 0, location: [0, 0], size: -1 };
    list[20] = { ...list[20], as: "rgb" };
    list[30] = null;
    list[31] = 5;
    list[40] = { ...list[40], as: undefined, signal: undefined };
    const got = [];
    for await (const read of slide.readStream(list, { order, as: "rgba" })) got.push(read);
    const places = got.map((read) => read.index);
    if (order === "ordered") assert.deepEqual(places, list.map((_, i) => i));
    assert.deepEqual([...places].sort((a, b) => a - b), list.map((_, i) => i));
    for (const { index, request, image, error } of got) {
      assert.equal(request, list[index]);
      if ([7, 20, 30, 31].includes(index)) {
        assert.deepEqual([image, error.kind], [undefined, "InvalidArgument"], `${index}`);
      } else {
        assert.equal(error, undefined);
        assert.deepEqual([image.msg.x, image.msg.y, image.msg.as], [...request.location, "rgba"]);
      }
    }
    engine.dispose();
  });
}

test("readStream starts at the first next, reads a few at once, and stops when nobody asks", async () => {
  const { engine, slide, windows } = await streamed();
  const reads = slide.readStream(windows(100), { order: "ordered" });
  await sleep(20);
  assert.equal(sent(), 0);
  assert.equal((await reads.next()).value.index, 0);
  await settles(sent, 8, "the windows held, and no more");
  assert.equal((await reads.next()).value.index, 1);
  await settles(sent, 9);
  // images too large for the memory of a stream: one at a time
  const large = slide.readStream(windows(100, 60000));
  void large.next();
  await settles(sent, 9 + 1);
  await large.return();
  // what an image counts for does not follow a request that the caller changes
  const list = [...windows(3, 60000), ...windows(97)];
  const before = sent();
  const changed = slide.readStream(list, { order: "ordered" });
  const first = changed.next();
  for (let i = 0; i < 3; i++) list[i].size = 8;
  await first;
  for (let i = 0; i < 3; i++) await changed.next();
  await settles(() => sent() - before, 3 + 8);
  await changed.return();
  engine.dispose();
});

// one window more than there are workers while they fit in the 256 MiB of the engine, others in a quarter
for (const [size, expected] of [[4000, 3], [3000, 3], [2000, 4], [1000, 8], [7000, 1]]) {
  test(`readStream holds ${expected} images of ${size} x ${size} pixels`, async () => {
    const { engine, slide, windows } = await streamed(256);
    const reads = slide.readStream(windows(100, size), { order: "ordered" });
    void reads.next();
    await settles(sent, expected);
    await reads.return();
    engine.dispose();
  });
}

test("the loop over a stream may read the same slide", async () => {
  const { engine, slide, windows } = await streamed();
  let n = 0;
  for await (const { index, request } of slide.readStream(windows(20), { as: "rgba" })) {
    const { msg } = await slide.read({ ...request, as: "rgba" });
    assert.equal(msg.x, (index % 16) * 256);
    n++;
  }
  assert.equal(n, 20);
  engine.dispose();
});

test("return cancels a stream: a waiting next ends, its reads are cancelled, its images closed", async () => {
  const { engine, slide, windows } = await streamed();
  FakeWorker.holdReads = true;
  const reads = slide.readStream(windows(100));
  const waiting = [reads.next(), reads.next()];
  await settles(held, 4);
  assert.deepEqual(await reads.return("v"), { done: true, value: "v" });
  for (const next of [...waiting, reads.next()]) assert.deepEqual(await next, { done: true, value: undefined });
  await settles(held, 0, "the workers were told");
  FakeWorker.holdReads = false;
  assert.ok((await within(slide.read(windows(1)[0]), 200)).ok, "every place is free again");
  // an image read and not given is closed; the one given is the caller's
  const known = answered();
  const ordered = slide.readStream(windows(100), { order: "ordered" });
  assert.equal((await ordered.next()).value.index, 0);
  await settles(() => answered() - known, 8);
  assert.equal(FakeWorker.closed, 0);
  await ordered.return();
  assert.equal(FakeWorker.closed, 7);
  // leaving a loop does it
  const before = sent();
  for await (const read of slide.readStream(windows(100))) if (read) break;
  await settles(() => Math.max(sent() - before, 8), 8);
  engine.dispose();
});

test("a stream cancelled with its signal rejects with its reason", async () => {
  const { engine, slide, windows } = await streamed();
  FakeWorker.holdReads = true;
  const abort = new AbortController();
  const reads = slide.readStream(windows(20), { signal: abort.signal });
  const waiting = reads.next();
  const why = new Error("enough");
  abort.abort(why);
  assert.equal((await within(waiting, 200)).err, why);
  assert.equal((await within(reads.next(), 200)).err, why);
  await settles(held, 0);
  const late = slide.readStream(windows(1), { signal: abort.signal });
  assert.equal((await within(late.next(), 200)).err, why);
  engine.dispose();
});

test("a stream that ended stays at its end when its signal aborts later", async () => {
  const { engine, slide, windows } = await streamed();
  const abort = new AbortController();
  const ended = slide.readStream(windows(2), { signal: abort.signal });
  for await (const read of ended) assert.equal(read.error, undefined);
  const returned = slide.readStream(windows(20), { signal: abort.signal });
  await returned.next();
  await returned.return();
  abort.abort(new Error("late"));
  for (const reads of [ended, returned]) assert.deepEqual(await reads.next(), { done: true, value: undefined });
  engine.dispose();
});

test("readStream refuses bad options, and an empty list ends at once", async () => {
  const { engine, slide } = await streamed();
  for (const call of [
    () => slide.readStream([], { order: "sorted" }),
    () => slide.readStream([], { orders: "ordered" }),
    () => slide.readStream([], { as: "png" }),
    () => slide.readStream(undefined),
    () => slide.readStream({ level: 0 }),
  ]) {
    assert.throws(call, { kind: "InvalidArgument" });
  }
  assert.deepEqual(await slide.readStream([]).next(), { done: true, value: undefined });
  engine.dispose();
});

test("a negative index is OutOfRange in every call, and one that is not an integer InvalidArgument", async () => {
  made = [];
  FakeWorker.openDelay = 5;
  FakeWorker.holdReads = false;
  const engine = await createEngine({ workers: 1, workerUrl: "x" });
  const slide = await engine.open({ url: "u" });
  const dz = await slide.deepZoom({ tileSize: 254 });
  const window = { level: 0, location: [0, 0], size: 8 };
  const calls = {
    "read level": async (i) => slide.read({ ...window, level: i }),
    "read image": async (i) => slide.read({ ...window, image: i }),
    "hasData level": async (i) => slide.hasData({ ...window, level: i }),
    "hasData image": async (i) => slide.hasData({ ...window, image: i }),
    "tiles level": async (i) => slide.tiles(i),
    "tiles image": async (i) => slide.tiles(0, { image: i }),
    "dataRegions level": async (i) => slide.dataRegions(i),
    "dataRegions image": async (i) => slide.dataRegions(0, { image: i }),
    "composed level": async (i) => dz.composed(i),
    "tile level": async (i) => dz.tile(i, 0, 0),
    "tile col": async (i) => dz.tile(0, i, 0),
    "tile row": async (i) => dz.tile(0, 0, i),
    "tileRegion level": async (i) => dz.tileRegion(i, 0, 0),
    "tileRegion col": async (i) => dz.tileRegion(0, i, 0),
    "tileRegion row": async (i) => dz.tileRegion(0, 0, i),
  };
  for (const [name, call] of Object.entries(calls)) {
    const what = name.split(" ")[1];
    assert.deepEqual(
      [(await within(call(-1), 200)).err?.kind, (await within(call(-1), 200)).err?.message],
      ["OutOfRange", `${what} -1 is out of range: it is negative`],
      name,
    );
    for (const value of [0.5, NaN, "0"]) {
      const { err } = await within(call(value), 200);
      assert.deepEqual([err?.kind, err?.message], ["InvalidArgument", `${what} must be an integer`], `${name} ${value}`);
    }
  }
  engine.dispose();
});
