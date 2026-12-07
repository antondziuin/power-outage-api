//! Python exception classes the generated `error` in `lib.rs` does not map (it knows only some
//! builtins and falls back to `ValueError`). `diff` compares exception classes by name.
//!
//! Hand-written; `lib.rs` is hooked to it by `python rust/harness/patch_unit_bindings.py
//! rust/bot-store-rs`, which must run again after every `rust-anything refresh`.

#![expect(non_camel_case_types, reason = "zlib.error is named `error`")]

use pyo3::prelude::*;

pyo3::create_exception!(_native, JSONDecodeError, pyo3::exceptions::PyValueError);
// `zlib.error`.
pyo3::create_exception!(_native, error, pyo3::exceptions::PyException);
// A module class: the builtin needs the encoding, object and positions.
pyo3::create_exception!(
    _native,
    UnicodeDecodeError,
    pyo3::exceptions::PyUnicodeError
);

/// The exception for `Err("Class: text")`, when `Class` is one of these.
pub fn raise(class: &str, text: &str) -> Option<PyErr> {
    let text = text.to_string();
    Some(match class {
        "JSONDecodeError" => JSONDecodeError::new_err(text),
        "error" => error::new_err(text),
        "UnicodeDecodeError" => UnicodeDecodeError::new_err(text),
        "RecursionError" => pyo3::exceptions::PyRecursionError::new_err(text),
        _ => return None,
    })
}

/// Adds the classes to the module, so Python code can catch them by name.
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = m.py();
    m.add("JSONDecodeError", py.get_type::<JSONDecodeError>())?;
    m.add("error", py.get_type::<error>())?;
    m.add("UnicodeDecodeError", py.get_type::<UnicodeDecodeError>())?;
    Ok(())
}
