//! Python bindings for `scraper.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn source_tz_inner() -> Result<serde_json::Value, String> {
    let out = port::source_tz()?;
    Ok(out)
}

/// `source_tz`.
#[pyfunction]
#[pyo3(name = "source_tz", signature = ())]
fn source_tz(py: Python<'_>) -> PyResult<Py<PyAny>> {
    source_tz_inner()
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn parse_inner(
    html: String,
    fetched_at: Option<Bound<'_, PyAny>>,
    messages: Option<Bound<'_, PyAny>>,
) -> Result<serde_json::Value, String> {
    let fetched_at: Option<serde_json::Value> = match &fetched_at {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let messages: Option<serde_json::Value> = match &messages {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let out = port::parse(html, fetched_at, messages)?;
    Ok(out)
}

/// `parse`.
#[pyfunction]
#[pyo3(name = "parse", signature = (html, *, fetched_at=None, messages=None))]
fn parse(
    py: Python<'_>,
    html: String,
    fetched_at: Option<Bound<'_, PyAny>>,
    messages: Option<Bound<'_, PyAny>>,
) -> PyResult<Py<PyAny>> {
    parse_inner(html, fetched_at, messages)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(source_tz, m)?)?;
    m.add_function(wrap_pyfunction!(parse, m)?)?;
    Ok(())
}
