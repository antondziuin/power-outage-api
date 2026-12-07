//! Python bindings for `fetchers.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn sanitize_user_agent_inner(agent: Bound<'_, PyAny>) -> Result<String, String> {
    let agent: serde_json::Value = crate::pyconv::FromPy::from_py(&agent)?;
    let out = port::sanitize_user_agent(agent)?;
    Ok(out)
}

/// `sanitize_user_agent`.
#[pyfunction]
#[pyo3(name = "sanitize_user_agent", signature = (agent))]
fn sanitize_user_agent(agent: Bound<'_, PyAny>) -> PyResult<String> {
    sanitize_user_agent_inner(agent).map_err(error)
}

fn default_user_agent_inner(browser: Option<Bound<'_, PyAny>>) -> Result<String, String> {
    let browser: Option<serde_json::Value> = match &browser {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let out = port::default_user_agent(browser)?;
    Ok(out)
}

/// `default_user_agent`.
#[pyfunction]
#[pyo3(name = "default_user_agent", signature = (browser=None))]
fn default_user_agent(browser: Option<Bound<'_, PyAny>>) -> PyResult<String> {
    default_user_agent_inner(browser).map_err(error)
}

fn browser_connection_failed_inner(exc: Option<Bound<'_, PyAny>>) -> Result<bool, String> {
    let exc: Option<serde_json::Value> = match &exc {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let out = port::browser_connection_failed(exc)?;
    Ok(out)
}

/// `browser_connection_failed`.
#[pyfunction]
#[pyo3(name = "browser_connection_failed", signature = (exc))]
fn browser_connection_failed(exc: Option<Bound<'_, PyAny>>) -> PyResult<bool> {
    browser_connection_failed_inner(exc).map_err(error)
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

fn default_user_agent_for_inner(version: Bound<'_, PyAny>) -> Result<String, String> {
    let version: serde_json::Value = crate::pyconv::FromPy::from_py(&version)?;
    let out = port::default_user_agent_for(version)?;
    Ok(out)
}

/// `default_user_agent_for`.
#[pyfunction]
#[pyo3(name = "default_user_agent_for", signature = (version))]
fn default_user_agent_for(version: Bound<'_, PyAny>) -> PyResult<String> {
    default_user_agent_for_inner(version).map_err(error)
}

fn connection_failed_inner(
    name: Bound<'_, PyAny>,
    message: Bound<'_, PyAny>,
) -> Result<bool, String> {
    let name: serde_json::Value = crate::pyconv::FromPy::from_py(&name)?;
    let message: serde_json::Value = crate::pyconv::FromPy::from_py(&message)?;
    let out = port::connection_failed(name, message)?;
    Ok(out)
}

/// `connection_failed`.
#[pyfunction]
#[pyo3(name = "connection_failed", signature = (name, message))]
fn connection_failed(name: Bound<'_, PyAny>, message: Bound<'_, PyAny>) -> PyResult<bool> {
    connection_failed_inner(name, message).map_err(error)
}

fn operation_timeout_of_inner(value: Bound<'_, PyAny>) -> Result<f64, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::operation_timeout_of(value)?;
    Ok(out)
}

/// `operation_timeout_of`.
#[pyfunction]
#[pyo3(name = "operation_timeout_of", signature = (value))]
fn operation_timeout_of(value: Bound<'_, PyAny>) -> PyResult<f64> {
    operation_timeout_of_inner(value).map_err(error)
}

fn rebrowser_env_inner(env: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let env: serde_json::Value = crate::pyconv::FromPy::from_py(&env)?;
    let out = port::rebrowser_env(env)?;
    Ok(out)
}

/// `rebrowser_env`.
#[pyfunction]
#[pyo3(name = "rebrowser_env", signature = (env))]
fn rebrowser_env(py: Python<'_>, env: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    rebrowser_env_inner(env)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn deadline_run_inner(
    kind: Bound<'_, PyAny>,
    timeout: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let kind: serde_json::Value = crate::pyconv::FromPy::from_py(&kind)?;
    let timeout: serde_json::Value = crate::pyconv::FromPy::from_py(&timeout)?;
    let out = port::deadline_run(kind, timeout)?;
    Ok(out)
}

/// `deadline_run`.
#[pyfunction]
#[pyo3(name = "deadline_run", signature = (kind, timeout))]
fn deadline_run(
    py: Python<'_>,
    kind: Bound<'_, PyAny>,
    timeout: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    deadline_run_inner(kind, timeout)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn bounded_run_inner(
    kind: Bound<'_, PyAny>,
    timeout: Bound<'_, PyAny>,
    what: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let kind: serde_json::Value = crate::pyconv::FromPy::from_py(&kind)?;
    let timeout: serde_json::Value = crate::pyconv::FromPy::from_py(&timeout)?;
    let what: serde_json::Value = crate::pyconv::FromPy::from_py(&what)?;
    let out = port::bounded_run(kind, timeout, what)?;
    Ok(out)
}

/// `bounded_run`.
#[pyfunction]
#[pyo3(name = "bounded_run", signature = (kind, timeout, what))]
fn bounded_run(
    py: Python<'_>,
    kind: Bound<'_, PyAny>,
    timeout: Bound<'_, PyAny>,
    what: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    bounded_run_inner(kind, timeout, what)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn bounded_error_inner(
    timeout: Bound<'_, PyAny>,
    what: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let timeout: serde_json::Value = crate::pyconv::FromPy::from_py(&timeout)?;
    let what: serde_json::Value = crate::pyconv::FromPy::from_py(&what)?;
    let out = port::bounded_error(timeout, what)?;
    Ok(out)
}

/// `bounded_error`.
#[pyfunction]
#[pyo3(name = "bounded_error", signature = (timeout, what))]
fn bounded_error(
    py: Python<'_>,
    timeout: Bound<'_, PyAny>,
    what: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    bounded_error_inner(timeout, what)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn fallback_run_inner(
    primary: Bound<'_, PyAny>,
    secondary: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let primary: serde_json::Value = crate::pyconv::FromPy::from_py(&primary)?;
    let secondary: serde_json::Value = crate::pyconv::FromPy::from_py(&secondary)?;
    let out = port::fallback_run(primary, secondary)?;
    Ok(out)
}

/// `fallback_run`.
#[pyfunction]
#[pyo3(name = "fallback_run", signature = (primary, secondary))]
fn fallback_run(
    py: Python<'_>,
    primary: Bound<'_, PyAny>,
    secondary: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    fallback_run_inner(primary, secondary)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn build_fetcher_kind_inner(attrs: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let attrs: serde_json::Value = crate::pyconv::FromPy::from_py(&attrs)?;
    let out = port::build_fetcher_kind(attrs)?;
    Ok(out)
}

/// `build_fetcher_kind`.
#[pyfunction]
#[pyo3(name = "build_fetcher_kind", signature = (attrs))]
fn build_fetcher_kind(py: Python<'_>, attrs: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    build_fetcher_kind_inner(attrs)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(sanitize_user_agent, m)?)?;
    m.add_function(wrap_pyfunction!(default_user_agent, m)?)?;
    m.add_function(wrap_pyfunction!(browser_connection_failed, m)?)?;
    m.add_function(wrap_pyfunction!(constants, m)?)?;
    m.add_function(wrap_pyfunction!(default_user_agent_for, m)?)?;
    m.add_function(wrap_pyfunction!(connection_failed, m)?)?;
    m.add_function(wrap_pyfunction!(operation_timeout_of, m)?)?;
    m.add_function(wrap_pyfunction!(rebrowser_env, m)?)?;
    m.add_function(wrap_pyfunction!(deadline_run, m)?)?;
    m.add_function(wrap_pyfunction!(bounded_run, m)?)?;
    m.add_function(wrap_pyfunction!(bounded_error, m)?)?;
    m.add_function(wrap_pyfunction!(fallback_run, m)?)?;
    m.add_function(wrap_pyfunction!(build_fetcher_kind, m)?)?;
    Ok(())
}
