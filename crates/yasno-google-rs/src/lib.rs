//! Python bindings for `yasno_google.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn varint_inner(n: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let n: serde_json::Value = crate::pyconv::FromPy::from_py(&n)?;
    let out = port::varint(n)?;
    Ok(out)
}

/// `varint`.
#[pyfunction]
#[pyo3(name = "varint", signature = (n))]
fn varint(py: Python<'_>, n: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    varint_inner(n)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn pvar_inner(
    field: Bound<'_, PyAny>,
    value: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let field: serde_json::Value = crate::pyconv::FromPy::from_py(&field)?;
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::pvar(field, value)?;
    Ok(out)
}

/// `pvar`.
#[pyfunction]
#[pyo3(name = "pvar", signature = (field, value))]
fn pvar(py: Python<'_>, field: Bound<'_, PyAny>, value: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    pvar_inner(field, value)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn pstr_inner(
    field: Bound<'_, PyAny>,
    value: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let field: serde_json::Value = crate::pyconv::FromPy::from_py(&field)?;
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::pstr(field, value)?;
    Ok(out)
}

/// `pstr`.
#[pyfunction]
#[pyo3(name = "pstr", signature = (field, value))]
fn pstr(py: Python<'_>, field: Bound<'_, PyAny>, value: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    pstr_inner(field, value)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn pfixed64_inner(
    field: Bound<'_, PyAny>,
    value: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let field: serde_json::Value = crate::pyconv::FromPy::from_py(&field)?;
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::pfixed64(field, value)?;
    Ok(out)
}

/// `pfixed64`.
#[pyfunction]
#[pyo3(name = "pfixed64", signature = (field, value))]
fn pfixed64(
    py: Python<'_>,
    field: Bound<'_, PyAny>,
    value: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    pfixed64_inner(field, value)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn checkin_body_inner(
    android_id: Option<Bound<'_, PyAny>>,
    sec_token: Option<Bound<'_, PyAny>>,
    digest: Option<Bound<'_, PyAny>>,
) -> Result<serde_json::Value, String> {
    let android_id: Option<serde_json::Value> = match &android_id {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let sec_token: Option<serde_json::Value> = match &sec_token {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let digest: Option<serde_json::Value> = match &digest {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let out = port::checkin_body(android_id, sec_token, digest)?;
    Ok(out)
}

/// `checkin_body`.
#[pyfunction]
#[pyo3(name = "checkin_body", signature = (android_id=None, sec_token=None, digest=None))]
fn checkin_body(
    py: Python<'_>,
    android_id: Option<Bound<'_, PyAny>>,
    sec_token: Option<Bound<'_, PyAny>>,
    digest: Option<Bound<'_, PyAny>>,
) -> PyResult<Py<PyAny>> {
    checkin_body_inner(android_id, sec_token, digest)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn parse_checkin_response_inner(data: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let data: serde_json::Value = crate::pyconv::FromPy::from_py(&data)?;
    let out = port::parse_checkin_response(data)?;
    Ok(out)
}

/// `parse_checkin_response`.
#[pyfunction]
#[pyo3(name = "parse_checkin_response", signature = (data))]
fn parse_checkin_response(py: Python<'_>, data: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    parse_checkin_response_inner(data)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn register3_form_inner(
    android_id: Bound<'_, PyAny>,
    cert_sha1: Option<Bound<'_, PyAny>>,
) -> Result<serde_json::Value, String> {
    let android_id: serde_json::Value = crate::pyconv::FromPy::from_py(&android_id)?;
    let cert_sha1: Option<serde_json::Value> = match &cert_sha1 {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let out = port::register3_form(android_id, cert_sha1)?;
    Ok(out)
}

/// `register3_form`.
#[pyfunction]
#[pyo3(name = "register3_form", signature = (android_id, cert_sha1=None))]
fn register3_form(
    py: Python<'_>,
    android_id: Bound<'_, PyAny>,
    cert_sha1: Option<Bound<'_, PyAny>>,
) -> PyResult<Py<PyAny>> {
    register3_form_inner(android_id, cert_sha1)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn login_body_inner(
    state: Bound<'_, PyAny>,
    received_pids: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let state: serde_json::Value = crate::pyconv::FromPy::from_py(&state)?;
    let received_pids: serde_json::Value = crate::pyconv::FromPy::from_py(&received_pids)?;
    let out = port::login_body(state, received_pids)?;
    Ok(out)
}

/// `login_body`.
#[pyfunction]
#[pyo3(name = "login_body", signature = (state, received_pids))]
fn login_body(
    py: Python<'_>,
    state: Bound<'_, PyAny>,
    received_pids: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    login_body_inner(state, received_pids)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn encode_frame_inner(
    tag: Bound<'_, PyAny>,
    payload: Option<Bound<'_, PyAny>>,
) -> Result<serde_json::Value, String> {
    let tag: serde_json::Value = crate::pyconv::FromPy::from_py(&tag)?;
    let payload: Option<serde_json::Value> = match &payload {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let out = port::encode_frame(tag, payload)?;
    Ok(out)
}

/// `encode_frame`.
#[pyfunction]
#[pyo3(name = "encode_frame", signature = (tag, payload=None))]
fn encode_frame(
    py: Python<'_>,
    tag: Bound<'_, PyAny>,
    payload: Option<Bound<'_, PyAny>>,
) -> PyResult<Py<PyAny>> {
    encode_frame_inner(tag, payload)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn parse_data_message_inner(payload: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let payload: serde_json::Value = crate::pyconv::FromPy::from_py(&payload)?;
    let out = port::parse_data_message(payload)?;
    Ok(out)
}

/// `parse_data_message`.
#[pyfunction]
#[pyo3(name = "parse_data_message", signature = (payload))]
fn parse_data_message(py: Python<'_>, payload: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    parse_data_message_inner(payload)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn parse_iq_inner(payload: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let payload: serde_json::Value = crate::pyconv::FromPy::from_py(&payload)?;
    let out = port::parse_iq(payload)?;
    Ok(out)
}

/// `parse_iq`.
#[pyfunction]
#[pyo3(name = "parse_iq", signature = (payload))]
fn parse_iq(py: Python<'_>, payload: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    parse_iq_inner(payload)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn selective_ack_payload_inner(pids: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let pids: serde_json::Value = crate::pyconv::FromPy::from_py(&pids)?;
    let out = port::selective_ack_payload(pids)?;
    Ok(out)
}

/// `selective_ack_payload`.
#[pyfunction]
#[pyo3(name = "selective_ack_payload", signature = (pids))]
fn selective_ack_payload(py: Python<'_>, pids: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    selective_ack_payload_inner(pids)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn stream_ack_payload_inner(stream_id: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let stream_id: serde_json::Value = crate::pyconv::FromPy::from_py(&stream_id)?;
    let out = port::stream_ack_payload(stream_id)?;
    Ok(out)
}

/// `stream_ack_payload`.
#[pyfunction]
#[pyo3(name = "stream_ack_payload", signature = (stream_id))]
fn stream_ack_payload(py: Python<'_>, stream_id: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    stream_ack_payload_inner(stream_id)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn classify_push_inner(message: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let message: serde_json::Value = crate::pyconv::FromPy::from_py(&message)?;
    let out = port::classify_push(message)?;
    Ok(out)
}

/// `classify_push`.
#[pyfunction]
#[pyo3(name = "classify_push", signature = (message))]
fn classify_push(py: Python<'_>, message: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    classify_push_inner(message)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(varint, m)?)?;
    m.add_function(wrap_pyfunction!(pvar, m)?)?;
    m.add_function(wrap_pyfunction!(pstr, m)?)?;
    m.add_function(wrap_pyfunction!(pfixed64, m)?)?;
    m.add_function(wrap_pyfunction!(checkin_body, m)?)?;
    m.add_function(wrap_pyfunction!(parse_checkin_response, m)?)?;
    m.add_function(wrap_pyfunction!(register3_form, m)?)?;
    m.add_function(wrap_pyfunction!(login_body, m)?)?;
    m.add_function(wrap_pyfunction!(encode_frame, m)?)?;
    m.add_function(wrap_pyfunction!(parse_data_message, m)?)?;
    m.add_function(wrap_pyfunction!(parse_iq, m)?)?;
    m.add_function(wrap_pyfunction!(selective_ack_payload, m)?)?;
    m.add_function(wrap_pyfunction!(stream_ack_payload, m)?)?;
    m.add_function(wrap_pyfunction!(classify_push, m)?)?;
    Ok(())
}
