//! Python bindings for `address_state_view.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn expired_check_inner(
    checked_at: Bound<'_, PyAny>,
    maximum_age: Bound<'_, PyAny>,
) -> Result<bool, String> {
    let checked_at: serde_json::Value = crate::pyconv::FromPy::from_py(&checked_at)?;
    let maximum_age: serde_json::Value = crate::pyconv::FromPy::from_py(&maximum_age)?;
    let out = port::expired_check(checked_at, maximum_age)?;
    Ok(out)
}

/// `expired_check`.
#[pyfunction]
#[pyo3(name = "expired_check", signature = (checked_at, maximum_age))]
fn expired_check(checked_at: Bound<'_, PyAny>, maximum_age: Bound<'_, PyAny>) -> PyResult<bool> {
    expired_check_inner(checked_at, maximum_age).map_err(error)
}

fn freshness_metadata_inner(
    state: Bound<'_, PyAny>,
    last_checked_at: Bound<'_, PyAny>,
    is_stale: Option<Bound<'_, PyAny>>,
    availability: Option<Bound<'_, PyAny>>,
    maximum_age: Option<Bound<'_, PyAny>>,
) -> Result<serde_json::Value, String> {
    let state: serde_json::Value = crate::pyconv::FromPy::from_py(&state)?;
    let last_checked_at: serde_json::Value = crate::pyconv::FromPy::from_py(&last_checked_at)?;
    let is_stale: Option<serde_json::Value> = match &is_stale {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let availability: Option<serde_json::Value> = match &availability {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let maximum_age: Option<serde_json::Value> = match &maximum_age {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let out =
        port::freshness_metadata(state, last_checked_at, is_stale, availability, maximum_age)?;
    Ok(out)
}

/// `freshness_metadata`.
#[pyfunction]
#[pyo3(name = "freshness_metadata", signature = (state, last_checked_at, *, is_stale=None, availability=None, maximum_age=None))]
fn freshness_metadata(
    py: Python<'_>,
    state: Bound<'_, PyAny>,
    last_checked_at: Bound<'_, PyAny>,
    is_stale: Option<Bound<'_, PyAny>>,
    availability: Option<Bound<'_, PyAny>>,
    maximum_age: Option<Bound<'_, PyAny>>,
) -> PyResult<Py<PyAny>> {
    freshness_metadata_inner(state, last_checked_at, is_stale, availability, maximum_age)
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
    m.add_function(wrap_pyfunction!(expired_check, m)?)?;
    m.add_function(wrap_pyfunction!(freshness_metadata, m)?)?;
    m.add_function(wrap_pyfunction!(script, m)?)?;
    Ok(())
}
