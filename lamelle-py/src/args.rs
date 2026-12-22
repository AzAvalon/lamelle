//! Integer arguments, checked as Python checks them: a value that is not an integer raises
//! `TypeError`, a negative or too large index `IndexError`, a negative or too large size or
//! count `ValueError`. The messages name the argument.

use pyo3::{
    exceptions::{PyIndexError, PyOverflowError, PyValueError},
    prelude::*,
};

/// A Python integer of any size, kept for the check of the argument it is: an index or a count.
pub(crate) enum Int {
    Val(u64),
    /// Below zero, as Python shows it.
    Neg(String),
    /// Past `u64`, as Python shows it.
    Big(String),
}

impl Int {
    pub(crate) const ZERO: Int = Int::Val(0);

    /// An index: `IndexError` when negative or past `T`.
    pub(crate) fn index<T: TryFrom<u64>>(self, name: &str) -> PyResult<T> {
        match self {
            Int::Val(n) => T::try_from(n)
                .map_err(|_| PyIndexError::new_err(format!("{name} {n} is out of range"))),
            Int::Neg(v) => Err(PyIndexError::new_err(format!(
                "{name} must be >= 0, not {v}"
            ))),
            Int::Big(v) => Err(PyIndexError::new_err(format!("{name} {v} is out of range"))),
        }
    }

    /// A size or a count: `ValueError` when negative or past `T`.
    pub(crate) fn count<T: TryFrom<u64>>(self, name: &str) -> PyResult<T> {
        match self {
            Int::Val(n) => T::try_from(n)
                .map_err(|_| PyValueError::new_err(format!("{name} {n} is too large"))),
            Int::Neg(v) => Err(PyValueError::new_err(format!(
                "{name} must be >= 0, not {v}"
            ))),
            Int::Big(v) => Err(PyValueError::new_err(format!("{name} {v} is too large"))),
        }
    }
}

impl<'a, 'py> FromPyObject<'a, 'py> for Int {
    type Error = PyErr;

    /// Any integer (an object with `__index__`); anything else raises `TypeError`.
    fn extract(obj: Borrowed<'a, 'py, PyAny>) -> PyResult<Self> {
        match obj.extract::<u64>() {
            Ok(n) => Ok(Int::Val(n)),
            Err(e) if e.is_instance_of::<PyOverflowError>(obj.py()) => {
                let shown = obj.str()?.to_string();
                Ok(if obj.lt(0)? {
                    Int::Neg(shown)
                } else {
                    Int::Big(shown)
                })
            }
            Err(e) => Err(e),
        }
    }
}
