"""
Fast, thread-safe whole-slide image reader, for local files and object storage.

Aperio SVS, generic, Philips, Huron, Trestle and OME TIFF, ARGOS, Leica SCN, Roche BIF,
Hamamatsu NDPI, VMS and VMU, 3DHISTECH MIRAX, DICOM WSI, Olympus VSI, Zeiss CZI, Philips
iSyntax, KFBio KFB and OME-Zarr 0.5, from a path or an ``s3://``, ``gs://``, ``az://``, ``abfs(s)://`` or ``http(s)://``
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
is divided by the level's downsample and rounded down to a whole level pixel, a negative one too. OpenSlide resamples
at the fractional position instead, so when ``x`` or ``y`` is not a multiple of the downsample
its window is shifted by a fraction of a pixel and the pixels differ. A window may
extend past the level: the rest is the slide's background (``"rgb"``) or transparent
(``"rgba"``).

Pixels
------
NumPy ``uint8`` arrays of shape ``(height, width, channels)``, C order: ``"rgb"`` (3, the
default), ``"rgba"`` and ``"bgra"`` (4). Every format is read as 8-bit RGB today, so
``"gray"``, ``"gray16"`` and ``"rgb16"`` raise ``ValueError``. The array owns the decoded buffer (no
copy); ``out=`` writes into an array of yours. NumPy arrays export DLPack.

Engines, threads, processes
---------------------------
An :class:`Engine` holds the caches, the decode threads and the settings; :func:`open` uses
the module's engine. A :class:`Slide` is shared by every thread: reads release the GIL and run
in parallel. Ctrl-C interrupts an open and the reads of a slide in object storage (a local
read runs to its end). After ``fork``, an engine or slide of the parent raises
:class:`ForkError` in the child: open slides in the worker. A slide pickles as its location and
the ``mmap`` it was opened with, and is opened again where it is unpickled, on that process's
default engine. A closed slide does not pickle.

Object storage
--------------
Credentials and endpoints come from the usual environment variables (``AWS_ACCESS_KEY_ID``,
``AWS_REGION``, ``AWS_ENDPOINT``, ``GOOGLE_APPLICATION_CREDENTIALS``, ``AZURE_STORAGE_*``...). An S3
server on plain HTTP also needs ``AWS_ALLOW_HTTP=true``. The files of the AWS CLI are not read.

The key in an ``s3://``, ``gs://`` or ``az://`` URL is the object's name as it is, without percent
encoding: ``"s3://bucket/slide [1].svs"``. A key with an empty part (``a//b.svs``) is refused. The
path of an ``http(s)://`` URL is percent-encoded, as in a browser, and a URL with a query or a
fragment is refused: a presigned URL cannot be read. Both raise :class:`InvalidLocationError`.
"""

import os
from collections.abc import Iterable, Mapping
from pathlib import Path
from typing import Generic, Literal, Self, SupportsIndex, TypeAlias, TypedDict, TypeVar, final, overload

from ._types import (
    Bytes as Bytes,
    Format as Format,
    Format16 as Format16,
    Location as Location,
    Pixels as Pixels,
    Pixels16 as Pixels16,
    Point as Point,
    Rect as Rect,
    Size as Size,
)
from .errors import (
    CorruptSlideError as CorruptSlideError,
    DecodeError as DecodeError,
    ForkError as ForkError,
    InvalidLocationError as InvalidLocationError,
    LamelleError as LamelleError,
    LimitExceededError as LimitExceededError,
    SlideChangedError as SlideChangedError,
    SlideNotFoundError as SlideNotFoundError,
    StorageError as StorageError,
    UnknownFormatError as UnknownFormatError,
    UnsupportedError as UnsupportedError,
)

