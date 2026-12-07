//! Python bindings for `yasno_service.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn account_id_inner(token: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let token: serde_json::Value = crate::pyconv::FromPy::from_py(&token)?;
    let out = port::account_id(token)?;
    Ok(out)
}

/// `account_id`.
#[pyfunction]
#[pyo3(name = "account_id", signature = (token))]
fn account_id(py: Python<'_>, token: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    account_id_inner(token)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn profile_inner(payload: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let payload: serde_json::Value = crate::pyconv::FromPy::from_py(&payload)?;
    let out = port::profile(payload)?;
    Ok(out)
}

/// `profile`.
#[pyfunction]
#[pyo3(name = "profile", signature = (payload))]
fn profile(py: Python<'_>, payload: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    profile_inner(payload)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn notification_settings_inner(result: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let result: serde_json::Value = crate::pyconv::FromPy::from_py(&result)?;
    let out = port::notification_settings(result)?;
    Ok(out)
}

/// `notification_settings`.
#[pyfunction]
#[pyo3(name = "notification_settings", signature = (result))]
fn notification_settings(py: Python<'_>, result: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    notification_settings_inner(result)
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
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(account_id, m)?)?;
    m.add_function(wrap_pyfunction!(profile, m)?)?;
    m.add_function(wrap_pyfunction!(notification_settings, m)?)?;
    m.add_function(wrap_pyfunction!(script, m)?)?;
    Ok(())
}
