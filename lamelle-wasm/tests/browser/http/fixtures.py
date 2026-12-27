"""Slides for the browser tests, written to the directory given (Pillow needed):

* slide.tif: a pyramidal TIFF (4096 x 3072 and 1024 x 768) of JPEG tiles of 256;
* big.tif: 8192 x 8192 and 2048 x 2048, the same tiles over again (16 MiB);
* vms/: a Hamamatsu VMS, two JPEG images side by side (restart markers) and a map, with
  manifest.json (its files by path, URLs relative to it);
* s.zarr/: an OME-Zarr image of lossless WebP chunks, their codec under a name of its own, with
  manifest.json; one chunk is not stored;
* not-a-slide.bin; flaky.tif, endless.tif and noetag.tif (slide.tif) and hedge.tif (big.tif),
  for the request tests;
* q/a.tif and q/b.tif: two uncompressed TIFFs of one size and modification time (one ETag from
  the server), red and blue, served at one path told apart by a query.
"""

import io
import json
import math
import os
import struct
import sys

from PIL import Image, ImageDraw


def picture(w, h, seed):
    img = Image.new("RGB", (w, h), (245, 240, 248))
    d = ImageDraw.Draw(img)
    for k in range(80):
        cx, cy = (k * 977 + seed) % w, (k * 613 + seed) % h
        r = 40 + (k * 37) % 220
        col = (150 + (k * 13) % 100, 60 + (k * 29) % 80, 140 + (k * 7) % 110)
        d.ellipse([cx - r, cy - r, cx + r, cy + r], fill=col, outline=(80, 30, 90), width=6)
    return img


def jpeg_tiles(img, t):
    w, h = img.size
    out = []
    for r in range(math.ceil(h / t)):
        for c in range(math.ceil(w / t)):
            tile = Image.new("RGB", (t, t), (255, 255, 255))
            tile.paste(img.crop((c * t, r * t, min(w, c * t + t), min(h, r * t + t))), (0, 0))
            b = io.BytesIO()
            tile.save(b, "JPEG", quality=88)
            out.append(b.getvalue())
    return out


def tiff(levels, t, desc):
    """A tiled TIFF, a directory per level: each level an image, or `(size, tiles)` (JPEG
    tiles already made)."""
    data = bytearray(b"II*\0\0\0\0\0")
    ifds = []
    for level in levels:
        size, tiles = level if isinstance(level, tuple) else (level.size, jpeg_tiles(level, t))
        offs, counts = [], []
        for tb in tiles:
            offs.append(len(data))
            counts.append(len(tb))
            data += tb
        ifds.append((size, offs, counts))
    desc_at = len(data)
    data += desc.encode() + b"\0"
    link = 4
    for i, ((w, h), offs, counts) in enumerate(ifds):
        n = len(offs)
        arr = len(data)
        for o in offs:
            data += struct.pack("<I", o)
        for c in counts:
            data += struct.pack("<I", c)
        bps = len(data)
        data += struct.pack("<HHH", 8, 8, 8)
        entries = [
            (256, 4, 1, w), (257, 4, 1, h), (258, 3, 3, bps), (259, 3, 1, 7),
            (262, 3, 1, 6), (277, 3, 1, 3), (284, 3, 1, 1),
            (322, 3, 1, t), (323, 3, 1, t), (324, 4, n, arr), (325, 4, n, arr + 4 * n),
        ]
        if i == 0:
            entries.append((270, 2, len(desc) + 1, desc_at))
        entries.sort()
        if len(data) % 2:
            data += b"\0"
        at = len(data)
        struct.pack_into("<I", data, link, at)
        data += struct.pack("<H", len(entries))
        for tag, typ, cnt, val in entries:
            if typ == 3 and cnt == 1:
                data += struct.pack("<HHIHH", tag, typ, cnt, val, 0)
            else:
                data += struct.pack("<HHII", tag, typ, cnt, val)
        link = len(data)
        data += b"\0\0\0\0"
    return bytes(data)


