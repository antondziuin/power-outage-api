//! The Rust port of `app/poller.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::Poller`] over the [`api::PollDb`] and [`api::PollEnv`]
//! traits, fetchers-rs's `Fetcher` and adapters-rs's `ProviderAdapter`, and
//! [`api::snapshot_metrics`]. The class `Poller` and the exception `SuspiciousData` stay in
//! Python; the harness export `script` drives the original and the port over the same fakes
//! (its Python twin is `record-env/poller_twin.py`, its Rust driver `harness/`).

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/mod.rs"]
mod harness;

/// Port of `snapshot_metrics` (`poller.py:34`), for any Python values.
pub fn snapshot_metrics(
    preset: serde_json::Value,
    fact: serde_json::Value,
    streets: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::snapshot_metrics(&preset, &fact, &streets)
}

/// Harness export: a `Poller` over fakes, driven by `spec`.
pub fn script(spec: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&spec)
}
