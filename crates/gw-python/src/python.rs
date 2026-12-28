//! The module that Python imports.
//!
//! Nothing here waits. A method starts something or reads what is there, and Python waits in its
//! event loop with its lock free. A panic becomes a `RuntimeError`.

use crate::call::{Call, Failure, Next, Opened, Order, Outcome, Wire};
use crate::engine::Engine;
use crate::ready::{Ready, lock};
use bytes::Bytes;
use gw_types::Secret;
use pyo3::exceptions::{PyOSError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::pybacked::PyBackedBytes;
use pyo3::types::{PyBool, PyBytes, PyTuple};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Taken only while Python's lock is held and never across a wait. A fork needs that lock too, so
/// a child can't inherit this one locked.
static ENGINE: Mutex<Option<Arc<Engine>>> = Mutex::new(None);

type Headers = Vec<(String, String)>;

fn caught<T>(task: impl FnOnce() -> PyResult<T>) -> PyResult<T> {
    catch_unwind(AssertUnwindSafe(task))
        .unwrap_or_else(|_| Err(PyRuntimeError::new_err("The native sender failed")))
}

/// The prompt as Python holds it, without a copy. It goes back through the port, because only a
/// thread with Python's lock may let go of it.
struct Lent {
    data: Option<PyBackedBytes>,
    back: Arc<Mutex<Vec<PyBackedBytes>>>,
}

impl AsRef<[u8]> for Lent {
    fn as_ref(&self) -> &[u8] {
        self.data.as_deref().unwrap_or_default()
    }
}

impl Drop for Lent {
    fn drop(&mut self) {
        lock(&self.back).extend(self.data.take());
    }
}

/// The calls of one event loop.
#[pyclass(frozen, module = "forgebench_gateway_native")]
struct Port {
    engine: Arc<Engine>,
    ready: Arc<Ready>,
    returned: Arc<Mutex<Vec<PyBackedBytes>>>,
    next: AtomicU64,
}

#[pymethods]
impl Port {
    #[new]
    #[pyo3(signature = (ca_file=None, ca_dir=None))]
    fn new(ca_file: Option<&str>, ca_dir: Option<&str>) -> PyResult<Self> {
        caught(|| {
            let mut shared = lock(&ENGINE);
            let engine = match shared.as_ref().filter(|engine| engine.alive()) {
                Some(engine) => engine.clone(),
                None => {
                    let engine =
                        Arc::new(Engine::new(ca_file, ca_dir).map_err(PyOSError::new_err)?);
                    *shared = Some(engine.clone());
                    engine
                }
            };
            let ready = Arc::new(Ready::new()?);
            Ok(Self { engine, ready, returned: Arc::default(), next: AtomicU64::new(0) })
        })
    }

    /// Whether this port still works. False after a fork and after `close`.
    fn alive(&self) -> bool {
        self.engine.alive()
    }

    /// Watch it for reading, then call `take`.
    fn fileno(&self) -> i32 {
        self.ready.fd()
    }

    /// The numbers of the calls that can go on.
    fn take(&self) -> Vec<u64> {
        drop(std::mem::take(&mut *lock(&self.returned)));
        self.ready.take()
    }

    /// (busy, idle) connections of the process.
    fn connections(&self) -> (usize, usize) {
        self.engine.connections()
    }

    /// Start a request. A `ValueError` means that it can't be sent from here and that nothing was.
    #[pyo3(signature = (wire, url, headers, body, *, model, alias, key, secrets, stream, timeout,
                        idle, connects, recover))]
    #[allow(clippy::too_many_arguments)] // Python passes each by name.
    fn send(
        &self,
        wire: &str,
        url: String,
        headers: Headers,
        body: PyBackedBytes,
        model: String,
        alias: Option<String>,
        key: &str,
        secrets: Vec<String>,
        stream: bool,
        timeout: f64,
        idle: Option<f64>,
        connects: u8,
        recover: bool,
    ) -> PyResult<PyCall> {
        caught(|| {
            if !self.engine.alive() {
                return Err(PyValueError::new_err("The port is closed"));
            }
            let wire = Wire::new(wire).ok_or_else(|| PyValueError::new_err("Unknown format"))?;
            let headers = headers.into_iter().map(|(name, value)| Ok((known(&name)?, value)));
            let lent = Lent { data: Some(body), back: self.returned.clone() };
            let order = Order {
                wire,
                url,
                headers: headers.collect::<PyResult<_>>()?,
                body: Bytes::from_owner(lent),
                model,
                alias,
                key: Secret::new(key),
                secrets: secrets.iter().map(|text| Secret::new(text)).collect(),
                stream,
                timeout: seconds(timeout)?,
                idle: idle.map(seconds).transpose()?,
                connects,
                recover,
            };
            let number = self.next.fetch_add(1, Ordering::Relaxed);
            Ok(PyCall { call: Call::start(&self.engine, &self.ready, number, order) })
        })
    }
}

