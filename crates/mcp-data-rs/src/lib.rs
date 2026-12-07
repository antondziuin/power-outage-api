//! Python bindings for `mcp_data.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn script_inner(
    databases: Bound<'_, PyAny>,
    steps: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let databases: serde_json::Value = crate::pyconv::FromPy::from_py(&databases)?;
    let steps: serde_json::Value = crate::pyconv::FromPy::from_py(&steps)?;
    let out = port::script(databases, steps)?;
    Ok(out)
}

/// `script`.
#[pyfunction]
#[pyo3(name = "script", signature = (databases, steps))]
fn script(
    py: Python<'_>,
    databases: Bound<'_, PyAny>,
    steps: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    script_inner(databases, steps)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn quote_inner(identifier: Bound<'_, PyAny>) -> Result<String, String> {
    let identifier: serde_json::Value = crate::pyconv::FromPy::from_py(&identifier)?;
    let out = port::quote(identifier)?;
    Ok(out)
}

/// `quote`.
#[pyfunction]
#[pyo3(name = "quote", signature = (identifier))]
fn quote(identifier: Bound<'_, PyAny>) -> PyResult<String> {
    quote_inner(identifier).map_err(error)
}

fn secret_inner(column: Bound<'_, PyAny>) -> Result<bool, String> {
    let column: serde_json::Value = crate::pyconv::FromPy::from_py(&column)?;
    let out = port::secret(column)?;
    Ok(out)
}

/// `secret`.
#[pyfunction]
#[pyo3(name = "secret", signature = (column))]
fn secret(column: Bound<'_, PyAny>) -> PyResult<bool> {
    secret_inner(column).map_err(error)
}

fn integer_inner(
    value: Bound<'_, PyAny>,
    name: Bound<'_, PyAny>,
    minimum: Bound<'_, PyAny>,
    maximum: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let name: serde_json::Value = crate::pyconv::FromPy::from_py(&name)?;
    let minimum: serde_json::Value = crate::pyconv::FromPy::from_py(&minimum)?;
    let maximum: serde_json::Value = crate::pyconv::FromPy::from_py(&maximum)?;
    let out = port::integer(value, name, minimum, maximum)?;
    Ok(out)
}

/// `integer`.
#[pyfunction]
#[pyo3(name = "integer", signature = (value, name, minimum, maximum))]
fn integer(
    py: Python<'_>,
    value: Bound<'_, PyAny>,
    name: Bound<'_, PyAny>,
    minimum: Bound<'_, PyAny>,
    maximum: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    integer_inner(value, name, minimum, maximum)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn authorize_inner(
    columns: Bound<'_, PyAny>,
    views: Bound<'_, PyAny>,
    action: Bound<'_, PyAny>,
    first: Bound<'_, PyAny>,
    second: Bound<'_, PyAny>,
    db_name: Bound<'_, PyAny>,
    trigger: Bound<'_, PyAny>,
) -> Result<i64, String> {
    let columns: serde_json::Value = crate::pyconv::FromPy::from_py(&columns)?;
    let views: serde_json::Value = crate::pyconv::FromPy::from_py(&views)?;
    let action: serde_json::Value = crate::pyconv::FromPy::from_py(&action)?;
    let first: serde_json::Value = crate::pyconv::FromPy::from_py(&first)?;
    let second: serde_json::Value = crate::pyconv::FromPy::from_py(&second)?;
    let db_name: serde_json::Value = crate::pyconv::FromPy::from_py(&db_name)?;
    let trigger: serde_json::Value = crate::pyconv::FromPy::from_py(&trigger)?;
    let out = port::authorize(columns, views, action, first, second, db_name, trigger)?;
    Ok(out)
}

/// `authorize`.
#[pyfunction]
#[pyo3(name = "authorize", signature = (columns, views, action, first, second, db_name, trigger))]
fn authorize(
    columns: Bound<'_, PyAny>,
    views: Bound<'_, PyAny>,
    action: Bound<'_, PyAny>,
    first: Bound<'_, PyAny>,
    second: Bound<'_, PyAny>,
    db_name: Bound<'_, PyAny>,
    trigger: Bound<'_, PyAny>,
) -> PyResult<i64> {
    authorize_inner(columns, views, action, first, second, db_name, trigger).map_err(error)
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(script, m)?)?;
    m.add_function(wrap_pyfunction!(quote, m)?)?;
    m.add_function(wrap_pyfunction!(secret, m)?)?;
    m.add_function(wrap_pyfunction!(integer, m)?)?;
    m.add_function(wrap_pyfunction!(authorize, m)?)?;
    Ok(())
}
