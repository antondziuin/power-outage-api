//! Python bindings for `mcp_assistant.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn verify_context_inner(
    token: Bound<'_, PyAny>,
    encoded: Bound<'_, PyAny>,
    signature: Bound<'_, PyAny>,
    now: Option<Bound<'_, PyAny>>,
) -> Result<serde_json::Value, String> {
    let token: serde_json::Value = crate::pyconv::FromPy::from_py(&token)?;
    let encoded: serde_json::Value = crate::pyconv::FromPy::from_py(&encoded)?;
    let signature: serde_json::Value = crate::pyconv::FromPy::from_py(&signature)?;
    let now: Option<serde_json::Value> = match &now {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let out = port::verify_context(token, encoded, signature, now)?;
    Ok(out)
}

/// `verify_context`.
#[pyfunction]
#[pyo3(name = "verify_context", signature = (token, encoded, signature, *, now=None))]
fn verify_context(
    py: Python<'_>,
    token: Bound<'_, PyAny>,
    encoded: Bound<'_, PyAny>,
    signature: Bound<'_, PyAny>,
    now: Option<Bound<'_, PyAny>>,
) -> PyResult<Py<PyAny>> {
    verify_context_inner(token, encoded, signature, now)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn script_inner(
    database: Bound<'_, PyAny>,
    steps: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let database: serde_json::Value = crate::pyconv::FromPy::from_py(&database)?;
    let steps: serde_json::Value = crate::pyconv::FromPy::from_py(&steps)?;
    let out = port::script(database, steps)?;
    Ok(out)
}

/// `script`.
#[pyfunction]
#[pyo3(name = "script", signature = (database, steps))]
fn script(
    py: Python<'_>,
    database: Bound<'_, PyAny>,
    steps: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    script_inner(database, steps)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn tools_inner() -> Result<serde_json::Value, String> {
    let out = port::tools()?;
    Ok(out)
}

/// `tools`.
#[pyfunction]
#[pyo3(name = "tools", signature = ())]
fn tools(py: Python<'_>) -> PyResult<Py<PyAny>> {
    tools_inner()
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(verify_context, m)?)?;
    m.add_function(wrap_pyfunction!(script, m)?)?;
    m.add_function(wrap_pyfunction!(tools, m)?)?;
    Ok(())
}
