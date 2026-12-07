//! The Rust port of `app/yasno_db.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::YasnoStore`] and the module's constants. The
//! original's only export is the class `YasnoStore`, which the bindings cannot carry, so it
//! stays in Python (`rust-anything.json`). The bindings in `lib.rs` are generated from the
//! harness export `script`, which drives [`api::YasnoStore`] as `record-env/yasno_db_twin.py`
//! drives the original class (its driver is harness/script.rs, outside `src/`, over kd-db-rs's
//! shared `twin` driver).
#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/script.rs"]
mod harness;

/// Harness export: run `steps` on fresh stores (`record-env/yasno_db_twin.py` documents them).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&steps)
}
