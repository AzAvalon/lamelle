"""A PyTorch dataset of patches read with lamelle, loaded by several worker processes.

    python torch_dataset.py CMU-1.svs

The dataset holds locations, not open slides: each worker process opens the slides it reads.
"""

import sys

import torch

import lamelle
from lamelle.torch import PatchDataset

PATCH = 224


def to_tensor(patch):
    """(224, 224, 3) uint8 to (3, 224, 224). A function, not a lambda: workers get it pickled."""
    return torch.from_numpy(patch).permute(2, 0, 1)


def main() -> None:
    location = sys.argv[1]
    with lamelle.open(location) as slide:
        mpp = (slide.info.mpp or (0.25, 0.25))[0]
        level = slide.best_level(0.5 / mpp)
        width, height = slide.levels[level].width, slide.levels[level].height
    patches = [(location, level, x, y) for y in range(0, height, PATCH) for x in range(0, width, PATCH)]

    dataset = PatchDataset(patches, PATCH, transform=to_tensor)
    loader = torch.utils.data.DataLoader(dataset, batch_size=64, num_workers=4)
    batches = 0
    for batch in loader:
        batches += 1
    print(f"{len(patches)} patches in {batches} batches of {tuple(batch.shape[1:])}")


if __name__ == "__main__":
    main()
