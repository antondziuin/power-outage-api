//! Python bindings for `mcp_address_lookup.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn normalized_building_inner(value: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::normalized_building(value)?;
    Ok(out)
}

/// `normalized_building`.
#[pyfunction]
#[pyo3(name = "normalized_building", signature = (value))]
fn normalized_building(py: Python<'_>, value: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    normalized_building_inner(value)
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

fn words_inner(value: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::words(value)?;
    Ok(out)
}

/// `words`.
#[pyfunction]
#[pyo3(name = "words", signature = (value))]
fn words(py: Python<'_>, value: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    words_inner(value)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn clean_query_inner(value: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::clean_query(value)?;
    Ok(out)
}

/// `clean_query`.
#[pyfunction]
#[pyo3(name = "clean_query", signature = (value))]
fn clean_query(py: Python<'_>, value: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    clean_query_inner(value)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn house_inner(value: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::house(value)?;
    Ok(out)
}

/// `house`.
#[pyfunction]
#[pyo3(name = "house", signature = (value))]
fn house(py: Python<'_>, value: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    house_inner(value)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn settlement_inner(value: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::settlement(value)?;
    Ok(out)
}

/// `settlement`.
#[pyfunction]
#[pyo3(name = "settlement", signature = (value))]
fn settlement(py: Python<'_>, value: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    settlement_inner(value)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn street_inner(value: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::street(value)?;
    Ok(out)
}

/// `street`.
#[pyfunction]
#[pyo3(name = "street", signature = (value))]
fn street(py: Python<'_>, value: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    street_inner(value)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn partial_street_inner(
    query_name: Bound<'_, PyAny>,
    street: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let query_name: serde_json::Value = crate::pyconv::FromPy::from_py(&query_name)?;
    let street: serde_json::Value = crate::pyconv::FromPy::from_py(&street)?;
    let out = port::partial_street(query_name, street)?;
    Ok(out)
}

/// `partial_street`.
#[pyfunction]
#[pyo3(name = "partial_street", signature = (query_name, street))]
fn partial_street(
    py: Python<'_>,
    query_name: Bound<'_, PyAny>,
    street: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    partial_street_inner(query_name, street)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn house_rank_inner(
    wanted: Bound<'_, PyAny>,
    building: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let wanted: serde_json::Value = crate::pyconv::FromPy::from_py(&wanted)?;
    let building: serde_json::Value = crate::pyconv::FromPy::from_py(&building)?;
    let out = port::house_rank(wanted, building)?;
    Ok(out)
}

/// `house_rank`.
#[pyfunction]
#[pyo3(name = "house_rank", signature = (wanted, building))]
fn house_rank(
    py: Python<'_>,
    wanted: Bound<'_, PyAny>,
    building: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    house_rank_inner(wanted, building)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn building_order_inner(building: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let building: serde_json::Value = crate::pyconv::FromPy::from_py(&building)?;
    let out = port::building_order(building)?;
    Ok(out)
}

/// `building_order`.
#[pyfunction]
#[pyo3(name = "building_order", signature = (building))]
fn building_order(py: Python<'_>, building: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    building_order_inner(building)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn public_state_inner(
    state: Bound<'_, PyAny>,
    key: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let state: serde_json::Value = crate::pyconv::FromPy::from_py(&state)?;
    let key: serde_json::Value = crate::pyconv::FromPy::from_py(&key)?;
    let out = port::public_state(state, key)?;
    Ok(out)
}

/// `public_state`.
#[pyfunction]
#[pyo3(name = "public_state", signature = (state, key))]
fn public_state(
    py: Python<'_>,
    state: Bound<'_, PyAny>,
    key: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    public_state_inner(state, key)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn ratio_inner(a: Bound<'_, PyAny>, b: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let a: serde_json::Value = crate::pyconv::FromPy::from_py(&a)?;
    let b: serde_json::Value = crate::pyconv::FromPy::from_py(&b)?;
    let out = port::ratio(a, b)?;
    Ok(out)
}

/// `ratio`.
#[pyfunction]
#[pyo3(name = "ratio", signature = (a, b))]
fn ratio(py: Python<'_>, a: Bound<'_, PyAny>, b: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    ratio_inner(a, b)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(normalized_building, m)?)?;
    m.add_function(wrap_pyfunction!(script, m)?)?;
    m.add_function(wrap_pyfunction!(words, m)?)?;
    m.add_function(wrap_pyfunction!(clean_query, m)?)?;
    m.add_function(wrap_pyfunction!(house, m)?)?;
    m.add_function(wrap_pyfunction!(settlement, m)?)?;
    m.add_function(wrap_pyfunction!(street, m)?)?;
    m.add_function(wrap_pyfunction!(partial_street, m)?)?;
    m.add_function(wrap_pyfunction!(house_rank, m)?)?;
    m.add_function(wrap_pyfunction!(building_order, m)?)?;
    m.add_function(wrap_pyfunction!(public_state, m)?)?;
    m.add_function(wrap_pyfunction!(ratio, m)?)?;
    Ok(())
}
