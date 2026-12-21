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
from typing import Any, Generic, Literal, Self, TypedDict, TypeVar, overload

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
Point = tuple[int, int] | list[int] | npt.NDArray[np.integer[Any]]
Location = str | os.PathLike[str]
Size = int | np.integer[Any] | Point
Bytes = int | str
Rect = tuple[int, int, int, int]

def open(location: Location, *, mmap: bool | None = None) -> Slide:
    """Opens a slide on the module's engine (:func:`default_engine`). ``mmap`` overrides the
    engine's choice for a local slide, as :meth:`Engine.open`."""

def default_engine() -> Engine:
    """The module's engine, made on first use in each process."""

class LocalOptions:
    """Settings of local files, for ``Engine(local=...)``."""

    def __init__(self, *, mmap: bool | None = None) -> None:
        """``mmap``: map each local file read-only instead of reading it (on by default on
        64-bit platforms); :meth:`Engine.open` overrides it per slide."""

class DiskCache:
    """A cache on disk of the bytes fetched from object storage, for
    ``StoreOptions(disk_cache=...)``."""

    def __init__(self, *, directory: Location, max_size: Bytes | None = None, keep: bool | None = None) -> None:
        """``directory``: a directory of the cache's own, used by one process at a time
        (required). ``max_size``: its budget (16 GiB by default), past which the least
        recently used objects are dropped. ``keep``: keep the cache for later processes
        (off by default: its files are removed on first use)."""

class StoreOptions:
    """Settings of object storage, for ``Engine(store=...)``. Each one left out keeps its
    default. Sizes are bytes or strings such as ``"1GiB"``; durations are seconds."""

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
    ) -> None:
        """``io_threads``: threads that send the requests (4). ``max_requests``: requests in
        flight for the whole store (64). ``max_requests_per_backend``: requests in flight to
        one bucket or host, 0 for no cap of its own (at most ``max_requests``).
        ``request_timeout``: longest wait for one request (30 s, at most 120). ``retries``:
        retries of a failed request (3); ``retry_timeout``: how long a request is retried for,
        from its first try (30 s, at most 120; needs ``retries``). ``block_cache``: the
        in-memory cache of fetched blocks (1 GiB). ``max_block``: the largest block a remote
        read fetches, 0 for each format's own size (1 MiB for most), else 4 KiB to 64 MiB,
        rounded down to a power of two; ``"64KiB"`` fetches much less on a slow link when
        reads are random. ``hedge``: a slow request sends a second, identical one (on).
        ``readahead``: a read continuing the last ones fetches the next bytes in the
        background (on). ``disk_cache``: a :class:`DiskCache` (off). ``open_traces_dir``: a
        directory where the opens of slides are traced, so the next open of a slide, in this
        process or another, fetches what it needs at once (off: traces kept in memory)."""

_Unit = TypeVar("_Unit", int, float)

class _Histogram(TypedDict, Generic[_Unit]):
    count: int
    sum: _Unit
    mean: _Unit
    p50: _Unit
    p90: _Unit
    p95: _Unit
    p99: _Unit
    max: _Unit
    buckets: list[tuple[_Unit, int]]

class _ReadTotals(TypedDict):
    reads: int
    pixels: int
    failed: int
    cancelled: int

class _SlideStats(_ReadTotals):
    read_seconds: float

class _ReadStats(_ReadTotals):
    latency: _Histogram[float]

class _CacheStats(TypedDict):
    bytes: int
    budget: int
    entries: int
    hits: int
    misses: int
    uncached_regions: int

class _PoolStats(TypedDict):
    threads: int
    queued: int
    reads: int
    decode: _Histogram[float]
    busy_seconds: float
    caller_jobs: int
    caller_seconds: float
    wait: _Histogram[float]

class _StoreStats(TypedDict):
    requests: int
    bytes_requested: int
    merged: int
    block_cache_bytes: int
    block_cache_budget: int
    blocks: int
    hedges: int
    disk_hits: int
    disk_hit_bytes: int
    disk_bytes: int
    disk_skipped_bytes: int
    prefetches: int
    in_flight: int
    peak_in_flight: int
    in_flight_bytes: int
    peak_in_flight_bytes: int
    io_busy_seconds: float
    waiting: int
    service: _Histogram[float]
    slot_wait: _Histogram[float]
    sizes: _Histogram[int]
    bytes_asked: int
    bytes_refetched: int
    prefetched_bytes: int
    prefetch_used_bytes: int
    prefetch_unused_bytes: int
    hedges_won: int
    failed: int
    cancelled: int
    retries: int
    throttled: int
    server_errors: int
    transport_errors: int

class _EngineStats(TypedDict):
    pixel_bytes: int
    peak_pixel_bytes: int
    idle_pixel_bytes: int
    pinned_slide_ids: int
    retained_slide_ids: int
    reads: _ReadStats
    tiles: _CacheStats
    metadata: _CacheStats
    deepzoom: _CacheStats
    pool: _PoolStats
    store: _StoreStats | None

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
        the composed Deep Zoom levels, apart from decoded tiles. ``local``: a
        :class:`LocalOptions`. ``store``: a :class:`StoreOptions`."""

    def open(self, location: Location, *, mmap: bool | None = None) -> Slide:
        """Opens a slide: a path or a URL. ``mmap`` overrides the engine's choice for a local
        slide."""
    def stats(self) -> _EngineStats:
        """Detached snapshot across all opens, including closed slides. Times are seconds,
        sizes are bytes. ``store`` is None until the engine creates a remote store."""
    def config(self) -> dict[str, Any]:
        """The settings in force, as a flat read-out for diagnosis: sizes in bytes, durations
        in seconds, ``limits`` as a dict of every limit. It is not a set of keyword arguments
        of ``Engine()``: ``Engine(**engine.config())`` raises ``TypeError``, since
        ``Engine()`` takes the storage settings grouped in :class:`LocalOptions`,
        :class:`StoreOptions` and :class:`DiskCache`."""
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
    """How a level is stored: ``cols`` x ``rows`` tiles of ``tile_width`` x ``tile_height``
    pixels."""

    cols: int
    rows: int
    tile_width: int
    tile_height: int

class ImageInfo:
    """One image plane of the slide and how its samples are stored. Its index in
    :attr:`Slide.images` is the ``image`` of :meth:`Slide.read`; ``images[0]`` is the main
    image, the one :attr:`Slide.levels` describes."""

    scene: int
    """Scene index."""
    z: int
    """Focal plane (Z) index."""
    channel: int
    """Channel index."""
    time: int
    """Time point index."""
    channels: int
    """Samples per pixel as stored (3 for RGB, 1 for grey)."""
    bytes_per_sample: int
    """Bytes per stored sample: 1, or 2 for a depth of 9 to 16 bits."""
    levels: list[Level]
    """The plane's levels, finest first."""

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
    def images(self) -> list[ImageInfo]:
        """The image planes, the main image first, in the order of ``read(image=...)``."""
    def tiles(self, level: int) -> TileGrid | None:
        """The stored tile grid of ``level`` of the main image; ``None`` when that level is not
        stored as a grid. ``IndexError`` for a level the slide does not have."""
    def has_data(self, *, level: int, location: Point, size: Size) -> bool:
        """Whether the ``size`` window of ``level`` at ``location`` (level pixels) intersects
        any data of the main image."""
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
    def stats(self) -> _SlideStats:
        """This slide's reads (region reads and Deep Zoom tiles): reads (those that returned
        pixels), read_seconds (their time, call to result), pixels, failed, cancelled.
        Counters only grow."""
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
