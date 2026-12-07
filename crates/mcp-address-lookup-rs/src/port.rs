//! The Rust port of `mcp_address_lookup.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: `Lookup::{search_cached_addresses, resolve_cached_location,
//! cached_address_preview}` over an `McpReader`, with the clock as a parameter. The original's
//! lookups take an `McpReader` (and Source objects), so they are proved through the harness
//! export `script` (Python twin `record-env/mcp_address_lookup_twin.py`, Rust driver
//! `harness/script.rs`); `normalized_building` is bridged; the other harness exports expose the
//! module's private text helpers so the recorder's string cases reach the ported patterns.

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/script.rs"]
mod harness;
mod pinned;

/// The wrappers with the clock as a parameter, for tests/cases.rs (the wrappers read the pinned
/// clock of `diff`).
pub mod clocked {
    pub use super::harness::{at, script};
}

fn now() -> jiff::Timestamp {
    harness::at(pinned::now_secs())
}

/// Port of `normalized_building` (`mcp_address_lookup.py:124`).
pub fn normalized_building(value: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::normalized_building(&value)
}

/// Harness export: build the power `database`, run `steps` against one `McpReader`.
pub fn script(
    database: serde_json::Value,
    steps: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::script(&database, &steps, now())
}

/// Harness export of `_words`.
pub fn words(value: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::words(&value)
}

/// Harness export of `_clean_query` (`[text, sorted sources]`).
pub fn clean_query(value: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::clean_query(&value)
}

/// Harness export of `_HOUSE.search` (`[house, start, end]`).
pub fn house(value: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::house(&value)
}

/// Harness export of `_settlement`.
pub fn settlement(value: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::settlement(&value)
}

/// Harness export of `_street` (`[names, sorted types]`).
pub fn street(value: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::street(&value)
}

/// Harness export of `_partial_street`.
pub fn partial_street(
    query_name: serde_json::Value,
    street: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::partial_street(&query_name, &street)
}

/// Harness export of `_house_rank`.
pub fn house_rank(
    wanted: serde_json::Value,
    building: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::house_rank(&wanted, &building)
}

/// Harness export of `_building_order` (the number as text).
pub fn building_order(building: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::building_order(&building)
}

/// Harness export of `_public_state`.
pub fn public_state(
    state: serde_json::Value,
    key: serde_json::Value,
) -> Result<serde_json::Value, String> {
    harness::public_state(&state, &key)
}

/// Harness export of `SequenceMatcher(None, a, b).ratio()`.
pub fn ratio(a: serde_json::Value, b: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::ratio(&a, &b)
}
