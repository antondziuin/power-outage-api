//! The Rust port of `street_sweep.py`.
//!
//! The Rust API is [`api`] (with [`store`]). The original's exports, the classes `StreetSweep`,
//! `StreetSweepStore` and the two exceptions, stay in Python (`rust-anything.json`, `js_only`):
//! `api::StreetSweep` runs over the `api::SweepManager` trait and db-rs's `Database`. The
//! harness export `script` proves it: its Python twin is record-env/street_sweep_twin.py, its
//! Rust twin harness/script.rs.

#![forbid(unsafe_code)]

pub mod api;
pub mod sql;
pub mod store;
pub mod time;
#[path = "../harness/script.rs"]
mod twin;

/// Harness export `script` (record-env/street_sweep_twin.py).
pub fn script(case: serde_json::Value) -> Result<serde_json::Value, String> {
    twin::script(&case)
}
