//! Python bindings for `oe_outage.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn timestamp_of_inner(
    value: Bound<'_, PyAny>,
    name: Bound<'_, PyAny>,
    local: Bound<'_, PyAny>,
    reference: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let name: serde_json::Value = crate::pyconv::FromPy::from_py(&name)?;
    let local: serde_json::Value = crate::pyconv::FromPy::from_py(&local)?;
    let reference: serde_json::Value = crate::pyconv::FromPy::from_py(&reference)?;
    let out = port::timestamp_of(value, name, local, reference)?;
    Ok(out)
}

/// `timestamp_of`.
#[pyfunction]
#[pyo3(name = "timestamp_of", signature = (value, name, local, reference))]
fn timestamp_of(
    py: Python<'_>,
    value: Bound<'_, PyAny>,
    name: Bound<'_, PyAny>,
    local: Bound<'_, PyAny>,
    reference: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    timestamp_of_inner(value, name, local, reference)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn day_of_inner(value: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::day_of(value)?;
    Ok(out)
}

/// `day_of`.
#[pyfunction]
#[pyo3(name = "day_of", signature = (value))]
fn day_of(py: Python<'_>, value: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    day_of_inner(value)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn parse_at_inner(
    text: Bound<'_, PyAny>,
    now: Bound<'_, PyAny>,
    expected_region: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let text: serde_json::Value = crate::pyconv::FromPy::from_py(&text)?;
    let now: serde_json::Value = crate::pyconv::FromPy::from_py(&now)?;
    let expected_region: serde_json::Value = crate::pyconv::FromPy::from_py(&expected_region)?;
    let out = port::parse_at(text, now, expected_region)?;
    Ok(out)
}

/// `parse_at`.
#[pyfunction]
#[pyo3(name = "parse_at", signature = (text, now, expected_region))]
fn parse_at(
    py: Python<'_>,
    text: Bound<'_, PyAny>,
    now: Bound<'_, PyAny>,
    expected_region: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    parse_at_inner(text, now, expected_region)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn validate_inner(
    snapshot: Bound<'_, PyAny>,
    previous: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let snapshot: serde_json::Value = crate::pyconv::FromPy::from_py(&snapshot)?;
    let previous: serde_json::Value = crate::pyconv::FromPy::from_py(&previous)?;
    let out = port::validate(snapshot, previous)?;
    Ok(out)
}

/// `validate`.
#[pyfunction]
#[pyo3(name = "validate", signature = (snapshot, previous))]
fn validate(
    py: Python<'_>,
    snapshot: Bound<'_, PyAny>,
    previous: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    validate_inner(snapshot, previous)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn region_of_inner(source_url: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let source_url: serde_json::Value = crate::pyconv::FromPy::from_py(&source_url)?;
    let out = port::region_of(source_url)?;
    Ok(out)
}

/// `region_of`.
#[pyfunction]
#[pyo3(name = "region_of", signature = (source_url))]
fn region_of(py: Python<'_>, source_url: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    region_of_inner(source_url)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn fetch_script_inner(spec: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let spec: serde_json::Value = crate::pyconv::FromPy::from_py(&spec)?;
    let out = port::fetch_script(spec)?;
    Ok(out)
}

/// `fetch_script`.
#[pyfunction]
#[pyo3(name = "fetch_script", signature = (spec))]
fn fetch_script(py: Python<'_>, spec: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    fetch_script_inner(spec)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(constants, m)?)?;
    m.add_function(wrap_pyfunction!(timestamp_of, m)?)?;
    m.add_function(wrap_pyfunction!(day_of, m)?)?;
    m.add_function(wrap_pyfunction!(parse_at, m)?)?;
    m.add_function(wrap_pyfunction!(validate, m)?)?;
    m.add_function(wrap_pyfunction!(region_of, m)?)?;
    m.add_function(wrap_pyfunction!(fetch_script, m)?)?;
    Ok(())
}
