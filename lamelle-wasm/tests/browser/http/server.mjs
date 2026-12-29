// Static files for the HTTP tests of the binding (index.html): GET with Range (206) and an
// ETag, If-Match (412) and If-None-Match (304), like a bucket; HEAD refused (as a URL presigned for GET does).
//   node server.mjs <site> <results> <port>    / -> <site>/index.html; /pkg/ -> the module;
//   /data/ -> the fixtures (fixtures.py)
// The page reads the requests under /data/ (`GET /log`, one line each: method, path, range)
// and empties that list (`POST /log/clear`), to count them.
// Test files: /data/hedge.tif holds the next large request after `GET /hedge?hold`: a held one is
// never answered, the second request of its range is. `/hedge` says how many were held, and how
// many of those got that second request while they still waited; `POST /hedge` starts again.
// /data/flaky.tif
// answers 503 to the first request of each range (retries); /data/endless.tif answers its
// first byte, then any range with a body that does not end (a hostile server); /data/silent.tif
// never answers; /data/noetag.tif has no ETag; /data/q/s.tif?f=a|b is data/q/a|b.tif (two files
// at one path told apart by a query, one size and one ETag).
import fs from "node:fs";
import http from "node:http";
import path from "node:path";

const [root, , port] = process.argv.slice(2);
/** The binding's hedging warm-up and its class of large ranges (hedge.rs). */
const hedgeRs = fs.readFileSync(new URL("../../../src/binding/hedge.rs", import.meta.url), "utf8");
const constant = (name) => {
  // a number, or a power of two written `1 << n`
  const m = new RegExp(`const ${name}: \\w+ = (?:1 << )?(\\d+);`).exec(hedgeRs);
  if (!m) throw new Error(`no ${name} in hedge.rs`);
  return m[0].includes("<<") ? 2 ** Number(m[1]) : Number(m[1]);
};
const SAMPLES = constant("SAMPLES");
const LARGE = constant("LARGE");
const LARGE_END = constant("LARGE_END");
const BUDGET = constant("BUDGET");
/** The answers of the first requests of a range from 1 to 4 MiB, ms: far above those of the next
 *  ones on a slow machine too, so that the binding sends few second requests but for held ones. */
const WARM_UP_MS = 250;
/** What happened to hedge.tif: its large requests, those held, those of them that got a second
 *  request; whether the next one is to be held; the open requests by range. */
const noHedge = () => ({ large: 0, held: 0, twinned: 0, holdNext: false, open: new Map() });
let hedge = noHedge();
const log = [];
const flakyRanges = new Set();
const types = { ".html": "text/html", ".js": "text/javascript", ".mjs": "text/javascript", ".wasm": "application/wasm", ".json": "application/json" };

http
  .createServer((req, res) => {
    const url = new URL(req.url, "http://x");
    const u = decodeURIComponent(url.pathname);
    if (u === "/log") {
      if (req.method === "POST") log.length = 0;
      res.writeHead(200, { "Content-Type": "application/json", "Cache-Control": "no-store" });
      return res.end(JSON.stringify(log));
    }
    if (u === "/hedge") {
      if (req.method === "POST") hedge = noHedge();
      if (url.searchParams.has("hold")) hedge.holdNext = true;
      res.writeHead(200, { "Content-Type": "application/json", "Cache-Control": "no-store" });
      return res.end(JSON.stringify({ held: hedge.held, twinned: hedge.twinned, budget: BUDGET }));
    }
    // files named by a query: /data/q/s.tif?f=a is data/q/a.tif
    const named = u === "/data/q/s.tif" ? url.searchParams.get("f") : null;
    const rel = named === "a" || named === "b" ? `/data/q/${named}.tif` : u === "/" ? "/index.html" : u;
    const file = path.resolve(root, "." + rel);
    if (!file.startsWith(path.resolve(root) + path.sep)) {
      res.writeHead(403);
      return res.end();
    }
    if (u.startsWith("/data/")) {
      const cond = req.headers["if-none-match"] ? " if-none-match" : "";
      log.push(`${req.method} ${u}${url.search} ${req.headers.range || ""}${cond}`.trim());
    }
    if (req.method === "HEAD") {
      res.writeHead(403);
      return res.end();
    }
    if (u === "/data/flaky.tif" && !flakyRanges.has(req.headers.range)) {
      flakyRanges.add(req.headers.range);
      res.writeHead(503);
      return res.end();
    }
    // images whose folder, or whose zarr.json, is refused; the other is a page or is missing
    // (as a presigned S3 URL, whose query signs one file, refuses what is below a missing slide)
    if (["/data/page.zarr", "/data/refused.zarr/zarr.json", "/data/none.svs/zarr.json"].includes(u)) {
      res.writeHead(403);
      return res.end();
    }
    if (u === "/data/page.zarr/zarr.json") return serve(req, res, path.resolve(root, "index.html"));
    if (u === "/data/silent.tif") return;
    if (u === "/data/endless.tif" && req.headers.range && req.headers.range !== "bytes=0-0") {
      return endless(req, res);
    }
    if (u !== "/data/hedge.tif") return serve(req, res, file);
    const wait = hedgeWait(req.headers.range, res);
    if (wait !== null) setTimeout(() => serve(req, res, file), wait);
  })
  .listen(Number(port), "127.0.0.1", () => console.log(`listening on ${port}`));

