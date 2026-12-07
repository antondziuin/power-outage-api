//! Python exception classes the original raises that the generated `error` in `lib.rs` does not
//! map (it knows only some builtins and falls back to `ValueError`). `diff` compares classes by
//! name. Hand-written; `lib.rs` is hooked to it by `python rust/harness/patch_unit_bindings.py
//! rust/mcp-assistant-rs`, which must run again after every `rust-anything refresh`.

use pyo3::prelude::*;

// `binascii.Error` (a `ValueError`), raised by `base64.b64decode` of a signature.
pyo3::create_exception!(_native, Error, pyo3::exceptions::PyValueError);
pyo3::create_exception!(
    _native,
    UnicodeEncodeError,
    pyo3::exceptions::PyUnicodeError
);

/// The exception for `Err("Class: text")` of a class the generated mapping lacks.
pub fn raise(class: &str, text: &str) -> Option<PyErr> {
    let text = text.to_string();
    Some(match class {
        "Error" => Error::new_err(text),
        "UnicodeEncodeError" => UnicodeEncodeError::new_err(text),
        _ => return None,
    })
}

/// Adds the classes to the module, so Python code can catch them by name.
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("Error", m.py().get_type::<Error>())
}
