"""Settings read back with `Engine.config()`, the limits (defaults, ceilings, a raised one), and
the counters of the store and its disk cache."""

import email.utils
import struct
import http.server
import threading
import time
from collections.abc import Iterator
from pathlib import Path
from types import MappingProxyType

import numpy as np
import pytest
from conftest import expected

import lamelle

LIMIT_DEFAULTS = {
    "read_bytes": 1 << 30,
    "tile_bytes": 256 << 20,
    "image_bytes": 1 << 30,
    "decode_pixels": 1 << 27,
    "j2k_decoder_bytes": 512 << 20,
    "j2k_tiles": 4096,
    "tag_bytes": 64 << 20,
    "tiff_entries": 1 << 20,
    "tile_table_bytes": 1 << 30,
    "planned_tiles": 1 << 20,
    "plan_rounds": 8,
    "derive_depth": 16,
    "open_requests": 4096,
}


def test_defaults() -> None:
    cfg = lamelle.Engine().config()
    assert cfg["limits"] == LIMIT_DEFAULTS
    assert (cfg["tile_cache"], cfg["metadata_cache"], cfg["deepzoom_cache"]) == (
        256 << 20,
        64 << 20,
        64 << 20,
    )
    assert cfg["threads"] >= 1
    assert (cfg["request_timeout"], cfg["retries"], cfg["retry_timeout"]) == (30.0, 3, 60.0)
    assert (cfg["io_threads"], cfg["max_requests"], cfg["max_requests_per_backend"]) == (4, 64, 0)
    assert (cfg["block_cache"], cfg["hedge"], cfg["readahead"]) == (1 << 30, True, True)
    assert cfg["max_block"] == 0
    assert cfg["disk_cache_dir"] is None and cfg["open_traces_dir"] is None


def test_config_is_a_read_out_not_engine_arguments() -> None:
    # the storage settings are read out flat but given grouped (README, "Migrating from 0.2")
    with pytest.raises(TypeError):
        lamelle.Engine(**lamelle.Engine().config())  # type: ignore[arg-type, misc]


def test_settings_are_read_back(tmp_path: Path) -> None:
    cfg = lamelle.Engine(
        tile_cache="8MiB",
        deepzoom_cache="2MiB",
        threads=2,
        local=lamelle.LocalOptions(mmap=False),
        store=lamelle.StoreOptions(
            max_requests=8,
            max_requests_per_backend=2,
            request_timeout=5,
            retries=1,
            retry_timeout=2,
            disk_cache=lamelle.DiskCache(directory=tmp_path, max_size="1GiB", keep=True, whole_object_size=0),
            max_block="64KiB",
            open_traces_dir=str(tmp_path),
        ),
    ).config()
    assert (cfg["tile_cache"], cfg["deepzoom_cache"], cfg["threads"]) == (8 << 20, 2 << 20, 2)
    assert cfg["mmap"] is False
    assert (cfg["max_requests"], cfg["max_requests_per_backend"]) == (8, 2)
    assert (cfg["request_timeout"], cfg["retries"], cfg["retry_timeout"]) == (5.0, 1, 2.0)
    # annotated: the types of the stub are those of the values
    disk_cache_dir: Path | None = cfg["disk_cache_dir"]
    open_traces_dir: Path | None = cfg["open_traces_dir"]
    assert disk_cache_dir == open_traces_dir == tmp_path
    assert (cfg["disk_cache_max"], cfg["disk_cache_keep"]) == (1 << 30, True)
    assert cfg["disk_cache_whole_object"] == 0
    assert cfg["max_block"] == 64 << 10


def test_deepzoom_cache_is_the_deepzoom_budget() -> None:
    engine = lamelle.Engine(deepzoom_cache="3MiB")
    assert engine.stats()["deepzoom"]["budget"] == 3 << 20


def test_more_requests_per_store_than_in_all_is_refused() -> None:
    with pytest.raises(ValueError):
        lamelle.Engine(store=lamelle.StoreOptions(max_requests=4, max_requests_per_backend=5))


@pytest.mark.parametrize("value", [0, (256 << 20) + 1])
def test_zero_and_past_the_ceiling_are_refused(value: int) -> None:
    # the message names the field and its ceiling
    with pytest.raises(ValueError, match=r"limits\.tag_bytes .*268435456 \(its ceiling\)"):
        lamelle.Engine(limits={"tag_bytes": value})


