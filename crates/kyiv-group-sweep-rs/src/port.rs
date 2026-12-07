//! The Rust port of `app/kyiv_group_sweep.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::KyivGroupSweep`] over db-rs's `Database` and the
//! [`api::GroupSweepManager`] and [`api::GroupLookup`] traits. The only export of the original is
//! a class over the address service and asyncio, which stays in Python; the only binding is the
//! harness export `script`, which drives the API as `record-env/kyiv_group_sweep_twin.py` drives
//! the original (its driver is harness/script.rs, outside `src/`).

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/script.rs"]
mod harness;

/// Harness export: run a scripted case on a fresh database with a fake address service
/// (`record-env/kyiv_group_sweep_twin.py` documents it).
pub fn script(case: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&case)
}
