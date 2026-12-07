//! Python bindings for `address_client.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn constants_inner() -> Result<serde_json::Value, String> {
    let out = port::constants()?;
    Ok(out)
}

/// `constants`.
#[pyfunction]
#[pyo3(name = "constants", signature = ())]
fn constants(py: Python<'_>) -> PyResult<Py<PyAny>> {
    constants_inner()
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn catalog_of_inner(streets: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let streets: serde_json::Value = crate::pyconv::FromPy::from_py(&streets)?;
    let out = port::catalog_of(streets)?;
    Ok(out)
}

/// `catalog_of`.
#[pyfunction]
#[pyo3(name = "catalog_of", signature = (streets))]
fn catalog_of(py: Python<'_>, streets: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    catalog_of_inner(streets)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn catalog_kind_inner(context: Bound<'_, PyAny>) -> Result<String, String> {
    let context: serde_json::Value = crate::pyconv::FromPy::from_py(&context)?;
    let out = port::catalog_kind(context)?;
    Ok(out)
}

/// `catalog_kind`.
#[pyfunction]
#[pyo3(name = "catalog_kind", signature = (context))]
fn catalog_kind(context: Bound<'_, PyAny>) -> PyResult<String> {
    catalog_kind_inner(context).map_err(error)
}

fn protection_body_inner(value: Bound<'_, PyAny>) -> Result<bool, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::protection_body(value)?;
    Ok(out)
}

/// `protection_body`.
#[pyfunction]
#[pyo3(name = "protection_body", signature = (value))]
fn protection_body(value: Bound<'_, PyAny>) -> PyResult<bool> {
    protection_body_inner(value).map_err(error)
}

fn script_inner(spec: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let spec: serde_json::Value = crate::pyconv::FromPy::from_py(&spec)?;
    let out = port::script(spec)?;
    Ok(out)
}

/// `script`.
#[pyfunction]
#[pyo3(name = "script", signature = (spec))]
fn script(py: Python<'_>, spec: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    script_inner(spec)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(constants, m)?)?;
    m.add_function(wrap_pyfunction!(catalog_of, m)?)?;
    m.add_function(wrap_pyfunction!(catalog_kind, m)?)?;
    m.add_function(wrap_pyfunction!(protection_body, m)?)?;
    m.add_function(wrap_pyfunction!(script, m)?)?;
    Ok(())
}
