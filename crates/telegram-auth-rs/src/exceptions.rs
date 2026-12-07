//! Python exception classes of the original that the generated `error` in `lib.rs` does not map
//! (it knows only some builtins and falls back to `ValueError`). `diff` compares exception
//! classes by name, so an `Err("TelegramAuthError: ...")` must raise a class of that name.
//!
//! Hand-written; `lib.rs` is hooked to it by `python rust/harness/patch_unit_bindings.py
//! rust/telegram-auth-rs`, which must run again after every `rust-anything refresh`.

use pyo3::prelude::*;

pyo3::create_exception!(_native, TelegramAuthError, pyo3::exceptions::PyValueError);
pyo3::create_exception!(_native, TelegramNotConfigured, TelegramAuthError);

/// The exception for `Err("Class: text")`, when `Class` is one of the original's own classes or a
/// builtin the generated mapping lacks.
pub fn raise(class: &str, text: &str) -> Option<PyErr> {
    let text = text.to_string();
    Some(match class {
        "TelegramAuthError" => TelegramAuthError::new_err(text),
        "TelegramNotConfigured" => TelegramNotConfigured::new_err(text),
        "RecursionError" => pyo3::exceptions::PyRecursionError::new_err(text),
        _ => return None,
    })
}

/// Adds the classes to the module, so Python code can catch them by name.
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = m.py();
    m.add("TelegramAuthError", py.get_type::<TelegramAuthError>())?;
    m.add(
        "TelegramNotConfigured",
        py.get_type::<TelegramNotConfigured>(),
    )?;
    Ok(())
}
