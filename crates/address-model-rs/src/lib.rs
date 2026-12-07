//! Python bindings for `address_model.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn current_schedule_state_inner(
    state: Option<Bound<'_, PyAny>>,
    at: Option<Bound<'_, PyAny>>,
) -> Result<Option<serde_json::Value>, String> {
    let state: Option<serde_json::Value> = match &state {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let at: Option<serde_json::Value> = match &at {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let out = port::current_schedule_state(state, at)?;
    Ok(out)
}

/// `current_schedule_state`.
#[pyfunction]
#[pyo3(name = "current_schedule_state", signature = (state, *, at=None))]
fn current_schedule_state(
    py: Python<'_>,
    state: Option<Bound<'_, PyAny>>,
    at: Option<Bound<'_, PyAny>>,
) -> PyResult<Py<PyAny>> {
    current_schedule_state_inner(state, at)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn normalize_building_inner(
    response: Bound<'_, PyAny>,
    building: Bound<'_, PyAny>,
    regional_snapshot: Option<Bound<'_, PyAny>>,
    source_id: Option<Bound<'_, PyAny>>,
    settlement: Option<Bound<'_, PyAny>>,
    street: Option<Bound<'_, PyAny>>,
    checked_at: Option<Bound<'_, PyAny>>,
) -> Result<serde_json::Value, String> {
    let response: serde_json::Value = crate::pyconv::FromPy::from_py(&response)?;
    let building: serde_json::Value = crate::pyconv::FromPy::from_py(&building)?;
    let regional_snapshot: Option<serde_json::Value> = match &regional_snapshot {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let source_id: Option<serde_json::Value> = match &source_id {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let settlement: Option<serde_json::Value> = match &settlement {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let street: Option<serde_json::Value> = match &street {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let checked_at: Option<serde_json::Value> = match &checked_at {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let out = port::normalize_building(
        response,
        building,
        regional_snapshot,
        source_id,
        settlement,
        street,
        checked_at,
    )?;
    Ok(out)
}

/// `normalize_building`.
#[pyfunction]
#[pyo3(name = "normalize_building", signature = (response, building, *, regional_snapshot=None, source_id=None, settlement=None, street=None, checked_at=None))]
fn normalize_building(
    py: Python<'_>,
    response: Bound<'_, PyAny>,
    building: Bound<'_, PyAny>,
    regional_snapshot: Option<Bound<'_, PyAny>>,
    source_id: Option<Bound<'_, PyAny>>,
    settlement: Option<Bound<'_, PyAny>>,
    street: Option<Bound<'_, PyAny>>,
    checked_at: Option<Bound<'_, PyAny>>,
) -> PyResult<Py<PyAny>> {
    normalize_building_inner(
        response,
        building,
        regional_snapshot,
        source_id,
        settlement,
        street,
        checked_at,
    )
    .map_err(error)
    .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn detect_address_events_inner(
    old_state: Option<Bound<'_, PyAny>>,
    new_state: Bound<'_, PyAny>,
) -> Result<Vec<serde_json::Value>, String> {
    let old_state: Option<serde_json::Value> = match &old_state {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let new_state: serde_json::Value = crate::pyconv::FromPy::from_py(&new_state)?;
    let out = port::detect_address_events(old_state, new_state)?;
    Ok(out)
}

/// `detect_address_events`.
#[pyfunction]
#[pyo3(name = "detect_address_events", signature = (old_state, new_state))]
fn detect_address_events(
    py: Python<'_>,
    old_state: Option<Bound<'_, PyAny>>,
    new_state: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    detect_address_events_inner(old_state, new_state)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(current_schedule_state, m)?)?;
    m.add_function(wrap_pyfunction!(normalize_building, m)?)?;
    m.add_function(wrap_pyfunction!(detect_address_events, m)?)?;
    Ok(())
}
