use crate as wire;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict};
use pythonize::{depythonize, pythonize};
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;

fn socket(fd: i32) -> PyResult<UnixStream> {
    // Duplicate under the GIL before releasing it for blocking socket I/O.
    // fcntl reports EBADF if the Python socket has already been closed.
    let owned = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if owned < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(unsafe { UnixStream::from_raw_fd(owned) })
}

#[pyclass]
#[derive(Default)]
struct Attachments(wire::Attachments);

#[pymethods]
impl Attachments {
    #[new]
    fn new() -> Self {
        Self::default()
    }

    fn add<'py>(&mut self, py: Python<'py>, data: &[u8]) -> PyResult<Bound<'py, PyAny>> {
        Ok(pythonize(py, &self.0.add(data)?)?)
    }

    fn read<'py>(&self, reference: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyBytes>> {
        let bytes = self.0.read(&depythonize(reference)?, wire::MAX_MEDIA)?;
        Ok(PyBytes::new(reference.py(), &bytes))
    }

    fn close(&mut self) {
        self.0 = Default::default();
    }
}

#[pyfunction]
fn call(fd: i32, request: &Bound<'_, PyAny>) -> PyResult<()> {
    let socket = socket(fd)?;
    let value = depythonize(request)?;
    request.py().detach(|| wire::call(&socket, value, None))?;
    Ok(())
}

#[pyfunction]
fn write_frame(fd: i32, frame: &Bound<'_, PyAny>, files: &Attachments) -> PyResult<()> {
    let socket = socket(fd)?;
    let value = depythonize(frame)?;
    frame
        .py()
        .detach(|| wire::write_frame(&socket, &value, &files.0))?;
    Ok(())
}

#[pyfunction]
fn read_frame(py: Python<'_>, fd: i32) -> PyResult<(Bound<'_, PyAny>, Attachments)> {
    let socket = socket(fd)?;
    let (frame, files) = py.detach(|| wire::read_frame(&socket))?.unwrap_or_default();
    Ok((pythonize(py, &frame)?, Attachments(files)))
}

#[pyfunction]
fn next_event(py: Python<'_>, fd: i32) -> PyResult<Bound<'_, PyAny>> {
    let socket = socket(fd)?;
    let event = py.detach(|| wire::next_event(&socket))?;
    Ok(pythonize(py, &event)?)
}

#[pyfunction]
fn next_request(py: Python<'_>, fd: i32) -> PyResult<Option<Bound<'_, PyAny>>> {
    let socket = socket(fd)?;
    let Some(input) = py.detach(|| wire::next_input(&socket))? else {
        return Ok(None);
    };
    let obj = pythonize(py, &input.request)?;
    for (key, media) in [("audio", input.audio), ("image", input.image)] {
        if let Some(bytes) = media {
            obj.set_item(key, PyBytes::new(py, &bytes))?;
        }
    }
    Ok(Some(obj))
}

#[pyfunction]
fn reply(fd: i32, event: &Bound<'_, PyDict>) -> PyResult<()> {
    let socket = socket(fd)?;
    let data = event.get_item("audio")?;
    if let Some(pcm) = data.as_ref().and_then(|v| v.cast::<PyBytes>().ok()) {
        let control = event.copy()?;
        control.del_item("audio")?;
        let value = depythonize(control.as_any())?;
        let bytes = pcm.as_bytes();
        event
            .py()
            .detach(|| wire::reply_with_audio(&socket, value, Some(bytes)))?;
    } else {
        let value = depythonize(event.as_any())?;
        event.py().detach(|| wire::reply(&socket, value))?;
    }
    Ok(())
}

#[pymodule]
fn _aileron_runtime_wire(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<Attachments>()?;
    module.add_function(wrap_pyfunction!(call, module)?)?;
    module.add_function(wrap_pyfunction!(write_frame, module)?)?;
    module.add_function(wrap_pyfunction!(read_frame, module)?)?;
    module.add_function(wrap_pyfunction!(next_event, module)?)?;
    module.add_function(wrap_pyfunction!(next_request, module)?)?;
    module.add_function(wrap_pyfunction!(reply, module)?)?;
    Ok(())
}
