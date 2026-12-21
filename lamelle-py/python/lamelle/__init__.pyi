"""
Fast, thread-safe whole-slide image reader, for local files and object storage.

Aperio SVS, generic, Philips, Huron, Trestle and OME TIFF, ARGOS, Leica SCN, Roche BIF,
Hamamatsu NDPI, VMS and VMU, 3DHISTECH MIRAX, DICOM WSI, Olympus VSI, Zeiss CZI, Philips
iSyntax and KFBio KFB, from a path or an ``s3://``, ``gs://``, ``az://``, ``abfs(s)://`` or ``http(s)://``
URL.

Quick start
-----------
::

    import lamelle

    with lamelle.open("CMU-1.svs") as s:                  # or "s3://bucket/CMU-1.svs"
        level = s.best_level(4.0)
        a = s.read(level=level, location=(1024, 2048), size=(512, 512))         # (512, 512, 3) uint8

Coordinates
-----------
``location=(x, y)`` coordinates are in pixels of the level read. ``location_level0=(x, y)`` takes them in level-0
pixels, as OpenSlide's ``read_region`` does; the size stays in the level's pixels. The origin
is divided by the level's downsample and truncated to a whole level pixel. OpenSlide resamples
at the fractional position instead, so when ``x`` or ``y`` is not a multiple of the downsample
its window is shifted by a fraction of a pixel and the pixels differ. A window may
extend past the level: the rest is the slide's background (``"rgb"``) or transparent
(``"rgba"``).

Pixels
------
NumPy ``uint8`` arrays of shape ``(height, width, channels)``, C order: ``"rgb"`` (3, the
default), ``"rgba"`` and ``"bgra"`` (4), ``"gray"`` (1). The array owns the decoded buffer (no
copy); ``out=`` writes into an array of yours. NumPy arrays export DLPack.

Engines, threads, processes
---------------------------
An :class:`Engine` holds the caches, the decode threads and the settings; :func:`open` uses
the module's engine. A :class:`Slide` is shared by every thread: reads release the GIL and run
in parallel. Ctrl-C interrupts an open and the reads of a slide in object storage (a local
read runs to its end). After ``fork``, an engine or slide of the parent raises
:class:`ForkError` in the child: open slides in the worker. A slide pickles as its location and
is opened again where it is unpickled, on that process's default engine.

Object storage
--------------
Credentials and endpoints come from the usual environment variables (``AWS_ACCESS_KEY_ID``,
``AWS_REGION``, ``AWS_ENDPOINT``, ``GOOGLE_APPLICATION_CREDENTIALS``, ``AZURE_STORAGE_*``...).
"""

import os
from typing import Any, Literal, Self, overload

import numpy as np
import numpy.typing as npt

from .errors import (
    CorruptSlideError as CorruptSlideError,
    DecodeError as DecodeError,
    ForkError as ForkError,
    InvalidLocationError as InvalidLocationError,
    LamelleError as LamelleError,
    LimitExceededError as LimitExceededError,
    SlideNotFoundError as SlideNotFoundError,
    StorageError as StorageError,
    UnknownFormatError as UnknownFormatError,
    UnsupportedError as UnsupportedError,
)

__version__: str

Pixels = npt.NDArray[np.uint8]
Format = Literal["rgb", "rgba", "bgra", "gray"]
Point = tuple[int, int]
Location = str | os.PathLike[str]
Size = int | tuple[int, int]
Bytes = int | str
Rect = tuple[int, int, int, int]

def open(location: Location) -> Slide:
    """Opens a slide on the module's engine (:func:`default_engine`)."""

def default_engine() -> Engine:
    """The module's engine, made on first use in each process."""

class LocalOptions:
    def __init__(self, *, mmap: bool | None = None) -> None: ...

class DiskCache:
    def __init__(self, *, directory: Location, max_size: Bytes | None = None, keep: bool | None = None) -> None: ...