__all__ = [
    "Bytes",
    "CorruptSlideError",
    "DecodeError",
    "DeepZoom",
    "DiskCache",
    "Engine",
    "ForkError",
    "Format",
    "Format16",
    "ImageInfo",
    "Info",
    "InvalidLocationError",
    "LamelleError",
    "Level",
    "LimitExceededError",
    "LocalOptions",
    "Location",
    "Pixels",
    "Pixels16",
    "Point",
    "ReadRequest",
    "ReadStream",
    "Rect",
    "Size",
    "Slide",
    "SlideChangedError",
    "SlideNotFoundError",
    "StorageError",
    "StoreOptions",
    "StreamedRead",
    "TileGrid",
    "TileRegion",
    "UnknownFormatError",
    "UnsupportedError",
    "__version__",
    "default_engine",
    "open",
]

__version__: str
"""The version of the package."""

def open(location: Location, *, mmap: bool | None = None) -> Slide:
    """Opens a slide on the module's engine (:func:`default_engine`). ``mmap`` overrides the
    engine's choice for a local slide, as :meth:`Engine.open`, whose locations it takes."""

def default_engine() -> Engine:
    """The module's engine, made on first use in each process."""

@final
class LocalOptions:
    """Settings of local files, for ``Engine(local=...)``."""

    def __new__(cls, *, mmap: bool | None = None) -> Self:
        """``mmap``: map each local file read-only instead of reading it (on by default on
        64-bit platforms); :meth:`Engine.open` overrides it per slide."""

@final
class DiskCache:
    """A cache on disk of the bytes fetched from object storage, for
    ``StoreOptions(disk_cache=...)``."""

    def __new__(
        cls,
        *,
        directory: Location,
        max_size: Bytes | None = None,
        keep: bool | None = None,
        whole_object_size: Bytes | None = None,
    ) -> Self:
        """``directory``: a directory of the cache's own, used by one process at a time
        (required). ``max_size``: its budget (16 GiB by default), past which the least
        recently used objects are dropped. ``keep``: keep the cache for later processes
        (off by default: its files are removed on first use). ``whole_object_size``: a file
        of this size or less is downloaded whole, in the background, when it is opened (64 MiB by
        default). With 0, only what is read is downloaded: use it on a slow or a paid link. The
        limit holds for each file, not for the slide: a slide of many small files (DICOM, MIRAX)
        can be downloaded in full. A file larger than ``max_size`` never is."""

@final
class StoreOptions:
    """Settings of object storage, for ``Engine(store=...)``. Each one left out keeps its
    default. Sizes are bytes or strings such as ``"1GiB"``; durations are seconds."""

    def __new__(
        cls,
        *,
        io_threads: SupportsIndex | None = None,
        max_requests: SupportsIndex | None = None,
        max_requests_per_backend: SupportsIndex | None = None,
        request_timeout: float | None = None,
        retries: SupportsIndex | None = None,
        retry_timeout: float | None = None,
        block_cache: Bytes | None = None,
        max_block: Bytes | None = None,
        hedge: bool | None = None,
        readahead: int | str | None = None,
        disk_cache: DiskCache | None = None,
        open_traces_dir: os.PathLike[str] | str | None = None,
    ) -> Self:
        """``io_threads``: threads that send the requests (4). ``max_requests``: requests in
        flight for the whole store (64). ``max_requests_per_backend``: requests in flight to
        one bucket or host, 0 for no cap of its own (at most ``max_requests``).
        ``request_timeout``: longest wait for one request (30 s, at most 120). ``retries``:
        retries of a failed request (3, at most 10: more help when a busy store refuses
        requests); ``retry_timeout``: how long after its first try a
        request may be tried again (at most 240 s; default 0: twice ``request_timeout``, 30 s at
        least; needs ``retries``): an open or a read of a store that does not answer fails after
        60 to 90 s by default. ``block_cache``: the in-memory cache of fetched blocks (1 GiB).
        ``max_block``: the largest block a remote read fetches, 0 for each format's own size (1 MiB for most), else 4 KiB to 64 MiB,
        rounded down to a power of two; ``"64KiB"`` fetches much less on a slow link when
        reads are random. ``hedge``: a slow request sends a second, identical one (on).
        ``readahead``: the most bytes one slide asks for ahead of its reads (8 MiB), 0 for
        none. The tiles of the windows that reads in rows or columns come to next are fetched,
        this far ahead at most, and decoded on idle cores. Other reads that continue the last
        ones fetch the next bytes of the file in the background, 8 MiB at most. Local slides
        prepare such windows whatever it is, and share 32 MiB for it, or ``readahead`` if that is
        more. At most 256 MiB.
        ``disk_cache``: a :class:`DiskCache` (off). ``open_traces_dir``: a directory where the
        opens of slides are traced, so the next open of a slide, in this process or another,
        fetches what it needs at once (off: traces kept in memory)."""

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

