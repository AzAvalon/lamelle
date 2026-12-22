"""The blocking API: metadata, windows, arrays of the caller, errors, threads, pickling."""

import errno
import functools
import os
import pickle
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any

import numpy as np
import pytest
from conftest import LEVELS, expected

import lamelle
from lamelle import Format16


def test_required_arguments(grid: Path) -> None:
    with lamelle.open(grid) as slide:
        for kwargs in (
            {"location": (0, 0), "size": 8},
            {"location": (0, 0), "level": 0},
            {"level": 0, "size": 8},
        ):
            with pytest.raises(TypeError):
                slide.read(**kwargs)
        with pytest.raises(TypeError):
            slide.read(0, 0, 0, 8)  # type: ignore[call-overload]
        with pytest.raises(TypeError):
            lamelle.DeepZoom(slide)  # type: ignore[call-arg]
        with pytest.raises(TypeError):
            lamelle.DiskCache(max_size="1GiB")  # type: ignore[call-arg]


def test_unsupported_output_depth(grid: Path) -> None:
    with lamelle.open(grid) as slide:
        for fmt in ("gray16", "rgb16"):
            with pytest.raises(ValueError):
                slide.read(level=0, location=(0, 0), size=16, pixel_format=fmt)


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
        assert s.images[0].channels == 3 and s.images[0].levels[1].width == 500
        assert s.images[0].bytes_per_sample == 1
        grid_of_0 = s.tiles(0)
        assert grid_of_0 is not None and (grid_of_0.cols, grid_of_0.rows) == (8, 6)
        with pytest.raises(IndexError):
            s.tiles(len(s.levels))
        assert s.has_data(level=0, location=(0, 0), size=32)
        assert not s.has_data(level=0, location=(1000, 700), size=32)
        assert s.location == str(grid)
        assert s.properties["openslide.vendor"] == "generic-tiff"
        assert s.associated == []
        assert s.icc_profile() is None
        assert "generic-tiff" in repr(s)


def test_repr_shows_python_values(grid: Path) -> None:
    s = lamelle.open(grid)
    assert repr(s) == f"Slide({str(grid)!r}, flavor='generic-tiff', dimensions=(1000, 700), levels=3)"
    assert repr(s.info) == (
        "Info(container='TIFF', vendor=None, flavor='generic-tiff', mpp=None, objective_power=None)"
    )
    s.close()
    assert repr(s) == f"Slide({str(grid)!r}, closed)"


def test_best_level_is_openslide_s(grid: Path) -> None:
    s = lamelle.open(grid)
    got = [s.best_level(d) for d in (0.5, 1, 1.99, 2, 3.9, 4, 100)]
    assert got == [0, 0, 0, 1, 1, 2, 2]


def test_read_is_level_coordinates(grid: Path) -> None:
    s = lamelle.open(grid)
    a = s.read(level=1, location=(100, 50), size=(300, 200))
    assert a.shape == (200, 300, 3) and a.dtype == np.uint8 and a.flags.c_contiguous
    np.testing.assert_array_equal(a, expected(100, 50, 300, 200))
    np.testing.assert_array_equal(s.read(level=0, location=(7, 9), size=16), expected(7, 9, 16, 16))


def test_level0_coordinates(grid: Path) -> None:
    s = lamelle.open(grid)
    # the origin is divided by the level's downsample, the size stays in level pixels
    a = s.read(level=2, location_level0=(400, 200), size=(50, 40))
    np.testing.assert_array_equal(a, expected(100, 50, 50, 40))


def test_reduce_reads_at_a_fraction_of_the_level(tmp_path: Path) -> None:
    Image = pytest.importorskip("PIL.Image")
    path = tmp_path / "flat.tif"
    Image.new("RGB", (256, 128), (200, 40, 90)).save(path, compression="jpeg")
    with lamelle.open(path) as s:
        full = s.read(level=0, location=(0, 0), size=(64, 32))
        half = s.read(level=0, location=(8, 4), size=(64, 32), reduce=1)
        assert half.shape == (32, 64, 3)
        np.testing.assert_allclose(half, full, atol=2)
        np.testing.assert_array_equal(
            s.read(level=0, location_level0=(16, 8), size=(64, 32), reduce=1), half
        )
        for bad in (-1, 256, 8):
            with pytest.raises(ValueError):
                s.read(level=0, location=(0, 0), size=8, reduce=bad)


