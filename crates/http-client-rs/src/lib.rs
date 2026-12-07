//! Python bindings for `http_client.py`: generated from the signatures in `port.rs` by rust-anything.
//! Regenerate with `rust-anything refresh` after changing them.
#![cfg_attr(
    feature = "port-only",
    expect(
        dead_code,
        reason = "the Python bindings are unused when the crate is linked as a Rust library"
    )
)]

use pyo3::prelude::*;

mod exceptions; // rust/harness/patch_unit_bindings.py
pub mod js;
pub mod port;
pub mod pyconv;
pub mod pynum;

#[allow(unused_imports)]
use pynum::Num;

fn error(message: String) -> PyErr {
    use pyo3::exceptions as e;
    let (kind, text) = message.split_once(": ").unwrap_or(("", message.as_str()));
    let text = text.to_string();
    if let Some(err) = exceptions::raise(kind, &text) {
        // rust/harness/patch_unit_bindings.py
        return err;
    }
    match kind {
        "TypeError" => e::PyTypeError::new_err(text),
        "KeyError" => e::PyKeyError::new_err(text),
        "IndexError" => e::PyIndexError::new_err(text),
        "OverflowError" => e::PyOverflowError::new_err(text),
        "ZeroDivisionError" => e::PyZeroDivisionError::new_err(text),
        "AttributeError" => e::PyAttributeError::new_err(text),
        "RuntimeError" => e::PyRuntimeError::new_err(text),
        "NotImplementedError" => e::PyNotImplementedError::new_err(text),
        "LookupError" => e::PyLookupError::new_err(text),
        "ArithmeticError" => e::PyArithmeticError::new_err(text),
        "UnicodeError" => e::PyUnicodeError::new_err(text),
        "ValueError" => e::PyValueError::new_err(text),
        _ => e::PyValueError::new_err(message),
    }
}

fn required_proxy_inner(attrs: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let attrs: serde_json::Value = crate::pyconv::FromPy::from_py(&attrs)?;
    let out = port::required_proxy(attrs)?;
    Ok(out)
}

/// `required_proxy`.
#[pyfunction]
#[pyo3(name = "required_proxy", signature = (attrs))]
fn required_proxy(py: Python<'_>, attrs: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    required_proxy_inner(attrs)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn http_options_inner(
    attrs: Bound<'_, PyAny>,
    transport: Option<Bound<'_, PyAny>>,
    trust_env: Option<Bound<'_, PyAny>>,
) -> Result<serde_json::Value, String> {
    let attrs: serde_json::Value = crate::pyconv::FromPy::from_py(&attrs)?;
    let transport: Option<serde_json::Value> = match &transport {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let trust_env: Option<serde_json::Value> = match &trust_env {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let out = port::http_options(attrs, transport, trust_env)?;
    Ok(out)
}

/// `http_options`.
#[pyfunction]
#[pyo3(name = "http_options", signature = (attrs, transport=None, trust_env=None))]
fn http_options(
    py: Python<'_>,
    attrs: Bound<'_, PyAny>,
    transport: Option<Bound<'_, PyAny>>,
    trust_env: Option<Bound<'_, PyAny>>,
) -> PyResult<Py<PyAny>> {
    http_options_inner(attrs, transport, trust_env)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn ssl_context_inner(spec: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let spec: serde_json::Value = crate::pyconv::FromPy::from_py(&spec)?;
    let out = port::ssl_context(spec)?;
    Ok(out)
}

/// `ssl_context`.
#[pyfunction]
#[pyo3(name = "ssl_context", signature = (spec))]
fn ssl_context(py: Python<'_>, spec: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    ssl_context_inner(spec)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(required_proxy, m)?)?;
    m.add_function(wrap_pyfunction!(http_options, m)?)?;
    m.add_function(wrap_pyfunction!(ssl_context, m)?)?;
    Ok(())
}
