//! Python bindings for `bot_api.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn script_inner(case: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let case: serde_json::Value = crate::pyconv::FromPy::from_py(&case)?;
    let out = port::script(case)?;
    Ok(out)
}

/// `script`.
#[pyfunction]
#[pyo3(name = "script", signature = (case))]
fn script(py: Python<'_>, case: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    script_inner(case)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn compat_case_inner(case: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let case: serde_json::Value = crate::pyconv::FromPy::from_py(&case)?;
    let out = port::compat_case(case)?;
    Ok(out)
}

/// `compat_case`.
#[pyfunction]
#[pyo3(name = "compat_case", signature = (case))]
fn compat_case(py: Python<'_>, case: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    compat_case_inner(case)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn decode_catalog_inner(
    data: Bound<'_, PyAny>,
    kyiv: Bound<'_, PyAny>,
) -> Result<Option<serde_json::Value>, String> {
    let data: serde_json::Value = crate::pyconv::FromPy::from_py(&data)?;
    let kyiv: serde_json::Value = crate::pyconv::FromPy::from_py(&kyiv)?;
    let out = port::decode_catalog(data, kyiv)?;
    Ok(out)
}

/// `decode_catalog`.
#[pyfunction]
#[pyo3(name = "decode_catalog", signature = (data, kyiv))]
fn decode_catalog(
    py: Python<'_>,
    data: Bound<'_, PyAny>,
    kyiv: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    decode_catalog_inner(data, kyiv)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(script, m)?)?;
    m.add_function(wrap_pyfunction!(compat_case, m)?)?;
    m.add_function(wrap_pyfunction!(decode_catalog, m)?)?;
    Ok(())
}
