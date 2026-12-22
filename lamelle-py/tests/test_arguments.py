"""Bad arguments raise Python's own exceptions: TypeError for the wrong type or shape,
IndexError for an index negative or out of range, ValueError for a value not allowed."""

from pathlib import Path
from typing import Any, Callable

import pytest

import lamelle

BIG = 1 << 70  # past every integer type of the library


@pytest.fixture
def slide(grid: Path) -> lamelle.Slide:
    return lamelle.open(grid)


@pytest.fixture
def dz(slide: lamelle.Slide) -> lamelle.DeepZoom:
    return lamelle.DeepZoom(slide, tile_size=254)


def _read(s: lamelle.Slide, **kwargs: Any) -> Any:
    args: dict[str, Any] = {"level": 0, "location": (0, 0), "size": 8} | kwargs
    return s.read(**args)


@pytest.mark.parametrize("level", [-1, 3, BIG])
def test_a_level_out_of_range_is_an_index_error(slide: lamelle.Slide, level: int) -> None:
    calls: list[Callable[[], object]] = [
        lambda: _read(slide, level=level),
        lambda: _read(slide, level=level, location=None, location_level0=(0, 0)),
        lambda: slide.tiles(level),
        lambda: slide.has_data(level=level, location=(0, 0), size=8),
        lambda: slide.data_regions(level),
    ]
    for call in calls:
        with pytest.raises(IndexError, match="level"):
            call()


@pytest.mark.parametrize("image", [-1, 1, BIG])
def test_an_image_out_of_range_is_an_index_error(slide: lamelle.Slide, image: int) -> None:
    with pytest.raises(IndexError):
        _read(slide, image=image)


def test_a_negative_image_names_the_argument(slide: lamelle.Slide) -> None:
    with pytest.raises(IndexError, match="image"):
        _read(slide, image=-1)


@pytest.mark.parametrize(
    ("level", "col", "row", "name"),
    [(-1, 0, 0, "level"), (0, -1, 0, "col"), (0, 0, -1, "row"), (BIG, 0, 0, "level")],
)
def test_a_negative_deepzoom_address_is_an_index_error(
    dz: lamelle.DeepZoom, level: int, col: int, row: int, name: str
) -> None:
    with pytest.raises(IndexError, match=name):
        dz.tile(level, col, row)
    with pytest.raises(IndexError, match=name):
        dz.tile_region(level, col, row)


def test_deepzoom_out_of_range(dz: lamelle.DeepZoom) -> None:
    top = dz.level_count - 1
    with pytest.raises(IndexError):
        dz.tile(dz.level_count, 0, 0)
    with pytest.raises(IndexError):
        dz.tile(top, 1000, 0)
    with pytest.raises(IndexError):
        dz.tile_region(top, 0, 1000)
    for level in (-1, dz.level_count):
        with pytest.raises(IndexError, match="level"):
            dz.composed(level)
    assert dz.composed(top) is False


@pytest.mark.parametrize("size", [-1, (-1, 8), (8, -1), [8, -1], 1 << 32, (8, 1 << 32), BIG, (BIG, 8)])
def test_a_negative_or_too_large_size_is_a_value_error(slide: lamelle.Slide, size: Any) -> None:
    with pytest.raises(ValueError, match="size"):
        _read(slide, size=size)
    with pytest.raises(ValueError, match="size"):
        slide.has_data(level=0, location=(0, 0), size=size)


@pytest.mark.parametrize("size", [8.0, "8", b"88", None, [8], (8,), (8, 8, 8), (8.0, 8), ("8", 8)])
def test_a_size_of_the_wrong_type_or_shape_is_a_type_error(slide: lamelle.Slide, size: Any) -> None:
    with pytest.raises(TypeError, match="size"):
        _read(slide, size=size)
    with pytest.raises(TypeError, match="size"):
        slide.has_data(level=0, location=(0, 0), size=size)


