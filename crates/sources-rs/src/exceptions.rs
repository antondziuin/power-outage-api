//! Python exception classes of the original that the generated `error` in `lib.rs` does not map
//! (it knows only some builtins and falls back to `ValueError`). `diff` compares exception
//! classes by name, so an `Err("JSONDecodeError: ...")` must raise a class of that name.
//!
//! Hand-written; `lib.rs` is hooked to it by `python rust/harness/patch_unit_bindings.py
//! rust/sources-rs`, which must run again after every `rust-anything refresh`.

use pyo3::exceptions as e;
use pyo3::prelude::*;

pyo3::create_exception!(_native, JSONDecodeError, e::PyValueError);
// The builtin needs (encoding, object, start, end, reason); the port has the message only.
pyo3::create_exception!(_native, UnicodeDecodeError, e::PyUnicodeError);

/// The exception for `Err("Class: text")`, when `Class` is a class the generated mapping lacks.
pub fn raise(class: &str, text: &str) -> Option<PyErr> {
    let text = text.to_string();
    Some(match class {
        "JSONDecodeError" => JSONDecodeError::new_err(text),
        "UnicodeDecodeError" => UnicodeDecodeError::new_err(text),
        "RecursionError" => e::PyRecursionError::new_err(text),
        "OSError" => e::PyOSError::new_err(text),
        "FileNotFoundError" => e::PyFileNotFoundError::new_err(text),
        "PermissionError" => e::PyPermissionError::new_err(text),
        "IsADirectoryError" => e::PyIsADirectoryError::new_err(text),
        _ => return None,
    })
}

/// Adds the classes to the module, so Python code can catch them by name.
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = m.py();
    m.add("JSONDecodeError", py.get_type::<JSONDecodeError>())?;
    m.add("UnicodeDecodeError", py.get_type::<UnicodeDecodeError>())?;
    Ok(())
}
