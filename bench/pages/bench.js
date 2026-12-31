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

// where a run was made: the machines of the selector, the default one first
export const MACHINES = { github: "GitHub runners", aws: "AWS" };

// the conditions of the runs of each machine, as the pages show them (BENCH.md, "How we benchmark")
const SETUP = {
  github: [
    ["Machine", "GitHub's Arm runner, ubuntu-26.04-arm: 4 cores. A shared machine: compare the libraries inside one run, not two runs."],
    ["Local files", "On the runner's own disk. We do not choose its speed."],
    ["S3", "The bucket is on Cloudflare R2, reached over the internet: the link counts as much as lamelle. Releases only."],
    ["Reads at once, local files", "viewer 48 (8 users, 6 each), random 16, scans as many as threads."],
    ["Reads at once, S3", "viewer 48, random and scans 32. Releases up to 0.3.0: random 16, scans as many as threads. Do not compare the two."],
    ["Numbers", "The median of 3 repetitions, each in its own process."],
  ],
  aws: [
    ["Machine", "EC2 m6a.2xlarge: AMD EPYC 7R13, 4 cores (8 vCPU), 32 GiB of memory (26 GiB for the benchmark), used by one benchmark at a time. Each slide is read by every library on the same machine."],
    ["Disk", "EBS gp3 volume of 90 GiB with 6,000 IOPS and 500 MB/s. It holds the slides and lamelle's disk cache. The machine itself sustains 312.5 MB/s with EBS, and more only in bursts."],
    ["S3", "The bucket is in the same AWS region as the machine. The network of the machine: 3.125 Gbit/s, up to 12.5 in bursts."],
    ["Reads at once, local files", "viewer 48 (8 users, 6 each), random 16, scans as many as threads."],
    ["Reads at once, S3", "viewer 48, random and scans 32, for every version."],
    ["Slides", "28: the OpenSlide test slides of each format, synthetic slides for VMU (no public sample exists), and public or synthetic slides for the formats OpenSlide does not read."],
    ["Versions", "OpenSlide 4.0.1. fastslide 0.8.7, built from its release tag, for 0.3.0, 0.4.0, 0.4.1 and the two runs before 0.4.0; 0.8.6 for the other runs. 0.4.1 was measured at d2c2cbf, the code of the release. 9047c8f is the code of 0.4.0 before OME-Zarr was added; reads of SVS and NDPI files in memory took the same time after it. a781fe5 is older: it has neither the last changes to how iSyntax slides are read from S3, nor the light tiles shared between cores, nor lamelle-j2k 0.2.1."],
    ["Numbers", "0.4.0 and 0.4.1: the median of 6 rounds, each in its own process. 0.3.0 and a781fe5: the median of 6 rounds or more, each in its own process. 9047c8f: the median of 3 rounds, and of 9 on S3 for NDPI, Philips, DICOM and OME-TIFF. 0.1.0, 0.2.0 and 195372f: the median of 3 repetitions."],
    ["Comparing versions", "0.4.0 and 0.4.1 were measured in one run, on the same machines. 0.3.0 and a781fe5 were measured in one run, on the same machines, with functions and branches aligned in the build. 9047c8f was measured a day later, and 0.4.0 and 0.4.1 three days later, with the same build flags, on other machines of the same type. 0.1.0, 0.2.0 and 195372f were measured before, with 3 repetitions and without the alignment flag. Small differences between two runs say little, and some scans on S3 go at one of two speeds from one round to the next, in every version. The largest case is NDPI, scan 224 px, 4 threads, S3, warm: about 4,000 or 9,000 tiles/s. The median of 9047c8f fell on the low speed there; over 24 rounds, 0.3.0 and 9047c8f have the same average."],
    ["BIF", "0.4.0, 0.4.1, 9047c8f and a781fe5 place the slide's image tiles differently (a fix for the seams between them), so pixels differ from 0.3.0 and levels are a few pixels narrower or taller. In the viewer, random and 512 px scans, some reads on the right or bottom edge therefore have another size, most by less than 50 pixels and a few by up to 187 (under 0.25 % of all pixels read). The 224 px scan makes identical reads."],
  ],
};
const SAME = [
  ["Libraries", "The same tile cache (1 GiB) and the same number of threads for each. 1 thread runs on 1 core, 4 threads on 4 cores. OpenSlide and fastslide read local files only."],
  ["Cold", "Local files: the slide is dropped from the system's page cache, so nearly every byte comes from the disk. S3: the first pass, with an empty disk cache."],
  ["Warm", "Local files: the slide is in the page cache, so the disk is not read. S3: the second pass; with the disk cache, it finds there what the first pass fetched, and those files are still in the page cache, so the disk is not read. The tile caches are emptied before each pass."],
];

/** Shows the conditions of the runs of `machine` in `box`. */
export function showSetup(box, machine) {
  const line = ([name, what]) => el("tr", {}, el("th", { scope: "row" }, name), el("td", {}, what));
  box.replaceChildren(
    el("h2", {}, `Test conditions: ${MACHINES[machine]}`),
    el("table", {}, el("tbody", {}, ...[...SETUP[machine], ...SAME].map(line))),
    el("p", { class: "muted" }, "More in ", el("a", { href: "https://github.com/AzAvalon/lamelle/blob/develop/BENCH.md#how-we-benchmark" }, "BENCH.md"), "."),
  );
}

/** The runs of a machine in one line, oldest first: develop and the releases, each commit once. */
export function timeline(index, machine) {
  const runs = new Map();
  for (const e of index.filter((e) => (e.machine ?? "github") === machine))
    if (!runs.has(e.file) || tagOf(e)) runs.set(e.file, e);
  return [...runs.values()].sort((a, b) => Date.parse(a.date) - Date.parse(b.date));
}

/** The tag of a run of a release, "" for another commit. */
export const tagOf = (entry) => (entry.ref === "develop" ? "" : entry.ref);

/** Whether the run is of a release: a name that starts with "pre-" is of a commit before one. */
export const isRelease = (entry) => tagOf(entry) !== "" && !tagOf(entry).startsWith("pre-");

/** The stored runs, oldest first: {sha, ref, date, message, run, file, machine}. */
export const loadIndex = () => getJSON(`${DATA}index.json`);

/** What names a run in the address: its commit, or its commit and `-aws`. */
export const idOf = (entry) => entry.file.replace(/^runs\/|\.json$/g, "");

const runs = new Map();
/** One run: {commit, run, meta, rows, verify}; fetched once. */
export function loadRun(entry) {
  if (!runs.has(entry.file)) runs.set(entry.file, getJSON(`${DATA}${entry.file}`).then(expand));
  return runs.get(entry.file);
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

// how the charts show a metric: as measured, or against OpenSlide on the local file
export const SCALES = { values: "values", openslide: "× OpenSlide" };

/** The title of the vertical axis. */
export const axisOf = (metric, scale) => (scale === "openslide" ? "times better than OpenSlide" : METRICS[metric][0]);

/** What a chart shows of `row`; `base`: the row of OpenSlide it is compared with. Null when either was
 *  not measured. */
export function shown(metric, scale, row, base) {
  const value = row?.status === "ok" ? row[metric] : undefined;
  if (scale !== "openslide") return value ?? null;
  return advantage(metric, value, base?.status === "ok" ? base[metric] : undefined);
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
