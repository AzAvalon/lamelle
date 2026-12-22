"""OpenSlide's interface over lamelle (with Pillow)."""

from pathlib import Path

import numpy as np
import pytest
from conftest import LEVELS, expected

pytest.importorskip("PIL")
from lamelle.compat.openslide import DeepZoomGenerator, OpenSlide  # noqa: E402


def test_openslide_interface(grid: Path) -> None:
    with OpenSlide(grid) as s:
        assert s.level_count == 3
        assert s.dimensions == (1000, 700)
        assert s.level_dimensions == tuple(LEVELS)
        assert s.level_downsamples == (1.0, 2.0, 4.0)
        assert s.get_best_level_for_downsample(2.5) == 1
        assert s.properties["openslide.vendor"] == "generic-tiff"
        assert len(s.associated_images) == 0
        tile = s.read_region((400, 200), 2, (50, 40))
        assert tile.mode == "RGBA" and tile.size == (50, 40)
        np.testing.assert_array_equal(np.asarray(tile)[..., :3], expected(100, 50, 50, 40))
        thumb = s.get_thumbnail((100, 100))
        assert thumb.size == (100, 70)


def test_images_without_deprecated_pillow_arguments(grid: Path) -> None:
    import warnings

    with warnings.catch_warnings():
        warnings.simplefilter("error", DeprecationWarning)
        with OpenSlide(grid) as s:
            assert s.read_region((0, 0), 0, (8, 8)).mode == "RGBA"
            assert s.get_thumbnail((50, 50)).mode == "RGB"
            dz = DeepZoomGenerator(s)
            tile = dz.get_tile(dz.level_count - 1, (0, 0))
            # OpenSlide's default overlap of 1: a corner tile overlaps on its two inner sides
            assert tile.mode == "RGB" and tile.size == (255, 255)
            np.testing.assert_array_equal(np.asarray(tile), expected(0, 0, 255, 255))


def test_a_tile_out_of_range_is_openslide_s_value_error(grid: Path) -> None:
    with OpenSlide(grid) as s:
        dz = DeepZoomGenerator(s)
        top = dz.level_count - 1
        for level, address in [(-1, (0, 0)), (top + 1, (0, 0)), (top, (1000, 0)), (top, (0, -1))]:
            # openslide-python raises ValueError; IndexError is what lamelle.DeepZoom raises
            for kind in (ValueError, IndexError):
                with pytest.raises(kind):
                    dz.get_tile(level, address)
