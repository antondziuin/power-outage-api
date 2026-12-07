//! Python bindings for `mcp_building_stats.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn script_inner(
    database: Bound<'_, PyAny>,
    steps: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let database: serde_json::Value = crate::pyconv::FromPy::from_py(&database)?;
    let steps: serde_json::Value = crate::pyconv::FromPy::from_py(&steps)?;
    let out = port::script(database, steps)?;
    Ok(out)
}

/// `script`.
#[pyfunction]
#[pyo3(name = "script", signature = (database, steps))]
fn script(
    py: Python<'_>,
    database: Bound<'_, PyAny>,
    steps: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    script_inner(database, steps)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn instant_inner(value: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::instant(value)?;
    Ok(out)
}

/// `instant`.
#[pyfunction]
#[pyo3(name = "instant", signature = (value))]
fn instant(py: Python<'_>, value: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    instant_inner(value)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn groups_inner(entry: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let entry: serde_json::Value = crate::pyconv::FromPy::from_py(&entry)?;
    let out = port::groups(entry)?;
    Ok(out)
}

/// `groups`.
#[pyfunction]
#[pyo3(name = "groups", signature = (entry))]
fn groups(py: Python<'_>, entry: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    groups_inner(entry)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn deferred_groups_inner(entry: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let entry: serde_json::Value = crate::pyconv::FromPy::from_py(&entry)?;
    let out = port::deferred_groups(entry)?;
    Ok(out)
}

/// `deferred_groups`.
#[pyfunction]
#[pyo3(name = "deferred_groups", signature = (entry))]
fn deferred_groups(py: Python<'_>, entry: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    deferred_groups_inner(entry)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(script, m)?)?;
    m.add_function(wrap_pyfunction!(instant, m)?)?;
    m.add_function(wrap_pyfunction!(groups, m)?)?;
    m.add_function(wrap_pyfunction!(deferred_groups, m)?)?;
    Ok(())
}
