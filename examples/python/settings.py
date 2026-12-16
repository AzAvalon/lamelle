"""Builds an engine with its own settings, then reports its state at run time.

    python settings.py CMU-1.svs
"""

import sys

import lamelle


def main() -> None:
    engine = lamelle.Engine(
        tile_cache="1GiB",  # decoded tiles of every slide of this engine together
        threads=4,  # in a container: from the CPUs it is given, not the machine's
        limits={"read_bytes": 64 << 20},  # clients choose the regions: refuse large ones
    )
    print(engine)

    slide = engine.open(sys.argv[1])
    slide.read(level=len(slide.levels) - 1, location=(0, 0), size=1024)
    print(f"tile cache in use: {engine.stats()['tiles']['bytes'] >> 10} KiB")
    engine.clear()

    try:
        slide.read(level=0, location=(0, 0), size=8192)  # 8192 x 8192 x 3 bytes: 192 MiB
    except ValueError as e:  # a request past a limit is the caller's error
        print(f"8192 x 8192 refused: {e}")


if __name__ == "__main__":
    main()
