//! The Rust port of `address_state_view.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: `expired_check`, `freshness_metadata` and
//! `saved_address_state` over rusqlite, with the clock as a parameter. The top-level functions
//! are the wrappers the Python bindings are generated from: the two bridged exports, and the
//! harness export `script` (Python twin `record-env/address_state_view_twin.py`, Rust driver
//! `harness/`), which drives `saved_address_state` on an in-memory database, since a
//! `sqlite3.Connection`, a row and a settings object cannot cross the bindings.

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/mod.rs"]
mod harness;
mod pinned;

fn now() -> jiff::Timestamp {
    clocked::at(pinned::now_secs())
}

/// Port of `expired_check` (`address_state_view.py:10`).
pub fn expired_check(
    checked_at: serde_json::Value,
    maximum_age: serde_json::Value,
) -> Result<bool, String> {
    Ok(harness::expired_check(&checked_at, &maximum_age, now()))
}

/// Port of `freshness_metadata` (`address_state_view.py:22`).
///
/// `is_stale` defaults to `False`, `availability` to `"available"` and `maximum_age` to `600`
/// in the source. The package's wrapper passes those defaults for omitted arguments
/// (patch_bindings.py), so `None` here is a Python `None`.
pub fn freshness_metadata(
    state: serde_json::Value,
    last_checked_at: serde_json::Value,
    is_stale: Option<serde_json::Value>,
    availability: Option<serde_json::Value>,
    maximum_age: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let keywords = [is_stale, availability, maximum_age];
    Ok(harness::freshness_metadata(
        &state,
        &last_checked_at,
        keywords,
        now(),
    ))
}

/// Harness export: `script(steps)`, `saved_address_state` on one in-memory database
/// (record-env/address_state_view_twin.py documents the steps).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script::run(&steps, now())
}

/// `DictRow`: a `dict` subscription row (client_api), for [`api::saved_address_state`].
pub use harness::{DictRow, clocked};
