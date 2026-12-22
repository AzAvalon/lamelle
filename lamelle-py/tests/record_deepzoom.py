"""Records what the binding's Deep Zoom gives on the synthetic slide of `conftest.py`:
geometry, tile regions and a hash of every tile and thumbnail, for `test_deepzoom.py`.

The stored answers were recorded once and are kept as they are:

    python lamelle-py/tests/record_deepzoom.py lamelle-py/tests/data/deepzoom_golden.json
"""

import hashlib
import json
import sys
import tempfile
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).parent))
from conftest import LEVELS, grid_tiff  # noqa: E402

# the option sets compared, as keyword arguments of DeepZoom
OPTIONS: dict[str, dict[str, Any]] = {
    "default": {"tile_size": 254},
    "overlap1": {"tile_size": 254, "overlap": 1},
    "rgba_bilinear": {"tile_size": 254, "pixel_format": "rgba", "resize_filter": "bilinear"},
    "tile100_closest": {"tile_size": 100, "level_selection": "closest"},
    "composed": {"tile_size": 254, "composed_levels": True},
    "reduced": {"tile_size": 254, "reduced_decode": True},
}


def digest(a) -> str:  # type: ignore[no-untyped-def]
    return f"{a.shape}:{hashlib.sha256(a.tobytes()).hexdigest()}"


def record(dz) -> dict:  # type: ignore[no-untyped-def]
    out: dict[str, Any] = {
        "level_dimensions": [list(d) for d in dz.level_dimensions],
        "level_tiles": [list(t) for t in dz.level_tiles],
        "tiles": {},
        "regions": {},
        "thumbnail": digest(dz.thumbnail(300, 300)),
    }
    for z, (cols, rows) in enumerate(dz.level_tiles):
        for c in range(cols):
            for r in range(rows):
                key = f"{z}/{c}/{r}"
                out["tiles"][key] = digest(dz.tile(z, c, r))
                t = dz.tile_region(z, c, r)
                out["regions"][key] = [
                    t.level, t.x, t.y, t.width, t.height, t.tile_width, t.tile_height
                ]
    return out


def main(dest: str) -> None:
    import lamelle

    with tempfile.TemporaryDirectory() as d:
        path = Path(d) / "grid.tif"
        path.write_bytes(grid_tiff(LEVELS, 128))
        slide = lamelle.open(path)
        data: dict[str, object] = {
            name: record(lamelle.DeepZoom(slide, **kw)) for name, kw in OPTIONS.items()
        }
        data["slide_thumbnail"] = digest(slide.thumbnail(100, 100))
    Path(dest).write_text(json.dumps(data, indent=1, sort_keys=True) + "\n")


if __name__ == "__main__":
    main(sys.argv[1])
