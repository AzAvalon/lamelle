// Shared by index.html and commit.html: the runs of bench.yml's compare mode, on develop and on each
// release (data/index.json, data/runs/<commit>.json, written by bench/ci/pages.py) and the metrics of
// lamelle-bench's summary rows.

// The metrics the pages show, in this order: [label, direction] (+1 higher is better, -1 lower
// is better). Every other number of the records stays in summary.json and in the job summary.
// Open time is left out on purpose: a viewer or a tiling job opens a slide once, and the
// reads that follow are what a user waits for (bench/README.md).
export const METRICS = {
  tiles_per_s: ["tiles/s", +1],
  lat_p95_ms: ["latency p95 (ms)", -1],
  lat_p99_ms: ["latency p99 (ms)", -1],
  rss_peak_mib: ["peak memory (MiB)", -1],
};

// The backends, in legend order, each with its fixed colour (a variable of bench.css, the only
// place colours are set): {id, label, lib, storage, variant, colour}.
export const SERIES = [
  { id: "lamelle-fs", label: "lamelle, local file", lib: "lamelle", storage: "fs", variant: "plain", colour: "--lamelle-fs" },
  { id: "lamelle-s3", label: "lamelle, S3", lib: "lamelle", storage: "bucket", variant: "plain", colour: "--lamelle-s3" },
  { id: "lamelle-s3dc", label: "lamelle, S3 + disk cache", lib: "lamelle", storage: "bucket", variant: "dc", colour: "--lamelle-s3dc" },
  { id: "openslide", label: "OpenSlide", lib: "openslide", storage: "fs", variant: "plain", colour: "--openslide" },
  { id: "fastslide", label: "fastslide", lib: "fastslide", storage: "fs", variant: "plain", colour: "--fastslide" },
];

/** The series of a row (lib, storage, variant), or undefined. */
export const seriesOf = (row) =>
  SERIES.find((s) => s.lib === row.lib && s.storage === row.storage && s.variant === (row.variant || "plain"));

/** The colour of a series, from bench.css. */
export const colour = (s) => getComputedStyle(document.documentElement).getPropertyValue(s.colour).trim();

/** The legend: a key per series of `series` (fixed order kept). */
export function legend(series) {
  return SERIES.filter((s) => series.includes(s)).map((s) =>
    el("span", { class: "key" }, el("i", { style: `background: var(${s.colour})` }), s.label));
}

// what identifies a measurement, as lamelle-bench's report (lib first)
export const KEY = ["lib", "slide", "scenario", "storage", "variant", "threads", "pass"];

// where the runs are: data/ (the site), or ?data=<dir>/ for a result set kept in the repository
// (?data=../results/0.1.0/, with `python3 -m http.server` run at the repository root)
export const DATA = new URLSearchParams(location.search).get("data") ?? "data/";

async function getJSON(path) {
  const r = await fetch(path, { cache: "no-cache" });
  if (!r.ok) throw new Error(`${path}: HTTP ${r.status}`);
  return r.json();
}

/** The stored runs, oldest first: {sha, ref, date, message, run, file}. */
export const loadIndex = () => getJSON(`${DATA}index.json`);

const runs = new Map();
/** One run: {commit, run, meta, rows, verify}; fetched once. */
export function loadRun(entry) {
  if (!runs.has(entry.sha)) runs.set(entry.sha, getJSON(`${DATA}${entry.file}`).then(expand));
  return runs.get(entry.sha);
}

/** A run stored as columns + values as rows of objects; null values left out. */
function expand(run) {
  if (run.rows || !run.columns) return run;
  const rows = run.values.map((v) => {
    const row = { status: "ok" };
    run.columns.forEach((c, i) => {
      if (v[i] !== null) row[c] = v[i];
    });
    return row;
  });
  return { ...run, rows };
}

/** The value of `key` in a row as text ("" when absent): what the filters compare. */
export const text = (row, key) => String(row[key] ?? "");

/** Distinct values of `key` in `rows` ("" when absent), numbers in numeric order. */
export function distinct(rows, key) {
  const vals = [...new Set(rows.map((r) => r[key] ?? ""))];
  return vals.sort((a, b) => (typeof a === "number" && typeof b === "number" ? a - b : String(a).localeCompare(String(b))));
}

/** Replaces the options of a <select>, keeping its value when it is still one of them. */
export function setOptions(select, values, labels = {}) {
  const keep = select.value;
  select.replaceChildren(
    ...values.map((v) => {
      const o = document.createElement("option");
      o.value = String(v);
      o.textContent = labels[v] ?? String(v);
      return o;
    }),
  );
  if (values.map(String).includes(keep)) select.value = keep;
}

export function fmt(v) {
  if (v === null || v === undefined || Number.isNaN(v)) return "–";
  if (Math.abs(v) >= 100) return v.toFixed(0);
  if (Math.abs(v) >= 10) return v.toFixed(1);
  return v.toFixed(2);
}

/** How many times better lamelle is than another library on `metric` (> 1: lamelle better). */
export function advantage(metric, ours, theirs) {
  const dir = METRICS[metric]?.[1] ?? 0;
  if (!dir || !ours || !theirs) return null;
  return dir > 0 ? ours / theirs : theirs / ours;
}

export const short = (sha) => sha.slice(0, 7);

export function el(tag, attrs = {}, ...children) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs)) {
    if (k === "class") e.className = v;
    else if (k.startsWith("on")) e.addEventListener(k.slice(2), v);
    else e.setAttribute(k, v);
  }
  e.append(...children);
  return e;
}
