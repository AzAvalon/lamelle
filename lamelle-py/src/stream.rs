//! `Slide.read_stream`: the images of a list of windows known in advance, one by one.

use std::{
    future::{Future, poll_fn},
    mem,
    pin::pin,
    sync::{Mutex, PoisonError},
    task::Poll,
};

use lamelle::Order;
use pyo3::{
    exceptions::{PyBaseException, PyTypeError, PyValueError},
    gc::{PyTraverseError, PyVisit},
    prelude::*,
    types::PyString,
};

use crate::{
    args::Int,
    error::to_py_err,
    native::Native,
    pixels::{Pixels, pixel_format as parse_format},
    slide::{point_of, request, size_of},
    wait::{Born, wait},
};

/// `"unordered"` or `"ordered"`.
pub(crate) fn order_of(name: &str) -> PyResult<Order> {
    match name {
        "unordered" => Ok(Order::Unordered),
        "ordered" => Ok(Order::Ordered),
        _ => Err(PyValueError::new_err(format!(
            "order must be \"unordered\" or \"ordered\", not {name:?}"
        ))),
    }
}

/// One window of `Slide.read_stream`: the arguments of `Slide.read`, checked as it checks them.
#[pyclass(frozen, eq, module = "lamelle")]
#[derive(PartialEq)]
pub(crate) struct ReadRequest {
    #[pyo3(get)]
    level: usize,
    /// `(width, height)`.
    #[pyo3(get)]
    size: (u32, u32),
    #[pyo3(get)]
    location: Option<(i64, i64)>,
    #[pyo3(get)]
    location_level0: Option<(i64, i64)>,
    #[pyo3(get)]
    pixel_format: String,
    #[pyo3(get)]
    image: usize,
    #[pyo3(get)]
    reduce: u8,
    /// All of these, as the library takes them.
    request: lamelle::ReadRequest,
}

#[pymethods]
impl ReadRequest {
    #[new]
    #[pyo3(signature = (*, level, size, location = None, location_level0 = None, pixel_format = "rgb", image = Int::ZERO, reduce = Int::ZERO))]
    fn new(
        level: Int,
        size: &Bound<'_, PyAny>,
        location: Option<&Bound<'_, PyAny>>,
        location_level0: Option<&Bound<'_, PyAny>>,
        pixel_format: &str,
        image: Int,
        reduce: Int,
    ) -> PyResult<ReadRequest> {
        let (format, size) = (parse_format(pixel_format)?, size_of(size)?);
        let (level, image, reduce) = (
            level.index::<u32>("level")?,
            image.index::<u32>("image")?,
            reduce.count::<u8>("reduce")?,
        );
        let request = request(
            Int::Val(level.into()),
            size,
            location,
            location_level0,
            Int::Val(image.into()),
            Int::Val(reduce.into()),
        )?
        .with_format(format);
        let point = |at: Option<&Bound<'_, PyAny>>, name| at.map(|at| point_of(at, name));
        Ok(ReadRequest {
            level: level as usize,
            size,
            location: point(location, "location").transpose()?,
            location_level0: point(location_level0, "location_level0").transpose()?,
            pixel_format: pixel_format.into(),
            image: image as usize,
            reduce,
            request,
        })
    }

    fn __hash__(&self, py: Python<'_>) -> PyResult<isize> {
        let values = (
            self.level,
            self.size,
            self.location,
            self.location_level0,
            &self.pixel_format,
            self.image,
            self.reduce,
        );
        values.into_pyobject(py)?.hash()
    }

    fn __repr__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        // the one origin that was given
        let (name, at) = match self.location {
            Some(at) => ("location", Some(at)),
            None => ("location_level0", self.location_level0),
        };
        PyString::new(
            py,
            "ReadRequest(level={}, size={!r}, {}={!r}, pixel_format={!r}, image={}, reduce={})",
        )
        .call_method1(
            "format",
            (
                self.level,
                self.size,
                name,
                at,
                &self.pixel_format,
                self.image,
                self.reduce,
            ),
        )
    }
}

/// One image of `Slide.read_stream`, or why its window could not be read.
#[pyclass(frozen, module = "lamelle")]
pub(crate) struct StreamedRead {
    /// The place of the request in the list, from 0.
    #[pyo3(get)]
    index: usize,
    #[pyo3(get)]
    request: Py<ReadRequest>,
    image: Result<Py<PyAny>, Py<PyBaseException>>,
}

#[pymethods]
impl StreamedRead {
    /// The pixels, as `Slide.read` gives them; raises `error` when there is one.
    #[getter]
    fn image(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        match &self.image {
            Ok(image) => Ok(image.clone_ref(py)),
            Err(error) => Err(PyErr::from_value(error.bind(py).clone().into_any())),
        }
    }

    /// The exception `Slide.read` raises for this request; `None` when it was read.
    #[getter]
    fn error(&self, py: Python<'_>) -> Option<Py<PyBaseException>> {
        let error = self.image.as_ref().err()?;
        Some(error.clone_ref(py))
    }

