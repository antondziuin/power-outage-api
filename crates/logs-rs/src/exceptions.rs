//! Python exception classes the generated `error` in `lib.rs` does not map (it knows only some
//! builtins and falls back to `ValueError`). `diff` compares exception classes by name, so
//! `Err("OSError: ...")` (Windows' `localtime` before 1970, `format_record`) must raise `OSError`.
//!
//! Hand-written; `lib.rs` is hooked to it by `python rust/harness/patch_unit_bindings.py
//! rust/logs-rs`, which must run again after every `rust-anything refresh`.

use pyo3::prelude::*;

/// The exception for `Err("Class: text")`, when `Class` is a builtin the generated mapping lacks.
pub fn raise(class: &str, text: &str) -> Option<PyErr> {
    let text = text.to_string();
    Some(match class {
        "OSError" => pyo3::exceptions::PyOSError::new_err(text),
        _ => return None,
    })
}

/// No classes of the original's own to add.
pub fn register(_m: &Bound<'_, PyModule>) -> PyResult<()> {
    Ok(())
}
