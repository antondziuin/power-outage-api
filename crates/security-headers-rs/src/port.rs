//! The Rust port of `security_headers.py`.
//!
//! The Rust API is [`api`]: the policy text, the header set per route path, and the send step of
//! the `SecurityHeaders` middleware on a raw header list (what the front door's edge finish step
//! applies to Rust answers). The top-level functions are the plain wrappers the Python bindings
//! in `lib.rs` are generated from: every top-level `pub fn` here becomes a Python function.
//!
//! Kept in Python by the bridge (`rust-anything.json`, `js_only`): the ASGI class
//! `SecurityHeaders`. Its send step is [`api::apply`], proved by `tests/api.rs`.

#![forbid(unsafe_code)]

pub mod api;

/// Port of `content_security_policy` (`security_headers.py:9`).
pub fn content_security_policy(path: String) -> Result<String, String> {
    Ok(api::content_security_policy(&path))
}

/// Port of `security_headers` (`security_headers.py:55`): a dict in the original's key order.
pub fn security_headers(path: String) -> Result<serde_json::Value, String> {
    let headers = api::security_headers(&path)
        .into_iter()
        .map(|(name, value)| (name.to_string(), serde_json::Value::String(value)))
        .collect();
    Ok(serde_json::Value::Object(headers))
}
