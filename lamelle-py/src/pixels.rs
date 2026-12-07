//! Pixels as NumPy arrays: `(height, width, channels)` `uint8`, C order. A read into an array
//! writes the array's own memory (a [`Sink`] over it).

use lamelle::{Image, OutLayout, PixelFormat, Sink};
use numpy::{PyArray1, PyArray3, PyArrayMethods};
use pyo3::{exceptions::PyValueError, prelude::*};

/// A decoded image on its way to Python. The array takes over the buffer: no copy.
pub(crate) struct Pixels(pub Image);

impl<'py> IntoPyObject<'py> for Pixels {
    type Target = PyArray3<u8>;
    type Output = Bound<'py, PyArray3<u8>>;
    type Error = PyErr;

    fn into_pyobject(self, py: Python<'py>) -> PyResult<Self::Output> {
        let shape = [
            to_usize(self.0.height())?,
            to_usize(self.0.width())?,
            self.0.format().bytes_per_pixel(),
        ];
        PyArray1::from_vec(py, self.0.into_bytes()).reshape(shape)
    }
}

fn to_usize(v: u32) -> PyResult<usize> {
    usize::try_from(v).map_err(|_| PyValueError::new_err("size past the address space"))
}

/// `"rgb"`, `"rgba"`, `"bgra"` or `"gray"`.
pub(crate) fn pixel_format(name: &str) -> PyResult<PixelFormat> {
    match name {
        "rgb" => Ok(PixelFormat::Rgb8),
        "rgba" => Ok(PixelFormat::Rgba8),
        "bgra" => Ok(PixelFormat::Bgra8),
        "gray" => Ok(PixelFormat::Gray8),
        _ => Err(PyValueError::new_err(format!(
            "format must be \"rgb\", \"rgba\", \"bgra\" or \"gray\", not {name:?}"
        ))),
    }
}

/// A window of pixels written into a caller's array: rows packed, `stride` bytes apart.
pub(crate) struct ArraySink<'a> {
    layout: OutLayout,
    stride: usize,
    data: &'a mut [u8],
}

impl<'a> ArraySink<'a> {
    /// A sink of `width` x `height` pixels of `format` over `data`, which must hold exactly
    /// that many bytes.
    pub(crate) fn new(
        format: PixelFormat,
        (width, height): (u32, u32),
        data: &'a mut [u8],
    ) -> PyResult<ArraySink<'a>> {
        let stride = to_usize(width)?
            .checked_mul(format.bytes_per_pixel())
            .ok_or_else(|| PyValueError::new_err("the window is too wide"))?;
        let want = stride
            .checked_mul(to_usize(height)?)
            .ok_or_else(|| PyValueError::new_err("the window is too large"))?;
        if data.len() != want {
            return Err(PyValueError::new_err(format!(
                "out holds {} bytes, the window needs {want}",
                data.len()
            )));
        }
        Ok(ArraySink {
            layout: OutLayout::new(format, width, height, stride),
            stride,
            data,
        })
    }
}

impl Sink for ArraySink<'_> {
    fn layout(&self) -> OutLayout {
        self.layout
    }

    fn rows(&mut self, y: u32, n: u32) -> &mut [u8] {
        // the library asks for rows of its window only
        let at = |r: u32| {
            (r as usize)
                .saturating_mul(self.stride)
                .min(self.data.len())
        };
        let (from, to) = (at(y), at(y.saturating_add(n)));
        &mut self.data[from..to]
    }
}

/// The shape of a window of `format`: `(height, width, channels)`.
pub(crate) fn shape(format: PixelFormat, (width, height): (u32, u32)) -> PyResult<[usize; 3]> {
    Ok([
        to_usize(height)?,
        to_usize(width)?,
        format.bytes_per_pixel(),
    ])
}
