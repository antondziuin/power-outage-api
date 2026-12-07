//! The Rust port of `app/kd_db.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::KdStore`] and the module's constants. The original's
//! only export is the class `KdStore`, which the bindings cannot carry, so it stays in Python
//! (`rust-anything.json`). The bindings in `lib.rs` are generated from the harness export
//! `script`, which drives [`api::KdStore`] as `record-env/kd_db_twin.py` drives the original
//! class (its driver is harness/script.rs, outside `src/`).
#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/script.rs"]
mod harness;
/// The script driver kd-db-rs and yasno-db-rs share (test scaffolding in `harness/twin.rs`).
#[path = "../harness/twin.rs"]
pub mod twin;

/// The deepest value a wrapper hands back to Python (playbook section 5, "Deep values").
pub const MAX_BRIDGE_DEPTH: usize = twin::MAX_BRIDGE_DEPTH;

/// Harness export: run `steps` on fresh stores (`record-env/kd_db_twin.py` documents them).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&steps)
}
