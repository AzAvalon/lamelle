"""Patches of slides as a PyTorch dataset, opened in each worker process.

    from lamelle.torch import PatchDataset

    ds = PatchDataset([("a.svs", 0, 0, 0), ("a.svs", 0, 224, 0)], size=224)
    loader = torch.utils.data.DataLoader(ds, batch_size=32, num_workers=8)

The dataset holds locations, never open slides: each worker process opens the slides it reads
on first use, on its own engine, and keeps the last ``max_open`` of them open. It works with any
start method, ``fork`` included. PyTorch is not imported here; ``DataLoader`` takes any object with
``__len__`` and ``__getitem__``.

Each process uses the package's engine, with the default settings. ``engine`` gives it another: a
function without arguments, called once in each process that reads. An engine itself cannot go to
another process. With the ``spawn`` start method the function is pickled, so it must be one defined
at the top level of a module::

    def small_engine():
        return lamelle.Engine(tile_cache="256MiB", threads=2)

    ds = PatchDataset(patches, size=224, engine=small_engine)
"""

from __future__ import annotations

import os
import threading
from collections import OrderedDict
from collections.abc import Callable, Sequence
from typing import Any

import numpy.typing as npt

from . import Engine, Format, Format16, Slide, default_engine

__all__ = ["PatchDataset"]

# In a child made by `fork`, the engines of the datasets of its parent: kept, never dropped, since
# dropping one there would touch threads that do not exist.
_inherited: list[Engine] = []


class PatchDataset:
    """One item per ``(location, level, x, y)`` of ``patches``: the ``size`` window of
    ``level`` at ``(x, y)`` (level pixels), passed through ``transform`` when given.

    ``max_open``: the slides each process keeps open, the least recently read closed first (an
    open slide holds its files and its parsed tables). ``engine``: makes the engine of each
    process that reads (default :func:`lamelle.default_engine`)."""

    def __init__(
        self,
        patches: Sequence[tuple[str | os.PathLike[str], int, int, int]],
        size: int | tuple[int, int],
        *,
        pixel_format: Format | Format16 = "rgb",
        transform: Callable[[npt.NDArray[Any]], Any] | None = None,
        max_open: int = 32,
        engine: Callable[[], Engine] = default_engine,
    ) -> None:
        if max_open < 1:
            raise ValueError(f"max_open must be at least 1, not {max_open}")
        self.patches = [(os.fspath(p[0]), p[1], p[2], p[3]) for p in patches]
        self.size = size
        self.pixel_format: Format | Format16 = pixel_format
        self.transform = transform
        self.max_open = max_open
        self.engine = engine
        self._forget()

    def _forget(self) -> None:
        """Starts with nothing open, as in a new process."""
        self._pid = os.getpid()
        self._lock = threading.Lock()
        self._opened_on: Engine | None = None
        # the least recently read first
        self._slides: OrderedDict[str, Slide] = OrderedDict()

    def __len__(self) -> int:
        return len(self.patches)

    def _slide(self, location: str) -> Slide:
        if self._pid != os.getpid():
            # a fork of the process that opened them: its slides and its engine are not used here
            if self._opened_on is not None:
                _inherited.append(self._opened_on)
            self._forget()
        with self._lock:
            slide = self._slides.get(location)
            if slide is not None:
                self._slides.move_to_end(location)
                return slide
            if self._opened_on is None:
                self._opened_on = self.engine()
            engine = self._opened_on
        # the other threads go on reading during an open; two may open the same slide
        slide = engine.open(location)
        with self._lock:
            slide = self._slides.setdefault(location, slide)
            self._slides.move_to_end(location)
            while len(self._slides) > self.max_open:
                # not closed: another thread may be reading it, and it closes after that read
                self._slides.popitem(last=False)
        return slide

    def __getitem__(self, i: int) -> Any:
        location, level, x, y = self.patches[i]
        patch = self._slide(location).read(level=level, location=(x, y), size=self.size, pixel_format=self.pixel_format)
        return self.transform(patch) if self.transform else patch

    def __getstate__(self) -> dict[str, Any]:
        # what is open stays in this process
        opened = ("_pid", "_lock", "_opened_on", "_slides")
        return {k: v for k, v in self.__dict__.items() if k not in opened}

    def __setstate__(self, state: dict[str, Any]) -> None:
        self.__dict__.update(state)
        self._forget()
