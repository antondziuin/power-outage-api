//! Python bindings for `sqlite_tuning.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn settings_in_inner(env: Bound<'_, PyAny>) -> Result<(String, i64, i64), String> {
    let env: serde_json::Value = crate::pyconv::FromPy::from_py(&env)?;
    let out = port::settings_in(env)?;
    Ok(out)
}

/// `settings_in`.
#[pyfunction]
#[pyo3(name = "settings_in", signature = (env))]
fn settings_in(py: Python<'_>, env: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    settings_in_inner(env)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn tune_in_inner(env: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let env: serde_json::Value = crate::pyconv::FromPy::from_py(&env)?;
    let out = port::tune_in(env)?;
    Ok(out)
}

/// `tune_in`.
#[pyfunction]
#[pyo3(name = "tune_in", signature = (env))]
fn tune_in(py: Python<'_>, env: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    tune_in_inner(env)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(settings_in, m)?)?;
    m.add_function(wrap_pyfunction!(tune_in, m)?)?;
    Ok(())
}
