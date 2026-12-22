//! Handles of the library held by Python objects, dropped with the GIL released.

use std::ops::{Deref, DerefMut};

use pyo3::prelude::*;

/// A handle of the library (an engine, a slide) that a Python object holds. The last handle of an
/// engine or a slide closes files, waits for locks and joins threads, and the thread that holds
/// such a lock may be handing a record to Python's `logging`, which needs the GIL. So a handle is
/// always dropped with the GIL released, also when Python frees the object that holds it.
pub(crate) struct Native<T: Send>(Option<T>);

impl<T: Send> Native<T> {
    pub(crate) fn new(handle: T) -> Native<T> {
        Native(Some(handle))
    }
}

impl<T: Send> Deref for Native<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.0.as_ref().expect("only `drop` takes the handle")
    }
}

impl<T: Send> DerefMut for Native<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.0.as_mut().expect("only `drop` takes the handle")
    }
}

impl<T: Send> Drop for Native<T> {
    fn drop(&mut self) {
        let handle = self.0.take();
        // while the interpreter shuts down, the closure does not run: the handle is dropped with it
        let _ = Python::try_attach(move |py| py.detach(move || drop(handle)));
    }
}
