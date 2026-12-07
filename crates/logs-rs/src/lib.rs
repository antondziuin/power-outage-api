//! Python bindings for `logs.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn classify_error_inner(exc: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let exc: serde_json::Value = crate::pyconv::FromPy::from_py(&exc)?;
    let out = port::classify_error(exc)?;
    Ok(out)
}

/// `classify_error`.
#[pyfunction]
#[pyo3(name = "classify_error", signature = (exc))]
fn classify_error(py: Python<'_>, exc: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    classify_error_inner(exc)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn infer_source_inner(
    urls: Bound<'_, PyAny>,
    fallback: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let urls: serde_json::Value = crate::pyconv::FromPy::from_py(&urls)?;
    let fallback: serde_json::Value = crate::pyconv::FromPy::from_py(&fallback)?;
    let out = port::infer_source(urls, fallback)?;
    Ok(out)
}

/// `infer_source`.
#[pyfunction]
#[pyo3(name = "infer_source", signature = (urls, fallback))]
fn infer_source(
    py: Python<'_>,
    urls: Bound<'_, PyAny>,
    fallback: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    infer_source_inner(urls, fallback)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn classify_exception_inner(
    name: String,
    message: String,
    error_code: Option<String>,
) -> Result<serde_json::Value, String> {
    let out = port::classify_exception(name, message, error_code)?;
    Ok(out)
}

/// `classify_exception`.
#[pyfunction]
#[pyo3(name = "classify_exception", signature = (name, message, error_code))]
fn classify_exception(
    py: Python<'_>,
    name: String,
    message: String,
    error_code: Option<String>,
) -> PyResult<Py<PyAny>> {
    classify_exception_inner(name, message, error_code)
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

fn format_record_inner(
    created_ns: i64,
    level: i64,
    name: String,
    message: String,
    exc_text: Option<String>,
    stack_info: Option<String>,
) -> Result<String, String> {
    let out = port::format_record(created_ns, level, name, message, exc_text, stack_info)?;
    Ok(out)
}

/// `format_record`.
#[pyfunction]
#[pyo3(name = "format_record", signature = (created_ns, level, name, message, exc_text, stack_info))]
fn format_record(
    created_ns: i64,
    level: i64,
    name: String,
    message: String,
    exc_text: Option<String>,
    stack_info: Option<String>,
) -> PyResult<String> {
    format_record_inner(created_ns, level, name, message, exc_text, stack_info).map_err(error)
}

fn logging_plan_inner(
    calls: Bound<'_, PyAny>,
    uvicorn_propagate: bool,
) -> Result<serde_json::Value, String> {
    let calls: serde_json::Value = crate::pyconv::FromPy::from_py(&calls)?;
    let out = port::logging_plan(calls, uvicorn_propagate)?;
    Ok(out)
}

/// `logging_plan`.
#[pyfunction]
#[pyo3(name = "logging_plan", signature = (calls, uvicorn_propagate))]
fn logging_plan(
    py: Python<'_>,
    calls: Bound<'_, PyAny>,
    uvicorn_propagate: bool,
) -> PyResult<Py<PyAny>> {
    logging_plan_inner(calls, uvicorn_propagate)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(classify_error, m)?)?;
    m.add_function(wrap_pyfunction!(infer_source, m)?)?;
    m.add_function(wrap_pyfunction!(classify_exception, m)?)?;
    m.add_function(wrap_pyfunction!(script, m)?)?;
    m.add_function(wrap_pyfunction!(format_record, m)?)?;
    m.add_function(wrap_pyfunction!(logging_plan, m)?)?;
    Ok(())
}
