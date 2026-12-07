//! The wrappers' bodies: the bindings' argument encoding turned into the typed API's arguments,
//! and the harness export `script` (its Python twin is record-env/address_state_view_twin.py).

pub mod script;

use crate::port::api::{self, Fields, PyError, PyValue};
use py_value::bridge::{from_bridge, truthy};
use rusqlite::types::Value as Cell;
use serde_json::{Value, json};

/// `dict(row)`: the columns by exact name (the last of a repeated name wins), `KeyError`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DictRow(pub Vec<(String, Cell)>);

impl Fields for DictRow {
    fn field(&self, name: &str) -> Result<&Cell, PyError> {
        let found = self.0.iter().rev().find(|(column, _)| column == name);
        let error = || PyError::new("KeyError", py_text::repr(name));
        found.map(|(_, value)| value).ok_or_else(error)
    }
}

/// A number argument as a Python value; anything else (`None`, a str, a tuple, ...) stands as
/// `None`, which the API treats as "not a number".
fn number(value: &Value) -> PyValue {
    from_bridge(value).unwrap_or(PyValue::Null)
}

/// `expired_check(checked_at, maximum_age)`.
pub fn expired_check(checked_at: &Value, maximum_age: &Value, now: jiff::Timestamp) -> bool {
    api::expired_check(checked_at.as_str(), &number(maximum_age), now)
}

/// `freshness_metadata(state, last_checked_at, is_stale=..., availability=..., maximum_age=...)`;
/// `keywords` holds the three keyword arguments as given, `None` for a Python `None` (the
/// package's wrapper passes the original's defaults for omitted ones, patch_bindings.py).
pub fn freshness_metadata(
    state: &Value,
    last_checked_at: &Value,
    keywords: [Option<Value>; 3],
    now: jiff::Timestamp,
) -> Value {
    let [is_stale, availability, maximum_age] = keywords;
    let availability = availability.unwrap_or(Value::Null);
    let fresh = api::freshness_metadata(
        !state.is_null(),
        last_checked_at.as_str(),
        is_stale.as_ref().is_some_and(truthy),
        availability.as_str() == Some("available"),
        &maximum_age.as_ref().map_or(PyValue::Null, number),
        now,
    );
    freshness_json(fresh, availability)
}

/// The original's dict of a [`api::Freshness`] with the caller's availability.
pub fn freshness_json(fresh: api::Freshness, availability: Value) -> Value {
    let status = fresh.data_status;
    json!({
        "is_stale": fresh.is_stale,
        "availability": fresh.replaced.map_or(availability, Value::from),
        "data_status": {"status": status.as_str(), "message": status.message()},
    })
}

/// The wrappers with the clock as an argument (tests/cases.rs passes the recording's pinned one).
pub mod clocked {
    pub use super::script::run as script;
    pub use super::{expired_check, freshness_metadata};

    /// `datetime.now(timezone.utc)` at `secs` seconds after the epoch, to the microsecond.
    pub fn at(secs: f64) -> jiff::Timestamp {
        let us = (secs * 1e6).round() as i64;
        jiff::Timestamp::from_microsecond(us).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
    }
}