def test_reduce_is_refused_where_the_codec_cannot(grid: Path) -> None:
    with lamelle.open(grid) as s, pytest.raises(ValueError, match="does not decode"):
        s.read(level=0, location=(0, 0), size=8, reduce=1)


def test_outside_the_level_is_background_or_transparent(grid: Path) -> None:
    s = lamelle.open(grid)
    rgb = s.read(level=2, location=(200, 150), size=(100, 50))
    np.testing.assert_array_equal(rgb[:25, :50], expected(200, 150, 50, 25))
    assert (rgb[25:] == 255).all() and (rgb[:, 50:] == 255).all()
    rgba = s.read(level=2, location=(200, 150), size=(100, 50), pixel_format="rgba")
    assert rgba.shape == (50, 100, 4)
    assert (rgba[:25, :50, 3] == 255).all() and (rgba[25:, :, 3] == 0).all()


def test_other_formats(grid: Path) -> None:
    s = lamelle.open(grid)
    rgb = s.read(level=0, location=(3, 4), size=(8, 6))
    bgra = s.read(level=0, location=(3, 4), size=(8, 6), pixel_format="bgra")
    np.testing.assert_array_equal(bgra[..., 2::-1], rgb)
    # an RGB slide does not read as grey
    with pytest.raises(ValueError, match="Gray8"):
        s.read(level=0, location=(3, 4), size=(8, 6), pixel_format="gray")


def test_out_is_written_in_place(grid: Path) -> None:
    s = lamelle.open(grid)
    out = np.zeros((64, 96, 3), np.uint8)
    got = s.read(level=0, location=(10, 20), size=(96, 64), out=out)
    assert got is out
    np.testing.assert_array_equal(out, expected(10, 20, 96, 64))
    rgba = np.zeros((64, 96, 4), np.uint8)
    s.read(level=0, location=(10, 20), size=(96, 64), out=rgba, pixel_format="rgba")
    np.testing.assert_array_equal(rgba[..., :3], expected(10, 20, 96, 64))
    with pytest.raises(ValueError, match="shape"):
        s.read(level=0, location=(0, 0), size=(96, 64), out=np.zeros((64, 96, 4), np.uint8))
    with pytest.raises(ValueError, match="contiguous"):
        s.read(level=0, location=(0, 0), size=(64, 96), out=np.zeros((64, 96, 3), np.uint8).transpose(1, 0, 2))
    with pytest.raises(ValueError, match="out must be a uint8 array, got float32"):
        s.read(level=0, location=(0, 0), size=(96, 64), out=np.zeros((64, 96, 3), np.float32))
    with pytest.raises(TypeError, match="out must be a numpy.ndarray, got list"):
        s.read(level=0, location=(0, 0), size=8, out=[0] * 192)  # type: ignore[call-overload]


