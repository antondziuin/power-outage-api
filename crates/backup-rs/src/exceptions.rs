//! Python exception classes the generated `error` in `lib.rs` does not map (it knows only some
//! builtins and falls back to `ValueError`): the `OSError` family and the `sqlite3` classes.
//! `diff` compares exception classes by name.
//!
//! Hand-written; `lib.rs` is hooked to it by `python rust/harness/patch_unit_bindings.py
//! rust/backup-rs`, which must run again after every `rust-anything refresh`.

use pyo3::exceptions as e;
use pyo3::prelude::*;

pyo3::create_exception!(_native, Error, pyo3::exceptions::PyException);
pyo3::create_exception!(_native, DatabaseError, Error);
pyo3::create_exception!(_native, OperationalError, DatabaseError);

/// The exception for `Err("Class: text")`, when the generated mapping lacks `Class`.
pub fn raise(class: &str, text: &str) -> Option<PyErr> {
    let text = text.to_string();
    Some(match class {
        "OSError" => e::PyOSError::new_err(text),
        "FileNotFoundError" => e::PyFileNotFoundError::new_err(text),
        "FileExistsError" => e::PyFileExistsError::new_err(text),
        "PermissionError" => e::PyPermissionError::new_err(text),
        "NotADirectoryError" => e::PyNotADirectoryError::new_err(text),
        "IsADirectoryError" => e::PyIsADirectoryError::new_err(text),
        "MemoryError" => e::PyMemoryError::new_err(text),
        "Error" => Error::new_err(text),
        "DatabaseError" => DatabaseError::new_err(text),
        "OperationalError" => OperationalError::new_err(text),
        _ => return None,
    })
}

/// Adds the `sqlite3` classes to the module, so Python code can catch them by name.
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = m.py();
    m.add("Error", py.get_type::<Error>())?;
    m.add("DatabaseError", py.get_type::<DatabaseError>())?;
    m.add("OperationalError", py.get_type::<OperationalError>())?;
    Ok(())
}
