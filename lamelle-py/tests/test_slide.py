"""The blocking API: metadata, windows, arrays of the caller, errors, threads, pickling."""

import os
import pickle
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import numpy as np
import pytest
from conftest import LEVELS, expected

import lamelle


def test_metadata(grid: Path) -> None:
    with lamelle.open(grid) as s:
        assert s.info.container == "TIFF"
        assert s.info.flavor == "generic-tiff"
        assert s.info.vendor is None and s.info.mpp is None
        assert s.info.background == (255, 255, 255)
        assert s.dimensions == (1000, 700)
        assert [(lv.width, lv.height) for lv in s.levels] == LEVELS
        assert [lv.downsample for lv in s.levels] == [1.0, 2.0, 4.0]
        assert s.levels[1].shape == (350, 500)
        assert s.levels[1].tile_width == 128
        assert s.location == str(grid)
        assert s.properties["openslide.vendor"] == "generic-tiff"
        assert s.associated == []
        assert s.icc_profile() is None
        assert "generic-tiff" in repr(s)


def test_best_level_is_openslide_s(grid: Path) -> None:
    s = lamelle.open(grid)
    got = [s.best_level(d) for d in (0.5, 1, 1.99, 2, 3.9, 4, 100)]
    assert got == [0, 0, 0, 1, 1, 2, 2]


def test_read_is_level_coordinates(grid: Path) -> None:
    s = lamelle.open(grid)
    a = s.read(1, 100, 50, (300, 200))
    assert a.shape == (200, 300, 3) and a.dtype == np.uint8 and a.flags.c_contiguous
    np.testing.assert_array_equal(a, expected(100, 50, 300, 200))
    np.testing.assert_array_equal(s.read(0, 7, 9, 16), expected(7, 9, 16, 16))


def test_level0_coordinates(grid: Path) -> None:
    s = lamelle.open(grid)
    # the origin is divided by the level's downsample, the size stays in level pixels
    a = s.read(2, 400, 200, (50, 40), coords="level0")
    np.testing.assert_array_equal(a, expected(100, 50, 50, 40))


def test_outside_the_level_is_background_or_transparent(grid: Path) -> None:
    s = lamelle.open(grid)
    rgb = s.read(2, 200, 150, (100, 50))
    np.testing.assert_array_equal(rgb[:25, :50], expected(200, 150, 50, 25))
    assert (rgb[25:] == 255).all() and (rgb[:, 50:] == 255).all()
    rgba = s.read(2, 200, 150, (100, 50), format="rgba")
    assert rgba.shape == (50, 100, 4)
    assert (rgba[:25, :50, 3] == 255).all() and (rgba[25:, :, 3] == 0).all()


def test_other_formats(grid: Path) -> None:
    s = lamelle.open(grid)
    rgb = s.read(0, 3, 4, (8, 6))
    bgra = s.read(0, 3, 4, (8, 6), format="bgra")
    np.testing.assert_array_equal(bgra[..., 2::-1], rgb)
    # an RGB slide does not read as grey
    with pytest.raises(ValueError, match="Gray8"):
        s.read(0, 3, 4, (8, 6), format="gray")


def test_out_is_written_in_place(grid: Path) -> None:
    s = lamelle.open(grid)
    out = np.zeros((64, 96, 3), np.uint8)
    got = s.read(0, 10, 20, (96, 64), out=out)
    assert got is out
    np.testing.assert_array_equal(out, expected(10, 20, 96, 64))
    rgba = np.zeros((64, 96, 4), np.uint8)
    s.read(0, 10, 20, (96, 64), out=rgba, format="rgba")
    np.testing.assert_array_equal(rgba[..., :3], expected(10, 20, 96, 64))
    with pytest.raises(ValueError, match="shape"):
        s.read(0, 0, 0, (96, 64), out=np.zeros((64, 96, 4), np.uint8))
    with pytest.raises(ValueError, match="contiguous"):
        s.read(0, 0, 0, (64, 96), out=np.zeros((64, 96, 3), np.uint8).transpose(1, 0, 2))


