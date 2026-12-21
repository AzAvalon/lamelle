"""The exceptions lamelle raises about slides.

Bad arguments raise Python's own exceptions instead:

- ``TypeError``: an argument of the wrong type or shape (a ``size`` that is neither an int nor
  a pair, a float where an int is expected, a size in bytes that is neither an int nor a
  string);
- ``IndexError``: an index negative or out of range (``level``, ``image``, a Deep Zoom
  ``level``, ``col`` or ``row``);
- ``KeyError``: an associated image the slide does not have;
- ``ValueError``: a value of the right type that is not allowed (a negative size, count or
  number of bytes, a read larger than the limits, an array of the wrong shape, invalid
  settings, a closed slide).
"""


class LamelleError(Exception):
    """Base of every exception lamelle raises about a slide."""


class SlideNotFoundError(LamelleError, FileNotFoundError):
    """The slide, or one of its files, does not exist (local or object store)."""


class InvalidLocationError(LamelleError, ValueError):
    """A location lamelle cannot use: unknown URL scheme, bad store configuration."""


class StorageError(LamelleError, OSError):
    """The file system or an object-store request failed."""


class UnknownFormatError(LamelleError):
    """No reader recognises the file."""


class UnsupportedError(LamelleError):
    """A known format using something lamelle does not read (a compression, a pixel type...)."""


class CorruptSlideError(LamelleError):
    """The file is damaged or inconsistent."""


class DecodeError(LamelleError):
    """Compressed pixel data failed to decode."""


class LimitExceededError(LamelleError):
    """The file declares more than the engine's limits allow (a size, a count, a table)."""


class ForkError(LamelleError, RuntimeError):
    """An engine or a slide of a parent process used in a child made by ``fork``.

    An engine's threads do not survive a fork. Open the slide in the worker (after the fork),
    or start workers with the ``spawn`` or ``forkserver`` method. A pickled slide is opened
    again where it is unpickled.
    """


__all__ = [
    "CorruptSlideError",
    "DecodeError",
    "ForkError",
    "InvalidLocationError",
    "LamelleError",
    "LimitExceededError",
    "SlideNotFoundError",
    "StorageError",
    "UnknownFormatError",
    "UnsupportedError",
]