class _Limits(TypedDict):
    read_bytes: int
    tile_bytes: int
    image_bytes: int
    decode_pixels: int
    j2k_decoder_bytes: int
    j2k_tiles: int
    tag_bytes: int
    tiff_entries: int
    tile_table_bytes: int
    planned_tiles: int
    plan_rounds: int
    derive_depth: int
    open_requests: int

_ZarrCodec: TypeAlias = Literal["jpeg", "png", "webp", "zstd", "gzip", "crc32c"]

class _Config(TypedDict):
    tile_cache: int
    metadata_cache: int
    deepzoom_cache: int
    threads: int
    mmap: bool
    io_threads: int
    max_requests: int
    max_requests_per_backend: int
    request_timeout: float
    retries: int
    retry_timeout: float
    block_cache: int
    max_block: int
    hedge: bool
    readahead: int
    disk_cache_dir: Path | None
    disk_cache_max: int | None
    disk_cache_keep: bool | None
    disk_cache_whole_object: int | None
    open_traces_dir: Path | None
    zarr_codecs: dict[str, _ZarrCodec]
    limits: _Limits

@final
class Engine:
    """Caches, decode threads, limits and storage settings. Two engines share nothing: each
    has its own threads and budgets. Sizes are bytes or strings such as ``"1GiB"``."""

    def __new__(
        cls,
        *,
        tile_cache: Bytes | None = None,
        metadata_cache: Bytes | None = None,
        deepzoom_cache: Bytes | None = None,
        threads: SupportsIndex | None = None,
        local: LocalOptions | None = None,
        store: StoreOptions | None = None,
        limits: Mapping[str, Bytes] | _Limits | None = None,
        zarr_codecs: Mapping[str, _ZarrCodec] | None = None,
    ) -> Self:
        """``tile_cache``: most memory the decoded tiles may take (256 MiB). ``metadata_cache``:
        the same for the parsed tile tables and headers of the slides, kept for their next
        reads and opens (64 MiB). ``deepzoom_cache``: the same for the composed Deep Zoom
        levels, apart from decoded tiles (64 MiB). ``threads``: decode threads (0, the default,
        is one per core). ``limits``: the library's ``Limits`` fields (``read_bytes``,
        ``tile_bytes``, ``image_bytes``, ``decode_pixels``, ``planned_tiles``...); the others
        keep their defaults. ``local``: a
        :class:`LocalOptions`. ``store``: a :class:`StoreOptions`. ``zarr_codecs``: the codec that
        decodes the Zarr chunks stored under a name of your own, such as
        ``{"example.webp": "webp"}``. A name that already has a meaning in Zarr raises
        ``ValueError``."""

    @staticmethod
    def _one_of(engines: int) -> Engine: ...
    def open(self, location: Location, *, mmap: bool | None = None) -> Slide:
        """Opens a slide: a path or a URL. ``mmap`` overrides the engine's choice for a local
        slide. An ``http(s)://`` URL with a query or a fragment (a presigned URL) raises
        :class:`InvalidLocationError`."""
    def stats(self) -> _EngineStats:
        """Detached snapshot across all opens, including closed slides. Times are seconds,
        sizes are bytes. ``store`` is None until the engine creates a remote store."""
    def config(self) -> _Config:
        """The settings in force, as a flat read-out for diagnosis: sizes in bytes, durations
        in seconds, ``limits`` as a dict of every limit. It is not a set of keyword arguments
        of ``Engine()``: ``Engine(**engine.config())`` raises ``TypeError``, since
        ``Engine()`` takes the storage settings grouped in :class:`LocalOptions`,
        :class:`StoreOptions` and :class:`DiskCache`."""
    def clear(self) -> None:
        """Empties every cache; threads and open slides stay."""

