//! Python exception classes of the original that the generated `error` in `lib.rs` does not map
//! (it knows only some builtins and falls back to `ValueError`). `diff` compares exception
//! classes by name, so an `Err("UndecodableValue: ...")` must raise a class of that name.
//!
//! Hand-written; `lib.rs` is hooked to it by `python rust/harness/patch_unit_bindings.py
//! rust/address-state-codec-rs`, which must run again after every `rust-anything refresh`.

use pyo3::prelude::*;

pyo3::create_exception!(_native, UndecodableValue, pyo3::exceptions::PyRuntimeError);
pyo3::create_exception!(_native, ValueTooLarge, UndecodableValue);
pyo3::create_exception!(_native, JSONDecodeError, pyo3::exceptions::PyValueError);

/// The exception for `Err("Class: text")`, when `Class` is one of the original's own classes or a
/// builtin the generated mapping lacks.
pub fn raise(class: &str, text: &str) -> Option<PyErr> {
    let text = text.to_string();
    Some(match class {
        "UndecodableValue" => UndecodableValue::new_err(text),
        "ValueTooLarge" => ValueTooLarge::new_err(text),
        "JSONDecodeError" => JSONDecodeError::new_err(text),
        "RecursionError" => pyo3::exceptions::PyRecursionError::new_err(text),
        _ => return None,
    })
}

/// Adds the classes to the module, so Python code can catch them by name.
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = m.py();
    m.add("UndecodableValue", py.get_type::<UndecodableValue>())?;
    m.add("ValueTooLarge", py.get_type::<ValueTooLarge>())?;
    m.add("JSONDecodeError", py.get_type::<JSONDecodeError>())?;
    Ok(())
}
