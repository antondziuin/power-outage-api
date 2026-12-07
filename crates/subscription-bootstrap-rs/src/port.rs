//! The Rust port of `app/subscription_bootstrap.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::SubscriptionBootstrap`] over subscription-import-rs's
//! `SubscriptionImporter`, and the pydantic models in [`api::model`]. The only binding is the
//! harness export `script`, which drives [`api::SubscriptionBootstrap`] as
//! `record-env/subscription_bootstrap_twin.py` drives the original class: it is client-db-rs's
//! script with the bootstrap added (harness/script.rs, outside `src/`).
#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/script.rs"]
mod harness;

/// Harness export: run `steps` on fresh databases (`record-env/subscription_bootstrap_twin.py`
/// documents them).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    notifications_rs::port::harness::script(&steps, Some(&harness::Bootstraps))
}
