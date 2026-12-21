//! The library's errors as Python exceptions.
//!
//! Errors about a slide raise the classes of `lamelle.errors` (defined in Python, so that
//! `SlideNotFoundError` is also a `FileNotFoundError` and `StorageError` an `OSError`); bad
//! arguments raise Python's own `TypeError`, `IndexError`, `KeyError` or `ValueError` (the
//! integer arguments are checked in `args`).

use lamelle::{Error, ErrorKind, InvalidRequest};
use pyo3::{
    exceptions::{PyIndexError, PyKeyError, PyRuntimeError, PyValueError},
    prelude::*,
};

/// The class of `lamelle.errors` for `err`, or the Python exception itself.
fn class_of(err: &Error) -> Result<&'static str, PyErr> {
    let msg = || err.to_string();
    Ok(match err {
        Error::Shared(inner) => return class_of(inner),
        Error::NotFound { .. } => "SlideNotFoundError",
        Error::Io(_) | Error::Storage(_) if err.kind() == ErrorKind::NotFound => {
            "SlideNotFoundError"
        }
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

/// The exception of `err`, built with the GIL held.
pub(crate) fn to_py_err(py: Python<'_>, err: Error) -> PyErr {
    match class_of(&err) {
        Ok(class) => raise(py, class, err.to_string()),
        Err(e) => e,
    }
}

/// An instance of `lamelle.errors.<class>`; a `RuntimeError` if the module cannot be read.
pub(crate) fn raise(py: Python<'_>, class: &str, msg: String) -> PyErr {
    let made = py
        .import("lamelle.errors")
        .and_then(|m| m.getattr(class))
        .and_then(|c| c.call1((msg.clone(),)));
    match made {
        Ok(exc) => PyErr::from_value(exc),
        Err(_) => PyRuntimeError::new_err(msg),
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