class StoreOptions:
    def __init__(
        self,
        *,
        io_threads: int | None = None,
        max_requests: int | None = None,
        max_requests_per_backend: int | None = None,
        request_timeout: float | None = None,
        retries: int | None = None,
        retry_timeout: float | None = None,
        block_cache: Bytes | None = None,
        max_block: Bytes | None = None,
        hedge: bool | None = None,
        readahead: bool | None = None,
        disk_cache: DiskCache | None = None,
        open_traces_dir: os.PathLike[str] | str | None = None,
    ) -> None: ...

class Engine:
    """Caches, decode threads, limits and storage settings. Two engines share nothing: each
    has its own threads and budgets. Sizes are bytes or strings such as ``"1GiB"``."""

    def __init__(
        self,
        *,
        tile_cache: Bytes | None = None,
        metadata_cache: Bytes | None = None,
        deepzoom_cache: Bytes | None = None,
        threads: int | None = None,
        local: LocalOptions | None = None,
        store: StoreOptions | None = None,
        limits: dict[str, Bytes] | None = None,
    ) -> None:
        """``limits``: the library's ``Limits`` fields (``read_bytes``, ``tile_bytes``,
        ``image_bytes``, ``decode_pixels``, ``planned_tiles``...); the others keep their
        defaults. ``metadata_cache``: the parsed tile tables and headers of the slides kept
        for their next reads and opens. ``deepzoom_cache``:
        the composed Deep Zoom levels, apart from decoded tiles. ``max_requests_per_backend``:
        requests in flight to one bucket or host, 0 for no cap of its own (at most
        ``max_requests``). ``max_block``: the largest block a remote read fetches, 0 for each
        format's own size (1 MiB for most), else 4 KiB to 64 MiB, rounded down to a power of
        two; ``"64KiB"`` fetches much less on a slow link when
        reads are random."""

    def open(self, location: Location, *, mmap: bool | None = None) -> Slide: ...
    def stats(self) -> dict[str, dict[str, int] | None]:
        """``tiles``, ``metadata``, ``deepzoom`` (bytes, budget, entries, hits, misses),
        ``pool`` (threads, queued, reads) and ``store`` (requests, bytes_requested, merged,
        block_cache_bytes, block_cache_budget, blocks, hedges, and the disk cache: disk_hits,
        disk_hit_bytes, disk_bytes, disk_skipped_bytes; ``None`` before the first slide of a
        store)."""
    def config(self) -> dict[str, Any]:
        """The settings in force, as a flat diagnostic snapshot: sizes in bytes,
        durations in seconds, ``limits`` as a dict of every limit."""
    def clear(self) -> None:
        """Empties every cache; threads and open slides stay."""

class Level:
    """One resolution of the pyramid."""

    width: int
    height: int
    downsample: float
    """Level-0 pixels per pixel of this level."""
    tile_width: int
    tile_height: int
    @property
    def shape(self) -> tuple[int, int]:
        """``(height, width)``."""

class Info:
    """What the slide is."""

    container: str
    """``"TIFF"``, ``"DICOM"``, ``"MIRAX"``, ``"VSI"``, ``"CZI"``, ``"iSyntax"``, ``"VMS"`` or ``"KFB"``."""
    vendor: str | None
    flavor: str
    """The reader's name, as OpenSlide's ``openslide.vendor``: ``"aperio"``, ``"generic-tiff"``..."""
    mpp: tuple[float, float] | None
    """Microns per level-0 pixel ``(x, y)``."""
    objective_power: float | None
    bounds: Rect | None
    """The scanned area in level-0 pixels."""
    background: tuple[int, int, int]

class TileGrid:
    cols: int
    rows: int
    tile_width: int
    tile_height: int

class ImageInfo:
    scene: int
    z: int
    channel: int
    time: int
    channels: int
    bits_per_sample: int
    levels: list[Level]