@final
class Level:
    """One resolution of the pyramid."""

    @property
    def width(self) -> int:
        """Width in pixels."""
    @property
    def height(self) -> int:
        """Height in pixels."""
    @property
    def downsample(self) -> float:
        """Level-0 pixels per pixel of this level."""
    @property
    def tile_width(self) -> int:
        """Width of the stored tiles in pixels. :meth:`Slide.tiles` gives their grid."""
    @property
    def tile_height(self) -> int:
        """Height of the stored tiles in pixels."""
    @property
    def shape(self) -> tuple[int, int]:
        """``(height, width)``."""

@final
class Info:
    """What the slide is."""

    @property
    def container(self) -> str:
        """``"TIFF"``, ``"DICOM"``, ``"MIRAX"``, ``"VSI"``, ``"CZI"``, ``"iSyntax"``, ``"VMS"``,
        ``"KFB"`` or ``"Zarr"``."""
    @property
    def vendor(self) -> str | None:
        """The scanner's vendor in lower case, ``"aperio"``, ``"3dhistech"``..., when known."""
    @property
    def flavor(self) -> str:
        """The reader's name, as OpenSlide's ``openslide.vendor``: ``"aperio"``, ``"generic-tiff"``..."""
    @property
    def mpp(self) -> tuple[float, float] | None:
        """Microns per level-0 pixel ``(x, y)``, when the file gives them."""
    @property
    def objective_power(self) -> float | None:
        """Magnification of the objective (20, 40...), when the file gives it."""
    @property
    def bounds(self) -> Rect | None:
        """The scanned area in level-0 pixels, when the file gives it."""
    @property
    def background(self) -> tuple[int, int, int]:
        """The ``(red, green, blue)`` colour of areas without data."""

@final
class TileGrid:
    """How a level is stored: ``cols`` x ``rows`` tiles of ``tile_width`` x ``tile_height``
    pixels."""

    @property
    def cols(self) -> int:
        """Tiles across."""
    @property
    def rows(self) -> int:
        """Tiles down."""
    @property
    def tile_width(self) -> int:
        """Width of a tile in pixels."""
    @property
    def tile_height(self) -> int:
        """Height of a tile in pixels."""

@final
class ImageInfo:
    """One image plane of the slide and how its samples are stored. Its index in
    :attr:`Slide.images` is the ``image`` of :meth:`Slide.read`; ``images[0]`` is the main
    image, the one :attr:`Slide.levels` describes."""

    @property
    def scene(self) -> int:
        """Scene index."""
    @property
    def z(self) -> int:
        """Focal plane (Z) index."""
    @property
    def channel(self) -> int:
        """Channel index."""
    @property
    def time(self) -> int:
        """Time point index."""
    @property
    def channels(self) -> int:
        """Samples per pixel as stored (3 for RGB, 1 for grey)."""
    @property
    def bytes_per_sample(self) -> int:
        """Bytes per stored sample: 1, or 2 for a depth of 9 to 16 bits."""
    @property
    def levels(self) -> list[Level]:
        """The plane's levels, finest first."""

