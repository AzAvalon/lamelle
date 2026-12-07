// Headless Firefox (WebDriver BiDi, Node's own WebSocket; no other dependency) opens the page
// of the browser check and waits for it to post its results.
//   node run.mjs <site> <results> [query] [log]
// `query`: the page's (check.html: `lib=lamelle&workers=2&set=all`); `log`: the server's request log.
// FIREFOX: the browser (default /snap/bin/firefox); COOP=1: a cross-origin isolated page.
// PAGE and SERVER: another page and its server, relative to this directory (default check.html
// and server.mjs; the HTTP tests: http/index.html and http/server.mjs).
import { spawn } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const [site, results, query = "", log = ""] = process.argv.slice(2);
const here = path.dirname(fileURLToPath(import.meta.url));
const pageFile = process.env.PAGE ?? "check.html";
const pageName = path.basename(pageFile);
fs.copyFileSync(path.join(here, pageFile), path.join(site, pageName));
fs.mkdirSync(results, { recursive: true });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const port = 20000 + Math.floor(Math.random() * 20000);
const server = spawn("node", [path.join(here, process.env.SERVER ?? "server.mjs"), site, results, String(port), ...(log ? [log] : [])], {
  stdio: ["ignore", "pipe", "inherit"],
});
await new Promise((r) => server.stdout.once("data", r));

// beside the results: a snap Firefox may not read hidden directories at the top of $HOME
const profile = path.join(path.dirname(results), `firefox-profile-${port}`);
fs.rmSync(profile, { recursive: true, force: true });
fs.mkdirSync(profile, { recursive: true });
fs.writeFileSync(
  path.join(profile, "user.js"),
  [
    'user_pref("browser.shell.checkDefaultBrowser", false);',
    'user_pref("datareporting.policy.dataSubmissionEnabled", false);',
    'user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);',
    'user_pref("browser.aboutwelcome.enabled", false);',
    'user_pref("devtools.console.stdout.content", true);',
    'user_pref("app.update.auto", false);',
  ].join("\n"),
);
const bidiPort = 30000 + Math.floor(Math.random() * 20000);
// as root (a CI job container), Firefox refuses to start with a HOME another user owns
// ("Running Firefox as root in a regular user's session is not supported"): HOME is then the
// profile, a directory of root's
const env = { ...process.env, MOZ_HEADLESS: "1", ...(process.getuid?.() === 0 ? { HOME: profile } : {}) };
delete env.DISPLAY;
delete env.WAYLAND_DISPLAY;
const firefox = process.env.FIREFOX ?? "/snap/bin/firefox";
const ff = spawn(firefox, ["--headless", "--no-remote", "--remote-debugging-port", String(bidiPort), "--profile", profile, "about:blank"], {
  env,
  stdio: "ignore",
});

let failed = false;
const stop = () => {
  ff.kill();
  server.kill();
  fs.rmSync(profile, { recursive: true, force: true });
};
try {
  let ws;
  for (let i = 0; i < 120 && !ws; i++) {
    try {
      ws = await new Promise((resolve, reject) => {
        const w = new WebSocket(`ws://127.0.0.1:${bidiPort}/session`);
        w.onopen = () => resolve(w);
        w.onerror = reject;
      });
    } catch {
      await sleep(500);
    }
  }
  if (!ws) throw new Error("Firefox did not open its BiDi socket");
  let id = 0;
  const pending = new Map();
  ws.onmessage = (m) => {
    const d = JSON.parse(m.data);
    if (d.type === "event" && d.method === "log.entryAdded") console.log(`[page] ${d.params.text}`);
    if (d.id !== undefined && pending.has(d.id)) {
      const p = pending.get(d.id);
      pending.delete(d.id);
      d.type === "error" ? p.reject(new Error(`${d.error}: ${d.message}`)) : p.resolve(d.result);
    }
  };
  const send = (method, params) =>
    new Promise((resolve, reject) => {
      const n = ++id;
      pending.set(n, { resolve, reject });
      ws.send(JSON.stringify({ id: n, method, params }));
    });
  await send("session.new", { capabilities: {} });
  await send("session.subscribe", { events: ["log.entryAdded"] });
  const ctx = (await send("browsingContext.create", { type: "tab" })).context;
  await send("browsingContext.navigate", { context: ctx, url: `http://127.0.0.1:${port}/${pageName}?${query}`, wait: "complete" });
  const evaluate = async (expr) =>
    (await send("script.evaluate", { expression: expr, target: { context: ctx }, awaitPromise: true })).result;
  const t0 = Date.now();
  while ((await evaluate("window.done === true")).value !== true) {
    if (Date.now() - t0 > 30 * 60 * 1000) throw new Error("the page did not finish in 30 minutes");
    await sleep(500);
  }
  const errors = JSON.parse((await evaluate("JSON.stringify(window.errors)")).value);
  const notes = (await evaluate("JSON.stringify(window.notes ?? {})")).value;
  console.log(`page done in ${((Date.now() - t0) / 1000).toFixed(1)} s, ${errors.length} errors; ${notes}`);
  for (const e of errors) console.log(`  ${e}`);
  failed = errors.length > 0;
} catch (e) {
  console.log(`FAIL ${e.stack ?? e}`);
  failed = true;
} finally {
  stop();
}
process.exit(failed ? 1 : 0);
