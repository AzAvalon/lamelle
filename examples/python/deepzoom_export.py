"""Writes a Deep Zoom pyramid that OpenSeadragon can show: `out/slide.dzi` and the tiles of the
coarsest levels under `out/slide_files/<level>/<col>_<row>.jpeg` (Pillow encodes them).

    python deepzoom_export.py CMU-1.svs out/ [levels]
"""

import pathlib
import sys

from PIL import Image

import lamelle

TILE, OVERLAP = 254, 1


def main() -> None:
    slide = lamelle.open(sys.argv[1])
    out = pathlib.Path(sys.argv[2])
    levels = int(sys.argv[3]) if len(sys.argv) > 3 else 10
    dz = lamelle.DeepZoom(slide, tile_size=TILE, overlap=OVERLAP)

    width, height = dz.level_dimensions[-1]
    out.mkdir(parents=True, exist_ok=True)
    (out / "slide.dzi").write_text(
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        f'<Image xmlns="http://schemas.microsoft.com/deepzoom/2008" Format="jpeg" '
        f'Overlap="{OVERLAP}" TileSize="{TILE}">\n'
        f'  <Size Width="{width}" Height="{height}"/>\n</Image>\n'
    )
    # level 0 is 1 x 1 pixel, the last level the full resolution
    for level in range(min(levels, dz.level_count)):
        folder = out / "slide_files" / str(level)
        folder.mkdir(parents=True, exist_ok=True)
        cols, rows = dz.level_tiles[level]
        for row in range(rows):
            for col in range(cols):
                Image.fromarray(dz.tile(level, col, row)).save(folder / f"{col}_{row}.jpeg", quality=90)
        print(f"level {level}: {cols} x {rows} tiles")


if __name__ == "__main__":
    main()