@final
class Slide:
    """An open slide. Made by :func:`open` or :meth:`Engine.open`."""

    @property
    def location(self) -> str | None:
        """The path or URL the slide was opened from."""
    @property
    def closed(self) -> bool:
        """Whether :meth:`close` was called."""
    @property
    def info(self) -> Info:
        """The slide's format, vendor, resolution and background."""
    @property
    def levels(self) -> list[Level]:
        """The levels of the main image, finest first."""
    @property
    def dimensions(self) -> tuple[int, int]:
        """Level-0 ``(width, height)``."""
    @property
    def properties(self) -> dict[str, str]:
        """OpenSlide-compatible names; a new dict at each access."""
    @property
    def associated(self) -> list[str]:
        """Names of the associated images (``label``, ``macro``, ``thumbnail``...)."""
    @property
    def associated_sizes(self) -> dict[str, tuple[int, int]]:
        """``(width, height)`` of each associated image by its name, ``(0, 0)`` when the open did
        not learn it; a new dict at each access."""
    def best_level(self, downsample: float) -> int:
        """The level to read for ``downsample``, as OpenSlide picks it. ``ValueError`` for a
        NaN."""
    @property
    def images(self) -> list[ImageInfo]:
        """The image planes, the main image first, in the order of ``read(image=...)``. Every
        format gives one plane today."""
    def tiles(self, level: SupportsIndex, *, image: SupportsIndex = 0) -> TileGrid | None:
        """The stored tile grid of ``level`` of ``image``; ``None`` when that level is not
        stored as a grid. ``IndexError`` for a level or an image the slide does not have."""
    @overload
    def has_data(
        self, *, level: SupportsIndex, size: Size, location: Point, location_level0: None = None,
        image: SupportsIndex = 0, reduce: SupportsIndex = 0,
    ) -> bool:
        """Whether the window :meth:`read` reads with the same arguments meets any data."""
    @overload
    def has_data(
        self, *, level: SupportsIndex, size: Size, location_level0: Point, location: None = None,
        image: SupportsIndex = 0, reduce: SupportsIndex = 0,
    ) -> bool: ...
    @overload
    def read(
        self, *, level: SupportsIndex, size: Size, location: Point, location_level0: None = None,
        pixel_format: Format = "rgb", image: SupportsIndex = 0, reduce: SupportsIndex = 0, out: Pixels | None = None,
    ) -> Pixels:
        """Reads a window of ``level`` as an array of shape ``(height, width, channels)``.

        ``size`` is ``(width, height)`` or one int for a square. Exactly one origin is required:
        ``location`` in the level's pixels, or ``location_level0`` in level-0 pixels. Pixels the
        slide does not have are its background in ``"rgb"`` and transparent in ``"rgba"`` and
        ``"bgra"``. ``image`` is an index of :attr:`images`. ``reduce`` reads the level at
        ``1/2**reduce`` of its resolution where the codec can; ``size`` and ``location`` are then
        in those reduced pixels. ``out`` is a writable C-contiguous array of the result's shape
        and type, filled and returned.

        ``IndexError`` for a level or an image the slide does not have, ``ValueError`` for a
        format or a reduction it cannot give and for a window past the engine's limits."""
    @overload
    def read(
        self, *, level: SupportsIndex, size: Size, location_level0: Point, location: None = None,
        pixel_format: Format = "rgb", image: SupportsIndex = 0, reduce: SupportsIndex = 0, out: Pixels | None = None,
    ) -> Pixels: ...
    @overload
    def read(
        self, *, level: SupportsIndex, size: Size, pixel_format: Format16, location: Point,
        location_level0: None = None, image: SupportsIndex = 0, reduce: SupportsIndex = 0, out: Pixels16 | None = None,
    ) -> Pixels16: ...
    @overload
    def read(
        self, *, level: SupportsIndex, size: Size, pixel_format: Format16, location_level0: Point,
        location: None = None, image: SupportsIndex = 0, reduce: SupportsIndex = 0, out: Pixels16 | None = None,
    ) -> Pixels16: ...
    def read_stream(
        self, requests: Iterable[ReadRequest], order: Literal["unordered", "ordered"] = "unordered"
    ) -> ReadStream:
        """Reads every window of ``requests``, a list known in advance, and gives the images one by
        one: each request gives exactly one :class:`StreamedRead`. A window that cannot be read
        gives its error, and the others go on. The whole of ``requests`` is taken at the call.

        Nothing is read before the first image is asked for, several windows are read at once, and
        none starts while nobody asks for an image. The images and tiles read ahead use memory of
        their own, beside the tile cache: at most a quarter of its budget and once its budget, more
        for large windows. On object storage the block cache of the store comes on top.

        ``"unordered"`` gives the images as they are ready. When windows of the list share stored
        tiles, they are read together, so that a tile is decoded once: a random list may then come
        out as neighbouring images. Training code that needs the random order must ask for
        ``"ordered"``, which gives the images as in the list."""
    def read_associated(self, name: str) -> Pixels:
        """An associated image, RGB. ``KeyError`` if the slide has none of that name."""
    def thumbnail(self, max_width: SupportsIndex, max_height: SupportsIndex) -> Pixels:
        """The slide fitting in ``max_width`` x ``max_height``, aspect ratio kept, RGB. On a large
        slide without small levels it raises ``ValueError`` past the ``read_bytes`` limit: use
        ``DeepZoom(slide, tile_size=254, composed_levels=True).thumbnail(...)`` for it."""
    def icc_profile(self) -> bytes | None:
        """The ICC colour profile, ``None`` when the slide has none. Reads never apply it."""
    def data_regions(self, level: SupportsIndex, *, image: SupportsIndex = 0) -> list[Rect]:
        """The areas of ``level`` of ``image`` that hold data, in its pixels."""
    def stats(self) -> _SlideStats:
        """This slide's reads (region reads and Deep Zoom tiles): reads (those that returned
        pixels), read_seconds (their time, call to result), pixels, failed, cancelled.
        Counters only grow."""
    def close(self) -> None:
        """Releases the slide and its files. Using it, or a :class:`DeepZoom` over it, after this
        raises ``ValueError``."""
    def __enter__(self) -> Self: ...
    def __exit__(self, exc_type: object, exc: object, tb: object, /) -> None: ...