def vms(out):
    os.makedirs(out, exist_ok=True)
    w, h = 2048, 1536
    full = picture(2 * w, h, 7)
    for i, name in enumerate(["s.jpg", "s(1,0).jpg"]):
        full.crop((i * w, 0, (i + 1) * w, h)).save(
            f"{out}/{name}", "JPEG", quality=88, restart_marker_rows=1
        )
    full.resize((256, 96)).save(f"{out}/s_map.jpg", "JPEG", quality=85, restart_marker_rows=1)
    keys = {
        "NoLayers": "1", "NoJpegColumns": "2", "NoJpegRows": "1", "ImageFile": "s.jpg",
        "ImageFile(1,0)": "s(1,0).jpg", "MapFile": "s_map.jpg", "PhysicalWidth": "1000000",
        "PhysicalHeight": "375000", "SourceLens": "20",
    }
    with open(f"{out}/s.vms", "w", newline="") as f:
        f.write("[Virtual Microscope Specimen]\r\n" + "".join(f"{k}={v}\r\n" for k, v in keys.items()))
    names = ["s.vms", "s.jpg", "s(1,0).jpg", "s_map.jpg"]
    with open(f"{out}/manifest.json", "w") as f:
        json.dump({"path": "s.vms", "files": {n: n for n in names}}, f)


def zarr(out):
    w, h, t = 600, 500, 256
    img = picture(w, h, 3)
    space = [{"name": n, "type": "space", "unit": "micrometer"} for n in "yx"]
    axes = [*space, {"name": "c", "type": "channel"}]
    scale = [{"type": "scale", "scale": [0.25, 0.25, 1.0]}]
    image = {"axes": axes, "datasets": [{"path": "0", "coordinateTransformations": scale}]}
    documents = {
        "zarr.json": {
            "zarr_format": 3,
            "node_type": "group",
            "attributes": {"ome": {"version": "0.5", "multiscales": [image]}},
        },
        "0/zarr.json": {
            "zarr_format": 3,
            "node_type": "array",
            "shape": [h, w, 3],
            "data_type": "uint8",
            "chunk_grid": {"name": "regular", "configuration": {"chunk_shape": [t, t, 3]}},
            "chunk_key_encoding": {"name": "default", "configuration": {"separator": "/"}},
            "fill_value": 7,
            "codecs": [{"name": "example.webp"}],
        },
    }
    files = {name: json.dumps(d).encode() for name, d in documents.items()}
    for r in range(math.ceil(h / t)):
        for c in range(math.ceil(w / t)):
            if (r, c) != (1, 2):
                b = io.BytesIO()
                img.crop((c * t, r * t, c * t + t, r * t + t)).save(b, "WEBP", lossless=True)
                files[f"0/c/{r}/{c}/0"] = b.getvalue()
    for name, data in files.items():
        os.makedirs(os.path.dirname(f"{out}/{name}"), exist_ok=True)
        with open(f"{out}/{name}", "wb") as f:
            f.write(data)
    with open(f"{out}/manifest.json", "w") as f:
        json.dump(sorted(files), f)
    img.save(f"{out}/whole.png")


def main(out):
    os.makedirs(out, exist_ok=True)
    base = picture(4096, 3072, 0)
    with open(f"{out}/slide.tif", "wb") as f:
        f.write(tiff([base, base.resize((1024, 768), Image.LANCZOS)], 256, "lamelle test slide"))
    # 8192 x 8192 of the base's tiles over again (16 MiB): reads that go to the network
    tiles = jpeg_tiles(base, 256)
    big = ((8192, 8192), [tiles[k % len(tiles)] for k in range(32 * 32)])
    small = base.resize((2048, 2048), Image.LANCZOS)
    with open(f"{out}/big.tif", "wb") as f:
        f.write(tiff([big, small], 256, "lamelle test slide, big"))
    vms(f"{out}/vms")
    zarr(f"{out}/s.zarr")
    with open(f"{out}/not-a-slide.bin", "wb") as f:
        f.write(b"hello, not a slide" * 100)
    # request tests: the server answers these late (hedging) or refuses them once (retries)
    for src, name in (
        ("slide.tif", "flaky.tif"),
        ("slide.tif", "endless.tif"),
        ("slide.tif", "noetag.tif"),
        ("big.tif", "hedge.tif"),
    ):
        with open(f"{out}/{src}", "rb") as a, open(f"{out}/{name}", "wb") as b:
            b.write(a.read())
    os.makedirs(f"{out}/q", exist_ok=True)
    for name, col in (("a", (220, 20, 20)), ("b", (20, 20, 220))):
        Image.new("RGB", (512, 512), col).save(f"{out}/q/{name}.tif", compression=None)
        os.utime(f"{out}/q/{name}.tif", (1_700_000_000, 1_700_000_000))


if __name__ == "__main__":
    main(sys.argv[1])