def _tiff_with_icc(icc_len: int) -> bytes:
    """A 128 x 128 RGB slide of one tile, with an ICC profile of `icc_len` bytes."""
    tile = expected(0, 0, 128, 128).tobytes()
    out = bytearray(b"II*\0" + b"\0\0\0\0")
    tile_at = len(out)
    out += tile
    icc_at = len(out)
    out += bytes(icc_len)
    entries = [
        (256, 4, 1, 128),
        (257, 4, 1, 128),
        (258, 3, 1, 8),
        (259, 3, 1, 1),
        (262, 3, 1, 2),
        (277, 3, 1, 3),
        (284, 3, 1, 1),
        (322, 3, 1, 128),
        (323, 3, 1, 128),
        (324, 4, 1, tile_at),
        (325, 4, 1, len(tile)),
        (34675, 7, icc_len, icc_at),
    ]
    struct.pack_into("<I", out, 4, len(out))
    out += struct.pack("<H", len(entries))
    for tag, typ, count, value in entries:
        out += struct.pack("<HHII", tag, typ, count, value)
    out += b"\0\0\0\0"
    return bytes(out)


def test_a_raised_limit_is_in_force(tmp_path: Path) -> None:
    # an ICC profile past the default tag_bytes (64 MiB): refused by the default engine, read by
    # an engine whose limit is raised, and the engine reports the limit it holds
    size = (64 << 20) + 1
    path = tmp_path / "icc.tif"
    path.write_bytes(_tiff_with_icc(size))
    with pytest.raises(lamelle.LimitExceededError, match="tag_bytes"):
        lamelle.Engine().open(path).icc_profile()
    engine = lamelle.Engine(limits={"tag_bytes": 256 << 20, "planned_tiles": 1 << 21})
    limits = engine.config()["limits"]
    assert (limits["tag_bytes"], limits["planned_tiles"]) == (256 << 20, 1 << 21)
    assert limits["tile_bytes"] == LIMIT_DEFAULTS["tile_bytes"]
    s = engine.open(path)
    icc = s.icc_profile()
    assert icc is not None and len(icc) == size
    np.testing.assert_array_equal(s.read(level=0, location=(0, 0), size=128), expected(0, 0, 128, 128))


class _Ranges(http.server.BaseHTTPRequestHandler):
    """A server of one directory's files with HEAD and ranged GETs, as an object store."""

    root: Path
    requests: list[str]

    def log_message(self, *args: object) -> None:
        pass

    def _file(self) -> bytes | None:
        p = self.root / self.path.lstrip("/")
        return p.read_bytes() if p.is_file() else None

    def _head(self, data: bytes) -> None:
        self.send_header("ETag", f'"{len(data)}"')
        self.send_header("Last-Modified", email.utils.formatdate(0, usegmt=True))
        self.send_header("Accept-Ranges", "bytes")

    def do_HEAD(self) -> None:
        data = self._file()
        self.requests.append("HEAD " + self.path)
        if data is None:
            self.send_response(404)
            self.end_headers()
            return
        self.send_response(200)
        self._head(data)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()

    def do_GET(self) -> None:
        data = self._file()
        self.requests.append("GET " + self.path)
        if data is None:
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if self.headers.get("If-Match") not in (None, f'"{len(data)}"'):
            self.send_response(412)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        rng = self.headers.get("Range")
        if rng is None:
            start, end = 0, len(data) - 1
            self.send_response(200)
        else:
            a, b = rng.removeprefix("bytes=").split("-")
            start, end = int(a), min(int(b) if b else len(data) - 1, len(data) - 1)
            self.send_response(206)
            self.send_header("Content-Range", f"bytes {start}-{end}/{len(data)}")
        body = data[start : end + 1]
        self._head(data)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


@pytest.fixture
def server(grid: Path) -> Iterator[tuple[str, list[str]]]:
    handler = type("Handler", (_Ranges,), {"root": grid.parent, "requests": []})
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    yield f"http://127.0.0.1:{srv.server_address[1]}/{grid.name}", handler.requests  # type: ignore[attr-defined]
    srv.shutdown()


def _wait_until_on_disk(engine: lamelle.Engine, size: int) -> None:
    """Waits until the disk cache holds an object of `size` bytes and no request is left.

    A small object is fetched whole onto disk in the background from its open on. A request counts
    as soon as it is sent, and its size when its answer comes.
    """
    give_up = time.monotonic() + 60
    while True:
        st = engine.stats()["store"]
        assert st is not None
        if st["disk_bytes"] >= size and st["in_flight"] == st["waiting"] == 0:
            return
        assert time.monotonic() < give_up, f"{size} bytes not on disk within a minute: {st}"
        time.sleep(0.001)


