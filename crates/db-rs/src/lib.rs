//! Python bindings for `db.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn content_hash_inner(payload: Bound<'_, PyAny>) -> Result<String, String> {
    let payload: serde_json::Value = crate::pyconv::FromPy::from_py(&payload)?;
    let out = port::content_hash(payload)?;
    Ok(out)
}

/// `content_hash`.
#[pyfunction]
#[pyo3(name = "content_hash", signature = (payload))]
fn content_hash(payload: Bound<'_, PyAny>) -> PyResult<String> {
    content_hash_inner(payload).map_err(error)
}

fn unpack_json_inner(value: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::unpack_json(value)?;
    Ok(out)
}

/// `unpack_json`.
#[pyfunction]
#[pyo3(name = "unpack_json", signature = (value))]
fn unpack_json(py: Python<'_>, value: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    unpack_json_inner(value)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn entity_pattern_inner(section: String, group: String) -> Result<String, String> {
    let out = port::entity_pattern(section, group)?;
    Ok(out)
}

/// `entity_pattern`.
#[pyfunction]
#[pyo3(name = "entity_pattern", signature = (section, group))]
fn entity_pattern(section: String, group: String) -> PyResult<String> {
    entity_pattern_inner(section, group).map_err(error)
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
    m.add_function(wrap_pyfunction!(content_hash, m)?)?;
    m.add_function(wrap_pyfunction!(unpack_json, m)?)?;
    m.add_function(wrap_pyfunction!(entity_pattern, m)?)?;
    m.add_function(wrap_pyfunction!(script, m)?)?;
    Ok(())
}
