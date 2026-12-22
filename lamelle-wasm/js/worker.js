// One engine of lamelle (its own WebAssembly memory, caches and store) in a Web Worker, with the
// slides the page opened. Every read is asynchronous (`fetch`, `Blob.arrayBuffer`): a worker
// serves several requests at once, each awaiting its bytes. Decoding runs here, never on the
// page's thread; lamelle.js starts a few of these and spreads the reads over them.
// Private: started by pool.js, next to the module (`make wasm-build`).
import initWasm, { DeepZoom, Engine } from "./lamelle_wasm.js";

let ready = null;
let engine = null;
/** Open slides by the page's id. */
const slides = new Map();
/** The Deep Zoom pyramids of each open slide by the page's id, by their options (made on their
 *  first use here: a restarted worker makes them again). */
const pyramids = new Map();
/** Requests running, by id: their AbortController (`cancel`). */
const running = new Map();

/** The module's format of `as`: a bitmap is made of RGBA. */
const formatOf = (as) => (as === "bitmap" ? "rgba" : as);

/** RGB samples as opaque RGBA (`ImageData` takes no other). */
function rgba(rgb) {
  const out = new Uint8ClampedArray((rgb.length / 3) * 4).fill(255);
  for (let i = 0, o = 0; i < rgb.length; i += 3, o += 4) {
    out[o] = rgb[i];
    out[o + 1] = rgb[i + 1];
    out[o + 2] = rgb[i + 2];
  }
  return out;
}

/** Pixels as asked: an ImageBitmap (`"bitmap"`), or the samples (`Uint8ClampedArray`, or
 *  `Uint16Array` for the 16-bit formats). */
async function image(img, as) {
  if (as === "bitmap") {
    // a Deep Zoom pyramid of RGB: every other bitmap is read as RGBA
    const data = img.data.length === img.width * img.height * 3 ? rgba(img.data) : img.data;
    const bitmap = await createImageBitmap(new ImageData(data, img.width, img.height));
    return { result: bitmap, transfer: [bitmap] };
  }
  return { result: { width: img.width, height: img.height, data: img.data }, transfer: [img.data.buffer] };
}

function opened(id) {
  const s = slides.get(id);
  if (!s) throw Object.assign(new Error(`no slide ${id} open`), { name: "LamelleError", kind: "InvalidArgument" });
  return s;
}

/** The Deep Zoom pyramid of slide `id` with `options` (every field set and validated by
 *  lamelle.js, in one order), made here on first use. */
function pyramid(id, options) {
  const slide = opened(id);
  const key = JSON.stringify(options);
  let mine = pyramids.get(id);
  if (!mine) pyramids.set(id, (mine = new Map()));
  let dz = mine.get(key);
  if (!dz) mine.set(key, (dz = new DeepZoom(slide, options)));
  return dz;
}

/** Frees slide `id` and its pyramids. */
function forget(id) {
  for (const dz of pyramids.get(id)?.values() ?? []) dz.free();
  pyramids.delete(id);
  slides.get(id)?.free();
  slides.delete(id);
}

const handlers = {
  init({ options, shared }) {
    ready = initWasm().then(() => {
      engine = new Engine(options ?? {});
      for (const { key, bytes } of shared ?? []) engine.share(key, bytes);
    });
    return ready.then(() => ({ result: true }));
  },
  async open({ slide: id, source, seed, keepSeed }, signal) {
    forget(id);
    const slide = await engine.open(source, { signal, seed, keepSeed: !!keepSeed });
    if (signal.aborted) {
      // cancelled once open: not kept (the page closes it everywhere)
      slide.free();
      throw Object.assign(new Error("aborted"), { name: "AbortError" });
    }
    slides.set(id, slide);
    const result = slide.info();
    // the stored tile grids: `tiles`, and the page routes reads by them
    result.grids = slide.grids();
    if (!keepSeed) return { result };
    // what the open fetched: the other workers open from it, without a request
    result.seed = slide.seed();
    return { result, transfer: result.seed ? result.seed.pieces.map((p) => p.bytes.buffer) : [] };
  },
  stats({ slide }) {
    return { result: (slide === undefined ? engine : opened(slide)).stats() };
  },
  clear() {
    engine.clear();
    return { result: true };
  },
  close({ slide: id }) {
    forget(id);
    return { result: true };
  },
  async read({ slide: id, level, x, y, width, height, as, coords, reduce, image: n }, signal) {
    return image(await opened(id).read(level, x, y, width, height, formatOf(as), coords, reduce, n, signal), as);
  },
  async has({ slide: id, level, x, y, width, height, coords, reduce, image: n }, signal) {
    return { result: await opened(id).hasData(level, x, y, width, height, coords, reduce, n, signal) };
  },
  deepzoom({ slide: id, options }) {
    const dz = pyramid(id, options);
    return { result: { levels: dz.levels(), tiles: dz.tiles(), routes: dz.routes(), composed: dz.composed() } };
  },
  tileRegion({ slide: id, options, level, col, row }) {
    return { result: pyramid(id, options).tileRegion(level, col, row) };
  },
  async pyramidThumbnail({ slide: id, options, maxWidth, maxHeight, as }, signal) {
    return image(await pyramid(id, options).thumbnail(maxWidth, maxHeight, signal), as);
  },
  async tile({ slide: id, options, level, col, row, as }, signal) {
    return image(await pyramid(id, options).tile(level, col, row, signal), as);
  },
  async thumbnail({ slide: id, maxWidth, maxHeight, as }, signal) {
    return image(await opened(id).thumbnail(maxWidth, maxHeight, formatOf(as), signal), as);
  },
  async associated({ slide: id, name, as }, signal) {
    return image(await opened(id).readAssociated(name, formatOf(as), signal), as);
  },
  async regions({ slide: id, level, image: n }, signal) {
    return { result: await opened(id).dataRegions(level, n, signal) };
  },
  async icc({ slide: id }, signal) {
    const b = await opened(id).icc(signal);
    return { result: b, transfer: b ? [b.buffer] : [] };
  },
};

onmessage = async (e) => {
  const { id, type } = e.data;
  // parsed state another worker built (pool.js)
  if (type === "shared-put") {
    await ready;
    engine.share(e.data.key, e.data.bytes);
    return;
  }
  // the page's answers to the module's asks for bytes: its own listener takes them (bytes.js)
  if (type === "bytes-answer") return;
  if (type === "cancel") {
    running.get(e.data.target)?.abort();
    return;
  }
  const abort = new AbortController();
  running.set(id, abort);
  try {
    if (type !== "init") await ready;
    const { result, transfer = [] } = await handlers[type](e.data, abort.signal);
    postMessage({ id, result }, transfer);
  } catch (err) {
    // a WebAssembly trap (a panic) leaves the module unusable: the page restarts the worker
    const fatal = err instanceof WebAssembly.RuntimeError;
    const panic = fatal ? (globalThis.lamellePanic ?? null) : null;
    postMessage({
      id,
      error: {
        name: err?.name ?? "Error",
        kind: err?.kind ?? (fatal ? "Panic" : "Other"),
        message: panic ?? String(err?.message ?? err),
        fatal,
      },
    });
  } finally {
    running.delete(id);
  }
};
