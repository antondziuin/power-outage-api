//! Python bindings for `telegram_auth.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn parse_bot_tokens_inner(bot_token: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let bot_token: serde_json::Value = crate::pyconv::FromPy::from_py(&bot_token)?;
    let out = port::parse_bot_tokens(bot_token)?;
    Ok(out)
}

/// `parse_bot_tokens`.
#[pyfunction]
#[pyo3(name = "parse_bot_tokens", signature = (bot_token))]
fn parse_bot_tokens(py: Python<'_>, bot_token: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    parse_bot_tokens_inner(bot_token)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn primary_bot_token_inner(bot_token: Bound<'_, PyAny>) -> Result<String, String> {
    let bot_token: serde_json::Value = crate::pyconv::FromPy::from_py(&bot_token)?;
    let out = port::primary_bot_token(bot_token)?;
    Ok(out)
}

/// `primary_bot_token`.
#[pyfunction]
#[pyo3(name = "primary_bot_token", signature = (bot_token))]
fn primary_bot_token(bot_token: Bound<'_, PyAny>) -> PyResult<String> {
    primary_bot_token_inner(bot_token).map_err(error)
}

fn validate_init_data_inner(
    init_data: Bound<'_, PyAny>,
    bot_token: Bound<'_, PyAny>,
    now: Option<Bound<'_, PyAny>>,
    max_age: Option<Bound<'_, PyAny>>,
    future_skew: Option<Bound<'_, PyAny>>,
) -> Result<serde_json::Value, String> {
    let init_data: crate::port::InitData = crate::pyconv::FromPy::from_py(&init_data)?; // patch_bindings.py
    let bot_token: serde_json::Value = crate::pyconv::FromPy::from_py(&bot_token)?;
    let now: Option<crate::pynum::Num> = match &now {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let max_age: Option<crate::pynum::Num> = match &max_age {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let future_skew: Option<crate::pynum::Num> = match &future_skew {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let out = port::validate_init_data(init_data, bot_token, now, max_age, future_skew)?;
    Ok(out)
}

/// `validate_init_data`.
#[pyfunction]
#[pyo3(name = "validate_init_data", signature = (init_data, bot_token, *, now=None, max_age=None, future_skew=None))]
fn validate_init_data(
    py: Python<'_>,
    init_data: Bound<'_, PyAny>,
    bot_token: Bound<'_, PyAny>,
    now: Option<Bound<'_, PyAny>>,
    max_age: Option<Bound<'_, PyAny>>,
    future_skew: Option<Bound<'_, PyAny>>,
) -> PyResult<Py<PyAny>> {
    validate_init_data_inner(init_data, bot_token, now, max_age, future_skew)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(parse_bot_tokens, m)?)?;
    m.add_function(wrap_pyfunction!(primary_bot_token, m)?)?;
    m.add_function(wrap_pyfunction!(validate_init_data, m)?)?;
    Ok(())
}
