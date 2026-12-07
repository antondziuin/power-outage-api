//! The Rust port of `app/service.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::SourceService`] over tokio. The only binding is the
//! harness export `script`, which drives [`api::SourceService`] as `record-env/service_twin.py`
//! drives the original class (its driver is harness/script.rs, outside `src/`).
#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/script.rs"]
mod harness;

/// Harness export: run a case on a fresh database (`record-env/service_twin.py` documents it).
pub fn script(case: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&case)
}
