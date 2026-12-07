//! Python exception classes of the original (and of the stdlib and httpx) that the generated
//! `error` in `lib.rs` does not map (it knows only some builtins and falls back to
//! `ValueError`). `diff` compares exception classes by name.
//!
//! Hand-written; `lib.rs` is hooked to it by `python rust/harness/patch_unit_bindings.py
//! rust/proxy-rs`, which must run again after every `rust-anything refresh`.

use pyo3::prelude::*;

pyo3::create_exception!(_native, ProxyTransportError, pyo3::exceptions::PyException);
pyo3::create_exception!(_native, Socks4ProxyError, ProxyTransportError);
pyo3::create_exception!(_native, Socks5ProxyError, ProxyTransportError);
pyo3::create_exception!(_native, InvalidURL, pyo3::exceptions::PyException);
pyo3::create_exception!(
    _native,
    UnicodeDecodeError,
    pyo3::exceptions::PyUnicodeError
);
pyo3::create_exception!(
    _native,
    UnicodeEncodeError,
    pyo3::exceptions::PyUnicodeError
);

/// The exception for `Err("Class: text")`, when `Class` is one of the original's own classes or a
/// builtin the generated mapping lacks.
pub fn raise(class: &str, text: &str) -> Option<PyErr> {
    let text = text.to_string();
    Some(match class {
        "ProxyTransportError" => ProxyTransportError::new_err(text),
        "Socks4ProxyError" => Socks4ProxyError::new_err(text),
        "Socks5ProxyError" => Socks5ProxyError::new_err(text),
        "InvalidURL" => InvalidURL::new_err(text),
        "UnicodeDecodeError" => UnicodeDecodeError::new_err(text),
        "UnicodeEncodeError" => UnicodeEncodeError::new_err(text),
        "RecursionError" => pyo3::exceptions::PyRecursionError::new_err(text),
        _ => return None,
    })
}

/// Adds the classes to the module, so Python code can catch them by name.
pub fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = m.py();
    m.add("ProxyTransportError", py.get_type::<ProxyTransportError>())?;
    m.add("Socks4ProxyError", py.get_type::<Socks4ProxyError>())?;
    m.add("Socks5ProxyError", py.get_type::<Socks5ProxyError>())?;
    m.add("InvalidURL", py.get_type::<InvalidURL>())?;
    Ok(())
}
