"""OpenSlide's Python interface over lamelle: level-0 coordinates, PIL images in RGBA.

Needs Pillow (``pip install pillow``), which lamelle itself does not depend on.

    from lamelle.compat.openslide import DeepZoomGenerator, OpenSlide

    with OpenSlide("CMU-1.svs") as s:
        tile = s.read_region((1000, 2000), 1, (512, 512))   # PIL.Image, RGBA
        dz = DeepZoomGenerator(s)                           # 254 px tiles, overlap 1
        top = dz.get_tile(dz.level_count - 1, (0, 0))       # PIL.Image, RGB
"""

from __future__ import annotations

import os
from collections.abc import Mapping
from typing import Iterator

import numpy as np
import numpy.typing as npt

from .. import DeepZoom, Slide, open as _open

try:
    from PIL import Image
except ImportError as e:  # pragma: no cover - depends on the environment
    raise ImportError("lamelle.compat.openslide needs Pillow: pip install pillow") from e

__all__ = ["DeepZoomGenerator", "InvalidTileError", "OpenSlide"]


class InvalidTileError(ValueError, IndexError):
    """A Deep Zoom level or tile the slide does not have. openslide-python raises
    ``ValueError`` for it, and :class:`lamelle.DeepZoom` ``IndexError``: this is both."""


def _image(pixels: npt.NDArray[np.uint8]) -> Image.Image:
    """A PIL image of ``(height, width, 3)`` (RGB) or ``(height, width, 4)`` (RGBA) pixels.

    Pillow infers the mode from the array (its ``mode`` argument is deprecated since 11.3).
    """
    if pixels.dtype != np.uint8 or pixels.ndim != 3 or pixels.shape[2] not in (3, 4):
        raise ValueError(f"expected (height, width, 3 or 4) uint8 pixels, not {pixels.dtype} {pixels.shape}")
    return Image.fromarray(np.ascontiguousarray(pixels))


class _Associated(Mapping[str, "Image.Image"]):
    """The associated images, read when asked."""

    def __init__(self, slide: Slide) -> None:
        self._slide = slide
        self._names = slide.associated

    def __getitem__(self, name: str) -> Image.Image:
        if name not in self._names:
            raise KeyError(name)
        return _image(self._slide.read_associated(name)).convert("RGBA")

    def __iter__(self) -> Iterator[str]:
        return iter(self._names)

    def __len__(self) -> int:
        return len(self._names)


class OpenSlide:
    """A slide with the properties and methods of ``openslide.OpenSlide`` that read it.

    Not provided: ``detect_format`` (:func:`lamelle.open` raises
    :class:`lamelle.UnknownFormatError` for a file it does not read), ``color_profile`` and the
    ``icc_profile`` entry of an image's ``info`` (:meth:`lamelle.Slide.icc_profile` gives the
    profile's bytes), and ``set_cache`` (the cache is the :class:`lamelle.Engine`'s). Errors are
    those of :mod:`lamelle.errors`, not ``OpenSlideError``."""

    def __init__(self, filename: str | os.PathLike[str]) -> None:
        self._slide = _open(filename)

    @property
    def level_count(self) -> int:
        return len(self._slide.levels)

    @property
    def dimensions(self) -> tuple[int, int]:
        return self._slide.dimensions

    @property
    def level_dimensions(self) -> tuple[tuple[int, int], ...]:
        return tuple((lv.width, lv.height) for lv in self._slide.levels)

    @property
    def level_downsamples(self) -> tuple[float, ...]:
        return tuple(lv.downsample for lv in self._slide.levels)

    @property
    def properties(self) -> dict[str, str]:
        return self._slide.properties

    @property
    def associated_images(self) -> Mapping[str, Image.Image]:
        return _Associated(self._slide)

    def get_best_level_for_downsample(self, downsample: float) -> int:
        return self._slide.best_level(downsample)

    def read_region(
        self, location: tuple[int, int], level: int, size: tuple[int, int]
    ) -> Image.Image:
        """``size`` pixels of ``level``, the top-left at ``location`` in level-0 pixels;
        transparent where the slide has no data. The origin is rounded down to a whole pixel
        of ``level``: OpenSlide resamples at the fractional position, so the pixels differ when
        ``location`` is not a multiple of the level's downsample."""
        x, y = location
        rgba = self._slide.read(level=level, location_level0=(x, y), size=(int(size[0]), int(size[1])), pixel_format="rgba")
        return _image(rgba)

    def get_thumbnail(self, size: tuple[int, int]) -> Image.Image:
        """The whole slide fitting in ``size``, RGB (``Slide.thumbnail``: the coarsest native
        level large enough, read whole and resized once)."""
        return _image(self._slide.thumbnail(size[0], size[1]))

    def close(self) -> None:
        self._slide.close()

    def __enter__(self) -> OpenSlide:
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()


class DeepZoomGenerator:
    """``openslide.deepzoom.DeepZoomGenerator`` over an :class:`OpenSlide`.

    Its defaults are OpenSlide's: 254-pixel tiles with an overlap of 1 (256-pixel tiles inside
    the grid). Native :class:`lamelle.DeepZoom` has no overlap unless asked.

    Not provided: ``get_tile_coordinates`` and ``get_tile_dimensions``
    (:meth:`lamelle.DeepZoom.tile_region` says what a tile is made of)."""

    def __init__(
        self, osr: OpenSlide, tile_size: int = 254, overlap: int = 1, limit_bounds: bool = False
    ) -> None:
        self._dz = DeepZoom(
            osr._slide, tile_size=tile_size, overlap=overlap, limit_bounds=limit_bounds
        )
        self._dz_tile_size, self._overlap = tile_size, overlap

    @property
    def level_count(self) -> int:
        return self._dz.level_count

    @property
    def level_tiles(self) -> tuple[tuple[int, int], ...]:
        return tuple(self._dz.level_tiles)

    @property
    def level_dimensions(self) -> tuple[tuple[int, int], ...]:
        return tuple(self._dz.level_dimensions)

    @property
    def tile_count(self) -> int:
        return self._dz.tile_count

    def get_tile(self, level: int, address: tuple[int, int]) -> Image.Image:
        """The tile at ``address`` (column, row) of ``level``, RGB. :class:`InvalidTileError`, a
        ``ValueError``, for a level or an address the pyramid does not have."""
        col, row = address
        try:
            tile = self._dz.tile(level, col, row)
        except IndexError as e:
            raise InvalidTileError(str(e)) from e
        return _image(tile)

    def get_dzi(self, format: str) -> str:  # noqa: A002 (OpenSlide's name)
        """The ``.dzi`` XML of the pyramid; ``format`` is the tiles' file type (``"jpeg"``)."""
        w, h = self._dz.level_dimensions[-1]
        size = self._dz_tile_size
        return (
            '<?xml version="1.0" encoding="UTF-8"?>\n'
            '<Image xmlns="http://schemas.microsoft.com/deepzoom/2008" '
            f'Format="{format}" Overlap="{self._overlap}" TileSize="{size}">'
            f'<Size Height="{h}" Width="{w}"/></Image>'
        )
