"""Prints what a slide says about itself, and saves its associated images (label, macro,
thumbnail...) and its ICC profile.

    python metadata.py CMU-1.svs out/
"""

import pathlib
import sys

import lamelle


def save_ppm(path: pathlib.Path, image) -> None:
    height, width = image.shape[:2]
    with open(path, "wb") as f:
        f.write(f"P6 {width} {height} 255\n".encode())
        f.write(image.tobytes())


def main() -> None:
    slide = lamelle.open(sys.argv[1])
    out = pathlib.Path(sys.argv[2])
    out.mkdir(parents=True, exist_ok=True)

    info = slide.info
    print(f"{info.container} ({info.flavor}), {slide.dimensions}, mpp {info.mpp}")
    print(f"objective {info.objective_power}, scanned area {info.bounds}")
    for i, level in enumerate(slide.levels):
        print(f"  level {i}: {level.width} x {level.height}, downsample {level.downsample:.3f}")
    for key in ("openslide.vendor", "openslide.objective-power", "openslide.mpp-x"):
        print(f"  {key} = {slide.properties.get(key)}")
    for x, y, width, height in slide.data_regions(0):
        print(f"  data at ({x}, {y}), {width} x {height}")

    for name in slide.associated:
        image = slide.read_associated(name)  # RGB
        save_ppm(out / f"{name}.ppm", image)
        print(f"  associated image {name}: {image.shape[1]} x {image.shape[0]}")

    icc = slide.icc_profile()
    if icc is not None:
        (out / "profile.icc").write_bytes(icc)
        print(f"  ICC profile: {len(icc)} bytes")


if __name__ == "__main__":
    main()
