"""Slides written on the fly: tiled, uncompressed RGB TIFFs whose pixels are known, and a server of
them."""

import email.utils
import http.server
import struct
import threading
from collections.abc import Iterator
from pathlib import Path

import numpy as np
import pytest


def expected(x0: int, y0: int, width: int, height: int) -> np.ndarray:
    """The pixels of `grid_tiff` at (x0, y0): (x, y, x ^ y), each modulo 256."""
    y, x = np.mgrid[y0 : y0 + height, x0 : x0 + width]
    return np.stack([x, y, x ^ y], axis=-1).astype(np.uint8)


def grid_tiff(levels: list[tuple[int, int]], tile: int) -> bytes:
    """A classic TIFF of one tiled directory per (width, height) in `levels`, finest first.

    Each level holds `expected` in its own coordinates; a generic TIFF reader makes each tiled
    directory a level.
    """
    out = bytearray(b"II*\0" + b"\0\0\0\0")
    previous_next = 4  # where the offset of the next directory goes
    for width, height in levels:
        cols, rows = -(-width // tile), -(-height // tile)
        offsets = []
        for r in range(rows):
            for c in range(cols):
                offsets.append(len(out))
                out += expected(c * tile, r * tile, tile, tile).tobytes()
        n = len(offsets)
        tile_bytes = tile * tile * 3
        entries = [
            (256, 4, 1, width),
            (257, 4, 1, height),
            (258, 3, 1, 8),
            (259, 3, 1, 1),
            (262, 3, 1, 2),
            (277, 3, 1, 3),
            (284, 3, 1, 1),
            (322, 3, 1, tile),
            (323, 3, 1, tile),
            (324, 4, n, 0),
            (325, 4, n, 0),
        ]
        ifd_at = len(out)
        arrays_at = ifd_at + 2 + 12 * len(entries) + 4
        struct.pack_into("<I", out, previous_next, ifd_at)
        out += struct.pack("<H", len(entries))
        for tag, typ, count, value in entries:
            if tag == 324:
                value = offsets[0] if n == 1 else arrays_at
            elif tag == 325:
                value = tile_bytes if n == 1 else arrays_at + 4 * n
            out += struct.pack("<HHII", tag, typ, count, value)
        previous_next = len(out)
        out += b"\0\0\0\0"
        if n > 1:
            out += struct.pack(f"<{n}I", *offsets)
            out += struct.pack(f"<{n}I", *([tile_bytes] * n))
    return bytes(out)


LEVELS = [(1000, 700), (500, 350), (250, 175)]


@pytest.fixture(scope="session")
def grid(tmp_path_factory: pytest.TempPathFactory) -> Path:
    """A three-level 1000 x 700 slide of 128 x 128 tiles."""
    path = tmp_path_factory.mktemp("slides") / "grid.tif"
    path.write_bytes(grid_tiff(LEVELS, 128))
    return path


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
