//! The Rust port of `manual_group_override.py`.
//!
//! The Rust API is [`api`]. `validate_request` is bridged as is. `cached_manual_group` (a
//! `sqlite3.Connection`) and `apply_override` (paths, files, the clock) stay in Python; the
//! harness exports `cached_manual_group_in` and `apply_override_in` prove their ports: their
//! Python twins are in record-env/manual_group_override_twin.py, their Rust twins in
//! harness/twin.rs.

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/twin.rs"]
mod twin;

/// Port of `validate_request` (`manual_group_override.py:58`): `((source_id, settlement,
/// street, building), group)`.
pub fn validate_request(request: serde_json::Value) -> Result<serde_json::Value, String> {
    // A value the bindings mark (tuple, set, bytes, non-str keys) is never the dict of str the
    // original accepts, wherever it is nested: the same refusal as `None`.
    let request = py_value::bridge::from_bridge(&request).unwrap_or(py_value::PyValue::Null);
    let (key, group) = api::validate_request(&request).map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "$tuple": [{ "$tuple": key }, group] }))
}

/// Harness export `cached_manual_group_in` (record-env/manual_group_override_twin.py).
pub fn cached_manual_group_in(case: serde_json::Value) -> Result<serde_json::Value, String> {
    twin::cached_manual_group_in(&case)
}

/// Harness export `apply_override_in` (record-env/manual_group_override_twin.py).
pub fn apply_override_in(case: serde_json::Value) -> Result<serde_json::Value, String> {
    twin::apply_override_in(&case)
}
