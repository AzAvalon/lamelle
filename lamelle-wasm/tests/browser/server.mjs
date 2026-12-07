// The site of the browser check: GET with Range (206), an ETag, If-Match (412) and
// If-None-Match (304), as a bucket answers; POST /results/<path> keeps a result of the page;
// POST /mark?<phase> notes where the page is; /pair/q/s.tif?f=a|b is pair/a|b/s.tif (files named by
// a query). Every request is logged (one JSON line) to `log`,
// so a run counts the requests of each open and each read. `COOP=1`: the page is cross-origin
// isolated (COOP and COEP headers).
//   node server.mjs <site> <results> <port> [log]
import crypto from "node:crypto";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";

const [site, results, port, logFile] = process.argv.slice(2);
const types = {
  ".html": "text/html",
  ".js": "text/javascript",
  ".mjs": "text/javascript",
  ".wasm": "application/wasm",
  ".json": "application/json",
};
const isolated = process.env.COOP === "1";
const log = logFile ? fs.openSync(logFile, "a") : null;
const note = (o) => log !== null && fs.writeSync(log, JSON.stringify({ t: Date.now(), ...o }) + "\n");
const inside = (root, p) => {
  const f = path.resolve(root, "." + p);
  return f.startsWith(path.resolve(root) + path.sep) ? f : null;
};

http
  .createServer((req, res) => {
    const url = new URL(req.url, "http://x");
    const u = decodeURIComponent(url.pathname);
    const head = isolated ? { "Cross-Origin-Opener-Policy": "same-origin", "Cross-Origin-Embedder-Policy": "require-corp" } : {};
    if (req.method === "POST" && u === "/mark") {
      note({ mark: url.search.slice(1) });
      req.resume();
      req.on("end", () => res.writeHead(204, head).end());
      return;
    }
    if (req.method === "POST" && u.startsWith("/results/")) {
      const f = inside(results, u.slice("/results".length));
      if (!f) return res.writeHead(403).end();
      const parts = [];
      req.on("data", (c) => parts.push(c));
      req.on("end", () => {
        fs.mkdirSync(path.dirname(f), { recursive: true });
        fs.writeFileSync(f, Buffer.concat(parts));
        res.writeHead(204, head).end();
      });
      return;
    }
    // files named by a query (`/pair/q/s.tif?f=a` is pair/a/s.tif): one path, two files
    const named = u === "/pair/q/s.tif" ? url.searchParams.get("f") : null;
    const f = named === "a" || named === "b" ? path.join(site, "pair", named, "s.tif") : inside(site, u === "/" ? "/check.html" : u);
    if (!f || !fs.existsSync(f) || !fs.statSync(f).isFile()) {
      note({ m: req.method, path: u, range: req.headers.range ?? null, status: 404 });
      return res.writeHead(404, head).end();
    }
    const st = fs.statSync(f);
    const etag = `"${crypto.createHash("sha1").update(`${st.size}-${st.mtimeMs}`).digest("hex").slice(0, 16)}"`;
    Object.assign(head, { "Content-Type": types[path.extname(f)] ?? "application/octet-stream", ETag: etag, "Accept-Ranges": "bytes" });
    const done = (status, bytes) => note({ m: req.method, path: u, range: req.headers.range ?? null, status, bytes });
    if (req.headers["if-match"] && req.headers["if-match"] !== etag) {
      done(412, 0);
      return res.writeHead(412, head).end();
    }
    if (req.headers["if-none-match"] === etag) {
      done(304, 0);
      return res.writeHead(304, head).end();
    }
    const m = /^bytes=(\d+)-(\d*)$/.exec(req.headers.range ?? "");
    if (!m) {
      done(200, st.size);
      res.writeHead(200, { ...head, "Content-Length": st.size });
      return fs.createReadStream(f).pipe(res);
    }
    const start = Number(m[1]);
    const end = Math.min(m[2] === "" ? st.size - 1 : Number(m[2]), st.size - 1);
    if (start >= st.size || end < start) {
      done(416, 0);
      return res.writeHead(416, { ...head, "Content-Range": `bytes */${st.size}` }).end();
    }
    done(206, end - start + 1);
    res.writeHead(206, { ...head, "Content-Range": `bytes ${start}-${end}/${st.size}`, "Content-Length": end - start + 1 });
    fs.createReadStream(f, { start, end }).pipe(res);
  })
  .listen(Number(port), "127.0.0.1", () => console.log(`listening ${port}`));
