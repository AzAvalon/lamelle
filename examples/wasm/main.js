// A whole-slide viewer that reads the slide in the browser: lamelle compiled to WebAssembly
// (lamelle.js: an engine of a few Web Workers), OpenSeadragon draws the Deep Zoom tiles of the
// slide's tile source. The slide never leaves the machine (or, opened by URL, is read with range
// requests).

import { createEngine } from "./pkg/lamelle.js";

const $ = (id) => document.getElementById(id);
// `?composed=1`: small levels made from the finer ones in blocks (slides of one level). Each
// worker then decodes the whole slide once, and needs room for its large tiles (a CZI tile is
// 15 MB decoded): the most memory then. Otherwise lamelle.js's defaults (workers and memory from
// the device's cores and memory).
const COMPOSED = new URLSearchParams(location.search).get("composed") === "1";
const engine = await createEngine(COMPOSED ? { memoryMiB: 2048 } : {});
let viewer = null;
let slide = null;

function status(text, isError = false) {
  $("status").textContent = text;
  $("status").classList.toggle("error", isError);
}

/** An ImageBitmap in a new canvas (the bitmap closed). */
function canvasOf(image) {
  const canvas = document.createElement("canvas");
  canvas.width = image.width;
  canvas.height = image.height;
  canvas.getContext("2d").drawImage(image, 0, 0);
  image.close();
  return canvas;
}

function showInfo(s) {
  const info = s.info;
  const p = info.properties;
  const l0 = info.levels[0];
  const mpp = info.mpp ? `${info.mpp[0].toFixed(4)} µm/px` : "unknown";
  const rows = [
    ["Format", `${info.flavor} (${info.container})`],
    ["Size", `${l0.width.toLocaleString()} × ${l0.height.toLocaleString()} px`],
    ["Resolution", mpp],
    ["Objective", info.objectivePower ? `${info.objectivePower}×` : "unknown"],
    ["Levels", info.levels.map((l) => `${l.width}×${l.height}`).join(", ")],
    ["Workers", String(engine.workers)],
  ];
  $("info").replaceChildren(
    ...rows.flatMap(([k, v]) => {
      const dt = document.createElement("dt");
      const dd = document.createElement("dd");
      dt.textContent = k;
      dd.textContent = v;
      return [dt, dd];
    }),
  );
  const props = Object.entries(p);
  $("properties-count").textContent = `(${props.length})`;
  $("properties").replaceChildren(
    ...props.map(([k, v]) => {
      const tr = document.createElement("tr");
      for (const text of [k, v]) {
        const td = document.createElement("td");
        td.textContent = text.length > 200 ? `${text.slice(0, 200)}…` : text;
        tr.append(td);
      }
      return tr;
    }),
  );
  $("associated").replaceChildren();
  for (const { name } of info.associated) {
    s.readAssociated(name).then(
      (image) => {
        const fig = document.createElement("figure");
        const cap = document.createElement("figcaption");
        cap.textContent = `${name} (${image.width}×${image.height})`;
        fig.append(canvasOf(image), cap);
        $("associated").append(fig);
      },
      (err) => console.warn(`associated image ${name}:`, err.message),
    );
  }
}

async function open(request, label) {
  status(`Opening ${label}…`);
  const start = performance.now();
  try {
    const opened = await engine.open(request);
    slide?.close();
    slide = opened;
    showInfo(slide);
    viewer?.destroy();
    viewer = OpenSeadragon({
      id: "viewer",
      prefixUrl: "https://cdn.jsdelivr.net/npm/openseadragon@4.1.1/build/openseadragon/images/",
      tileSources: slide.tileSource({ tileSize: 254, composedLevels: COMPOSED }),
      showNavigator: true,
      maxZoomPixelRatio: 2,
      imageLoaderLimit: engine.workers * 2,
      timeout: 120000,
    });
    document.body.classList.add("open");
    const ms = Math.round(performance.now() - start);
    status(`${label}: ${slide.info.flavor}, opened in ${ms} ms`);
  } catch (err) {
    status(`${label}: ${err.message}`, true);
  }
}

