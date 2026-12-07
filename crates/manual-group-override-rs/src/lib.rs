//! Python bindings for `manual_group_override.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn validate_request_inner(request: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let request: serde_json::Value = crate::pyconv::FromPy::from_py(&request)?;
    let out = port::validate_request(request)?;
    Ok(out)
}

/// `validate_request`.
#[pyfunction]
#[pyo3(name = "validate_request", signature = (request))]
fn validate_request(py: Python<'_>, request: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    validate_request_inner(request)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn cached_manual_group_in_inner(case: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let case: serde_json::Value = crate::pyconv::FromPy::from_py(&case)?;
    let out = port::cached_manual_group_in(case)?;
    Ok(out)
}

/// `cached_manual_group_in`.
#[pyfunction]
#[pyo3(name = "cached_manual_group_in", signature = (case))]
fn cached_manual_group_in(py: Python<'_>, case: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    cached_manual_group_in_inner(case)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn apply_override_in_inner(case: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let case: serde_json::Value = crate::pyconv::FromPy::from_py(&case)?;
    let out = port::apply_override_in(case)?;
    Ok(out)
}

/// `apply_override_in`.
#[pyfunction]
#[pyo3(name = "apply_override_in", signature = (case))]
fn apply_override_in(py: Python<'_>, case: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    apply_override_in_inner(case)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(validate_request, m)?)?;
    m.add_function(wrap_pyfunction!(cached_manual_group_in, m)?)?;
    m.add_function(wrap_pyfunction!(apply_override_in, m)?)?;
    Ok(())
}
