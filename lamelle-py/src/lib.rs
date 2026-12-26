//! `lamelle`, the Python package: whole-slide images read by the lamelle library.
//!
//! The Rust side is the native module `lamelle._native`; the package's `__init__.py` re-exports
//! it with the exceptions of `lamelle.errors`, and `__init__.pyi` documents it.

#![deny(unsafe_code)]

mod args;
mod deepzoom;
mod engine;
mod error;
mod logs;
mod native;
mod pixels;
mod slide;
mod stream;
mod wait;

use pyo3::prelude::*;

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    logs::forward(m.py());
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    m.add_class::<engine::Engine>()?;
    m.add_class::<engine::PyLocal>()?;
    m.add_class::<engine::PyDisk>()?;
    m.add_class::<engine::PyStore>()?;
    m.add_class::<slide::ImageInfo>()?;
    m.add_class::<slide::TileGrid>()?;

    m.add_function(wrap_pyfunction!(wait::after_fork, m)?)?;
    m.add_class::<slide::Slide>()?;
    m.add_class::<stream::ReadRequest>()?;
    m.add_class::<stream::ReadStream>()?;
    m.add_class::<stream::StreamedRead>()?;
    m.add_class::<slide::Level>()?;
    m.add_class::<slide::Info>()?;
    m.add_class::<deepzoom::DeepZoom>()?;
    m.add_class::<deepzoom::TileRegion>()?;
    Ok(())
}