@final
class ReadRequest:
    """One window of :meth:`Slide.read_stream`: the arguments of :meth:`Slide.read` but ``out``."""

    @overload
    def __init__(
        self, *, level: SupportsIndex, size: Size, location: Point, location_level0: None = None,
        pixel_format: Format = "rgb", image: SupportsIndex = 0, reduce: SupportsIndex = 0,
    ) -> None: ...
    @overload
    def __init__(
        self, *, level: SupportsIndex, size: Size, location_level0: Point, location: None = None,
        pixel_format: Format = "rgb", image: SupportsIndex = 0, reduce: SupportsIndex = 0,
    ) -> None: ...
    @property
    def level(self) -> int:
        """The level read."""
    @property
    def size(self) -> tuple[int, int]:
        """``(width, height)``."""
    @property
    def location(self) -> tuple[int, int] | None:
        """The origin in the level's pixels, when it was given so."""
    @property
    def location_level0(self) -> tuple[int, int] | None:
        """The origin in level-0 pixels, when it was given so."""
    @property
    def pixel_format(self) -> str:
        """The pixel format."""
    @property
    def image(self) -> int:
        """The index of the image plane."""
    @property
    def reduce(self) -> int:
        """The level is read at ``1/2**reduce`` of its resolution."""

@final
class StreamedRead:
    """One image of :meth:`Slide.read_stream`, or why its window could not be read."""

    @property
    def index(self) -> int:
        """The place of the request in the list, from 0."""
    @property
    def request(self) -> ReadRequest:
        """The request."""
    @property
    def image(self) -> Pixels:
        """The pixels, as :meth:`Slide.read` gives them. Raises :attr:`error` when there is one."""
    @property
    def error(self) -> Exception | None:
        """What :meth:`Slide.read` raises for this request; ``None`` when it was read."""

@final
class ReadStream:
    """The images of a list of windows, an iterator. Made by :meth:`Slide.read_stream`.

    Waiting for an image releases the GIL. One thread at a time may wait: another one gets a
    ``ValueError``. The stream keeps the slide's files open until its last image or
    :meth:`close`."""

    def __iter__(self) -> Self: ...
    def __next__(self) -> StreamedRead: ...
    def close(self) -> None:
        """Cancels what is left and ends the iteration, also for a thread that waits for an image.
        A store gets no new request, unless another read waits for one of its tiles; short ones
        already sent end. Deleting the stream does it too."""

