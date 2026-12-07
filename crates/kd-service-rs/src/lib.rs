//! Python bindings for `kd_service.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn normalize_phone_inner(phone: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let phone: serde_json::Value = crate::pyconv::FromPy::from_py(&phone)?;
    let out = port::normalize_phone(phone)?;
    Ok(out)
}

/// `normalize_phone`.
#[pyfunction]
#[pyo3(name = "normalize_phone", signature = (phone))]
fn normalize_phone(py: Python<'_>, phone: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    normalize_phone_inner(phone)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn normalize_recaptcha_token_inner(value: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::normalize_recaptcha_token(value)?;
    Ok(out)
}

/// `normalize_recaptcha_token`.
#[pyfunction]
#[pyo3(name = "normalize_recaptcha_token", signature = (value))]
fn normalize_recaptcha_token(py: Python<'_>, value: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    normalize_recaptcha_token_inner(value)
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
    m.add_function(wrap_pyfunction!(normalize_phone, m)?)?;
    m.add_function(wrap_pyfunction!(normalize_recaptcha_token, m)?)?;
    m.add_function(wrap_pyfunction!(script, m)?)?;
    Ok(())
}
