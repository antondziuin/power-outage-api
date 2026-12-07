//! Exception classes the generated `error` in `lib.rs` does not map (it falls back to
//! `ValueError`); `diff` compares exception classes by name. Hooked into `lib.rs` by
//! `python rust/harness/patch_unit_bindings.py rust/yasno-service-rs` after every `refresh`.

use pyo3::prelude::*;

pyo3::create_exception!(_native, YasnoError, pyo3::exceptions::PyRuntimeError);

/// The exception for `Err("Class: text")` when the generated mapping lacks `Class`.
pub fn raise(class: &str, text: &str) -> Option<PyErr> {
    let text = text.to_string();
    match class {
        "YasnoError" => Some(YasnoError::new_err(text)),
        "RecursionError" => Some(pyo3::exceptions::PyRecursionError::new_err(text)),
        _ => None,
    }
}

/// Adds yasno_client's `YasnoError` (raised by `notification_settings`) to the module.
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add("YasnoError", m.py().get_type::<YasnoError>())
}
