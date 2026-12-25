"""Processes: the fork guard, the module engine of a forked child, the patch dataset."""

import gc
import multiprocessing as mp
import os
from collections.abc import Callable
import pickle
import signal
import sys
import threading
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from types import ModuleType, SimpleNamespace
from typing import TypeVar

import numpy as np
import pytest
from conftest import expected

import lamelle
from lamelle.torch import PatchDataset, process_engine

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
        open_before = not _PARENT[0].closed
        _PARENT[0].close()
        return f"ForkError: {e}" if open_before and _PARENT[0].closed else "not closed"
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


def _drop_in_child(held: list[object]) -> int:
    """Forks a child that raises `ForkError` on the slide of `held`, then frees all of it, and
    returns the child's exit status: 0, or minus the signal that ended it. A child that hangs is
    ended after 30 s."""
    pid = os.fork()
    if pid == 0:
        status = 1
        try:
            signal.alarm(30)
            slide = held[1]
            assert isinstance(slide, lamelle.Slide)
            try:
                slide.read(level=0, location=(0, 0), size=8)
            except lamelle.ForkError:
                del slide
                held.clear()
                gc.collect()
                status = 0
        finally:
            os._exit(status)
    return os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1])


@fork_only
@pytest.mark.parametrize("remote", [False, True])
def test_a_forked_child_frees_what_the_parent_made(
    remote: bool, grid: Path, server: tuple[str, list[str]], tmp_path: Path, capfd: pytest.CaptureFixture[str]
) -> None:
    """An engine, a slide, a pyramid and a stream of the parent, freed in children made while other threads of
    the parent read. With a disk cache, an engine that ends waits for a thread of its own."""
    store = lamelle.StoreOptions(disk_cache=lamelle.DiskCache(directory=tmp_path))
    engine = lamelle.Engine(store=store)
    held: list[object] = [engine, engine.open(server[0] if remote else grid)]
    del engine
    assert isinstance(held[1], lamelle.Slide)
    held.append(lamelle.DeepZoom(held[1], tile_size=254))
    held[1].read(level=0, location=(0, 0), size=512)
    # a stream with images left to read
    patches = held[1].read_stream([lamelle.ReadRequest(level=0, location=(n, n), size=64) for n in range(200)])
    next(patches)
    held.append(patches)
    del patches
    other, stop = lamelle.Engine().open(grid), threading.Event()

    def reads() -> None:
        while not stop.is_set():
            other.read(level=0, location=(0, 0), size=512)

    with ThreadPoolExecutor(4) as threads:
        reading = [threads.submit(reads) for _ in range(4)]
        try:
            assert [_drop_in_child(held) for _ in range(8)] == [0] * 8
        finally:
            stop.set()
        for r in reading:
            r.result()
    assert "panicked" not in capfd.readouterr().err
    # the parent's go on
    np.testing.assert_array_equal(held[1].read(level=0, location=(1, 2), size=4), expected(1, 2, 4, 4))


@fork_new_engine
def test_open_in_a_forked_child_works(grid: Path) -> None:
    lamelle.open(grid).read(level=0, location=(0, 0), size=8)
    assert _in_child(_open_in_child, str(grid)) is True


@fork_new_engine
def test_open_in_a_child_forked_while_a_thread_holds_the_module_lock(grid: Path) -> None:
    held, release = threading.Event(), threading.Event()

    def hold() -> None:
        with lamelle._lock:  # type: ignore[attr-defined]
            held.set()
            release.wait()

    thread = threading.Thread(target=hold)
    thread.start()
    held.wait()
    try:
        assert _in_child(_open_in_child, str(grid)) is True
    finally:
        release.set()
        thread.join()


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


def test_patch_dataset_keeps_the_last_slides_open(grid: Path, tmp_path: Path) -> None:
    paths = [tmp_path / f"{i}.tif" for i in range(4)]
    for path in paths:
        path.write_bytes(grid.read_bytes())
    ds = PatchDataset([(p, 0, 0, 0) for p in paths], size=8, max_open=2)
    for i in (0, 1, 0, 2):
        np.testing.assert_array_equal(ds[i], expected(0, 0, 8, 8))
    # 1 is the least recently read when 2 opens
    assert list(ds._slides) == [str(paths[0]), str(paths[2])]
    assert PatchDataset([], size=8).max_open == 32
    with pytest.raises(ValueError, match="max_open"):
        PatchDataset([], size=8, max_open=0)


