//! Python bindings for `reference_candidates.py`: generated from the signatures in `port.rs` by rust-anything.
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

fn reference_candidate_page_inner(
    table: Bound<'_, PyAny>,
    sources: Bound<'_, PyAny>,
    after: Bound<'_, PyAny>,
    through: Bound<'_, PyAny>,
    limit: Bound<'_, PyAny>,
) -> Result<serde_json::Value, String> {
    let table: serde_json::Value = crate::pyconv::FromPy::from_py(&table)?;
    let sources: serde_json::Value = crate::pyconv::FromPy::from_py(&sources)?;
    let after: serde_json::Value = crate::pyconv::FromPy::from_py(&after)?;
    let through: serde_json::Value = crate::pyconv::FromPy::from_py(&through)?;
    let limit: serde_json::Value = crate::pyconv::FromPy::from_py(&limit)?;
    let out = port::reference_candidate_page(table, sources, after, through, limit)?;
    Ok(out)
}

/// `reference_candidate_page`.
#[pyfunction]
#[pyo3(name = "reference_candidate_page", signature = (table, sources, after, through, limit))]
fn reference_candidate_page(
    py: Python<'_>,
    table: Bound<'_, PyAny>,
    sources: Bound<'_, PyAny>,
    after: Bound<'_, PyAny>,
    through: Bound<'_, PyAny>,
    limit: Bound<'_, PyAny>,
) -> PyResult<Py<PyAny>> {
    reference_candidate_page_inner(table, sources, after, through, limit)
        .map_err(error)
        .and_then(|v| crate::pyconv::ToPy::to_py(&v, py))
}

#[cfg(not(feature = "port-only"))] // rust/harness/patch_unit_bindings.py
#[pymodule]
#[pyo3(name = "_native")]
fn native_module(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(reference_candidate_page, m)?)?;
    Ok(())
}
