//! The Rust port of `app/group_lookup.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::KyivGroupLookup`] over db-rs's `Database` and the
//! [`api::LookupHttp`] trait, and [`api::cached_group`] over rusqlite. Every export of the
//! original stays in Python (a `sqlite3.Connection`, a class with an httpx transport, asyncio
//! and callables); the only binding is the harness export `script`, which drives the API as
//! `record-env/group_lookup_twin.py` drives the original (its driver is harness/script.rs,
//! outside `src/`).

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/script.rs"]
mod harness;

/// Harness export: run `steps` on fresh databases and a scripted proxy
/// (`record-env/group_lookup_twin.py` documents them).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&steps)
}