def test_errors(grid: Path, tmp_path: Path) -> None:
    with pytest.raises(lamelle.SlideNotFoundError) as e:
        lamelle.open(tmp_path / "missing.svs")
    assert isinstance(e.value, FileNotFoundError)
    not_a_slide = tmp_path / "notes.txt"
    not_a_slide.write_text("hello")
    with pytest.raises(lamelle.UnknownFormatError):
        lamelle.open(not_a_slide)
    s = lamelle.open(grid)
    with pytest.raises(IndexError):
        s.read(3, 0, 0, 10)
    with pytest.raises(KeyError):
        s.read_associated("label")
    with pytest.raises(ValueError):
        s.read(0, 0, 0, 10, format="bgr")
    with pytest.raises(ValueError):
        s.read(0, 0, 0, 10, coords="pixels")
    assert issubclass(lamelle.StorageError, OSError)
    assert issubclass(lamelle.ForkError, lamelle.LamelleError)


def test_a_read_past_the_engine_limit_is_a_value_error(grid: Path) -> None:
    engine = lamelle.Engine(limits={"read_bytes": "1MiB"})
    s = engine.open(grid)
    assert s.read(0, 0, 0, 512).shape == (512, 512, 3)
    with pytest.raises(ValueError):
        s.read(0, 0, 0, 1024)


def test_closed_slide(grid: Path) -> None:
    with lamelle.open(grid) as s:
        assert not s.closed
    assert s.closed
    assert "closed" in repr(s)
    with pytest.raises(ValueError, match="closed"):
        s.read(0, 0, 0, 8)
    s.close()  # twice is fine


def test_threads_share_one_slide(grid: Path) -> None:
    s = lamelle.open(grid)
    spots = [(x, y) for x in range(0, 900, 97) for y in range(0, 600, 83)]

    def read(spot: tuple[int, int]) -> bool:
        x, y = spot
        return np.array_equal(s.read(0, x, y, 100), expected(x, y, 100, 100))

    with ThreadPoolExecutor(8) as pool:
        assert all(pool.map(read, spots))


def test_pickle_reopens(grid: Path) -> None:
    s = pickle.loads(pickle.dumps(lamelle.open(grid)))
    np.testing.assert_array_equal(s.read(0, 5, 5, 8), expected(5, 5, 8, 8))


def test_engines_are_separate(grid: Path) -> None:
    a, b = lamelle.Engine(tile_cache="8MiB", threads=2), lamelle.Engine(tile_cache=1 << 20)
    a.open(grid).read(0, 0, 0, 256)
    assert a.stats()["tiles"]["bytes"] > 0
    assert b.stats()["tiles"]["bytes"] == 0
    assert a.stats()["tiles"]["budget"] == 8 << 20
    assert a.stats()["pool"]["threads"] == 2
    assert a.stats()["store"] is None
    a.clear()
    assert a.stats()["tiles"]["bytes"] == 0
    assert lamelle.default_engine() is lamelle.default_engine()


@pytest.mark.parametrize(
    ("kwargs", "match"),
    [
        ({"tile_cache": "1 parsec"}, "unknown unit"),
        ({"tile_cache": "1.5B"}, "whole number"),
        ({"jpeg": "fast"}, "jpeg must be"),
        ({"limits": {"tag_bytes": 0}}, "tag_bytes"),
        ({"limits": {"no_such": 1}}, "unknown limit"),
        ({"disk_cache_max": 1}, "need disk_cache_dir"),
    ],
)
def test_bad_settings(kwargs: dict, match: str) -> None:
    with pytest.raises(ValueError, match=match):
        lamelle.Engine(**kwargs)


@pytest.mark.skipif(
    os.name != "posix" or sys.platform == "darwin", reason="a file name of any bytes (not APFS)"
)
def test_a_non_utf8_path_is_refused(grid: Path, tmp_path: Path) -> None:
    # the library refuses it at open, so a slide never holds a location that pickles wrong
    odd = tmp_path / os.fsdecode(b"grid-\xff.tif")
    odd.write_bytes(grid.read_bytes())
    with pytest.raises(lamelle.InvalidLocationError, match="UTF-8"):
        lamelle.open(odd)
