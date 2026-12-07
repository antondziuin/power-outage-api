//! Python exception classes the generated `error` in `lib.rs` does not map (it knows only some
//! builtins and falls back to `ValueError`). `diff` compares exception classes by name.
//!
//! Hand-written; `lib.rs` is hooked to it by `python rust/harness/patch_unit_bindings.py
//! rust/regional-address-rs`, which must run again after every `rust-anything refresh`.

use pyo3::prelude::*;

pyo3::create_exception!(_native, FetchError, pyo3::exceptions::PyRuntimeError);
pyo3::create_exception!(_native, AddressCatalogError, FetchError);
pyo3::create_exception!(_native, Error, pyo3::exceptions::PyException);
pyo3::create_exception!(_native, BadZipFile, pyo3::exceptions::PyException);
pyo3::create_exception!(_native, UnicodeDecodeError, pyo3::exceptions::PyValueError);

/// The exception for `Err("Class: text")`, when `Class` is a class the generated mapping lacks.
pub fn raise(class: &str, text: &str) -> Option<PyErr> {
    let text = text.to_string();
    Some(match class {
        "FetchError" => FetchError::new_err(text),
        "AddressCatalogError" => AddressCatalogError::new_err(text),
        "Error" => Error::new_err(text),
        "BadZipFile" => BadZipFile::new_err(text),
        "UnicodeDecodeError" => UnicodeDecodeError::new_err(text),
        "EOFError" => pyo3::exceptions::PyEOFError::new_err(text),
        "MemoryError" => pyo3::exceptions::PyMemoryError::new_err(text),
        "RecursionError" => pyo3::exceptions::PyRecursionError::new_err(text),
        "OSError" => pyo3::exceptions::PyOSError::new_err(text),
        _ => return None,
    })
}

/// Adds the classes to the module, so Python code can catch them by name.
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = m.py();
    m.add("FetchError", py.get_type::<FetchError>())?;
    m.add("AddressCatalogError", py.get_type::<AddressCatalogError>())?;
    m.add("Error", py.get_type::<Error>())?;
    m.add("BadZipFile", py.get_type::<BadZipFile>())?;
    m.add("UnicodeDecodeError", py.get_type::<UnicodeDecodeError>())?;
    Ok(())
}
