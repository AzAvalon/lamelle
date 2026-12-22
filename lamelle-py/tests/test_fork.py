"""Processes: the fork guard, the module engine of a forked child, the patch dataset."""

import multiprocessing as mp
import os
from collections.abc import Callable
import pickle
import sys
from pathlib import Path
from typing import TypeVar

import numpy as np
import pytest
from conftest import expected

import lamelle
from lamelle.torch import PatchDataset

fork_only = pytest.mark.skipif(
    sys.platform == "win32" or "fork" not in mp.get_all_start_methods(), reason="needs fork"
)
# a forked child that starts threads of its own: hangs on macOS, where forking a process that
# runs threads is unsafe (CPython's default there is spawn)
fork_new_engine = pytest.mark.skipif(
    sys.platform in ("win32", "darwin") or "fork" not in mp.get_all_start_methods(),
    reason="needs a fork that can start threads (not macOS)",
)


T = TypeVar("T")


def _in_child(target: Callable[..., T], *args: object) -> T:
    """Runs `target(*args)` in a forked child and returns what it returns; a child that hangs
    fails the test after 30 s instead of hanging it."""
    ctx = mp.get_context("fork")
    with ctx.Pool(1) as pool:
        return pool.apply_async(target, args).get(timeout=30)


def _use_parent_slide() -> str:
    try:
        _PARENT[0].read(level=0, location=(0, 0), size=8)
    except lamelle.ForkError as e:
        return f"ForkError: {e}"
    return "no error"


def _use_parent_engine() -> str:
    try:
        _PARENT_ENGINE[0].open(_PARENT[0].location)
    except lamelle.ForkError:
        return "ForkError"
    return "no error"


def _open_in_child(path: str) -> bool:
    s = lamelle.open(path)
    return bool(np.array_equal(s.read(level=0, location=(3, 3), size=8), expected(3, 3, 8, 8)))


_PARENT: list = []
_PARENT_ENGINE: list = []


@fork_only
def test_a_parent_slide_in_a_forked_child_raises(grid: Path) -> None:
    _PARENT[:] = [lamelle.open(grid)]
    _PARENT_ENGINE[:] = [lamelle.default_engine()]
    _PARENT[0].read(level=0, location=(0, 0), size=8)  # the parent's engine is running
    got = _in_child(_use_parent_slide)
    assert got.startswith("ForkError") and "worker" in got
    assert _in_child(_use_parent_engine) == "ForkError"
    # the parent goes on
    np.testing.assert_array_equal(_PARENT[0].read(level=0, location=(1, 2), size=4), expected(1, 2, 4, 4))


@fork_new_engine
def test_open_in_a_forked_child_works(grid: Path) -> None:
    lamelle.open(grid).read(level=0, location=(0, 0), size=8)
    assert _in_child(_open_in_child, str(grid)) is True


def _read_pickled(blob: bytes) -> bool:
    s = pickle.loads(blob)
    return bool(np.array_equal(s.read(level=0, location=(9, 9), size=4), expected(9, 9, 4, 4)))


@fork_new_engine
def test_a_pickled_slide_reopens_in_the_child(grid: Path) -> None:
    blob = pickle.dumps(lamelle.open(grid))
    assert _in_child(_read_pickled, blob) is True


def _dataset_items(ds: PatchDataset) -> tuple[int, bool]:
    a = ds[1]
    return os.getpid(), bool(np.array_equal(a, expected(224, 0, 224, 224)))


@fork_new_engine
def test_patch_dataset_opens_in_each_process(grid: Path) -> None:
    ds = PatchDataset([(grid, 0, 0, 0), (grid, 0, 224, 0)], size=224)
    assert len(ds) == 2
    np.testing.assert_array_equal(ds[0], expected(0, 0, 224, 224))  # opened in the parent
    pid, same = _in_child(_dataset_items, ds)
    assert pid != os.getpid() and same
    ds2 = PatchDataset([(grid, 1, 5, 5)], size=(8, 4), transform=lambda a: a.sum())
    assert ds2[0] == expected(5, 5, 8, 4).sum()
    assert pickle.loads(pickle.dumps(ds))._slides == {}