def test_store_and_disk_counters(server: tuple[str, list[str]], grid: Path, tmp_path: Path) -> None:
    url, requests = server
    engine = lamelle.Engine(store=lamelle.StoreOptions(
        disk_cache=lamelle.DiskCache(directory=tmp_path), hedge=False
    ))
    assert engine.stats()["store"] is None
    s = engine.open(url)
    np.testing.assert_array_equal(s.read(level=0, location=(3, 4), size=300), expected(3, 4, 300, 300))
    _wait_until_on_disk(engine, grid.stat().st_size)
    first = engine.stats()["store"]
    assert first is not None
    assert first["requests"] > 0 and first["bytes_requested"] > 0
    # the block cache emptied: the same read is served from disk, without a request
    engine.clear()
    sent = len(requests)
    np.testing.assert_array_equal(s.read(level=0, location=(3, 4), size=300), expected(3, 4, 300, 300))
    st = engine.stats()["store"]
    assert st is not None
    assert st["disk_hits"] > first["disk_hits"]
    assert st["disk_hit_bytes"] > first["disk_hit_bytes"]
    assert st["disk_bytes"] > 0 and st["disk_skipped_bytes"] >= 0
    assert len(requests) == sent
    # every GET timed and sized; the reads' bytes asked for; nothing in the air at rest
    assert st["service"]["count"] == st["sizes"]["count"] > 0
    assert st["sizes"]["sum"] == st["bytes_requested"]
    assert st["bytes_asked"] > 0 and st["in_flight"] == st["waiting"] == 0
    assert st["retries"] == st["throttled"] == st["server_errors"] == st["transport_errors"] == 0


def test_repr_shows_no_password(server: tuple[str, list[str]]) -> None:
    url, _ = server
    location = url.replace("http://", "http://user:hunter2@")
    s = lamelle.open(location)
    assert repr(s).startswith(f"Slide({url!r}, ")
    assert s.location == location
    s.close()
    assert repr(s) == f"Slide({url!r}, closed)"


def test_a_replaced_file_raises_slide_changed_error(server: tuple[str, list[str]], grid: Path) -> None:
    url, _ = server
    replaced = grid.with_name("replaced.tif")
    replaced.write_bytes(grid.read_bytes())
    engine = lamelle.Engine(store=lamelle.StoreOptions(hedge=False))
    # blocks of 4 KiB: the open does not fetch the pixels
    s = lamelle.Engine(store=lamelle.StoreOptions(hedge=False, max_block="4KiB", readahead=False)).open(
        url.replace(grid.name, replaced.name)
    )
    replaced.write_bytes(grid.read_bytes() + b"more")
    with pytest.raises(lamelle.SlideChangedError) as raised:
        for x in range(0, 1000, 128):
            s.read(level=0, location=(x, 512), size=128)
    assert isinstance(raised.value, lamelle.StorageError)
    assert raised.value.filename is not None and replaced.name in raised.value.filename
    np.testing.assert_array_equal(
        engine.open(url.replace(grid.name, replaced.name)).read(level=0, location=(1, 2), size=8), expected(1, 2, 8, 8)
    )


def test_a_url_with_a_query_and_a_key_with_an_empty_part_are_refused() -> None:
    for url in ("http://127.0.0.1:9/a.svs?X-Amz-Signature=1", "http://127.0.0.1:9/a.svs#1", "s3://b/a//b.svs"):
        with pytest.raises(lamelle.InvalidLocationError):
            lamelle.open(url)


def test_limits_take_any_mapping() -> None:
    limits: dict[str, int] = {"planned_tiles": 1 << 21}
    assert lamelle.Engine(limits=MappingProxyType(limits)).config()["limits"]["planned_tiles"] == 1 << 21
    assert lamelle.Engine(limits=limits).config()["limits"]["planned_tiles"] == 1 << 21
    with pytest.raises(TypeError):
        lamelle.Engine(limits=[("planned_tiles", 1)])  # type: ignore[arg-type]


def test_settings_show_their_values(tmp_path: Path) -> None:
    assert repr(lamelle.LocalOptions(mmap=False)) == "LocalOptions(mmap=False)"
    cache = lamelle.DiskCache(directory=tmp_path, max_size="1GiB", keep=True)
    shown = f"DiskCache(directory={str(tmp_path)!r}, max_size={1 << 30}, keep=True, whole_object_size={64 << 20})"
    assert repr(cache) == shown
    store = lamelle.StoreOptions(io_threads=2, retries=1, retry_timeout=5, hedge=False, disk_cache=cache)
    assert repr(store).startswith("StoreOptions(io_threads=2, max_requests=64, ")
    assert "retries=1, retry_timeout=5.0, " in repr(store)
    assert repr(store).endswith(f"hedge=False, readahead=True, disk_cache={shown}, open_traces_dir=None)")
    assert "disk_cache=None" in repr(lamelle.StoreOptions())
