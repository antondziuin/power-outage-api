//! Python bindings for `proxy.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn normalize_proxy_type_inner(value: Bound<'_, PyAny>) -> Result<String, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::normalize_proxy_type(value)?;
    Ok(out)
}

/// `normalize_proxy_type`.
#[pyfunction]
#[pyo3(name = "normalize_proxy_type", signature = (value))]
fn normalize_proxy_type(value: Bound<'_, PyAny>) -> PyResult<String> {
    normalize_proxy_type_inner(value).map_err(error)
}

fn build_socks4_connect_request_inner(
    host: Bound<'_, PyAny>,
    port: Bound<'_, PyAny>,
    resolved_ipv4: Option<Bound<'_, PyAny>>,
    username: Option<Bound<'_, PyAny>>,
) -> Result<serde_json::Value, String> {
    let host: serde_json::Value = crate::pyconv::FromPy::from_py(&host)?;
    let port: serde_json::Value = crate::pyconv::FromPy::from_py(&port)?;
    let resolved_ipv4: Option<serde_json::Value> = match &resolved_ipv4 {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let username: Option<serde_json::Value> = match &username {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let out = port::build_socks4_connect_request(host, port, resolved_ipv4, username)?;
    Ok(out)
}

/// `build_socks4_connect_request`.
#[pyfunction]
#[pyo3(name = "build_socks4_connect_request", signature = (host, port, *, resolved_ipv4=None, username=None))]
fn build_socks4_connect_request(
    py: Python<'_>,
    host: Bound<'_, PyAny>,
    port: Bound<'_, PyAny>,
    resolved_ipv4: Option<Bound<'_, PyAny>>,
    username: Option<Bound<'_, PyAny>>,
) -> PyResult<Py<PyAny>> {
    build_socks4_connect_request_inner(host, port, resolved_ipv4, username)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn build_socks5h_connect_request_inner(
    host: Bound<'_, PyAny>,
    port: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let host: serde_json::Value = crate::pyconv::FromPy::from_py(&host)?;
    let port: serde_json::Value = crate::pyconv::FromPy::from_py(&port)?;
    let out = port::build_socks5h_connect_request(host, port)?;
    Ok(out)
}

/// `build_socks5h_connect_request`.
#[pyfunction]
#[pyo3(name = "build_socks5h_connect_request", signature = (host, port))]
fn build_socks5h_connect_request(
    py: Python<'_>,
    host: Bound<'_, PyAny>,
    port: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    build_socks5h_connect_request_inner(host, port)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn proxy_config_inner(
    fields: Bound<'_, PyAny>,
    texts: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let fields: serde_json::Value = crate::pyconv::FromPy::from_py(&fields)?;
    let texts: serde_json::Value = crate::pyconv::FromPy::from_py(&texts)?;
    let out = port::proxy_config(fields, texts)?;
    Ok(out)
}

/// `proxy_config`.
#[pyfunction]
#[pyo3(name = "proxy_config", signature = (fields, texts))]
fn proxy_config(
    py: Python<'_>,
    fields: Bound<'_, PyAny>,
    texts: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    proxy_config_inner(fields, texts)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn config_from_settings_inner(attrs: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let attrs: serde_json::Value = crate::pyconv::FromPy::from_py(&attrs)?;
    let out = port::config_from_settings(attrs)?;
    Ok(out)
}

/// `config_from_settings`.
#[pyfunction]
#[pyo3(name = "config_from_settings", signature = (attrs))]
fn config_from_settings(py: Python<'_>, attrs: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    config_from_settings_inner(attrs)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn settings_script_inner(steps: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let steps: serde_json::Value = crate::pyconv::FromPy::from_py(&steps)?;
    let out = port::settings_script(steps)?;
    Ok(out)
}

/// `settings_script`.
#[pyfunction]
#[pyo3(name = "settings_script", signature = (steps))]
fn settings_script(py: Python<'_>, steps: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    settings_script_inner(steps)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn default_timeouts_inner(
    extensions: Bound<'_, PyAny>,
    connect_timeout: Bound<'_, PyAny>,
    read_timeout: Bound<'_, PyAny>,
    write_timeout: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let extensions: serde_json::Value = crate::pyconv::FromPy::from_py(&extensions)?;
    let connect_timeout: serde_json::Value = crate::pyconv::FromPy::from_py(&connect_timeout)?;
    let read_timeout: serde_json::Value = crate::pyconv::FromPy::from_py(&read_timeout)?;
    let write_timeout: serde_json::Value = crate::pyconv::FromPy::from_py(&write_timeout)?;
    let out = port::default_timeouts(extensions, connect_timeout, read_timeout, write_timeout)?;
    Ok(out)
}

/// `default_timeouts`.
#[pyfunction]
#[pyo3(name = "default_timeouts", signature = (extensions, connect_timeout, read_timeout, write_timeout))]
fn default_timeouts(
    py: Python<'_>,
    extensions: Bound<'_, PyAny>,
    connect_timeout: Bound<'_, PyAny>,
    read_timeout: Bound<'_, PyAny>,
    write_timeout: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    default_timeouts_inner(extensions, connect_timeout, read_timeout, write_timeout)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn healthcheck_request_url_inner(url: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let url: serde_json::Value = crate::pyconv::FromPy::from_py(&url)?;
    let out = port::healthcheck_request_url(url)?;
    Ok(out)
}

/// `healthcheck_request_url`.
#[pyfunction]
#[pyo3(name = "healthcheck_request_url", signature = (url))]
fn healthcheck_request_url(py: Python<'_>, url: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    healthcheck_request_url_inner(url)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn extract_ip_inner(
    status: Bound<'_, PyAny>,
    headers: Bound<'_, PyAny>,
    body: Bound<'_, PyAny>,
) -> Result<String, String> {
    let status: serde_json::Value = crate::pyconv::FromPy::from_py(&status)?;
    let headers: serde_json::Value = crate::pyconv::FromPy::from_py(&headers)?;
    let body: serde_json::Value = crate::pyconv::FromPy::from_py(&body)?;
    let out = port::extract_ip(status, headers, body)?;
    Ok(out)
}

/// `extract_ip`.
#[pyfunction]
#[pyo3(name = "extract_ip", signature = (status, headers, body))]
fn extract_ip(
    status: Bound<'_, PyAny>,
    headers: Bound<'_, PyAny>,
    body: Bound<'_, PyAny>,
) -> PyResult<String> {
    extract_ip_inner(status, headers, body).map_err(error)
}

fn is_domain_host_inner(host: Bound<'_, PyAny>) -> Result<bool, String> {
    let host: serde_json::Value = crate::pyconv::FromPy::from_py(&host)?;
    let out = port::is_domain_host(host)?;
    Ok(out)
}

/// `is_domain_host`.
#[pyfunction]
#[pyo3(name = "is_domain_host", signature = (host))]
fn is_domain_host(host: Bound<'_, PyAny>) -> PyResult<bool> {
    is_domain_host_inner(host).map_err(error)
}

fn auto_script_inner(spec: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let spec: serde_json::Value = crate::pyconv::FromPy::from_py(&spec)?;
    let out = port::auto_script(spec)?;
    Ok(out)
}

/// `auto_script`.
#[pyfunction]
#[pyo3(name = "auto_script", signature = (spec))]
fn auto_script(py: Python<'_>, spec: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    auto_script_inner(spec)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn client_script_inner(spec: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let spec: serde_json::Value = crate::pyconv::FromPy::from_py(&spec)?;
    let out = port::client_script(spec)?;
    Ok(out)
}

/// `client_script`.
#[pyfunction]
#[pyo3(name = "client_script", signature = (spec))]
fn client_script(py: Python<'_>, spec: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    client_script_inner(spec)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn health_script_inner(spec: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let spec: serde_json::Value = crate::pyconv::FromPy::from_py(&spec)?;
    let out = port::health_script(spec)?;
    Ok(out)
}

/// `health_script`.
#[pyfunction]
#[pyo3(name = "health_script", signature = (spec))]
fn health_script(py: Python<'_>, spec: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    health_script_inner(spec)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(normalize_proxy_type, m)?)?;
    m.add_function(wrap_pyfunction!(build_socks4_connect_request, m)?)?;
    m.add_function(wrap_pyfunction!(build_socks5h_connect_request, m)?)?;
    m.add_function(wrap_pyfunction!(proxy_config, m)?)?;
    m.add_function(wrap_pyfunction!(config_from_settings, m)?)?;
    m.add_function(wrap_pyfunction!(settings_script, m)?)?;
    m.add_function(wrap_pyfunction!(default_timeouts, m)?)?;
    m.add_function(wrap_pyfunction!(healthcheck_request_url, m)?)?;
    m.add_function(wrap_pyfunction!(extract_ip, m)?)?;
    m.add_function(wrap_pyfunction!(is_domain_host, m)?)?;
    m.add_function(wrap_pyfunction!(auto_script, m)?)?;
    m.add_function(wrap_pyfunction!(client_script, m)?)?;
    m.add_function(wrap_pyfunction!(health_script, m)?)?;
    Ok(())
}
