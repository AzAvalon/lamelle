"""Prints a slide's levels and properties, and saves a region as a PPM image.

    python info.py CMU-1.svs [level x y width height out.ppm]
"""

import sys

import lamelle


def main() -> None:
    with lamelle.open(sys.argv[1]) as slide:
        print(slide.info)
        for i, level in enumerate(slide.levels):
            print(f"  level {i}: {level.width} x {level.height}, downsample {level.downsample:.4f}")
        for key, value in slide.properties.items():
            print(f"  {key} = {value}")
        if len(sys.argv) == 8:
            level, x, y, width, height = map(int, sys.argv[2:7])
            # x and y are in pixels of the level read
            pixels = slide.read(level=level, location=(x, y), size=(width, height))
            with open(sys.argv[7], "wb") as f:
                f.write(f"P6 {width} {height} 255\n".encode())
                f.write(pixels.tobytes())


if __name__ == "__main__":
    main()
