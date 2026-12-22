"""Fast, thread-safe whole-slide image reader. See ``__init__.pyi``."""

import logging
import os
import threading

from . import _cpu

# before the native module: on a CPU without x86-64-v3, loading it would kill the process
_cpu.check()

from . import _native
from ._native import (
    DeepZoom,
    DiskCache,
    Engine,
    ImageInfo,
    Info,
    Level,
    LocalOptions,
    Slide,
    StoreOptions,
    TileGrid,
    TileRegion,
    __version__,
)
from ._types import Bytes, Format, Format16, Location, Pixels, Pixels16, Point, Rect, Size
from .errors import (
    CorruptSlideError,
    DecodeError,
    ForkError,
    InvalidLocationError,
    LamelleError,
    LimitExceededError,
    SlideChangedError,
    SlideNotFoundError,
    StorageError,
    UnknownFormatError,
    UnsupportedError,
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
    "Rect",
    "Size",
    "Slide",
    "SlideChangedError",
    "SlideNotFoundError",
    "StorageError",
    "StoreOptions",
    "TileGrid",
    "TileRegion",
    "UnknownFormatError",
    "UnsupportedError",
    "__version__",
    "default_engine",
    "open",
]

# The module's engine, made on first use, one per process: a child made by `fork` gets its own
# (the parent's threads are not in the child). The parent's engine is kept, never dropped, in a
# child: dropping it there would touch threads that do not exist.
_lock = threading.Lock()
_engine: Engine | None = None
_engine_pid = 0
_inherited: list[Engine] = []


def default_engine() -> Engine:
    """The engine :func:`open` uses: made on first use with the default settings."""
    global _engine, _engine_pid
    with _lock:
        if _engine is None or _engine_pid != os.getpid():
            if _engine is not None:
                _inherited.append(_engine)
            _engine = Engine()
            _engine_pid = os.getpid()
        return _engine


def open(location: "str | os.PathLike[str]", *, mmap: bool | None = None) -> Slide:  # noqa: A001 (the package's verb)
    """Opens a slide on the module's engine: a path, or an ``s3://``, ``gs://``, ``az://``,
    ``abfs(s)://`` or ``http(s)://`` URL. ``mmap`` overrides the engine's choice for a local
    slide, as :meth:`Engine.open`."""
    return default_engine().open(location, mmap=mmap)


def _after_fork_in_child() -> None:
    """Makes the module usable in a child made by ``fork``: tells the native module, which then
    refuses the parent's engines, and replaces the lock, which a thread of the parent may have
    held at the fork: that thread is not in the child and would never release it."""
    global _lock
    _native.after_fork()
    _lock = threading.Lock()


# Windows has no fork, nor this function
if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_after_fork_in_child)

# A library logs, the application decides what is shown: silent until `logging` is configured.
logging.getLogger("lamelle").addHandler(logging.NullHandler())
