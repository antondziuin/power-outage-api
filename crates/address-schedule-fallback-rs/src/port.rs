//! The Rust port of `address_schedule_fallback.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: `confirmed_groups`, `reference_buildings` and
//! `reference_schedule` over rusqlite (the clock as a parameter), the regional memo shared
//! between houses, and the two fingerprints. The top-level functions are the wrappers the Python
//! bindings are generated from: the three bridged exports, and the harness export `script`
//! (Python twin `record-env/address_schedule_fallback_twin.py`, Rust driver `harness/`), which
//! drives `reference_buildings` and `reference_schedule` on an in-memory database, since a
//! `sqlite3.Connection`, a settings object and a datetime cannot cross the bindings.

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/mod.rs"]
mod harness;
mod pinned;

/// Port of `confirmed_groups` (`address_schedule_fallback.py:14`).
pub fn confirmed_groups(state: serde_json::Value) -> Result<bool, String> {
    harness::confirmed_groups(&state)
}

/// Port of `reference_fingerprint` (`address_schedule_fallback.py:102`).
pub fn reference_fingerprint(reference: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::reference_fingerprint(&reference)
}

/// Port of `reference_content_fingerprint` (`address_schedule_fallback.py:111`).
pub fn reference_content_fingerprint(
    reference: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::reference_content_fingerprint(&reference)
}

/// Harness export: `script(steps)`, `reference_buildings` and `reference_schedule` on one
/// in-memory database (record-env/address_schedule_fallback_twin.py documents the steps).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    clocked::script(&steps, pinned::now_secs())
}

/// The wrappers that read the clock, with the clock as an argument (tests/cases.rs passes the
/// recording's pinned one).
pub mod clocked {
    /// [`super::script`] with `utcnow()` at `now_secs`.
    pub fn script(steps: &serde_json::Value, now_secs: f64) -> Result<serde_json::Value, String> {
        super::harness::script::run(steps, now_secs)
    }
}
