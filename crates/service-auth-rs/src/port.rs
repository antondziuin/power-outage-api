//! The Rust port of `app/service_auth.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::ServiceAuth`] over db-rs's `Database`. The bindings
//! are the original's validators `_name`, `_scopes`, `_sources` and `_watch_limit`, and the
//! harness export `script`, which drives [`api::ServiceAuth`] as `record-env/service_auth_twin.py`
//! drives the original class: notifications-rs's script with the ServiceAuth added
//! (harness/script.rs, outside `src/`).
#![forbid(unsafe_code)]

pub mod api;
/// The Rust twin of the script's ServiceAuth, and the bindings' argument conversion.
#[doc(hidden)]
#[path = "../harness/script.rs"]
pub mod harness;

/// `_name(value)`.
pub fn _name(value: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::validate(&value, |v| api::name(v).map(serde_json::Value::from))
}

/// `_scopes(values)`.
pub fn _scopes(values: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::validate(&values, |v| api::scopes(v).map(serde_json::Value::from))
}

/// `_sources(values)`.
pub fn _sources(values: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::validate(&values, |v| api::sources(v).map(serde_json::Value::from))
}

/// `_watch_limit(value)`.
pub fn _watch_limit(value: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::validate(&value, |v| api::watch_limit(v).map(serde_json::Value::from))
}

/// Harness export: run `steps` on fresh databases (`record-env/service_auth_twin.py` and
/// notifications-rs's `record-env/notifications_twin.py` document them).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    notifications_rs::port::harness::script(&steps, Some(&harness::Auths))
}
