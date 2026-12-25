//! Handles of the library held by Python objects, dropped with the GIL released.

use std::{
    mem::ManuallyDrop,
    ops::{Deref, DerefMut},
};

use pyo3::prelude::*;

use crate::wait::Born;

/// A handle of the library (an engine, a slide) that a Python object holds. The last handle of an
/// engine or a slide closes files, waits for locks and joins threads, and the thread that holds
/// such a lock may be handing a record to Python's `logging`, which needs the GIL. So a handle is
/// always dropped with the GIL released, also when Python frees the object that holds it.
///
/// In a child made by a fork, a handle of the parent is never dropped: its threads are not in the
/// child, to be joined or detached, and a lock one of them held stays held. Its memory stays with
/// the child, as the parent's does.
pub(crate) struct Native<T: Send> {
    handle: Option<T>,
    born: Born,
}

impl<T: Send> Native<T> {
    /// `handle`, of an engine made in the process `born`.
    pub(crate) fn new(handle: T, born: Born) -> Native<T> {
        Native {
            handle: Some(handle),
            born,
        }
    }
}

impl<T: Send> Deref for Native<T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.handle.as_ref().expect("only `drop` takes the handle")
    }
}

impl<T: Send> DerefMut for Native<T> {
    fn deref_mut(&mut self) -> &mut T {
        self.handle.as_mut().expect("only `drop` takes the handle")
    }
}

impl<T: Send> Drop for Native<T> {
    fn drop(&mut self) {
        let handle = self.handle.take();
        if !self.born.is_here() {
            // left in memory on purpose
            let _ = ManuallyDrop::new(handle);
            return;
        }
        // while the interpreter shuts down, the closure does not run: the handle is dropped with it
        let _ = Python::try_attach(move |py| py.detach(move || drop(handle)));
    }
}
