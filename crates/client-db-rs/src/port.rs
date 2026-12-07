//! The Rust port of `app/client_db.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::ClientStore`] over db-rs's `Database`, with the
//! notifications-rs store it owns. The only binding is the harness export `script`, which
//! drives [`api::ClientStore`] as `record-env/client_db_twin.py` drives the original class: it
//! is notifications-rs's script with the ClientStore added (harness/script.rs, outside `src/`).
#![forbid(unsafe_code)]

pub mod api;
/// The Rust twin of the script's ClientStore; subscription-import-rs extends it.
#[doc(hidden)]
#[path = "../harness/script.rs"]
pub mod harness;

/// Harness export: run `steps` on fresh databases (`record-env/client_db_twin.py` and
/// notifications-rs's `record-env/notifications_twin.py` document them).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    notifications_rs::port::harness::script(&steps, Some(&harness::Clients))
}