/** How long this request of hedge.tif (its `range` header) waits for its answer, ms; null: it is
 *  held. The first large requests are answered after `WARM_UP_MS`, as hedging needs SAMPLES
 *  latencies of their class; none is held before a few more were answered. */
function hedgeWait(range, res) {
  const h = hedge;
  const first = h.open.get(range);
  if (first) {
    if (first.held) h.twinned += 1;
    first.held = false;
    return 0;
  }
  const m = /^bytes=(\d+)-(\d+)$/.exec(range || "");
  const len = m ? Number(m[2]) - Number(m[1]) + 1 : 0;
  if (len < LARGE || len >= LARGE_END) return 0;
  h.large += 1;
  const request = { held: h.holdNext && h.large > SAMPLES + 6 };
  h.open.set(range, request);
  res.on("close", () => h.open.delete(range));
  if (request.held) {
    h.held += 1;
    h.holdNext = false;
    return null;
  }
  return h.large > SAMPLES ? 0 : WARM_UP_MS;
}

function serve(req, res, file) {
    fs.stat(file, (err, st) => {
      if (err || !st.isFile()) {
        res.writeHead(404);
        return res.end();
      }
      const headers = {
        "Content-Type": types[path.extname(file)] || "application/octet-stream",
        "Accept-Ranges": "bytes",
        ETag: `"${st.size}-${Math.floor(st.mtimeMs)}"`,
        "Cache-Control": "no-store",
      };
      if (file.endsWith("noetag.tif")) delete headers.ETag;
      // conditional requests, as a bucket answers them
      if (headers.ETag && req.headers["if-match"] && req.headers["if-match"] !== headers.ETag) {
        res.writeHead(412, headers);
        return res.end();
      }
      if (headers.ETag && req.headers["if-none-match"] === headers.ETag) {
        res.writeHead(304, headers);
        return res.end();
      }
      const m = /^bytes=(\d+)-(\d+)?$/.exec(req.headers.range || "");
      if (m) {
        const a = Number(m[1]);
        const b = Math.min(m[2] === undefined ? st.size - 1 : Number(m[2]), st.size - 1);
        if (a > b) {
          res.writeHead(416, { "Content-Range": `bytes */${st.size}` });
          return res.end();
        }
        res.writeHead(206, { ...headers, "Content-Length": b - a + 1, "Content-Range": `bytes ${a}-${b}/${st.size}` });
        return req.method === "HEAD" ? res.end() : fs.createReadStream(file, { start: a, end: b }).pipe(res);
      }
      res.writeHead(200, { ...headers, "Content-Length": st.size });
      return req.method === "HEAD" ? res.end() : fs.createReadStream(file).pipe(res);
    });
}

/** A 206 for the range asked whose body never ends (until the client goes, or 4 GiB). */
function endless(req, res) {
  const m = /^bytes=(\d+)-(\d+)$/.exec(req.headers.range) ?? [0, 0, 0];
  res.writeHead(206, { "Content-Range": `bytes ${m[1]}-${m[2]}/1000000000`, "Cache-Control": "no-store" });
  const chunk = Buffer.alloc(1 << 16, 7);
  let sent = 0;
  let open = true;
  res.on("close", () => (open = false));
  const more = () => {
    while (open && sent < 4 * 2 ** 30) {
      sent += chunk.length;
      if (!res.write(chunk)) return res.once("drain", more);
    }
    res.end();
  };
  more();
}
