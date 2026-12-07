//! The Rust port of `app/integration_db.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::IntegrationStore`] over db-rs's `Database`. The only
//! binding is the harness export `script`, which drives [`api::IntegrationStore`] as
//! `record-env/integration_db_twin.py` drives the original class (its driver is
//! harness/script.rs, outside `src/`).
#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/script.rs"]
mod harness;

/// Harness export: run `steps` on fresh databases (`record-env/integration_db_twin.py`
/// documents them).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&steps)
}
