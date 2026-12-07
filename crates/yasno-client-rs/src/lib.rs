//! Python bindings for `yasno_client.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn code_challenge_inner(verifier: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let verifier: serde_json::Value = crate::pyconv::FromPy::from_py(&verifier)?;
    let out = port::code_challenge(verifier)?;
    Ok(out)
}

/// `code_challenge`.
#[pyfunction]
#[pyo3(name = "code_challenge", signature = (verifier))]
fn code_challenge(py: Python<'_>, verifier: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    code_challenge_inner(verifier)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn token_endpoint_inner(authority: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let authority: serde_json::Value = crate::pyconv::FromPy::from_py(&authority)?;
    let out = port::token_endpoint(authority)?;
    Ok(out)
}

/// `token_endpoint`.
#[pyfunction]
#[pyo3(name = "token_endpoint", signature = (authority))]
fn token_endpoint(py: Python<'_>, authority: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    token_endpoint_inner(authority)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn auth_scope_inner(scope: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let scope: serde_json::Value = crate::pyconv::FromPy::from_py(&scope)?;
    let out = port::auth_scope(scope)?;
    Ok(out)
}

/// `auth_scope`.
#[pyfunction]
#[pyo3(name = "auth_scope", signature = (scope))]
fn auth_scope(py: Python<'_>, scope: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    auth_scope_inner(scope)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(script, m)?)?;
    m.add_function(wrap_pyfunction!(code_challenge, m)?)?;
    m.add_function(wrap_pyfunction!(token_endpoint, m)?)?;
    m.add_function(wrap_pyfunction!(auth_scope, m)?)?;
    Ok(())
}