class Slide:
    """An open slide. Made by :func:`open` or :meth:`Engine.open`."""

    @property
    def location(self) -> str | None: ...
    @property
    def closed(self) -> bool: ...
    @property
    def info(self) -> Info: ...
    @property
    def levels(self) -> list[Level]:
        """Finest first."""
    @property
    def dimensions(self) -> tuple[int, int]:
        """Level-0 ``(width, height)``."""
    @property
    def properties(self) -> dict[str, str]:
        """OpenSlide-compatible names; a new dict at each access."""
    @property
    def associated(self) -> list[str]:
        """Names of the associated images (``label``, ``macro``, ``thumbnail``...)."""
    def best_level(self, downsample: float) -> int:
        """The level to read for ``downsample``, as OpenSlide picks it."""
    @property
    def images(self) -> list[ImageInfo]: ...
    def tiles(self, level: int) -> TileGrid | None: ...
    def has_data(self, *, level: int, location: Point, size: Size) -> bool: ...
    @overload
    def read(
        self, *, level: int, size: Size, location: Point, location_level0: None = None,
        pixel_format: Format = "rgb", image: int = 0, out: Pixels | None = None,
    ) -> Pixels: ...
    @overload
    def read(
        self, *, level: int, size: Size, location_level0: Point, location: None = None,
        pixel_format: Format = "rgb", image: int = 0, out: Pixels | None = None,
    ) -> Pixels: ...
    def read_associated(self, name: str) -> Pixels:
        """An associated image, RGB. ``KeyError`` if the slide has none of that name."""
    def thumbnail(self, max_width: int, max_height: int) -> Pixels:
        """The slide fitting in ``max_width`` x ``max_height``, aspect ratio kept, RGB."""
    def icc_profile(self) -> bytes | None: ...
    def data_regions(self, level: int) -> list[Rect]:
        """The areas of ``level`` that hold data, in its pixels."""
    def close(self) -> None:
        """Releases the slide; using it after this raises ``ValueError``."""
    def __enter__(self) -> Self: ...
    def __exit__(self, *exc: object) -> bool: ...

class TileRegion:
    """The native pixels a Deep Zoom tile is made of: ``width`` x ``height`` pixels of native
    ``level`` at (``x``, ``y``), resized to ``tile_width`` x ``tile_height``."""

    level: int
    x: int
    y: int
    width: int
    height: int
    tile_width: int
    tile_height: int

class DeepZoom:
    """A Deep Zoom pyramid over a slide, with the geometry of OpenSlide's ``deepzoom.py``:
    level ``level_count - 1`` is the slide's level 0, each level below halves it down to 1 x 1.
    ``overlap`` defaults to 0 (``deepzoom.py``'s is 1: pass ``overlap=1`` for its tiles)."""

    def __init__(
        self,
        slide: Slide,
        *,
        tile_size: int,
        overlap: int = 0,
        limit_bounds: bool = False,
        level_selection: Literal["finer", "finer_within", "closest"] = "finer_within",
        tolerance: float = 0.01,
        resize_filter: Literal[
            "nearest", "box", "bilinear", "hamming", "catmull_rom", "mitchell", "gaussian", "lanczos3"
        ] = "lanczos3",
        pixel_format: Literal["rgb", "rgba"] = "rgb",
        reduced_decode: bool = False,
        composed_levels: bool = False,
    ) -> None: ...
    @property
    def slide(self) -> Slide: ...
    @property
    def level_count(self) -> int: ...
    @property
    def level_dimensions(self) -> list[tuple[int, int]]:
        """Width and height of each level, 1 x 1 first."""
    @property
    def level_tiles(self) -> list[tuple[int, int]]:
        """Columns and rows of tiles of each level."""
    @property
    def tile_count(self) -> int: ...
    def tile(self, level: int, col: int, row: int) -> Pixels:
        """Tile (``col``, ``row``) of ``level``, resized from the native level it reads."""
    def tile_region(self, level: int, col: int, row: int) -> TileRegion: ...
    def composed(self, level: int) -> bool:
        """Whether ``level`` is made from the next finer level (``composed_levels`` only)."""
    def thumbnail(self, max_width: int, max_height: int) -> Pixels:
        """The pyramid fitting in ``max_width`` x ``max_height``, in its pixel format."""
