//! The Rust port of `app/notifications.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::NotificationStore`] over db-rs's `Database`. The only
//! binding is the harness export `script`, which drives [`api::NotificationStore`] as
//! `record-env/notifications_twin.py` drives the original class (its driver is
//! harness/script.rs, outside `src/`; client-db-rs extends it with the ClientStore).
#![forbid(unsafe_code)]

pub mod api;
#[doc(hidden)]
#[path = "../harness/script.rs"]
pub mod harness;

/// Harness export: run `steps` on fresh databases (`record-env/notifications_twin.py`
/// documents them).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&steps, None)
}
