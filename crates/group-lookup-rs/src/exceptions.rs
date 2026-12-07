//! Python exception classes that the generated `error` in `lib.rs` does not map (it knows only
//! some builtins and falls back to `ValueError`). `diff` compares exception classes by name, so
//! the `RecursionError` of a script whose result is nested past the bindings' depth (ADR-030)
//! must raise that class.
//!
//! Hand-written; `lib.rs` is hooked to it by `python rust/harness/patch_unit_bindings.py
//! rust/group-lookup-rs`, which must run again after every `rust-anything refresh`.

use pyo3::prelude::*;

/// The exception for `Err("Class: text")`, when `Class` is a builtin the generated mapping lacks.
pub fn raise(class: &str, text: &str) -> Option<PyErr> {
    let text = text.to_string();
    Some(match class {
        "RecursionError" => pyo3::exceptions::PyRecursionError::new_err(text),
        _ => return None,
    })
}

/// Adds the classes to the module (none of the original's own: the bindings raise only builtins).
pub fn register(_m: &Bound<'_, PyModule>) -> PyResult<()> {
    Ok(())
}
