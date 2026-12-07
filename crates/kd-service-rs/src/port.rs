//! The Rust port of `app/kd_service.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::KdService`] over the [`api::Io`] trait. Every export of
//! the original is a class (`KdService`, `KdNotAuthorized`, `KdDisabled`), so the crate was built
//! by hand and the bindings carry three harness exports: `normalize_phone` and
//! `normalize_recaptcha_token` (the class's static methods, for the generated cases) and
//! `script`, which drives [`api::KdService`] as `record-env/kd_service_twin.py` drives the
//! original class (its driver is harness/script.rs, outside `src/`).

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/script.rs"]
mod harness;
mod pinned;

use serde_json::{Value, json};

fn type_error(message: String) -> String {
    format!("TypeError: {message}")
}

/// `bytes.strip()`: ASCII whitespace.
fn strip_bytes(b: &[u8]) -> &[u8] {
    let space = |c: &u8| b" \t\n\r\x0b\x0c".contains(c);
    let start = b.iter().position(|c| !space(c)).unwrap_or(b.len());
    let end = b.iter().rposition(|c| !space(c)).map_or(start, |e| e + 1);
    &b[start..end]
}

fn bytes_of(value: &Value) -> Option<Vec<u8>> {
    let items = value.as_object()?.get("$bytes")?.as_array()?;
    items
        .iter()
        .map(|b| b.as_u64().and_then(|b| u8::try_from(b).ok()))
        .collect()
}

/// Harness export: `KdService._normalize_phone(phone)` (`kd_service.py:251`).
pub fn normalize_phone(phone: serde_json::Value) -> Result<serde_json::Value, String> {
    if !py_value::bridge::truthy(&phone) {
        return Err(format!("ValueError: {}", api::BAD_PHONE));
    }
    match &phone {
        Value::String(s) => api::normalize_phone(s)
            .map(Value::String)
            .map_err(|e| e.to_string()),
        other => match py_args::type_name(other) {
            "bytes" | "bytearray" => Err(type_error(
                "cannot use a string pattern on a bytes-like object".into(),
            )),
            name => Err(type_error(format!(
                "expected string or bytes-like object, got '{name}'"
            ))),
        },
    }
}

/// Harness export: `KdService._normalize_recaptcha_token(value)` (`kd_service.py:222`).
pub fn normalize_recaptcha_token(value: serde_json::Value) -> Result<serde_json::Value, String> {
    if let Value::String(s) = &value {
        return api::normalize_recaptcha_token(s)
            .map(Value::String)
            .map_err(|e| e.to_string());
    }
    if let Some(b) = bytes_of(&value) {
        let stripped = strip_bytes(&b);
        if stripped.is_empty() {
            return Ok(json!({ "$bytes": [] }));
        }
        if stripped.len() > 16384 {
            return Err(format!("ValueError: {}", api::BAD_CAPTCHA));
        }
        return Err(type_error(
            "cannot use a string pattern on a bytes-like object".into(),
        ));
    }
    let name = py_args::type_name(&value);
    Err(format!(
        "AttributeError: '{name}' object has no attribute 'strip'"
    ))
}

/// Harness export: run `steps` on one service (`record-env/kd_service_twin.py` documents them).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&steps)
}
