"""Reads a slide in place from S3 (or gs://, az://, https://) with a disk cache: the second pass
only checks that the slide has not changed. Credentials come from the usual variables (AWS_ACCESS_KEY_ID, AWS_REGION,
AWS_ENDPOINT for MinIO, RustFS, Cloudflare R2...). A server on plain HTTP also needs AWS_ALLOW_HTTP=true.

    python object_store.py s3://bucket/CMU-1.svs ./lamelle-cache
"""

import sys
import time

import lamelle


def main() -> None:
    url, cache_dir = sys.argv[1], sys.argv[2]
    engine = lamelle.Engine(
        store=lamelle.StoreOptions(
            disk_cache=lamelle.DiskCache(directory=f"{cache_dir}/bytes", keep=True),
            open_traces_dir=f"{cache_dir}/traces",
        ),
    )

    before = 0
    for attempt in ("first", "second"):
        start = time.perf_counter()
        slide = engine.open(url)
        level = len(slide.levels) // 2
        slide.read(level=level, location=(0, 0), size=2048)
        slide.close()
        engine.clear()  # the memory caches too: the second pass reads the bytes again
        elapsed = (time.perf_counter() - start) * 1e3
        requests = engine.stats()["store"]["requests"]
        print(f"{attempt} pass: {elapsed:.0f} ms, {requests - before} requests")
        before = requests


if __name__ == "__main__":
    main()
