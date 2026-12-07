"""Slides written on the fly: tiled, uncompressed RGB TIFFs whose pixels are known."""

import struct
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
