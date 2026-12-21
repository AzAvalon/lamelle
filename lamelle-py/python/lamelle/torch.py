"""Patches of slides as a PyTorch dataset, opened in each worker process.

    from lamelle.torch import PatchDataset

    ds = PatchDataset([("a.svs", 0, 0, 0), ("a.svs", 0, 224, 0)], size=224)
    loader = torch.utils.data.DataLoader(ds, batch_size=32, num_workers=8)

The dataset holds locations, never open slides: each worker process opens the slides it reads
on first use, on its own engine. It works with any start method, ``fork`` included. PyTorch is
not imported here; ``DataLoader`` takes any object with ``__len__`` and ``__getitem__``.
"""

from __future__ import annotations

import os
from collections.abc import Callable, Sequence
from typing import TYPE_CHECKING, Any

import numpy as np
import numpy.typing as npt

from . import Slide, open as _open

if TYPE_CHECKING:
    from . import Format

__all__ = ["PatchDataset"]


class PatchDataset:
    """One item per ``(location, level, x, y)`` of ``patches``: the ``size`` window of
    ``level`` at ``(x, y)`` (level pixels), passed through ``transform`` when given."""

    def __init__(
        self,
        patches: Sequence[tuple[str | os.PathLike[str], int, int, int]],
        size: int | tuple[int, int],
        *,
        pixel_format: Format = "rgb",
        transform: Callable[[npt.NDArray[np.uint8]], Any] | None = None,
    ) -> None:
        self.patches = [(os.fspath(p[0]), p[1], p[2], p[3]) for p in patches]
        self.size = size
        self.pixel_format: Format = pixel_format
        self.transform = transform
        self._pid = 0
        self._slides: dict[str, Slide] = {}

    def __len__(self) -> int:
        return len(self.patches)

    def _slide(self, location: str) -> Slide:
        if self._pid != os.getpid():
            # a new process (a worker, or a fork of one): nothing opened elsewhere is used
            self._slides = {}
            self._pid = os.getpid()
        slide = self._slides.get(location)
        if slide is None:
            slide = self._slides[location] = _open(location)
        return slide

    def __getitem__(self, i: int) -> Any:
        location, level, x, y = self.patches[i]
        patch = self._slide(location).read(level=level, location=(x, y), size=self.size, pixel_format=self.pixel_format)
        return self.transform(patch) if self.transform else patch

    def __getstate__(self) -> dict[str, Any]:
        state = self.__dict__.copy()
        state["_slides"], state["_pid"] = {}, 0
        return state
