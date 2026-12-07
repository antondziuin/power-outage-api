//! Python bindings for `grouped_schedules.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn snapshot_groups_inner(
    fact: Bound<'_, PyAny>,
    preset: Bound<'_, PyAny>,
    flags: Bound<'_, PyAny>,
    fetched_at: Bound<'_, PyAny>,
) -> Result<Option<serde_json::Value>, String> {
    let fact: serde_json::Value = crate::pyconv::FromPy::from_py(&fact)?;
    let preset: serde_json::Value = crate::pyconv::FromPy::from_py(&preset)?;
    let flags: serde_json::Value = crate::pyconv::FromPy::from_py(&flags)?;
    let fetched_at: serde_json::Value = crate::pyconv::FromPy::from_py(&fetched_at)?;
    let out = port::snapshot_groups(fact, preset, flags, fetched_at)?;
    Ok(out)
}

/// `snapshot_groups`.
#[pyfunction]
#[pyo3(name = "snapshot_groups", signature = (fact, preset, flags, fetched_at))]
fn snapshot_groups(
    py: Python<'_>,
    fact: Bound<'_, PyAny>,
    preset: Bound<'_, PyAny>,
    flags: Bound<'_, PyAny>,
    fetched_at: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    snapshot_groups_inner(fact, preset, flags, fetched_at)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn current_groups_in_inner(case: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let case: serde_json::Value = crate::pyconv::FromPy::from_py(&case)?;
    let out = port::current_groups_in(case)?;
    Ok(out)
}

/// `current_groups_in`.
#[pyfunction]
#[pyo3(name = "current_groups_in", signature = (case))]
fn current_groups_in(py: Python<'_>, case: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    current_groups_in_inner(case)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn group_changes_in_inner(case: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let case: serde_json::Value = crate::pyconv::FromPy::from_py(&case)?;
    let out = port::group_changes_in(case)?;
    Ok(out)
}

/// `group_changes_in`.
#[pyfunction]
#[pyo3(name = "group_changes_in", signature = (case))]
fn group_changes_in(py: Python<'_>, case: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    group_changes_in_inner(case)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(snapshot_groups, m)?)?;
    m.add_function(wrap_pyfunction!(current_groups_in, m)?)?;
    m.add_function(wrap_pyfunction!(group_changes_in, m)?)?;
    Ok(())
}
