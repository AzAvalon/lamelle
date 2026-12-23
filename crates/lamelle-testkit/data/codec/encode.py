#!/usr/bin/env python3
"""Writes the codec tiles of the synthetic golden corpus (lamelle_testkit::corpus).

Run once; the output files are committed and never written again, since the golden corpus
records the pixels of exactly these bytes. Written with Pillow 11.1.0 (libjpeg
8.0 API, OpenJPEG 2.5.3):

    python3 -I crates/lamelle-testkit/data/codec/encode.py crates/lamelle-testkit/data/codec

Each output file holds tiles as records: a 4-byte little-endian length, then that many bytes.
Tiles are 64 x 64, listed level by level, row by row. The pixel pattern of a level-0 pixel
(x, y) is (x * 255 // 160, y * 255 // 100, 64 + 128 * ((x // 8 + y // 8) % 2)); level 1
samples it every 2 pixels. Tiles past the level's edge continue the pattern.

- jpeg420.bin: baseline JPEG, YCbCr 4:2:0, quality 90; level 0 of 160 x 100 (3 x 2 tiles),
  level 1 of 80 x 50 (2 x 1 tiles).
- jpeg444.bin: the same, YCbCr 4:4:4, level 0 only.
- jpeg420-tables.bin: jpeg420.bin's level 0 as TIFF JPEGTables keeps it: first record the
  tables (SOI, DQT, DHT, EOI), then each tile without its tables or JFIF marker.
- j2k-ycc.bin: JPEG 2000 codestreams of YCbCr samples without a colour transform (Aperio
  33003), 9/7 irreversible at 10:1, level 0 only.
- j2k-rgb.bin: JPEG 2000 codestreams of RGB samples with the reversible colour transform
  (Aperio 33005), 5/3 lossless, level 0 only.

Not written here: rgb48-56x40.jxr, a JPEG XR image of 16-bit RGB in spatial order, by jxrlib's
JxrEncApp (`-c 10 -l 1 -f`). It is `rgb48-spatial.jxr` of the lamelle-jxr repository's tests.
"""
import io
import struct
import sys

from PIL import Image

TILE = 64
LEVELS = [(160, 100, 1), (80, 50, 2)]


def pattern(x, y):
    return (x * 255 // 160 % 256, y * 255 // 100 % 256, 64 + 128 * ((x // 8 + y // 8) % 2))


def tile(level, col, row):
    _, _, scale = LEVELS[level]
    im = Image.new("RGB", (TILE, TILE))
    px = im.load()
    for j in range(TILE):
        for i in range(TILE):
            px[i, j] = pattern((col * TILE + i) * scale, (row * TILE + j) * scale)
    return im


def tiles(levels):
    for level in levels:
        w, h, _ = LEVELS[level]
        for row in range((h + TILE - 1) // TILE):
            for col in range((w + TILE - 1) // TILE):
                yield tile(level, col, row)


def jpeg(im, subsampling):
    b = io.BytesIO()
    im.save(b, "JPEG", quality=90, subsampling=subsampling, optimize=False, progressive=False)
    return b.getvalue()


def segments(stream):
    """(marker, bytes) of every segment before the scan, then the scan to the end."""
    assert stream[:2] == b"\xff\xd8"
    at, out = 2, []
    while True:
        marker = stream[at + 1]
        if marker == 0xDA:
            out.append((marker, stream[at:]))
            return out
        (n,) = struct.unpack(">H", stream[at + 2 : at + 4])
        out.append((marker, stream[at : at + 2 + n]))
        at += 2 + n


def j2k(im, ycc):
    b = io.BytesIO()
    if ycc:
        y, cb, cr = im.convert("YCbCr").split()
        Image.merge("RGB", (y, cb, cr)).save(
            b, "JPEG2000", no_jp2=True, irreversible=True, mct=0, quality_mode="rates", quality_layers=[10]
        )
    else:
        im.save(b, "JPEG2000", no_jp2=True, irreversible=False, mct=1)
    return b.getvalue()


def write(path, records):
    with open(path, "wb") as f:
        for r in records:
            f.write(struct.pack("<I", len(r)))
            f.write(r)


def main():
    out = sys.argv[1]
    write(f"{out}/jpeg420.bin", [jpeg(t, 2) for t in tiles([0, 1])])
    write(f"{out}/jpeg444.bin", [jpeg(t, 0) for t in tiles([0])])
    full = [jpeg(t, 2) for t in tiles([0])]
    tables = None
    abbreviated = []
    for s in full:
        seg = segments(s)
        t = b"\xff\xd8" + b"".join(b for m, b in seg if m in (0xDB, 0xC4)) + b"\xff\xd9"
        assert tables is None or tables == t, "every tile has the same tables"
        tables = t
        abbreviated.append(b"\xff\xd8" + b"".join(b for m, b in seg if m not in (0xDB, 0xC4, 0xE0)))
    write(f"{out}/jpeg420-tables.bin", [tables] + abbreviated)
    write(f"{out}/j2k-ycc.bin", [j2k(t, True) for t in tiles([0])])
    write(f"{out}/j2k-rgb.bin", [j2k(t, False) for t in tiles([0])])


if __name__ == "__main__":
    main()
