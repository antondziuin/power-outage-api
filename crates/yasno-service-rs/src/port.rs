//! The Rust port of `app/yasno_service.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::YasnoService`] over the [`api::Host`] and [`api::Api`]
//! traits. The original's only export is the class `YasnoService`, so the crate was built by
//! hand and the bindings carry four harness exports: `account_id`, `profile` and
//! `notification_settings` (the class's static methods, for the generated cases) and `script`,
//! which drives [`api::YasnoService`] as `record-env/yasno_service_twin.py` drives the original
//! class (their drivers are in harness/, outside `src/`).

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/exports.rs"]
mod exports;
#[path = "../harness/script.rs"]
mod harness;
mod pinned;

/// Harness export: `YasnoService._account_id(token)` (`yasno_service.py:148`), the tuple as a
/// list.
pub fn account_id(token: serde_json::Value) -> Result<serde_json::Value, String> {
    exports::account_id(&token)
}

/// Harness export: `YasnoService._profile(payload)` (`yasno_service.py:163`).
pub fn profile(payload: serde_json::Value) -> Result<serde_json::Value, String> {
    Ok(exports::profile(&payload))
}

/// Harness export: `YasnoService._notification_settings(result)` (`yasno_service.py:271`).
pub fn notification_settings(result: serde_json::Value) -> Result<serde_json::Value, String> {
    exports::notification_settings(&result)
}

/// Harness export: run `steps` on one service (`record-env/yasno_service_twin.py` documents them).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&steps)
}
