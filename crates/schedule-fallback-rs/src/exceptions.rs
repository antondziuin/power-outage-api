//! Python exception classes of the original that the generated `error` in `lib.rs` does not map
//! (it knows only some builtins and falls back to `ValueError`). `diff` compares exception
//! classes by name, so an `Err("ScheduleFallbackError: ...")` must raise a class of that name.
//!
//! Hand-written; `lib.rs` is hooked to it by `python rust/harness/patch_unit_bindings.py
//! rust/schedule-fallback-rs`, which must run again after every `rust-anything refresh`.

use pyo3::prelude::*;

pyo3::create_exception!(_native, ParseError, pyo3::exceptions::PyValueError);
pyo3::create_exception!(_native, ScheduleFallbackError, ParseError);
pyo3::create_exception!(_native, FetchError, pyo3::exceptions::PyRuntimeError);

/// The exception for `Err("Class: text")`, when `Class` is one of the original's own classes or a
/// builtin the generated mapping lacks.
pub fn raise(class: &str, text: &str) -> Option<PyErr> {
    let text = text.to_string();
    Some(match class {
        "ScheduleFallbackError" => ScheduleFallbackError::new_err(text),
        "ParseError" => ParseError::new_err(text),
        "FetchError" => FetchError::new_err(text),
        "RecursionError" => pyo3::exceptions::PyRecursionError::new_err(text),
        "OSError" => pyo3::exceptions::PyOSError::new_err(text),
        _ => return None,
    })
}

/// Adds the classes to the module, so Python code can catch them by name.
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("ParseError", m.py().get_type::<ParseError>())?;
    m.add(
        "ScheduleFallbackError",
        m.py().get_type::<ScheduleFallbackError>(),
    )?;
    m.add("FetchError", m.py().get_type::<FetchError>())?;
    Ok(())
}
