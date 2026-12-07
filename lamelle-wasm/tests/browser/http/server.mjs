// Static files for the HTTP tests of the binding (index.html): GET with Range (206) and an
// ETag, If-Match (412) and If-None-Match (304), like a bucket; HEAD refused (as a URL presigned for GET does).
//   node server.mjs <site> <results> <port>    / -> <site>/index.html; /pkg/ -> the module;
//   /data/ -> the fixtures (fixtures.py)
// The page reads the requests under /data/ (`GET /log`, one line each: method, path, range)
// and empties that list (`POST /log/clear`), to count them.
// Test files: /data/hedge.tif answers 1.5 s late every 25th request of a size class (a power of
// two of the range's length, one class from 1 MiB to 4 MiB, as the binding's hedging counts
// them) once that class had SAMPLES + 6 requests: hedging needs SAMPLES latencies of a class
// (SAMPLES, LARGE and LARGE_END are read from src/binding/hedge.rs, so the two cannot drift
// apart); /data/flaky.tif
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
/** Requests of hedge.tif by size class. */
const hedgeClasses = new Map();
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
    if (u === "/data/silent.tif") return;
    if (u === "/data/endless.tif" && req.headers.range && req.headers.range !== "bytes=0-0") {
      return endless(req, res);
    }
    const late = u === "/data/hedge.tif" && lateHedge(req.headers.range);
    setTimeout(() => serve(req, res, file), late ? 1500 : 0);
  })
  .listen(Number(port), "127.0.0.1", () => console.log(`listening on ${port}`));

/** Whether this request of hedge.tif (its `range` header) is answered late. */
function lateHedge(range) {
  const m = /^bytes=(\d+)-(\d+)$/.exec(range || "");
  const len = m ? Number(m[2]) - Number(m[1]) + 1 : 0;
  const shared = len >= LARGE && len < LARGE_END;
  const cls = shared ? "large" : len > 0 ? Math.floor(Math.log2(len)) + 1 : 0;
  const n = (hedgeClasses.get(cls) ?? 0) + 1;
  hedgeClasses.set(cls, n);
  return n > SAMPLES + 6 && n % 25 === 0;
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
