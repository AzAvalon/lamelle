"""Deep Zoom: pyramid geometry, tiles, options, and the same tiles as the stored answers."""

import json
from pathlib import Path

import numpy as np
import pytest
from conftest import expected
from record_deepzoom import OPTIONS, digest, record

import lamelle

GOLDEN = json.loads((Path(__file__).parent / "data" / "deepzoom_golden.json").read_text())


@pytest.mark.parametrize("name", sorted(OPTIONS))
def test_same_as_the_stored_answers(grid: Path, name: str) -> None:
    # every tile, tile region, level and thumbnail of the option set, byte for byte
    got = record(lamelle.DeepZoom(lamelle.open(grid), **OPTIONS[name]))
    want = GOLDEN[name]
    for key in ("level_dimensions", "level_tiles", "regions", "thumbnail"):
        assert got[key] == want[key], key
    differ = [k for k in want["tiles"] if got["tiles"].get(k) != want["tiles"][k]]
    assert not differ and got["tiles"].keys() == want["tiles"].keys(), differ


def test_slide_thumbnail_as_the_stored_answer(grid: Path) -> None:
    assert digest(lamelle.open(grid).thumbnail(100, 100)) == GOLDEN["slide_thumbnail"]


def test_geometry(grid: Path) -> None:
    dz = lamelle.DeepZoom(lamelle.open(grid), tile_size=254)
    assert dz.level_count == 11  # 1000 px: 2^10 > 1000 > 2^9
    assert dz.level_dimensions[-1] == (1000, 700)
    assert dz.level_dimensions[0] == (1, 1)
    assert dz.level_tiles[-1] == (4, 3)  # 254 px tiles
    assert dz.tile_count == sum(c * r for c, r in dz.level_tiles)
    assert dz.slide.dimensions == (1000, 700)


def test_full_resolution_tiles_are_the_slide_pixels(grid: Path) -> None:
    dz = lamelle.DeepZoom(lamelle.open(grid), tile_size=254, overlap=1)
    top = dz.level_count - 1
    region = dz.tile_region(top, 1, 1)
    assert (region.level, region.x, region.y) == (0, 253, 253)
    assert (region.width, region.height) == (256, 256)
    np.testing.assert_array_equal(dz.tile(top, 1, 1), expected(253, 253, 256, 256))


def test_bad_options(grid: Path) -> None:
    s = lamelle.open(grid)
    with pytest.raises(ValueError):
        lamelle.DeepZoom(s, tile_size=254, level_selection="nearest")  # type: ignore[arg-type]
    with pytest.raises(ValueError):
        lamelle.DeepZoom(s, tile_size=254, resize_filter="cubic")  # type: ignore[arg-type]
    with pytest.raises(ValueError):
        lamelle.DeepZoom(s, tile_size=254, tolerance=-1.0)
    with pytest.raises(IndexError):
        lamelle.DeepZoom(s, tile_size=254).tile(0, 1, 0)
    with pytest.raises(ValueError):
        s.thumbnail(0, 10)
    s.close()
    with pytest.raises(ValueError, match="closed"):
        lamelle.DeepZoom(s, tile_size=254)


def test_composed_levels(grid: Path) -> None:
    s = lamelle.open(grid)
    off, on = lamelle.DeepZoom(s, tile_size=254), lamelle.DeepZoom(s, tile_size=254, composed_levels=True)
    assert not any(off.composed(z) for z in range(off.level_count))
    assert on.composed(0) and not on.composed(on.level_count - 1)


def test_openslide_generator(grid: Path) -> None:
    pytest.importorskip("PIL")
    from lamelle.compat.openslide import DeepZoomGenerator, OpenSlide

    dz = DeepZoomGenerator(OpenSlide(grid), tile_size=254, overlap=1)
    top = dz.level_count - 1
    tile = dz.get_tile(top, (1, 1))
    assert tile.size == (256, 256)
    np.testing.assert_array_equal(np.asarray(tile), expected(253, 253, 256, 256))
    assert 'TileSize="254"' in dz.get_dzi("jpeg") and 'Width="1000"' in dz.get_dzi("jpeg")


def test_compat_overlap_defaults_to_openslides(grid: Path) -> None:
    pytest.importorskip("PIL")
    from lamelle.compat.openslide import DeepZoomGenerator, OpenSlide

    s = lamelle.open(grid)
    native = lamelle.DeepZoom(s, tile_size=254)
    top = native.level_count - 1
    region = native.tile_region(top, 1, 1)
    # native Deep Zoom has no overlap unless asked
    assert (region.x, region.y, region.width, region.height) == (254, 254, 254, 254)
    # the compat generator takes OpenSlide's defaults: 254-pixel tiles, an overlap of 1
    dz = lamelle.DeepZoom(s, tile_size=254, overlap=1)
    gen = DeepZoomGenerator(OpenSlide(grid))
    assert 'Overlap="1"' in gen.get_dzi("jpeg")
    assert gen.level_tiles == tuple(dz.level_tiles)
    np.testing.assert_array_equal(np.asarray(gen.get_tile(top, (1, 1))), dz.tile(top, 1, 1))
