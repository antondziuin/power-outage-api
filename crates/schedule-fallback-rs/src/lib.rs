//! Python bindings for `schedule_fallback.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn parse_schedule_inner(
    payload: Bound<'_, PyAny>,
    source_id: Bound<'_, PyAny>,
    previous: Option<Bound<'_, PyAny>>,
    now: Option<Bound<'_, PyAny>>,
    maximum_age: Option<Bound<'_, PyAny>>,
) -> Result<serde_json::Value, String> {
    let payload: serde_json::Value = crate::pyconv::FromPy::from_py(&payload)?;
    let source_id: serde_json::Value = crate::pyconv::FromPy::from_py(&source_id)?;
    let previous: Option<serde_json::Value> = match &previous {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let now: Option<serde_json::Value> = match &now {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let maximum_age: Option<serde_json::Value> = match &maximum_age {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let out = port::parse_schedule(payload, source_id, previous, now, maximum_age)?;
    Ok(out)
}

/// `parse_schedule`.
#[pyfunction]
#[pyo3(name = "parse_schedule", signature = (payload, source_id, previous=None, *, now=None, maximum_age=None))]
fn parse_schedule(
    py: Python<'_>,
    payload: Bound<'_, PyAny>,
    source_id: Bound<'_, PyAny>,
    previous: Option<Bound<'_, PyAny>>,
    now: Option<Bound<'_, PyAny>>,
    maximum_age: Option<Bound<'_, PyAny>>,
) -> PyResult<Py<PyAny>> {
    parse_schedule_inner(payload, source_id, previous, now, maximum_age)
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
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(parse_schedule, m)?)?;
    m.add_function(wrap_pyfunction!(script, m)?)?;
    Ok(())
}
