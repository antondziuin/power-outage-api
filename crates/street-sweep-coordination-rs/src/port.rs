//! The Rust port of `street_sweep_coordination.py`.
//!
//! The Rust API is [`api`]. The only export, the class `StreetSweepCoordination`, stays in
//! Python (`rust-anything.json`, `js_only`): its port, `api::StreetSweepCoordination`, runs over
//! db-rs's `Database`. The harness export `script` proves it: its Python twin is
//! record-env/street_sweep_coordination_twin.py, its Rust twin harness/script.rs.

#![forbid(unsafe_code)]

pub mod api;
pub mod sql;
#[path = "../harness/script.rs"]
mod twin;

/// Harness export `script` (record-env/street_sweep_coordination_twin.py).
pub fn script(case: serde_json::Value) -> Result<serde_json::Value, String> {
    twin::script(&case)
}
