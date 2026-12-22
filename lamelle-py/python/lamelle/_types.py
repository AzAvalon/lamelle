"""The type aliases of the package's signatures, importable from ``lamelle``."""

import os
from typing import Any, Literal

import numpy as np
import numpy.typing as npt

__all__ = ["Bytes", "Format", "Format16", "Location", "Pixels", "Pixels16", "Point", "Rect", "Size"]

Pixels = npt.NDArray[np.uint8]
"""A ``(height, width, channels)`` array of 8-bit samples."""
Pixels16 = npt.NDArray[np.uint16]
"""A ``(height, width, channels)`` array of 16-bit samples."""
Format = Literal["rgb", "rgba", "bgra", "gray"]
"""The 8-bit pixel formats of ``Slide.read``."""
Format16 = Literal["gray16", "rgb16"]
"""The 16-bit pixel formats of ``Slide.read``, for images read in 16 bits. None is today."""
Point = tuple[int, int] | list[int] | npt.NDArray[np.integer[Any]]
"""An origin ``(x, y)``."""
Location = str | os.PathLike[str]
"""A path, or a URL as a string."""
Size = int | np.integer[Any] | Point
"""``(width, height)``, or one int for a square."""
Bytes = int | str
"""A number of bytes, or a string such as ``"1GiB"``."""
Rect = tuple[int, int, int, int]
"""``(x, y, width, height)``."""
