//! The library's errors as Python exceptions.
//!
//! Errors about a slide raise the classes of `lamelle.errors` (defined in Python, so that
//! `SlideNotFoundError` is also a `FileNotFoundError` and `StorageError` an `OSError`); bad
//! arguments raise Python's own `TypeError`, `IndexError`, `KeyError` or `ValueError` (the
//! integer arguments are checked in `args`).

use std::fmt::Display;

use lamelle::{Error, ErrorKind, InvalidRequest, StorageClass};
use pyo3::{
    call::PyCallArgs,
    exceptions::{PyIndexError, PyKeyError, PyRuntimeError, PyValueError},
    prelude::*,
};

/// "No such file or directory", the same number on every system.
const ENOENT: i32 = 2;

/// The class of `lamelle.errors` for `err`, or the Python exception itself.
fn class_of(err: &Error) -> Result<&'static str, PyErr> {
    let msg = || err.to_string();
    Ok(match err {
        Error::Shared(inner) => return class_of(inner),
        Error::NotFound { .. } => "SlideNotFoundError",
        Error::Io(_) | Error::Storage(_) if err.kind() == ErrorKind::NotFound => {
            "SlideNotFoundError"
        }
        Error::Io(_) | Error::Storage(_) if err.kind() == ErrorKind::Changed => "SlideChangedError",
        Error::Io(_) | Error::Storage(_) => "StorageError",
        Error::UnknownFormat { .. } => "UnknownFormatError",
        Error::Unsupported { .. } | Error::FeatureDisabled(_) => "UnsupportedError",
        Error::Corrupt(_) if err.kind() == ErrorKind::Internal => "LamelleError",
        Error::Corrupt(_) => "CorruptSlideError",
        Error::Decode { .. } => "DecodeError",
        Error::NoAssociatedImage(_) => return Err(PyKeyError::new_err(msg())),
        Error::InvalidRequest(r) => {
            return match r {
                InvalidRequest::Level { .. }
                | InvalidRequest::Image { .. }
                | InvalidRequest::DeepZoomLevel { .. }
                | InvalidRequest::DeepZoomTile { .. } => Err(PyIndexError::new_err(msg())),
                InvalidRequest::Location { .. } => Ok("InvalidLocationError"),
                _ => Err(PyValueError::new_err(msg())),
            };
        }
        // a read larger than the caller's limits: a smaller one passes
        Error::LimitExceeded { .. } if err.kind() == ErrorKind::Caller => {
            return Err(PyValueError::new_err(msg()));
        }
        // the file declares more than the engine's limits allow
        Error::LimitExceeded { .. } => "LimitExceededError",
        _ => "LamelleError",
    })
}

/// The `errno` and the `filename` of `err` as an `OSError`, each when it is known.
fn errno_and_file(err: &Error) -> (Option<i32>, Option<&str>) {
    match err.root() {
        Error::NotFound { path, .. } => (Some(ENOENT), Some(path)),
        // on Windows the code is the system's own, not an `errno`
        Error::Io(e) if cfg!(unix) => (e.raw_os_error(), None),
        Error::Storage(s) if s.class == StorageClass::NotFound => (Some(ENOENT), Some(&s.location)),
        Error::Storage(s) => (None, Some(&s.location)),
        _ => (None, None),
    }
}

/// The exception of `err`, built with the GIL held.
pub(crate) fn to_py_err(py: Python<'_>, err: Error) -> PyErr {
    match class_of(&err) {
        Ok(class @ ("SlideNotFoundError" | "SlideChangedError" | "StorageError")) => {
            let (errno, file) = errno_and_file(&err);
            instance(py, class, (errno, err.to_string(), file), &err)
        }
        Ok(class) => raise(py, class, err.to_string()),
        Err(e) => e,
    }
}

/// An instance of `lamelle.errors.<class>`; a `RuntimeError` if the module cannot be read.
pub(crate) fn raise(py: Python<'_>, class: &str, msg: String) -> PyErr {
    instance(py, class, (msg.as_str(),), &msg)
}

/// `lamelle.errors.<class>(*args)`; a `RuntimeError` that says `msg` if the module cannot be read.
fn instance<'py>(
    py: Python<'py>,
    class: &str,
    args: impl PyCallArgs<'py>,
    msg: &dyn Display,
) -> PyErr {
    let made = py
        .import("lamelle.errors")
        .and_then(|m| m.getattr(class))
        .and_then(|c| c.call1(args));
    match made {
        Ok(exc) => PyErr::from_value(exc),
        Err(_) => PyRuntimeError::new_err(msg.to_string()),
    }
}

/// Converts a result of the library, with the GIL held.
pub(crate) trait OrRaise<T> {
    fn or_raise(self, py: Python<'_>) -> PyResult<T>;
}

impl<T> OrRaise<T> for lamelle::Result<T> {
    fn or_raise(self, py: Python<'_>) -> PyResult<T> {
        self.map_err(|e| to_py_err(py, e))
    }
}
