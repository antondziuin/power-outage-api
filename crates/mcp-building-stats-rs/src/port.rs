//! Rust port of `app/mcp_building_stats.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]. The exports of the original, `cached_building_stats` (it
//! takes an `McpReader` and a diagnostics callable) and the class `BuildingStatsUnavailable`,
//! cannot cross the bindings, so the bindings are harness exports
//! (record-env/mcp_building_stats_twin.py has their Python twins): `script` builds a power
//! database from SQL text and runs scans step by step (its driver is harness/script.rs, outside
//! `src/`), and `instant`, `groups` and `deferred_groups` expose the module's pure helpers.
#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/script.rs"]
mod harness;

/// Harness export: build the power `database`, run `steps` against one `McpReader`.
pub fn script(
    database: serde_json::Value,
    steps: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::script(&database, &steps)
}

/// Harness export of `_instant` (its `isoformat()`).
pub fn instant(value: serde_json::Value) -> Result<serde_json::Value, String> {
    Ok(harness::instant(&value))
}

/// Harness export of `_groups`.
pub fn groups(entry: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::groups(&entry)
}

/// Harness export of `_deferred_groups` (its ASCII text).
pub fn deferred_groups(entry: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::deferred_groups(&entry)
}
