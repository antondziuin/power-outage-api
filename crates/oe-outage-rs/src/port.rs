//! The Rust port of `app/oe_outage.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::parse_payload`], [`api::validate_snapshot`],
//! [`api::OeOutageAdapter`] and [`api::OeOutageFetcher`] (over fetchers-rs's `Fetcher` trait and
//! http-client-rs's provider route). Every export of the original stays in Python (a datetime
//! argument, two classes); the harness exports below drive them on plain data (their Python twin
//! is `record-env/oe_outage_twin.py`, their Rust driver `harness/`). tests/api.rs proves the
//! fetcher against fake servers on 127.0.0.1 (tests/fixtures, written by make_fixtures.py from
//! the original).

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/mod.rs"]
mod harness;

/// Harness export: the module's constants and class attributes.
pub fn constants() -> Result<serde_json::Value, String> {
    Ok(harness::constants())
}

/// Harness export: `_timestamp(value, name, local=local, reference=reference).isoformat()`.
pub fn timestamp_of(
    value: serde_json::Value,
    name: serde_json::Value,
    local: serde_json::Value,
    reference: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::timestamp_of(&value, &name, &local, &reference)
}

/// Harness export: `_day(value).isoformat()`.
pub fn day_of(value: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::day_of(&value)
}

/// Harness export: `vars(parse_payload(text, now=now, expected_region=expected_region))`.
pub fn parse_at(
    text: serde_json::Value,
    now: serde_json::Value,
    expected_region: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::parse_at(&text, &now, &expected_region)
}

/// Harness export: `OeOutageAdapter().validate_snapshot(snapshot, previous)`.
pub fn validate(
    snapshot: serde_json::Value,
    previous: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::validate(&snapshot, &previous)
}

/// Harness export: the `expected_region` `OeOutageAdapter.build_fetcher` sets.
pub fn region_of(source_url: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::region_of(&source_url)
}

/// Harness export: `OeOutageFetcher(settings, transport=MockTransport(...)).fetch(url)`,
/// observed.
pub fn fetch_script(spec: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::fetch_script(&spec)
}
