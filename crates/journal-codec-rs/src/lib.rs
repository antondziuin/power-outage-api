//! Python bindings for `journal_codec.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn dictionary_id_inner(value: Bound<'_, PyAny>) -> Result<Option<i64>, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::dictionary_id(value)?;
    Ok(out)
}

/// `dictionary_id`.
#[pyfunction]
#[pyo3(name = "dictionary_id", signature = (value))]
fn dictionary_id(value: Bound<'_, PyAny>) -> PyResult<Option<i64>> {
    dictionary_id_inner(value).map_err(error)
}

fn blank_house_identity_inner(payload_text: String) -> Result<String, String> {
    let out = port::blank_house_identity(payload_text)?;
    Ok(out)
}

/// `blank_house_identity`.
#[pyfunction]
#[pyo3(name = "blank_house_identity", signature = (payload_text))]
fn blank_house_identity(payload_text: String) -> PyResult<String> {
    blank_house_identity_inner(payload_text).map_err(error)
}

fn build_dictionary_inner(
    payload_texts: Vec<String>,
    budget: Option<i64>,
) -> Result<serde_json::Value, String> {
    let out = port::build_dictionary(payload_texts, budget)?;
    Ok(out)
}

/// `build_dictionary`.
#[pyfunction]
#[pyo3(name = "build_dictionary", signature = (payload_texts, *, budget=None))]
fn build_dictionary(
    py: Python<'_>,
    payload_texts: Vec<String>,
    budget: Option<i64>,
) -> PyResult<Py<PyAny>> {
    build_dictionary_inner(payload_texts, budget)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn rebuild_due_inner(
    has_dictionary: bool,
    events: i64,
    recent_mean: Option<f64>,
    sample_bytes: f64,
    age_seconds: f64,
) -> Result<bool, String> {
    let out = port::rebuild_due(
        has_dictionary,
        events,
        recent_mean,
        sample_bytes,
        age_seconds,
    )?;
    Ok(out)
}

/// `rebuild_due`.
#[pyfunction]
#[pyo3(name = "rebuild_due", signature = (*, has_dictionary, events, recent_mean, sample_bytes, age_seconds))]
fn rebuild_due(
    has_dictionary: bool,
    events: i64,
    recent_mean: Option<f64>,
    sample_bytes: f64,
    age_seconds: f64,
) -> PyResult<bool> {
    rebuild_due_inner(
        has_dictionary,
        events,
        recent_mean,
        sample_bytes,
        age_seconds,
    )
    .map_err(error)
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(dictionary_id, m)?)?;
    m.add_function(wrap_pyfunction!(blank_house_identity, m)?)?;
    m.add_function(wrap_pyfunction!(build_dictionary, m)?)?;
    m.add_function(wrap_pyfunction!(rebuild_due, m)?)?;
    Ok(())
}
