//! The Rust port of `app/schedule_fallback.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::parse_schedule`], [`api::fetch_payload`] over
//! http-client-rs's provider route, [`api::ScheduleFallbackCache`] over db-rs's `Database`, and
//! [`api::fetch_schedule`]. The bindings carry `parse_schedule` (its `now` is the clock: a
//! datetime cannot cross them) and the harness export `script`, which drives the API as
//! `record-env/schedule_fallback_twin.py` drives the original (its driver is harness/script.rs,
//! outside `src/`). [`clocked`] holds both with the clock given, for tests/cases.rs.

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/bindings.rs"]
mod bindings;
#[path = "../harness/script.rs"]
mod harness;
mod pinned;

/// The wrappers with the clock given (`pinned::now_secs()` in the bindings), for tests/cases.rs.
pub mod clocked {
    pub use super::bindings::{parse_schedule, script};
}

/// Port of `parse_schedule` (`schedule_fallback.py:110`).
///
/// `previous` defaults to `None` in the source.
///
/// `now` defaults to `None` in the source.
///
/// `maximum_age` defaults to `86400` in the source.
pub fn parse_schedule(
    payload: serde_json::Value,
    source_id: serde_json::Value,
    previous: Option<serde_json::Value>,
    now: Option<serde_json::Value>,
    maximum_age: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    bindings::parse_schedule(
        &payload,
        &source_id,
        previous.as_ref(),
        now.as_ref(),
        maximum_age.as_ref(),
        pinned::now_secs(),
    )
}

/// Harness export: run `steps` on fresh databases, a scripted HTTP transport and the script's
/// clock (`record-env/schedule_fallback_twin.py` documents them).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    bindings::script(&steps, pinned::now_secs())
}
