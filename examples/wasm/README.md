# A slide viewer in the browser

This page reads a slide in the browser with [lamelle-wasm](../../lamelle-wasm/README.md) (lamelle
compiled to WebAssembly), and draws it with [OpenSeadragon](https://openseadragon.github.io).
Nothing is uploaded. The user's files are read in place, one slice per read, so a slide of
several gigabytes opens at once.

```sh
rustup target add wasm32-unknown-unknown
cargo install wasm-bindgen-cli --version <the wasm-bindgen version of Cargo.lock>
make wasm-build                                  # examples/wasm/pkg/: the module and its JS
python3 -m http.server -d examples/wasm 8000    # then open http://localhost:8000
```

Any static server works for local files. To open a slide by URL, the slide's server must answer
`Range` requests with `206`. Python's `http.server` does not; nginx, `npx http-server` and object
stores do.

## What it does

- **Open files**, **Open folder**, or drop files or a folder on the page. A single-file slide
  (SVS, NDPI, TIFF, SCN, BIF, CZI, iSyntax, ...) or a folder: MRXS (the folder holding both
  `s.mrxs` and `s/`), VMS with its images, VSI with its stacks, or a DICOM series.
- lamelle.js guesses which file is the slide. You can also type its name in the box
  next to the buttons.
- **Open files** gives file names without folders. That is enough for a single file, VMS or
  DICOM, but not for MRXS or VSI: use **Open folder** for those.
- **A URL**, or `index.html?url=...`: a single-file slide read with range requests, or a manifest
  (`.json`) of a slide's files. Put `url=` last: it takes the rest of the address, so a presigned
  URL can be pasted as is, or encoded. `index.html#url=...` works too, and the browser never sends
  it to the server.
- The associated images (label, macro) and the properties are shown beside the slide.

## Slides on S3, R2 and other servers

- **A URL** can be a public object, or a **presigned URL** made by your backend. The browser
  never sees credentials. The viewer shows the URL without its query, so the signature is not
  displayed.
- **CORS** must be set on the bucket when the page is on another origin. Allow your origin, the
  methods `GET` (and `HEAD`), the request headers `Range`, `If-Match` and `If-None-Match`, and
  expose `Content-Range`, `Content-Length` and `ETag`:

  ```json
  [{ "AllowedOrigins": ["https://viewer.example.org"], "AllowedMethods": ["GET", "HEAD"],
     "AllowedHeaders": ["Range", "If-Match", "If-None-Match"],
     "ExposeHeaders": ["Content-Range", "Content-Length", "ETag"] }]
  ```

- **Slides of several files** (MRXS, VMS, VSI, a DICOM series) need a **manifest**, because a
  server cannot list a directory. The manifest gives each path of the slide and its URL (each may
  be presigned):

  ```json
  { "path": "s.mrxs",
    "files": { "s.mrxs": "https://bucket.example.org/s.mrxs?X-Amz-Signature=...",
               "s/Slidedat.ini": { "url": "https://..." },
               "s/Index.dat": "https://...", "s/Data0000.dat": "https://..." } }
  ```

  Give the viewer the manifest's URL (`.json`). Relative URLs in it are relative to the manifest.
- **Slides of one level** (a CZI without a pyramid): add `?composed=1` to the page's address.
  The small Deep Zoom levels are then made from the finer ones in blocks
  (`tileSource({ tileSize: 254, composedLevels: true })`), instead of each overview tile reading the whole
  slide; their pixels differ slightly (resized in steps).
- Ranges of slides on HTTP servers are kept in the browser's private storage across visits
  (`createEngine({ store: { diskCacheMiB } })`, default 1024 MiB; files whose responses carry a strong
  `ETag` only).

## How the page uses the API

The page uses `lamelle.js`, which `make wasm-build` copies to `pkg/`:

```js
import { createEngine } from "./pkg/lamelle.js";
const engine = await createEngine();               // the workers and memory from the device
const slide = await engine.open({ url });          // or { files }, { manifest, path }
OpenSeadragon({ id: "viewer", tileSources: slide.tileSource({ tileSize: 254 }) });
const label = await slide.readAssociated("label"); // an ImageBitmap, drawn in a canvas
```

- `engine.open` opens the slide in one worker, and hands what that open read to the others, so
  they open without a request.
- The tile source, for OpenSeadragon 4 and 5 (version 6 is not tested), queues tiles on the page;
  each worker gets a few at a time. When the job of a tile is aborted (`downloadTileAbort`), the
  tile is dropped before it is sent, or its requests are aborted.
- If a worker stops (a bug: its message is on the console), it is started again with its slides
  open, and its read is sent again.

How it works inside, and the whole API: [lamelle-wasm](../../lamelle-wasm/README.md).
