"""The same reads with openslide-python and with lamelle, side by side: what changes when moving
code over (coordinates of the level read, NumPy arrays instead of PIL images).

    python from_openslide.py CMU-1.svs

`lamelle.compat.openslide.OpenSlide` takes openslide-python's calls as they are.
"""

import sys

import numpy as np
import openslide

import lamelle


def main() -> None:
    path = sys.argv[1]
    theirs = openslide.OpenSlide(path)
    ours = lamelle.open(path)

    level = min(1, len(ours.levels) - 1)
    x0, y0 = 1000, 1000  # level-0 coordinates, as openslide-python takes them
    # lamelle takes coordinates of the level read, or level-0 ones with location_level0
    x = int(x0 / ours.levels[level].downsample)
    y = int(y0 / ours.levels[level].downsample)

    pil = theirs.read_region((x0, y0), level, (512, 512)).convert("RGB")
    array = ours.read(level=level, location=(x, y), size=(512, 512))
    same = np.array(pil) == array
    print(f"level {level}: {same.mean():.4%} of the bytes identical")
    assert (array == ours.read(level=level, location_level0=(x0, y0), size=(512, 512))).all()

    print(theirs.get_best_level_for_downsample(8), ours.best_level(8))
    print(theirs.properties["openslide.vendor"], ours.properties["openslide.vendor"])
    print(sorted(theirs.associated_images), ours.associated)


if __name__ == "__main__":
    main()
