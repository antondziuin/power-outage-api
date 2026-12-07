//! Python bindings for `regional_address.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn clean_inner(value: Bound<'_, PyAny>) -> Result<String, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::clean(value)?;
    Ok(out)
}

/// `clean`.
#[pyfunction]
#[pyo3(name = "clean", signature = (value))]
fn clean(value: Bound<'_, PyAny>) -> PyResult<String> {
    clean_inner(value).map_err(error)
}

fn gpv_code_inner(
    queue: Bound<'_, PyAny>,
    subqueue: Option<Bound<'_, PyAny>>,
) -> Result<Option<String>, String> {
    let queue: serde_json::Value = crate::pyconv::FromPy::from_py(&queue)?;
    let subqueue: Option<serde_json::Value> = match &subqueue {
        None => None,
        Some(v) => Some(crate::pyconv::FromPy::from_py(v)?),
    };
    let out = port::gpv_code(queue, subqueue)?;
    Ok(out)
}

/// `gpv_code`.
#[pyfunction]
#[pyo3(name = "gpv_code", signature = (queue, subqueue=None))]
fn gpv_code(
    queue: Bound<'_, PyAny>,
    subqueue: Option<Bound<'_, PyAny>>,
) -> PyResult<Option<String>> {
    gpv_code_inner(queue, subqueue).map_err(error)
}

fn split_houses_inner(value: Bound<'_, PyAny>, separators: String) -> Result<Vec<String>, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::split_houses(value, separators)?;
    Ok(out)
}

/// `split_houses`.
#[pyfunction]
#[pyo3(name = "split_houses", signature = (value, separators=String::from(",")))]
fn split_houses(value: Bound<'_, PyAny>, separators: String) -> PyResult<Vec<String>> {
    split_houses_inner(value, separators).map_err(error)
}

fn hydra_members_inner(value: Bound<'_, PyAny>) -> Result<Vec<serde_json::Value>, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::hydra_members(value)?;
    Ok(out)
}

/// `hydra_members`.
#[pyfunction]
#[pyo3(name = "hydra_members", signature = (value))]
fn hydra_members(py: Python<'_>, value: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    hydra_members_inner(value)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn html_rows_inner(text: String) -> Result<Vec<Vec<String>>, String> {
    let out = port::html_rows(text)?;
    Ok(out)
}