def test_pairs_are_any_sequence_of_two_ints(grid: Path) -> None:
    s = lamelle.open(grid)
    want = expected(7, 9, 16, 12)
    for at in ([7, 9], np.array([7, 9]), (np.int64(7), np.int32(9)), np.array([7, 9], np.uint16)):
        np.testing.assert_array_equal(s.read(level=0, location=at, size=(16, 12)), want)  # type: ignore[arg-type]
    for size in ([16, 12], np.array([16, 12]), (np.int64(16), 12)):
        np.testing.assert_array_equal(s.read(level=0, location=(7, 9), size=size), want)  # type: ignore[arg-type]
    assert s.read(level=0, location=(0, 0), size=np.int64(8)).shape == (8, 8, 3)
    np.testing.assert_array_equal(
        s.read(level=2, location_level0=[400, 200], size=[50, 40]), expected(100, 50, 50, 40)
    )
    assert s.has_data(level=0, location=[0, 0], size=[32, 32])
    assert s.has_data(level=0, location=np.array([0, 0]), size=np.array([32, 32]))
    for bad in ((1.5, 2), (1, 2, 3), [1], "ab", 7, np.array([1.0, 2.0]), np.array([[1, 2], [3, 4]])):
        with pytest.raises(TypeError, match=r"location must be a pair of ints \(x, y\)"):
            s.read(level=0, location=bad, size=8)  # type: ignore[arg-type]
    with pytest.raises(TypeError, match="location_level0 must be a pair of ints"):
        s.read(level=0, location_level0=[1.0, 2.0], size=8)  # type: ignore[list-item]
    with pytest.raises(TypeError, match="location must be a pair of ints"):
        s.has_data(level=0, location=(0,), size=8)  # type: ignore[arg-type]
    # the wrong type or shape: TypeError; a negative side: ValueError
    for bad_size in ((1, 2, 3), [1.5, 2], "ab", 2.0, np.array([[1, 2], [3, 4]])):
        with pytest.raises(TypeError, match="size must be"):
            s.read(level=0, location=(0, 0), size=bad_size)  # type: ignore[arg-type]
    with pytest.raises(ValueError, match="size must be"):
        s.read(level=0, location=(0, 0), size=-1)
    with pytest.raises(TypeError, match="size must be"):
        s.has_data(level=0, location=(0, 0), size=[1])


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
        s.read(level=3, location=(0, 0), size=10)
    with pytest.raises(KeyError):
        s.read_associated("label")
    with pytest.raises(ValueError):
        s.read(level=0, location=(0, 0), size=10, pixel_format="bgr")  # type: ignore[call-overload]
    with pytest.raises(TypeError):
        s.read(level=0, size=10, location=(0, 0), location_level0=(0, 0))  # type: ignore[call-overload]
    assert issubclass(lamelle.StorageError, OSError)
    assert issubclass(lamelle.ForkError, lamelle.LamelleError)


def test_a_read_past_the_engine_limit_is_a_value_error(grid: Path) -> None:
    engine = lamelle.Engine(limits={"read_bytes": "1MiB"})
    s = engine.open(grid)
    assert s.read(level=0, location=(0, 0), size=512).shape == (512, 512, 3)
    with pytest.raises(ValueError):
        s.read(level=0, location=(0, 0), size=1024)


def test_closed_slide(grid: Path) -> None:
    with lamelle.open(grid) as s:
        assert not s.closed
    assert s.closed
    assert "closed" in repr(s)
    with pytest.raises(ValueError, match="closed"):
        s.read(level=0, location=(0, 0), size=8)
    s.close()  # twice is fine


def test_threads_share_one_slide(grid: Path) -> None:
    s = lamelle.open(grid)
    spots = [(x, y) for x in range(0, 900, 97) for y in range(0, 600, 83)]

    def read(spot: tuple[int, int]) -> bool:
        x, y = spot
        return np.array_equal(s.read(level=0, location=(x, y), size=100), expected(x, y, 100, 100))

    with ThreadPoolExecutor(8) as pool:
        assert all(pool.map(read, spots))


def test_pickle_reopens(grid: Path) -> None:
    s = pickle.loads(pickle.dumps(lamelle.open(grid)))
    np.testing.assert_array_equal(s.read(level=0, location=(5, 5), size=8), expected(5, 5, 8, 8))


def test_engines_are_separate(grid: Path) -> None:
    a, b = lamelle.Engine(tile_cache="8MiB", threads=2), lamelle.Engine(tile_cache=1 << 20)
    a.open(grid).read(level=0, location=(0, 0), size=256)
    assert a.stats()["tiles"]["bytes"] > 0
    assert b.stats()["tiles"]["bytes"] == 0
    assert a.stats()["tiles"]["budget"] == 8 << 20
    assert a.stats()["pool"]["threads"] == 2
    assert a.stats()["store"] is None
    a.clear()
    assert a.stats()["tiles"]["bytes"] == 0
    assert lamelle.default_engine() is lamelle.default_engine()