@pytest.mark.parametrize("name", ["location", "location_level0"])
@pytest.mark.parametrize("at", [(1 << 63, 0), (0, BIG), [0, -BIG], (-(1 << 63) - 1, 0)])
def test_a_coordinate_past_64_bits_is_a_value_error(slide: lamelle.Slide, name: str, at: Any) -> None:
    origin: dict[str, Any] = {"location": None, name: at}
    with pytest.raises(ValueError, match=f"{name}: the coordinate -?[0-9]+ is out of range"):
        _read(slide, **origin)
    with pytest.raises(ValueError, match=name):
        slide.has_data(level=0, size=8, **{name: at})


@pytest.mark.parametrize("at", [8, "88", b"88", (8,), (8, 8, 8), (8.0, 8), ("8", 8)])
def test_a_location_of_the_wrong_type_or_shape_is_a_type_error(slide: lamelle.Slide, at: Any) -> None:
    with pytest.raises(TypeError, match=r"location must be a pair of ints \(x, y\)"):
        _read(slide, location=at)


def test_a_level_of_the_wrong_type_is_a_type_error(slide: lamelle.Slide, dz: lamelle.DeepZoom) -> None:
    with pytest.raises(TypeError):
        _read(slide, level=0.0)
    with pytest.raises(TypeError):
        _read(slide, image="0")
    with pytest.raises(TypeError):
        dz.tile(0, 0.0, 0)  # type: ignore[arg-type]


@pytest.mark.parametrize(("w", "h", "name"), [(-1, 10, "max_width"), (10, -1, "max_height"), (BIG, 10, "max_width")])
def test_a_negative_thumbnail_size_is_a_value_error(
    slide: lamelle.Slide, dz: lamelle.DeepZoom, w: int, h: int, name: str
) -> None:
    with pytest.raises(ValueError, match=name):
        slide.thumbnail(w, h)
    with pytest.raises(ValueError, match=name):
        dz.thumbnail(w, h)


@pytest.mark.parametrize(("kwargs", "name"), [({"tile_size": -1}, "tile_size"), ({"tile_size": 254, "overlap": -1}, "overlap")])
def test_negative_deepzoom_settings_are_value_errors(
    slide: lamelle.Slide, kwargs: dict[str, int], name: str
) -> None:
    with pytest.raises(ValueError, match=name):
        lamelle.DeepZoom(slide, **kwargs)  # type: ignore[arg-type]


@pytest.mark.parametrize("name", ["io_threads", "max_requests", "max_requests_per_backend", "retries"])
def test_negative_store_counts_are_value_errors(name: str) -> None:
    with pytest.raises(ValueError, match=name):
        lamelle.StoreOptions(**{name: -1})  # type: ignore[arg-type]


def test_negative_threads_is_a_value_error() -> None:
    with pytest.raises(ValueError, match="threads"):
        lamelle.Engine(threads=-1)


def _bytes_settings(value: Any) -> list[tuple[Callable[[], object], str]]:
    return [
        (lambda: lamelle.Engine(tile_cache=value), "tile_cache"),
        (lambda: lamelle.Engine(metadata_cache=value), "metadata_cache"),
        (lambda: lamelle.Engine(deepzoom_cache=value), "deepzoom_cache"),
        (lambda: lamelle.Engine(limits={"read_bytes": value}), "read_bytes"),
        (lambda: lamelle.DiskCache(directory="/tmp", max_size=value), "max_size"),
        (lambda: lamelle.StoreOptions(block_cache=value), "block_cache"),
        (lambda: lamelle.StoreOptions(max_block=value), "max_block"),
    ]


@pytest.mark.parametrize("value", [-1, -(1 << 70)])
def test_a_negative_number_of_bytes_is_a_value_error(value: int) -> None:
    for call, name in _bytes_settings(value):
        with pytest.raises(ValueError, match=name):
            call()


@pytest.mark.parametrize("value", [1.5, [1], object()])
def test_bytes_of_the_wrong_type_is_a_type_error(value: Any) -> None:
    for call, name in _bytes_settings(value):
        with pytest.raises(TypeError, match=rf"{name} must be a number of bytes or a string"):
            call()


def test_numpy_integers_are_integers(slide: lamelle.Slide) -> None:
    np = pytest.importorskip("numpy")
    assert _read(slide, level=np.int64(1), size=(np.uint32(4), np.int16(3))).shape == (3, 4, 3)
    with pytest.raises(IndexError, match="level"):
        _read(slide, level=np.int64(-1))
