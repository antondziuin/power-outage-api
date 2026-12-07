//! Python bindings for `poller.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn snapshot_metrics_inner(
    preset: Bound<'_, PyAny>,
    fact: Bound<'_, PyAny>,
    streets: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let preset: serde_json::Value = crate::pyconv::FromPy::from_py(&preset)?;
    let fact: serde_json::Value = crate::pyconv::FromPy::from_py(&fact)?;
    let streets: serde_json::Value = crate::pyconv::FromPy::from_py(&streets)?;
    let out = port::snapshot_metrics(preset, fact, streets)?;
    Ok(out)
}

/// `snapshot_metrics`.
#[pyfunction]
#[pyo3(name = "snapshot_metrics", signature = (preset, fact, streets))]
fn snapshot_metrics(
    py: Python<'_>,
    preset: Bound<'_, PyAny>,
    fact: Bound<'_, PyAny>,
    streets: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    snapshot_metrics_inner(preset, fact, streets)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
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
    m.add_function(wrap_pyfunction!(snapshot_metrics, m)?)?;
    m.add_function(wrap_pyfunction!(script, m)?)?;
    Ok(())
}
