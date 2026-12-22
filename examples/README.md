# Examples

Small programs that show how to use lamelle. Each one starts with a comment that says what it
does and how to run it.

## Rust ([`crates/lamelle/examples/`](../crates/lamelle/examples))

Run one with `cargo run --release -p lamelle --example <name> -- <arguments>`, adding
`--features <feature>` when the list names one. Images are saved as PPM, or as
PNG where the list says so.

- [`read_region`](../crates/lamelle/examples/read_region.rs): one region of a slide, saved as a PPM image.
- [`metadata`](../crates/lamelle/examples/metadata.rs): format, pyramid, properties, data regions, associated images and ICC profile.
- [`patches`](../crates/lamelle/examples/patches.rs): every 224 px patch at about 0.5 µm/px, background skipped, with the throughput.
- [`async_read`](../crates/lamelle/examples/async_read.rs): many regions read concurrently from async code.
- [`settings`](../crates/lamelle/examples/settings.rs): an engine with its own settings, made the default, and its state at run time.
- [`thumbnail`](../crates/lamelle/examples/thumbnail.rs) (`deepzoom`): a thumbnail saved as a PNG image.
- [`deepzoom`](../crates/lamelle/examples/deepzoom.rs) (`deepzoom`): a Deep Zoom pyramid that OpenSeadragon can show.
- [`object_store`](../crates/lamelle/examples/object_store.rs) (`s3`): a slide read in place from an object store, with the requests it took.
- [`disk_cache`](../crates/lamelle/examples/disk_cache.rs) (`s3`): object-store bytes kept on local disk, so a second pass only checks that the slide has not changed.
- [`custom_store`](../crates/lamelle/examples/custom_store.rs) (`object-store`): a slide opened through an `object_store` client you build yourself.

## Python ([`python/`](python))

For the bindings in [`lamelle-py`](../lamelle-py/README.md). Run one with
`python examples/python/<name>.py <arguments>`.

- [`info.py`](python/info.py): levels and properties, and a region saved as a PPM image.
- [`metadata.py`](python/metadata.py): the slide's info, properties, data regions, associated images and ICC profile.
- [`thumbnail.py`](python/thumbnail.py): a thumbnail saved as a PPM image.
- [`patches.py`](python/patches.py): every 224 px patch at about 0.5 µm/px from 8 threads, with the throughput.
- [`deepzoom_export.py`](python/deepzoom_export.py): a Deep Zoom pyramid that OpenSeadragon can show (needs Pillow).
- [`object_store.py`](python/object_store.py): a slide on S3 with the disk cache, so the second pass only checks that the slide has not changed.
- [`torch_dataset.py`](python/torch_dataset.py): `lamelle.torch.PatchDataset` loaded by worker processes (needs PyTorch).
- [`settings.py`](python/settings.py): an engine with its own settings: the cache and the read limit.
- [`from_openslide.py`](python/from_openslide.py): the same reads with openslide-python and with lamelle (needs openslide-python).

## WebAssembly ([`wasm/`](wasm))

- [`wasm/`](wasm/README.md): a slide viewer in the browser. [`lamelle-wasm`](../lamelle-wasm/README.md)
  reads the slide in Web Workers, from your files or from a URL, and OpenSeadragon draws it.
  Nothing is uploaded. Run it with
  `make wasm-build && python3 -m http.server -d examples/wasm 8000`, then open http://localhost:8000.
