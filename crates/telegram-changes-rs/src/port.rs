//! The Rust port of `app/telegram_changes.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]. Every function of the original takes a `sqlite3` connection, a
//! store object or a request, so none crosses the bindings; the only binding is the harness
//! export `script`, which drives [`api`] as `record-env/telegram_changes_twin.py` drives the
//! original (its driver is harness/script.rs, outside `src/`).
#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/script.rs"]
mod harness;

/// Harness export: run `steps` on a fresh database (`record-env/telegram_changes_twin.py`
/// documents them).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&steps)
}
