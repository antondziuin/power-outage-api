//! Python bindings for `service_auth.py`: generated from the signatures in `port.rs` by rust-anything.
//! Regenerate with `rust-anything refresh` after changing them.
#![cfg_attr(
    feature = "port-only",
    expect(
        dead_code,
        reason = "the Python bindings are unused when the crate is linked as a Rust library"
    )
)]

use pyo3::prelude::*;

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

fn _name_inner(value: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::_name(value)?;
    Ok(out)
}

/// `_name`.
#[pyfunction]
#[pyo3(name = "_name", signature = (value))]
fn _name(py: Python<'_>, value: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    _name_inner(value)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn _scopes_inner(values: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let values: serde_json::Value = crate::pyconv::FromPy::from_py(&values)?;
    let out = port::_scopes(values)?;
    Ok(out)
}

/// `_scopes`.
#[pyfunction]
#[pyo3(name = "_scopes", signature = (values))]
fn _scopes(py: Python<'_>, values: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    _scopes_inner(values)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn _sources_inner(values: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let values: serde_json::Value = crate::pyconv::FromPy::from_py(&values)?;
    let out = port::_sources(values)?;
    Ok(out)
}

/// `_sources`.
#[pyfunction]
#[pyo3(name = "_sources", signature = (values))]
fn _sources(py: Python<'_>, values: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    _sources_inner(values)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn _watch_limit_inner(value: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::_watch_limit(value)?;
    Ok(out)
}

/// `_watch_limit`.
#[pyfunction]
#[pyo3(name = "_watch_limit", signature = (value))]
fn _watch_limit(py: Python<'_>, value: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    _watch_limit_inner(value)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn script_inner(steps: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let steps: serde_json::Value = crate::pyconv::FromPy::from_py(&steps)?;
    let out = port::script(steps)?;
    Ok(out)
}

/// `script`.
#[pyfunction]
#[pyo3(name = "script", signature = (steps))]
fn script(py: Python<'_>, steps: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    script_inner(steps)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(_name, m)?)?;
    m.add_function(wrap_pyfunction!(_scopes, m)?)?;
    m.add_function(wrap_pyfunction!(_sources, m)?)?;
    m.add_function(wrap_pyfunction!(_watch_limit, m)?)?;
    m.add_function(wrap_pyfunction!(script, m)?)?;
    Ok(())
}
