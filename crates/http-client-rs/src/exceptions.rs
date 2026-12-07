//! Python exception classes the generated `error` in `lib.rs` does not map (it knows only some
//! builtins and falls back to `ValueError`). `diff` compares exception classes by name.
//!
//! Hand-written; `lib.rs` is hooked to it by `python rust/harness/patch_unit_bindings.py
//! rust/http-client-rs`, which must run again after every `rust-anything refresh`.

use pyo3::prelude::*;

pyo3::create_exception!(_native, SSLError, pyo3::exceptions::PyOSError);

/// The exception for `Err("Class: text")`, when `Class` is a class the generated mapping lacks.
pub fn raise(class: &str, text: &str) -> Option<PyErr> {
    let text = text.to_string();
    Some(match class {
        "SSLError" => SSLError::new_err(text),
        "FileNotFoundError" => pyo3::exceptions::PyFileNotFoundError::new_err(text),
        "PermissionError" => pyo3::exceptions::PyPermissionError::new_err(text),
        "OSError" => pyo3::exceptions::PyOSError::new_err(text),
        "OverflowError" => pyo3::exceptions::PyOverflowError::new_err(text),
        _ => return None,
    })
}

/// Adds the classes to the module, so Python code can catch them by name.
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = m.py();
    m.add("SSLError", py.get_type::<SSLError>())?;
    Ok(())
}
