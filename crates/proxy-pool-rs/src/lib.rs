//! Python bindings for `proxy_pool.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn compute_proxy_score_inner(
    alive: bool,
    latency_ms: Option<f64>,
    ok_count: i64,
    fail_count: i64,
    dtek_ok_count: i64,
    dtek_fail_count: i64,
    consecutive_failures: i64,
    protocol: String,
    country: String,
) -> Result<f64, String> {
    let out = port::compute_proxy_score(
        alive,
        latency_ms,
        ok_count,
        fail_count,
        dtek_ok_count,
        dtek_fail_count,
        consecutive_failures,
        protocol,
        country,
    )?;
    Ok(out)
}

/// `compute_proxy_score`.
#[pyfunction]
#[pyo3(name = "compute_proxy_score", signature = (*, alive, latency_ms, ok_count, fail_count, dtek_ok_count=0, dtek_fail_count=0, consecutive_failures=0, protocol=String::from("socks5h"), country=String::from("UA")))]
fn compute_proxy_score(
    alive: bool,
    latency_ms: Option<f64>,
    ok_count: i64,
    fail_count: i64,
    dtek_ok_count: i64,
    dtek_fail_count: i64,
    consecutive_failures: i64,
    protocol: String,
    country: String,
) -> PyResult<f64> {
    compute_proxy_score_inner(
        alive,
        latency_ms,
        ok_count,
        fail_count,
        dtek_ok_count,
        dtek_fail_count,
        consecutive_failures,
        protocol,
        country,
    )
    .map_err(error)
}

fn parse_proxy_candidate_inner(
    raw_host: String,
    raw_port: Bound<'_, PyAny>,
    raw_protocol: String,
    source: String,
    country: String,
    allow_private: bool,
) -> Result<Option<serde_json::Value>, String> {
    let raw_port: serde_json::Value = crate::pyconv::FromPy::from_py(&raw_port)?;
    let out = port::parse_proxy_candidate(
        raw_host,
        raw_port,
        raw_protocol,
        source,
        country,
        allow_private,
    )?;
    Ok(out)
}

/// `parse_proxy_candidate`.
#[pyfunction]
#[pyo3(name = "parse_proxy_candidate", signature = (raw_host, raw_port, raw_protocol=String::from("socks5h"), *, source=String::from("manual"), country=String::from("UA"), allow_private=false))]
fn parse_proxy_candidate(
    py: Python<'_>,
    raw_host: String,
    raw_port: Bound<'_, PyAny>,
    raw_protocol: String,
    source: String,
    country: String,
    allow_private: bool,
) -> PyResult<Py<PyAny>> {
    parse_proxy_candidate_inner(
        raw_host,
        raw_port,
        raw_protocol,
        source,
        country,
        allow_private,
    )
    .map_err(error)
    .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn parse_discovery_payload_inner(
    source_name: String,
    fmt: String,
    text: String,
) -> Result<Vec<serde_json::Value>, String> {
    let out = port::parse_discovery_payload(source_name, fmt, text)?;
    Ok(out)
}

/// `parse_discovery_payload`.
#[pyfunction]
#[pyo3(name = "parse_discovery_payload", signature = (source_name, fmt, text))]
fn parse_discovery_payload(
    py: Python<'_>,
    source_name: String,
    fmt: String,
    text: String,
) -> PyResult<Py<PyAny>> {
    parse_discovery_payload_inner(source_name, fmt, text)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn alive_count_text_inner(count: i64) -> Result<String, String> {
    let out = port::alive_count_text(count)?;
    Ok(out)
}

/// `alive_count_text`.
#[pyfunction]
#[pyo3(name = "alive_count_text", signature = (count))]
fn alive_count_text(count: i64) -> PyResult<String> {
    alive_count_text_inner(count).map_err(error)
}

fn pool_script_inner(steps: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let steps: serde_json::Value = crate::pyconv::FromPy::from_py(&steps)?;
    let out = port::pool_script(steps)?;
    Ok(out)
}

/// `pool_script`.
#[pyfunction]
#[pyo3(name = "pool_script", signature = (steps))]
fn pool_script(py: Python<'_>, steps: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    pool_script_inner(steps)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(compute_proxy_score, m)?)?;
    m.add_function(wrap_pyfunction!(parse_proxy_candidate, m)?)?;
    m.add_function(wrap_pyfunction!(parse_discovery_payload, m)?)?;
    m.add_function(wrap_pyfunction!(alive_count_text, m)?)?;
    m.add_function(wrap_pyfunction!(pool_script, m)?)?;
    Ok(())
}