def test_patch_dataset_reads_from_threads_past_max_open(grid: Path, tmp_path: Path) -> None:
    paths = [tmp_path / f"{i}.tif" for i in range(6)]
    for path in paths:
        path.write_bytes(grid.read_bytes())
    ds = PatchDataset([(p, 0, 0, 0) for p in paths], size=8, max_open=1)
    with ThreadPoolExecutor(6) as threads:
        for patch in threads.map(ds.__getitem__, [i % 6 for i in range(300)]):
            np.testing.assert_array_equal(patch, expected(0, 0, 8, 8))
    assert len(ds._slides) == 1


_MADE: list[tuple[int, lamelle.Engine]] = []


def _own_engine() -> lamelle.Engine:
    _MADE.append((os.getpid(), lamelle.Engine(tile_cache="1MiB", threads=1)))
    return _MADE[-1][1]


def _items_on_own_engine(ds: PatchDataset) -> tuple[int, list[int], int]:
    ds[0], ds[1]
    return os.getpid(), [pid for pid, _ in _MADE], _MADE[-1][1].stats()["reads"]["reads"]


@fork_new_engine
def test_patch_dataset_makes_its_engine_once_per_process(grid: Path) -> None:
    _MADE.clear()
    ds = PatchDataset([(grid, 0, 0, 0), (grid, 0, 224, 0)], size=224, engine=_own_engine)
    assert _MADE == []
    parent, made, reads = _items_on_own_engine(ds)
    assert (made, reads) == ([parent], 2)
    # pickled into the child: its own engine, made once
    child, made, reads = _in_child(_items_on_own_engine, ds)
    assert (made, reads) == ([parent, child], 2)
    # inherited by the child: the parent's engine and slides are not used there
    _DATASET[:] = [ds]
    child, made, reads = _in_child(_items_of_the_parents)
    assert (made, reads) == ([parent, child], 2)


@pytest.fixture
def worker_of_four(monkeypatch: pytest.MonkeyPatch) -> None:
    """PyTorch as a worker of four sees it."""
    data = ModuleType("torch.utils.data")
    data.get_worker_info = lambda: SimpleNamespace(num_workers=4)  # type: ignore[attr-defined]
    monkeypatch.setitem(sys.modules, "torch.utils.data", data)


def test_outside_a_loader_worker_the_engine_is_the_packages() -> None:
    assert process_engine() is lamelle.default_engine()


def _engines_of_two_datasets(path: str) -> tuple[int, int]:
    engines: list[lamelle.Engine] = []
    for _ in range(2):
        ds = PatchDataset([(path, 0, 0, 0)], size=8)
        ds[0]
        assert ds._opened_on is not None
        engines.append(ds._opened_on)
    return len({id(engine) for engine in engines}), engines[0].stats()["reads"]["reads"]


@fork_new_engine
@pytest.mark.usefixtures("worker_of_four")
def test_the_datasets_of_a_loader_worker_share_an_engine(grid: Path) -> None:
    assert _engines_of_two_datasets(str(grid))[0] == 1
    # a child of that worker makes its own, once
    assert _in_child(_engines_of_two_datasets, str(grid)) == (1, 2)


@pytest.mark.usefixtures("worker_of_four")
def test_a_loader_worker_has_its_part_of_the_defaults() -> None:
    whole, part = lamelle.default_engine().config(), process_engine().config()
    assert (part["tile_cache"], part["block_cache"]) == (whole["tile_cache"] // 4, whole["block_cache"] // 4)
    assert part["metadata_cache"] == whole["metadata_cache"] // 4
    assert part["deepzoom_cache"] == whole["deepzoom_cache"] // 4
    assert part["threads"] == max(1, whole["threads"] // 4)


_DATASET: list[PatchDataset] = []


def _items_of_the_parents() -> tuple[int, list[int], int]:
    return _items_on_own_engine(_DATASET[0])
