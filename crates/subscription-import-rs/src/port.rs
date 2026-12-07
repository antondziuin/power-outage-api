//! The Rust port of `app/subscription_import.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::SubscriptionImporter`] over db-rs's `Database` and
//! client-db-rs's `ClientStore`, and the pydantic models in [`api::model`]. The only binding is
//! the harness export `script`, which drives [`api::SubscriptionImporter`] as
//! `record-env/subscription_import_twin.py` drives the original class: it is client-db-rs's
//! script with the importer added (harness/script.rs, outside `src/`).
#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/script.rs"]
mod harness;

/// Harness export: run `steps` on fresh databases (`record-env/subscription_import_twin.py`
/// documents them).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    notifications_rs::port::harness::script(&steps, Some(&harness::Importers))
}