def test_reads_are_measured(grid: Path) -> None:
    engine = lamelle.Engine(threads=2)
    s = engine.open(grid)
    before = engine.stats()
    s.read(level=0, location=(0, 0), size=(16, 8))
    one = engine.stats()["reads"]["latency"]
    assert one["max"] == one["sum"] > 0
    out = np.empty((8, 16, 3), dtype=np.uint8)
    s.read(level=0, location=(0, 0), size=(16, 8), out=out)
    with pytest.raises(IndexError):
        s.read(level=3, location=(0, 0), size=(16, 8))
    reads = engine.stats()["reads"]
    assert before["reads"]["latency"]["buckets"] == []
    assert (reads["reads"], reads["pixels"], reads["failed"]) == (2, 256, 1)
    latency = reads["latency"]
    assert latency["count"] == 2 and latency["sum"] > 0
    assert latency["p50"] <= latency["p90"] <= latency["p95"] <= latency["p99"]
    assert one["max"] <= latency["max"] <= latency["sum"]
    assert sum(c for _, c in latency["buckets"]) == 2
    pool = engine.stats()["pool"]
    assert pool["decode"]["count"] >= 1 and pool["busy_seconds"] > 0
    assert pool["wait"]["count"] <= pool["decode"]["count"]
    mine = s.stats()
    assert (mine["reads"], mine["pixels"], mine["failed"], mine["cancelled"]) == (
        2,
        256,
        1,
        0,
    )
    assert mine["read_seconds"] == pytest.approx(latency["sum"])
    with engine.open(grid) as other:
        assert other.stats()["reads"] == 0
        other.read(level=1, location=(0, 0), size=8)
    assert s.stats() == mine
    s.close()
    with pytest.raises(ValueError):
        s.stats()
    engine.clear()
    assert engine.stats()["reads"]["reads"] == 3