    /// The error leads back here once raised: its traceback holds the frame that asked for `image`,
    /// and the frame this object. Python clears the frame to break the cycle.
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.request)?;
        match &self.image {
            Ok(image) => visit.call(image),
            Err(error) => visit.call(error),
        }
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        let request = self.request.bind(py).repr()?;
        let error = self.error(py).into_pyobject(py)?.repr()?;
        Ok(format!(
            "StreamedRead(index={}, request={request}, error={error})",
            self.index
        ))
    }
}

/// Where a stream is between two calls.
enum State {
    Open(Box<Native<lamelle::ReadStream>>),
    /// A thread took the stream and waits for its next image.
    Running,
    /// Every image was given, or `close()` was called.
    Closed,
}

/// The images of a list of windows, an iterator of `StreamedRead`. A call releases the GIL.
#[pyclass(frozen, module = "lamelle")]
pub(crate) struct ReadStream {
    /// The lock is held for a moment only, never while Python code runs nor while waiting for the
    /// GIL.
    state: Mutex<State>,
    requests: Vec<Py<ReadRequest>>,
    born: Born,
}

impl ReadStream {
    pub(crate) fn new(
        slide: lamelle::Slide,
        requests: &Bound<'_, PyAny>,
        order: Order,
        born: Born,
    ) -> PyResult<ReadStream> {
        // dropped with the GIL released, as every handle of a slide
        let slide = Native::new(slide, born);
        let mut kept = Vec::new();
        let mut list = Vec::new();
        for item in requests.try_iter()? {
            let item = item?;
            let request = item.cast::<ReadRequest>().map_err(|_| {
                let given = item.get_type();
                PyTypeError::new_err(format!("requests must be of ReadRequest, got {given}"))
            })?;
            list.push(request.get().request);
            kept.push(request.clone().unbind());
        }
        // it sorts the list
        let reads = requests.py().detach(|| slide.read_stream(list, order));
        let reads = Native::new(reads, born);
        Ok(ReadStream {
            state: Mutex::new(State::Open(Box::new(reads))),
            requests: kept,
            born,
        })
    }

    /// Puts `new` in place of the state, which is returned.
    fn replace(&self, new: State) -> State {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        mem::replace(&mut *state, new)
    }

    /// Gives the stream back after a call, unless it was closed meanwhile.
    fn give_back(&self, stream: Box<Native<lamelle::ReadStream>>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(*state, State::Running) {
            *state = State::Open(stream);
        } else {
            // the lock is free before the drop, which may wait
            drop(state);
            drop(stream);
        }
    }

    fn is_closed(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        matches!(*state, State::Closed)
    }

    /// Takes the stream for a call; `None` when it is closed.
    fn take(&self) -> PyResult<Option<Box<Native<lamelle::ReadStream>>>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match mem::replace(&mut *state, State::Running) {
            State::Open(stream) => Ok(Some(stream)),
            State::Running => Err(PyValueError::new_err(
                "the stream is already waiting for an image in another thread",
            )),
            State::Closed => {
                *state = State::Closed;
                Ok(None)
            }
        }
    }
}

#[pymethods]
impl ReadStream {
    fn __iter__(slf: Py<Self>) -> Py<Self> {
        slf
    }

    fn __next__(&self, py: Python<'_>) -> PyResult<Option<StreamedRead>> {
        self.born.check_threads(py)?;
        let Some(mut stream) = self.take()? else {
            return Ok(None);
        };
        // an interrupted wait (Ctrl-C) loses no image: the next call gives it
        let next = {
            let mut reading = pin!(stream.next());
            // `wait` polls again at each of its checks for a signal: `close()` in another thread is
            // seen then
            let open = poll_fn(|cx| {
                if self.is_closed() {
                    return Poll::Ready(None);
                }
                reading.as_mut().poll(cx)
            });
            wait(py, open)
        };
        if matches!(next, Ok(None)) {
            // the end, or `close()` in another thread: the slide's files may close
            self.close();
        } else {
            self.give_back(stream);
        }
        let Some(read) = next? else { return Ok(None) };
        let Some(request) = self.requests.get(read.index) else {
            return Ok(None);
        };
        let image = match read.image {
            Ok(image) => Ok(Pixels(image).into_pyobject(py)?.unbind()),
            Err(error) => Err(to_py_err(py, error).into_value(py)),
        };
        Ok(Some(StreamedRead {
            index: read.index,
            request: request.clone_ref(py),
            image,
        }))
    }

    /// Stops the reads that are left: the iteration ends, also for a thread that waits for an image.
    /// Dropping the stream does it too.
    fn close(&self) {
        if !self.born.is_here() {
            // the reads are the parent's, and a thread of it may have held the lock at the fork
            return;
        }
        // the lock is free again: the drop may wait
        drop(self.replace(State::Closed));
    }
}
