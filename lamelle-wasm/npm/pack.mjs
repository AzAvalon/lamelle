#!/usr/bin/env node
// The npm package of lamelle-wasm, from the module `make wasm-build` built (examples/wasm/pkg).
//
//   node lamelle-wasm/npm/pack.mjs [--out DIR] [--tarball DIR]
//
// Writes the package to DIR (default target/npm/lamelle): the module and its JavaScript,
// package.json at the version of the `lamelle` crate (Cargo.toml is the only place a version is
// set), the licences, and the README with links that work on npmjs.com. Then checks it: the
// files npm would pack are the expected ones, and every import and `new URL(..., import.meta.url)`
// in the package's JavaScript names a file of the package. With --tarball, also packs it there.
// Used by: ci.yml (wasm), publish.yml (npm). Needs Node, cargo and cargo-about.

import { execFileSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const here = path.dirname(fileURLToPath(import.meta.url));
const root = path.resolve(here, "../..");
const args = process.argv.slice(2);
const option = (name, fallback) => {
  const i = args.indexOf(name);
  return i < 0 ? fallback : path.resolve(args[i + 1]);
};
const out = option("--out", path.join(root, "target/npm/lamelle"));
const tarballDir = option("--tarball", null);
const pkg = path.join(root, "examples/wasm/pkg");
const run = (cmd, argv, opts = {}) => execFileSync(cmd, argv, { cwd: root, encoding: "utf8", ...opts });
const fail = (message) => {
  console.error(`pack.mjs: ${message}`);
  process.exit(1);
};

if (!fs.existsSync(path.join(pkg, "lamelle_wasm_bg.wasm"))) fail(`no module in ${pkg}: run \`make wasm-build\` first`);

// the version: package.json's, which the release sets with the crates' (edit-version.sh); a
// package.json behind the `lamelle` crate is a release that missed it
const manifest = JSON.parse(fs.readFileSync(path.join(here, "package.json"), "utf8"));
const { version } = manifest;
const metadata = JSON.parse(run("cargo", ["metadata", "--no-deps", "--format-version", "1", "--locked"]));
const crate = metadata.packages.find((p) => p.name === "lamelle")?.version;
if (!crate) fail("no `lamelle` package in cargo metadata");
if (version !== crate) fail(`package.json is at ${version}, the lamelle crate at ${crate}: run edit-version.sh`);

fs.rmSync(out, { recursive: true, force: true });
fs.mkdirSync(out, { recursive: true });
fs.cpSync(pkg, out, { recursive: true });
for (const f of ["LICENSE-MIT", "LICENSE-APACHE"]) fs.copyFileSync(path.join(root, f), path.join(out, f));

// the licences of the Rust crates built into the module (fails on a licence outside the list)
run("cargo", [
  "about", "generate", "--locked",
  "-c", ".github/about/about.toml",
  "-m", "lamelle-wasm/Cargo.toml",
  "-o", path.join(out, "THIRD-PARTY-LICENSES.txt"),
  ".github/about/about.hbs",
], { stdio: ["ignore", "ignore", "inherit"] });

fs.writeFileSync(path.join(out, "package.json"), `${JSON.stringify(manifest, null, 2)}\n`);

// the README: links relative to lamelle-wasm/ point to the repository at the release's tag
const blob = `https://github.com/AzAvalon/lamelle/blob/${version}/`;
const readme = fs
  .readFileSync(path.join(root, "lamelle-wasm/README.md"), "utf8")
  .replace(/\]\((?!https?:|#|mailto:)([^)\s]+)\)/g, (_, target) => {
    const [file, anchor] = target.split("#");
    const resolved = path.posix.normalize(path.posix.join("lamelle-wasm", file));
    return `](${blob}${resolved}${anchor ? `#${anchor}` : ""})`;
  });
fs.writeFileSync(path.join(out, "README.md"), readme);

// ── checks ──
const packed = JSON.parse(run("npm", ["pack", "--dry-run", "--json", "--ignore-scripts"], { cwd: out }))[0];
const files = new Set(packed.files.map((f) => f.path));
const required = [
  "package.json", "README.md", "LICENSE-MIT", "LICENSE-APACHE", "THIRD-PARTY-LICENSES.txt",
  "lamelle.js", "lamelle.d.ts", "lamelle_wasm.js", "lamelle_wasm_bg.wasm",
  "errors.js", "pool.js", "worker.js",
];
const missing = required.filter((f) => !files.has(f));
if (missing.length) fail(`not in the package: ${missing.join(", ")}`);
const unexpected = [...files].filter((f) => !required.includes(f) && !/^snippets\/.+\.js$/.test(f));
if (unexpected.length) fail(`unexpected files in the package: ${unexpected.join(", ")}`);

// every relative import and module-relative URL of the package's JavaScript names a packaged file
// (comments left out: their examples name files of the page, not of the package)
const imports = /(?:\bfrom|\bimport\s*\(?)\s*["'](\.{1,2}\/[^"']+)["']/g;
const urls = /new URL\(\s*["']([^"':]+)["']\s*,\s*import\.meta\.url\s*\)/g;
for (const file of files) {
  if (!file.endsWith(".js")) continue;
  const source = fs
    .readFileSync(path.join(out, file), "utf8")
    .replace(/\/\*[\s\S]*?\*\//g, "")
    .replace(/^\s*\/\/.*$/gm, "");
  for (const [, target] of [...source.matchAll(imports), ...source.matchAll(urls)]) {
    const resolved = path.posix.normalize(path.posix.join(path.posix.dirname(file), target));
    if (!files.has(resolved)) fail(`${file} refers to ${target}, which is not in the package`);
  }
}

console.log(`${packed.name}@${packed.version}: ${files.size} files, ${packed.size} bytes packed, ${packed.unpackedSize} unpacked (${out})`);

if (tarballDir) {
  fs.mkdirSync(tarballDir, { recursive: true });
  const [made] = JSON.parse(run("npm", ["pack", "--json", "--ignore-scripts", "--pack-destination", tarballDir], { cwd: out }));
  console.log(path.join(tarballDir, made.filename));
}
