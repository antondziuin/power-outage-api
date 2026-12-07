//! Python bindings for `security_headers.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn content_security_policy_inner(path: String) -> Result<String, String> {
    let out = port::content_security_policy(path)?;
    Ok(out)
}

/// `content_security_policy`.
#[pyfunction]
#[pyo3(name = "content_security_policy", signature = (path))]
fn content_security_policy(path: String) -> PyResult<String> {
    content_security_policy_inner(path).map_err(error)
}

fn security_headers_inner(path: String) -> Result<serde_json::Value, String> {
    let out = port::security_headers(path)?;
    Ok(out)
}

/// `security_headers`.
#[pyfunction]
#[pyo3(name = "security_headers", signature = (path))]
fn security_headers(py: Python<'_>, path: String) -> PyResult<Py<PyAny>> {
    security_headers_inner(path)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(content_security_policy, m)?)?;
    m.add_function(wrap_pyfunction!(security_headers, m)?)?;
    Ok(())
}
