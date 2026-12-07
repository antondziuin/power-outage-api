//! Python bindings for `mykolaiv.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn constants_inner() -> Result<serde_json::Value, String> {
    let out = port::constants()?;
    Ok(out)
}

/// `constants`.
#[pyfunction]
#[pyo3(name = "constants", signature = ())]
fn constants(py: Python<'_>) -> PyResult<Py<PyAny>> {
    constants_inner()
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn parse_inner(html: String) -> Result<serde_json::Value, String> {
    let out = port::parse(html)?;
    Ok(out)
}

/// `parse`.
#[pyfunction]
#[pyo3(name = "parse", signature = (html))]
fn parse(py: Python<'_>, html: String) -> PyResult<Py<PyAny>> {
    parse_inner(html)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn id_text_inner(value: Bound<'_, PyAny>) -> Result<String, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::id_text(value)?;
    Ok(out)
}

/// `id_text`.
#[pyfunction]
#[pyo3(name = "id_text", signature = (value))]
fn id_text(value: Bound<'_, PyAny>) -> PyResult<String> {
    id_text_inner(value).map_err(error)
}

fn datetime_text_inner(value: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::datetime_text(value)?;
    Ok(out)
}

/// `datetime_text`.
#[pyfunction]
#[pyo3(name = "datetime_text", signature = (value))]
fn datetime_text(py: Python<'_>, value: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    datetime_text_inner(value)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn minute_of_inner(value: Bound<'_, PyAny>) -> Result<i64, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::minute_of(value)?;
    Ok(out)
}

/// `minute_of`.
#[pyfunction]
#[pyo3(name = "minute_of", signature = (value))]
fn minute_of(value: Bound<'_, PyAny>) -> PyResult<i64> {
    minute_of_inner(value).map_err(error)
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(constants, m)?)?;
    m.add_function(wrap_pyfunction!(parse, m)?)?;
    m.add_function(wrap_pyfunction!(id_text, m)?)?;
    m.add_function(wrap_pyfunction!(datetime_text, m)?)?;
    m.add_function(wrap_pyfunction!(minute_of, m)?)?;
    Ok(())
}
