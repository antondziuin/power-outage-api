//! The Rust port of `address_model.py`.
//!
//! The Rust API is [`api`] (GLOSSARY: `AddressState`). The support crates hold the Python
//! semantics it needs: `py-ops` (`==`, `x[key]`, `x.get`, iteration, dict keys on JSON values),
//! `py-datetime`, `py-html` and `py-case` (the `datetime`, `html.parser` and `str.lower` calls). The top-level functions are the plain wrappers the Python bindings in `lib.rs`
//! are generated from: every top-level `pub fn` here becomes a Python function. They take and
//! return JSON values the way the bindings pass Python objects, read the clock through
//! [`pinned`] (fixed while rust-anything records and diffs) and give errors as "Class: message".
//!
//! Kept in Python by the bridge (`rust-anything.json`, `js_only`): the class
//! `AddressUnavailable`, raised by the bindings from `src/exceptions.rs`.

#![forbid(unsafe_code)]

pub mod api;
mod pinned;

use std::borrow::Cow;

use jiff::Timestamp;
use py_value::bridge::{deeper_than, from_bridge, to_bridge};
use py_value::{PyError, PyValue};
use serde_json::Value;

/// Results nested this deep cannot cross the bindings or the recorder (unit playbook, "Deep
/// values"); the original's `deepcopy` stops there too.
const MAX_BRIDGE_DEPTH: usize = 1000;

fn arg(value: &Value) -> Result<PyValue, String> {
    from_bridge(value)
        .map_err(|class| format!("TypeError: a {class} argument is not supported by the port"))
}

fn out(value: &PyValue) -> Result<Value, String> {
    match deeper_than(value, MAX_BRIDGE_DEPTH) {
        true => Err("RecursionError: maximum recursion depth exceeded".to_string()),
        false => Ok(to_bridge(value)),
    }
}

fn text(error: PyError) -> String {
    error.to_string()
}

/// The clock: rust-anything's pinned clock while it records and diffs, else the system clock.
fn now() -> Timestamp {
    let us = (pinned::now_secs() * 1e6).round() as i64;
    Timestamp::from_microsecond(us).unwrap_or(Timestamp::UNIX_EPOCH)
}

/// An object argument as the recorder gives it (`{"$object": class, "attrs": {...}}`): its
/// attributes, which `getattr` reads.
fn attrs(value: &Value) -> &Value {
    match value {
        Value::Object(map) if map.contains_key("$object") => map.get("attrs").unwrap_or(value),
        _ => value,
    }
}

/// Port of `current_schedule_state` (`address_model.py:220`).
///
/// `at` defaults to `None` in the source.
pub fn current_schedule_state(
    state: Option<serde_json::Value>,
    at: Option<serde_json::Value>,
) -> Result<Option<serde_json::Value>, String> {
    clocked::current_schedule_state(state, at, now())
}

/// Port of `normalize_building` (`address_model.py:265`).
///
/// `regional_snapshot` defaults to `None` in the source.
///
/// `source_id` defaults to `""` in the source.
///
/// `settlement` defaults to `""` in the source.
///
/// `street` defaults to `""` in the source.
///
/// `checked_at` defaults to `None` in the source.
pub fn normalize_building(
    response: serde_json::Value,
    building: serde_json::Value,
    regional_snapshot: Option<serde_json::Value>,
    source_id: Option<serde_json::Value>,
    settlement: Option<serde_json::Value>,
    street: Option<serde_json::Value>,
    checked_at: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let keywords = [regional_snapshot, source_id, settlement, street, checked_at];
    clocked::normalize_building(response, building, keywords, now())
}

/// The wrappers with the clock as a parameter, for tests/cases.rs (`cargo test` runs without the
/// recorder's pinned clock).
pub mod clocked {
    use super::*;

    pub fn current_schedule_state(
        state: Option<Value>,
        at: Option<Value>,
        now: Timestamp,
    ) -> Result<Option<Value>, String> {
        let Some(state) = state else {
            return Ok(None);
        };
        let (state, at) = (
            arg(&state)?,
            at.as_ref().map(arg).transpose()?.unwrap_or(PyValue::Null),
        );
        match api::current_schedule_state(&state, &api::At::Value(&at), now).map_err(text)? {
            PyValue::Null => Ok(None),
            result => out(&result).map(Some),
        }
    }

    /// `keywords`: regional_snapshot, source_id, settlement, street, checked_at.
    pub fn normalize_building(
        response: Value,
        building: Value,
        keywords: [Option<Value>; 5],
        now: Timestamp,
    ) -> Result<Value, String> {
        let [regional, source_id, settlement, street, checked_at] = keywords;
        let optional = |value: Option<&Value>| value.map(arg).transpose();
        let regional = optional(regional.as_ref().map(attrs))?.unwrap_or(PyValue::Null);
        let checked_at = optional(checked_at.as_ref())?.unwrap_or(PyValue::Null);
        let mut query = api::Query {
            regional_snapshot: api::Regional::of(&regional),
            checked_at: api::At::Value(&checked_at),
            ..api::Query::default()
        };
        for (field, value) in [
            (&mut query.source_id, source_id),
            (&mut query.settlement, settlement),
            (&mut query.street, street),
        ] {
            if let Some(value) = optional(value.as_ref())? {
                *field = Cow::Owned(value);
            }
        }
        let state = api::normalize_building(&arg(&response)?, &arg(&building)?, &query, now)
            .map_err(text)?;
        out(&state)
    }
}

/// Port of `detect_address_events` (`address_model.py:423`).
pub fn detect_address_events(
    old_state: Option<serde_json::Value>,
    new_state: serde_json::Value,
) -> Result<Vec<serde_json::Value>, String> {
    let old_state = old_state
        .as_ref()
        .map(arg)
        .transpose()?
        .unwrap_or(PyValue::Null);
    let events = api::detect_address_events(&old_state, &arg(&new_state)?).map_err(text)?;
    events.iter().map(out).collect()
}