/** `files`: `File`s (their `webkitRelativePath` or name), or `{ file, path }` of a dropped folder. */
function openFiles(files) {
  if (files.length === 0) return;
  const first = files[0].file ?? files[0];
  const label = files.length === 1 ? first.name : `${files.length} files`;
  open({ files, path: $("path").value.trim() || null }, label);
}

/** The files of dropped items, folders walked: `{ file, path }` with paths relative to the drop. */
async function droppedFiles(dataTransfer) {
  // the entries now: a DataTransfer is emptied once the handler yields
  const entries = [...dataTransfer.items].map((i) => i.webkitGetAsEntry?.()).filter(Boolean);
  if (entries.length === 0) return [...dataTransfer.files];
  const out = [];
  const walk = async (entry) => {
    if (entry.isFile) {
      const file = await new Promise((resolve, reject) => entry.file(resolve, reject));
      out.push({ file, path: entry.fullPath.replace(/^\//, "") });
    } else if (entry.isDirectory) {
      const reader = entry.createReader();
      // a directory is read in batches, until an empty one
      for (;;) {
        const batch = await new Promise((resolve, reject) => reader.readEntries(resolve, reject));
        if (batch.length === 0) break;
        await Promise.all(batch.map(walk));
      }
    }
  };
  await Promise.all(entries.map(walk));
  return out;
}

/**
 * A slide of several files over HTTP, from a manifest (JSON): `{ "path": "s.mrxs", "files":
 * { "s.mrxs": url, "s/Index.dat": { "url": url }, ... } }`, or the `files` object
 * alone. URLs are relative to the manifest's.
 */
async function openManifest(manifestUrl) {
  status(`Reading ${manifestUrl}…`);
  try {
    const res = await fetch(manifestUrl);
    if (!res.ok) throw new Error(`HTTP ${res.status}`);
    const json = await res.json();
    const files = json.files ?? json;
    const manifest = {};
    for (const [p, v] of Object.entries(files)) {
      const entry = typeof v === "string" ? { url: v } : { ...v };
      entry.url = new URL(entry.url, res.url).href;
      manifest[p] = entry;
    }
    await open({ manifest, path: json.path ?? ($("path").value.trim() || null) }, manifestUrl);
  } catch (err) {
    status(`${manifestUrl}: ${err.message}`, true);
  }
}

function openLocation(url) {
  const href = new URL(url, location.href).href;
  if (new URL(href).pathname.endsWith(".json")) openManifest(href);
  // shown without the query: a presigned URL's query holds its credentials
  else open({ url: href }, url.split("?")[0]);
}

$("files").addEventListener("change", (e) => openFiles([...e.target.files]));
$("folder").addEventListener("change", (e) => openFiles([...e.target.files]));
$("url-form").addEventListener("submit", (e) => {
  e.preventDefault();
  const url = $("url").value.trim();
  if (url) openLocation(url);
});
document.addEventListener("dragover", (e) => e.preventDefault());
document.addEventListener("drop", (e) => {
  e.preventDefault();
  droppedFiles(e.dataTransfer).then(openFiles, (err) => status(err.message, true));
});
setInterval(() => {
  engine.stats().then((st) => {
    const t = st.tiles;
    if (t) $("tiles").textContent = `tile cache: ${t.hits ?? 0} hits, ${t.misses ?? 0} misses`;
  });
}, 1000);

// `?url=` opens a slide at once (a `.json` URL: a manifest of its files), and lets a test drive
// the page
// `?url=` takes the rest of the address: a presigned URL's own `&` stays in it.
// Encoded (https%3A...) or pasted raw, both work. `#url=` too (never sent to the server).
function urlFromAddress() {
  const m = /[?&#]url=(.*)$/s.exec(location.search + location.hash);
  if (!m) return null;
  const v = m[1];
  return /^[a-z][a-z0-9+.-]*%3A/i.test(v) ? decodeURIComponent(v) : v;
}
const fromQuery = urlFromAddress();
if (fromQuery) openLocation(fromQuery);
