//! Python bindings for `sources.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn load_sources_inner(settings: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let settings: serde_json::Value = crate::pyconv::FromPy::from_py(&settings)?;
    let out = port::load_sources(settings)?;
    Ok(out)
}

/// `load_sources`.
#[pyfunction]
#[pyo3(name = "load_sources", signature = (settings))]
fn load_sources(py: Python<'_>, settings: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    load_sources_inner(settings)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn load_sources_in_inner(
    settings: Bound<'_, PyAny>,
    files: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let settings: serde_json::Value = crate::pyconv::FromPy::from_py(&settings)?;
    let files: serde_json::Value = crate::pyconv::FromPy::from_py(&files)?;
    let out = port::load_sources_in(settings, files)?;
    Ok(out)
}

/// `load_sources_in`.
#[pyfunction]
#[pyo3(name = "load_sources_in", signature = (settings, files))]
fn load_sources_in(
    py: Python<'_>,
    settings: Bound<'_, PyAny>,
    files: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    load_sources_in_inner(settings, files)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn builtin_sources_inner() -> Result<serde_json::Value, String> {
    let out = port::builtin_sources()?;
    Ok(out)
}

/// `builtin_sources`.
#[pyfunction]
#[pyo3(name = "builtin_sources", signature = ())]
fn builtin_sources(py: Python<'_>) -> PyResult<Py<PyAny>> {
    builtin_sources_inner()
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn source_new_inner(fields: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let fields: serde_json::Value = crate::pyconv::FromPy::from_py(&fields)?;
    let out = port::source_new(fields)?;
    Ok(out)
}

/// `source_new`.
#[pyfunction]
#[pyo3(name = "source_new", signature = (fields))]
fn source_new(py: Python<'_>, fields: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    source_new_inner(fields)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn source_public_inner(source: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let source: serde_json::Value = crate::pyconv::FromPy::from_py(&source)?;
    let out = port::source_public(source)?;
    Ok(out)
}

/// `source_public`.
#[pyfunction]
#[pyo3(name = "source_public", signature = (source))]
fn source_public(py: Python<'_>, source: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    source_public_inner(source)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn source_settings_for_inner(
    source: Bound<'_, PyAny>,
    settings: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let source: serde_json::Value = crate::pyconv::FromPy::from_py(&source)?;
    let settings: serde_json::Value = crate::pyconv::FromPy::from_py(&settings)?;
    let out = port::source_settings_for(source, settings)?;
    Ok(out)
}

/// `source_settings_for`.
#[pyfunction]
#[pyo3(name = "source_settings_for", signature = (source, settings))]
fn source_settings_for(
    py: Python<'_>,
    source: Bound<'_, PyAny>,
    settings: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    source_settings_for_inner(source, settings)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(load_sources, m)?)?;
    m.add_function(wrap_pyfunction!(load_sources_in, m)?)?;
    m.add_function(wrap_pyfunction!(builtin_sources, m)?)?;
    m.add_function(wrap_pyfunction!(source_new, m)?)?;
    m.add_function(wrap_pyfunction!(source_public, m)?)?;
    m.add_function(wrap_pyfunction!(source_settings_for, m)?)?;
    Ok(())
}
