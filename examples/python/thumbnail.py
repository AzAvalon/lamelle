"""Saves a thumbnail of a slide as a PPM image (any viewer opens it; Pillow converts it).

    python thumbnail.py CMU-1.svs 1024 thumbnail.ppm
"""

import sys

import lamelle


def main() -> None:
    slide = lamelle.open(sys.argv[1])
    side = int(sys.argv[2])
    # the coarsest level large enough, read whole and resized once; aspect ratio kept
    image = slide.thumbnail(side, side)
    height, width = image.shape[:2]
    with open(sys.argv[3], "wb") as f:
        f.write(f"P6 {width} {height} 255\n".encode())
        f.write(image.tobytes())
    print(f"{width} x {height} -> {sys.argv[3]}")


if __name__ == "__main__":
    main()
