//! Python bindings for `notification_delivery.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn message_inner(notice: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let notice: serde_json::Value = crate::pyconv::FromPy::from_py(&notice)?;
    let out = port::message(notice)?;
    Ok(out)
}

/// `message`.
#[pyfunction]
#[pyo3(name = "message", signature = (notice))]
fn message(py: Python<'_>, notice: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    message_inner(notice)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn positive_seconds_inner(value: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::positive_seconds(value)?;
    Ok(out)
}

/// `positive_seconds`.
#[pyfunction]
#[pyo3(name = "positive_seconds", signature = (value))]
fn positive_seconds(py: Python<'_>, value: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    positive_seconds_inner(value)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn bot_url_inner(token: Bound<'_, PyAny>) -> Result<String, String> {
    let token: serde_json::Value = crate::pyconv::FromPy::from_py(&token)?;
    let out = port::bot_url(token)?;
    Ok(out)
}

/// `bot_url`.
#[pyfunction]
#[pyo3(name = "bot_url", signature = (token))]
fn bot_url(token: Bound<'_, PyAny>) -> PyResult<String> {
    bot_url_inner(token).map_err(error)
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(script, m)?)?;
    m.add_function(wrap_pyfunction!(message, m)?)?;
    m.add_function(wrap_pyfunction!(positive_seconds, m)?)?;
    m.add_function(wrap_pyfunction!(bot_url, m)?)?;
    Ok(())
}