@pytest.mark.parametrize(
    ("kwargs", "match"),
    [
        ({"tile_cache": "1 parsec"}, "unknown unit"),
        ({"tile_cache": "1.5B"}, "whole number"),
        ({"limits": {"tag_bytes": 0}}, "tag_bytes"),
        ({"limits": {"no_such": 1}}, "unknown limit"),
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


@pytest.mark.parametrize("mmap", [None, True, False])
def test_open_takes_mmap(grid: Path, mmap: bool | None) -> None:
    with lamelle.open(grid, mmap=mmap) as s:
        np.testing.assert_array_equal(s.read(level=2, location=(10, 20), size=(30, 40)), expected(10, 20, 30, 40))
    with pytest.raises(TypeError):
        lamelle.open(grid, True)  # type: ignore[misc]


@pytest.mark.parametrize(
    ("pixel_format", "name", "channels"), [("gray16", "Gray16", 1), ("rgb16", "Rgb16", 3)]
)
def test_sixteen_bit_formats(
    grid: Path, pixel_format: Format16, name: str, channels: int
) -> None:
    # no slide of the tests holds 16-bit pixels: the formats are known, and an 8-bit image
    # refuses them
    with lamelle.open(grid) as s:
        with pytest.raises(ValueError, match=f"does not read as {name}"):
            s.read(level=0, location=(0, 0), size=8, pixel_format=pixel_format)
        out = np.zeros((8, 8, channels), np.uint16)
        with pytest.raises(ValueError, match=f"does not read as {name}"):
            s.read(level=0, location=(0, 0), size=8, pixel_format=pixel_format, out=out)
        with pytest.raises(ValueError, match="out must be a uint16 array"):
            s.read(
                level=0, location=(0, 0), size=8, pixel_format=pixel_format,
                out=np.zeros((8, 8, channels), np.uint8),  # type: ignore[call-overload]
            )


def test_image_argument(grid: Path) -> None:
    with lamelle.open(grid) as s:
        assert s.has_data(level=2, location_level0=(400, 200), size=8, image=0)
        assert s.data_regions(0, image=0) == s.data_regions(0)
        tiles = s.tiles(0, image=0)
        assert tiles is not None and tiles.cols == 8
        for call in (
            lambda: s.has_data(level=0, location=(0, 0), size=8, image=1),
            lambda: s.data_regions(0, image=1),
            lambda: s.tiles(0, image=1),
        ):
            with pytest.raises(IndexError):
                call()


def test_aliases_are_importable() -> None:
    from lamelle import Bytes, Format, Format16, Location, Pixels, Pixels16, Point, Rect, Size

    assert all((Bytes, Format, Format16, Location, Pixels, Pixels16, Point, Rect, Size))


def test_a_pickled_slide_keeps_its_mmap_and_a_closed_one_does_not_pickle(grid: Path) -> None:
    for mmap in (True, False):
        s = lamelle.open(grid, mmap=mmap)
        reduced: Any = s.__reduce__()
        reopen, args = reduced
        assert isinstance(reopen, functools.partial)
        assert (reopen.func, reopen.keywords, args) == (lamelle.open, {"mmap": mmap}, (str(grid),))
        again = pickle.loads(pickle.dumps(pickle.loads(pickle.dumps(s))))
        assert again.__reduce__()[0].keywords == {"mmap": mmap}
    assert lamelle.open(grid).__reduce__()[0] is lamelle.open
    s.close()
    with pytest.raises(ValueError, match="closed"):
        pickle.dumps(s)


def test_values_compare_and_hash_by_value(grid: Path) -> None:
    with lamelle.open(grid) as a, lamelle.open(grid) as b:
        for one, two in (
            (a.info, b.info),
            (a.levels[1], b.levels[1]),
            (a.images[0], b.images[0]),
            (a.tiles(0), b.tiles(0)),
        ):
            assert one is not two and one == two and hash(one) == hash(two)
            assert one != object()
        assert a.levels[0] != a.levels[1] and a.tiles(0) != a.tiles(1)
        assert a.levels.index(b.levels[2]) == 2
        assert repr(a.tiles(1)) == "TileGrid(cols=4, rows=3, tile_width=128, tile_height=128)"
        assert repr(a.images[0]).startswith("ImageInfo(scene=0, z=0, channel=0, time=0, channels=3, bytes_per_sample=1, levels=[Level(width=1000, ")


def test_the_system_errors_have_an_errno_and_a_filename(tmp_path: Path) -> None:
    missing = tmp_path / "missing.svs"
    with pytest.raises(FileNotFoundError) as raised:
        lamelle.open(missing)
    err = raised.value
    assert isinstance(err, lamelle.SlideNotFoundError)
    assert (err.errno, err.filename) == (errno.ENOENT, str(missing))
    assert str(err) == f"not found: {missing}"
    again = pickle.loads(pickle.dumps(err))
    assert (type(again), again.errno, again.filename, str(again)) == (type(err), err.errno, err.filename, str(err))
    assert str(lamelle.StorageError("a message")) == "a message"


def test_best_level_of_a_nan(grid: Path) -> None:
    with lamelle.open(grid) as s, pytest.raises(ValueError, match="downsample"):
        s.best_level(float("nan"))


def test_numpy_integers_are_integers(grid: Path) -> None:
    with lamelle.open(grid) as s:
        level = np.int64(1)
        assert s.tiles(level) == s.tiles(1)
        assert s.read(level=level, location=(0, 0), size=np.int32(8)).shape == (8, 8, 3)
        assert lamelle.DeepZoom(s, tile_size=np.int64(254)).composed(np.uint8(0)) is False


def test_a_negative_level0_origin_rounds_down(grid: Path) -> None:
    with lamelle.open(grid) as s:
        # level 1 is half the size: -1 / 2 is -0.5, the pixel -1 of the level
        got = s.read(level=1, location_level0=(-1, -3), size=8)
        np.testing.assert_array_equal(got, s.read(level=1, location=(-1, -2), size=8))


def test_associated_sizes(grid: Path) -> None:
    with lamelle.open(grid) as s:
        assert s.associated_sizes == {} and s.associated == []