/// `html_rows`.
#[pyfunction]
#[pyo3(name = "html_rows", signature = (text))]
fn html_rows(py: Python<'_>, text: String) -> PyResult<Py<PyAny>> {
    html_rows_inner(text)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn select_options_inner(text: String, name: String) -> Result<Vec<serde_json::Value>, String> {
    let out = port::select_options(text, name)?;
    Ok(out)
}

/// `select_options`.
#[pyfunction]
#[pyo3(name = "select_options", signature = (text, name))]
fn select_options(py: Python<'_>, text: String, name: String) -> PyResult<Py<PyAny>> {
    select_options_inner(text, name)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn xlsx_rows_inner(content: Bound<'_, PyAny>) -> Result<Vec<Vec<String>>, String> {
    let content: serde_json::Value = crate::pyconv::FromPy::from_py(&content)?;
    let out = port::xlsx_rows(content)?;
    Ok(out)
}

/// `xlsx_rows`.
#[pyfunction]
#[pyo3(name = "xlsx_rows", signature = (content))]
fn xlsx_rows(py: Python<'_>, content: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    xlsx_rows_inner(content)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn unsupported_reason_inner(source: Bound<'_, PyAny>) -> Result<String, String> {
    let source: serde_json::Value = crate::pyconv::FromPy::from_py(&source)?;
    let out = port::unsupported_reason(source)?;
    Ok(out)
}

/// `unsupported_reason`.
#[pyfunction]
#[pyo3(name = "unsupported_reason", signature = (source))]
fn unsupported_reason(source: Bound<'_, PyAny>) -> PyResult<String> {
    unsupported_reason_inner(source).map_err(error)
}

fn catalog_script_inner(ops: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let ops: serde_json::Value = crate::pyconv::FromPy::from_py(&ops)?;
    let out = port::catalog_script(ops)?;
    Ok(out)
}

/// `catalog_script`.
#[pyfunction]
#[pyo3(name = "catalog_script", signature = (ops))]
fn catalog_script(py: Python<'_>, ops: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    catalog_script_inner(ops)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn collect_script_inner(ops: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let ops: serde_json::Value = crate::pyconv::FromPy::from_py(&ops)?;
    let out = port::collect_script(ops)?;
    Ok(out)
}

/// `collect_script`.
#[pyfunction]
#[pyo3(name = "collect_script", signature = (ops))]
fn collect_script(py: Python<'_>, ops: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    collect_script_inner(ops)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn source_info_inner(attrs: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let attrs: serde_json::Value = crate::pyconv::FromPy::from_py(&attrs)?;
    let out = port::source_info(attrs)?;
    Ok(out)
}

/// `source_info`.
#[pyfunction]
#[pyo3(name = "source_info", signature = (attrs))]
fn source_info(py: Python<'_>, attrs: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    source_info_inner(attrs)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn iri_id_inner(value: Bound<'_, PyAny>) -> Result<Option<String>, String> {
    let value: serde_json::Value = crate::pyconv::FromPy::from_py(&value)?;
    let out = port::iri_id(value)?;
    Ok(out)
}

/// `iri_id`.
#[pyfunction]
#[pyo3(name = "iri_id", signature = (value))]
fn iri_id(value: Bound<'_, PyAny>) -> PyResult<Option<String>> {
    iri_id_inner(value).map_err(error)
}

fn hydra_catalog_inner(
    cities: Bound<'_, PyAny>,
    streets: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let cities: serde_json::Value = crate::pyconv::FromPy::from_py(&cities)?;
    let streets: serde_json::Value = crate::pyconv::FromPy::from_py(&streets)?;
    let out = port::hydra_catalog(cities, streets)?;
    Ok(out)
}

/// `hydra_catalog`.
#[pyfunction]
#[pyo3(name = "hydra_catalog", signature = (cities, streets))]
fn hydra_catalog(
    py: Python<'_>,
    cities: Bound<'_, PyAny>,
    streets: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    hydra_catalog_inner(cities, streets)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn hydra_rows_inner(rows: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let rows: serde_json::Value = crate::pyconv::FromPy::from_py(&rows)?;
    let out = port::hydra_rows(rows)?;
    Ok(out)
}

/// `hydra_rows`.
#[pyfunction]
#[pyo3(name = "hydra_rows", signature = (rows))]
fn hydra_rows(py: Python<'_>, rows: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    hydra_rows_inner(rows)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn csv_rows_inner(content: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let content: serde_json::Value = crate::pyconv::FromPy::from_py(&content)?;
    let out = port::csv_rows(content)?;
    Ok(out)
}

/// `csv_rows`.
#[pyfunction]
#[pyo3(name = "csv_rows", signature = (content))]
fn csv_rows(py: Python<'_>, content: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    csv_rows_inner(content)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn parse_sheet_inner(
    content: Bound<'_, PyAny>,
    link: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let content: serde_json::Value = crate::pyconv::FromPy::from_py(&content)?;
    let link: serde_json::Value = crate::pyconv::FromPy::from_py(&link)?;
    let out = port::parse_sheet(content, link)?;
    Ok(out)
}

/// `parse_sheet`.
#[pyfunction]
#[pyo3(name = "parse_sheet", signature = (content, link))]
fn parse_sheet(
    py: Python<'_>,
    content: Bound<'_, PyAny>,
    link: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    parse_sheet_inner(content, link)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn parse_sheets_inner(sheets: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let sheets: serde_json::Value = crate::pyconv::FromPy::from_py(&sheets)?;
    let out = port::parse_sheets(sheets)?;
    Ok(out)
}

/// `parse_sheets`.
#[pyfunction]
#[pyo3(name = "parse_sheets", signature = (sheets))]
fn parse_sheets(py: Python<'_>, sheets: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    parse_sheets_inner(sheets)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

fn build_table_inner(rows: Bound<'_, PyAny>) -> Result<serde_json::Value, String> {
    let rows: serde_json::Value = crate::pyconv::FromPy::from_py(&rows)?;
    let out = port::build_table(rows)?;
    Ok(out)
}

/// `build_table`.
#[pyfunction]
#[pyo3(name = "build_table", signature = (rows))]
fn build_table(py: Python<'_>, rows: Bound<'_, PyAny>) -> PyResult<Py<PyAny>> {
    build_table_inner(rows)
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

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    exceptions::register(m)?; // rust/harness/patch_unit_bindings.py
    m.add_function(wrap_pyfunction!(clean, m)?)?;
    m.add_function(wrap_pyfunction!(gpv_code, m)?)?;
    m.add_function(wrap_pyfunction!(split_houses, m)?)?;
    m.add_function(wrap_pyfunction!(hydra_members, m)?)?;
    m.add_function(wrap_pyfunction!(html_rows, m)?)?;
    m.add_function(wrap_pyfunction!(select_options, m)?)?;
    m.add_function(wrap_pyfunction!(xlsx_rows, m)?)?;
    m.add_function(wrap_pyfunction!(unsupported_reason, m)?)?;
    m.add_function(wrap_pyfunction!(catalog_script, m)?)?;
    m.add_function(wrap_pyfunction!(collect_script, m)?)?;
    m.add_function(wrap_pyfunction!(source_info, m)?)?;
    m.add_function(wrap_pyfunction!(iri_id, m)?)?;
    m.add_function(wrap_pyfunction!(hydra_catalog, m)?)?;
    m.add_function(wrap_pyfunction!(hydra_rows, m)?)?;
    m.add_function(wrap_pyfunction!(csv_rows, m)?)?;
    m.add_function(wrap_pyfunction!(parse_sheet, m)?)?;
    m.add_function(wrap_pyfunction!(parse_sheets, m)?)?;
    m.add_function(wrap_pyfunction!(build_table, m)?)?;
    m.add_function(wrap_pyfunction!(client_script, m)?)?;
    Ok(())
}
