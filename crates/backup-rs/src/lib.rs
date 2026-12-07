//! Python bindings for `backup.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn auto_copies_in_inner(
    names: Bound<'_, PyAny>,
    prefix: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let names: serde_json::Value = crate::pyconv::FromPy::from_py(&names)?;
    let prefix: serde_json::Value = crate::pyconv::FromPy::from_py(&prefix)?;
    let out = port::auto_copies_in(names, prefix)?;
    Ok(out)
}

/// `auto_copies_in`.
#[pyfunction]
#[pyo3(name = "auto_copies_in", signature = (names, prefix))]
fn auto_copies_in(
    py: Python<'_>,
    names: Bound<'_, PyAny>,
    prefix: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    auto_copies_in_inner(names, prefix)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn backup_sqlite_in_inner(case: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let case: serde_json::Value = crate::pyconv::FromPy::from_py(&case)?;
    let out = port::backup_sqlite_in(case)?;
    Ok(out)
}

/// `backup_sqlite_in`.
#[pyfunction]
#[pyo3(name = "backup_sqlite_in", signature = (case))]
fn backup_sqlite_in(py: Python<'_>, case: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    backup_sqlite_in_inner(case)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn backup_due_in_inner(case: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let case: serde_json::Value = crate::pyconv::FromPy::from_py(&case)?;
    let out = port::backup_due_in(case)?;
    Ok(out)
}

/// `backup_due_in`.
#[pyfunction]
#[pyo3(name = "backup_due_in", signature = (case))]
fn backup_due_in(py: Python<'_>, case: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    backup_due_in_inner(case)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(auto_copies_in, m)?)?;
    m.add_function(wrap_pyfunction!(backup_sqlite_in, m)?)?;
    m.add_function(wrap_pyfunction!(backup_due_in, m)?)?;
    Ok(())
}