/// The client wants names that live as long as the program.
fn known(name: &str) -> PyResult<&'static str> {
    ["accept", "anthropic-beta", "anthropic-version", "content-type"]
        .into_iter()
        .find(|known| *known == name)
        .ok_or_else(|| PyValueError::new_err("Unknown header"))
}

fn seconds(value: f64) -> PyResult<Duration> {
    // A year, so that no sum with the clock can overflow.
    Duration::try_from_secs_f64(value.min(31_536_000.0))
        .map_err(|_| PyValueError::new_err("Invalid time limit"))
}

/// One request.
#[pyclass(frozen, name = "Call", module = "forgebench_gateway_native")]
struct PyCall {
    call: Call,
}

#[pymethods]
impl PyCall {
    #[getter]
    fn number(&self) -> u64 {
        self.call.number()
    }

    /// Whether a byte may have reached the provider.
    #[getter]
    fn sent(&self) -> bool {
        self.call.sent()
    }

    /// `None` until there is one, then once `(kind, value, earlier refusal)`:
    /// `("opened", (status, headers, body or None))`, `("refused", (status, headers, body))` or
    /// `("failed", failure)`.
    fn outcome<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyTuple>>> {
        caught(|| {
            let Some((outcome, earlier)) = self.call.outcome() else { return Ok(None) };
            let refusal = |refusal: gw_http_client::Refusal| {
                (refusal.head.status, refusal.head.headers, PyBytes::new(py, &refusal.body))
            };
            let earlier = earlier.map(|earlier| refusal(*earlier));
            match outcome {
                Outcome::Opened(Opened { head, body }) => {
                    let body = body.map(|body| PyBytes::new(py, &body));
                    ("opened", (head.status, head.headers, body), earlier).into_pyobject(py)
                }
                Outcome::Refused(last) => ("refused", refusal(*last), earlier).into_pyobject(py),
                Outcome::Failed(failure) => {
                    ("failed", tuple(py, failure)?, earlier).into_pyobject(py)
                }
            }
            .map(Some)
        })
    }

    /// The next part of a stream: `bytes`, `False` to wait for the port, `None` at the end, or a
    /// failure as in `outcome`.
    fn read<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        caught(|| match self.call.read() {
            Next::Data(data) => Ok(PyBytes::new(py, &data).into_any()),
            Next::Wait => Ok(PyBool::new(py, false).to_owned().into_any()),
            Next::End => Ok(py.None().into_bound(py)),
            Next::Failed(failure) => Ok(tuple(py, failure)?.into_any()),
        })
    }

    /// End it. Safe at any time and more than once.
    fn cancel(&self) {
        self.call.cancel();
    }
}

/// `("transport", exception name, text, accepted)`, `("reported", status, text)` or
/// `("unusable", text)`.
fn tuple(py: Python<'_>, failure: Failure) -> PyResult<Bound<'_, PyTuple>> {
    match failure {
        Failure::Transport { kind, detail, accepted } => {
            ("transport", kind, detail, accepted).into_pyobject(py)
        }
        Failure::Reported { status, detail } => ("reported", status, detail).into_pyobject(py),
        Failure::Unusable { detail } => ("unusable", detail).into_pyobject(py),
    }
}

/// End all calls of the process and close its connections. A later `Port` starts again.
#[pyfunction]
fn close(py: Python<'_>) -> PyResult<()> {
    let engine = lock(&ENGINE).take();
    let Some(engine) = engine else { return Ok(()) };
    if !engine.ours() {
        return Ok(());
    }
    // It can wait a moment for the runtime's thread.
    py.detach(|| {
        caught(|| {
            engine.close();
            Ok(())
        })
    })
}

/// Sends prepared provider requests with the native gateway's code.
#[pymodule]
pub fn forgebench_gateway_native(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<Port>()?;
    module.add_class::<PyCall>()?;
    module.add_function(wrap_pyfunction!(close, module)?)?;
    module.add("__version__", env!("CARGO_PKG_VERSION"))
}