@final
class TileRegion:
    """The native pixels a Deep Zoom tile is made of: ``width`` x ``height`` pixels of native
    ``level`` at (``x``, ``y``), resized to ``tile_width`` x ``tile_height``."""

    @property
    def level(self) -> int:
        """The slide's level read."""
    @property
    def x(self) -> int:
        """Left edge, in that level's pixels."""
    @property
    def y(self) -> int:
        """Top edge, in that level's pixels."""
    @property
    def width(self) -> int:
        """Width read."""
    @property
    def height(self) -> int:
        """Height read."""
    @property
    def tile_width(self) -> int:
        """Width of the tile, overlap included."""
    @property
    def tile_height(self) -> int:
        """Height of the tile, overlap included."""

@final
class DeepZoom:
    """A Deep Zoom pyramid over a slide, with the geometry of OpenSlide's ``deepzoom.py``:
    level ``level_count - 1`` is the slide's level 0, each level below halves it down to 1 x 1.
    ``overlap`` defaults to 0 (``deepzoom.py``'s is 1: pass ``overlap=1`` for its tiles).

    The pyramid reads the slide it is given: once that slide is closed, everything but
    :attr:`slide` raises ``ValueError``."""

    def __new__(
        cls,
        slide: Slide,
        *,
        tile_size: SupportsIndex,
        overlap: SupportsIndex = 0,
        limit_bounds: bool = False,
        level_selection: Literal["finer", "finer_within", "closest"] = "finer_within",
        tolerance: float = 0.01,
        resize_filter: Literal[
            "nearest", "box", "bilinear", "hamming", "catmull_rom", "mitchell", "gaussian", "lanczos3"
        ] = "lanczos3",
        pixel_format: Literal["rgb", "rgba"] = "rgb",
        reduced_decode: bool = False,
        composed_levels: bool = False,
    ) -> Self:
        """``tile_size``: side of a tile without its overlap (required). ``overlap``: pixels a
        tile shares with each neighbour. ``limit_bounds``: cover only the scanned area.
        ``level_selection``: how each level picks the slide level it reads: ``"finer"``, never
        coarser; ``"finer_within"``, coarser by at most ``tolerance`` (0.01 is 1 %);
        ``"closest"``. ``resize_filter``: the filter that resizes tiles. ``pixel_format``: the
        format of tiles. ``reduced_decode``: decode at a fraction of the resolution where the
        codec can, for less work and slightly different pixels. ``composed_levels``: make the
        overview levels from the next finer one, in bounded memory whatever the slide."""
    @property
    def slide(self) -> Slide:
        """The slide the tiles are read from."""
    @property
    def level_count(self) -> int:
        """How many levels the pyramid has."""
    @property
    def level_dimensions(self) -> list[tuple[int, int]]:
        """Width and height of each level, 1 x 1 first."""
    @property
    def level_tiles(self) -> list[tuple[int, int]]:
        """Columns and rows of tiles of each level."""
    @property
    def tile_count(self) -> int:
        """How many tiles the levels have together."""
    def tile(self, level: SupportsIndex, col: SupportsIndex, row: SupportsIndex) -> Pixels:
        """Tile (``col``, ``row``) of ``level``, resized from the native level it reads. On a large
        slide without small levels, an overview tile raises ``ValueError`` past the
        ``read_bytes`` limit, unless the pyramid has ``composed_levels``."""
    def tile_region(self, level: SupportsIndex, col: SupportsIndex, row: SupportsIndex) -> TileRegion:
        """The region of the slide tile (``col``, ``row``) of ``level`` is made of."""
    def composed(self, level: SupportsIndex) -> bool:
        """Whether ``level`` is made from the next finer level (``composed_levels`` only)."""
    def thumbnail(self, max_width: SupportsIndex, max_height: SupportsIndex) -> Pixels:
        """The pyramid fitting in ``max_width`` x ``max_height``, in its pixel format."""
