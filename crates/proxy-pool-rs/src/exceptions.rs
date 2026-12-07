//! Python exception classes the generated `error` in `lib.rs` does not map (it knows only some
//! builtins and falls back to `ValueError`). `diff` compares exception classes by name.
//!
//! Hand-written; `lib.rs` is hooked to it by `python rust/harness/patch_unit_bindings.py
//! rust/proxy-pool-rs`, which must run again after every `rust-anything refresh`.

use pyo3::prelude::*;

/// The exception for `Err("Class: text")`, when `Class` is a builtin the generated mapping lacks.
pub fn raise(class: &str, text: &str) -> Option<PyErr> {
    let text = text.to_string();
    Some(match class {
        "RecursionError" => pyo3::exceptions::PyRecursionError::new_err(text),
        "OverflowError" => pyo3::exceptions::PyOverflowError::new_err(text),
        "RuntimeError" => pyo3::exceptions::PyRuntimeError::new_err(text),
        "KeyError" => pyo3::exceptions::PyKeyError::new_err(text),
        _ => return None,
    })
}

/// Adds the classes to the module, so Python code can catch them by name (none of its own).
pub fn register(_m: &Bound<'_, PyModule>) -> PyResult<()> {
    Ok(())
}
