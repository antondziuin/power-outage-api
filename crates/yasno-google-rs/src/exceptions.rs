//! Python exception classes the generated `error` in `lib.rs` does not map (it knows only some
//! builtins and falls back to `ValueError`). `diff` compares exception classes by name.
//!
//! Hand-written; `lib.rs` is hooked to it by `python rust/harness/patch_unit_bindings.py
//! rust/yasno-google-rs`, which must run again after every `rust-anything refresh`.

use pyo3::prelude::*;

/// `struct.error` (its Python name is `error`).
mod struct_module {
    #![allow(non_camel_case_types)]
    pyo3::create_exception!(_native, error, pyo3::exceptions::PyException);
}

/// The exception for `Err("Class: text")`, when `Class` is one the generated mapping lacks.
pub fn raise(class: &str, text: &str) -> Option<PyErr> {
    let text = text.to_string();
    Some(match class {
        "error" => struct_module::error::new_err(text),
        "MemoryError" => pyo3::exceptions::PyMemoryError::new_err(text),
        "RecursionError" => pyo3::exceptions::PyRecursionError::new_err(text),
        _ => return None,
    })
}

/// Adds the classes to the module, so Python code can catch them by name.
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("error", m.py().get_type::<struct_module::error>())?;
    Ok(())
}
