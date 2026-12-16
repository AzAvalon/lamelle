"""Reads every 224 x 224 patch of a slide at about 0.5 um/px from 8 threads, and reports the
throughput: the pattern of a model's inference over a slide.

    python patches.py CMU-1.svs [threads]

A slide is shared by every thread: reads release the GIL and run in parallel.
"""

import sys
import time
from concurrent.futures import ThreadPoolExecutor

import lamelle


def main() -> None:
    slide = lamelle.open(sys.argv[1])
    threads = int(sys.argv[2]) if len(sys.argv) > 2 else 8
    mpp = (slide.info.mpp or (0.25, 0.25))[0]
    level = slide.best_level(0.5 / mpp)
    width, height = slide.levels[level].width, slide.levels[level].height
    spots = [(x, y) for y in range(0, height, 224) for x in range(0, width, 224)]
    start = time.perf_counter()
    with ThreadPoolExecutor(threads) as pool:
        for _ in pool.map(lambda xy: slide.read(level=level, location=xy, size=224), spots):
            pass
    elapsed = time.perf_counter() - start
    print(f"{len(spots)} patches of level {level} in {elapsed:.2f} s: {len(spots) / elapsed:.0f}/s")


if __name__ == "__main__":
    main()
