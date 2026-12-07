//! The harness exports' bodies (the Python twin is original/bot_store_seam.py). Not counted by
//! gate's size check.

pub mod compat;
pub mod script;

use crate::port::api::{self, Catalog, PyError, PyValue};
use py_value::bridge::{to_bridge, truthy};
use rusqlite::types::{Value as Cell, ValueRef};
use serde_json::Value;

/// A malformed case or step (the twins' `TypeError("malformed ...")`).
#[derive(Debug)]
pub struct Malformed;

/// The script's clock, for tests/cases.rs (which cannot set the pinning variables).
pub mod clocked {
    /// The UTC instant `secs` after the epoch (pinned.json's clock while recording).
    pub fn at(secs: f64) -> jiff::Timestamp {
        jiff::Timestamp::from_microsecond((secs * 1e6).round() as i64)
            .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
    }

    /// `script(case)` at `now`.
    pub fn script(
        case: &serde_json::Value,
        now: jiff::Timestamp,
    ) -> Result<serde_json::Value, String> {
        super::script::run(case, now)
    }
}

/// "Class: message" of a Python exception.
pub fn error_text(e: &PyError) -> String {
    format!("{}: {}", e.class, e.message)
}

/// A recorded argument as the SQL value the original binds; `{"$blob": hex}` is `bytes`.
pub fn sql_value(value: &Value) -> Result<Cell, Malformed> {
    Ok(match value {
        Value::Null => Cell::Null,
        Value::Bool(b) => Cell::Integer(i64::from(*b)),
        Value::Number(n) if n.is_i64() => Cell::Integer(n.as_i64().ok_or(Malformed)?),
        Value::Number(n) if n.is_u64() => return Err(Malformed),
        Value::Number(n) => Cell::Real(n.as_f64().ok_or(Malformed)?),
        Value::String(s) => Cell::Text(s.clone()),
        Value::Object(map) => {
            let hex = map
                .get("$blob")
                .and_then(Value::as_str)
                .filter(|_| map.len() == 1)
                .ok_or(Malformed)?;
            Cell::Blob(blob(hex)?)
        }
        Value::Array(_) => return Err(Malformed),
    })
}

fn blob(hex: &str) -> Result<Vec<u8>, Malformed> {
    if !hex.len().is_multiple_of(2) || !hex.is_ascii() {
        return Err(Malformed);
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).map_err(|_| Malformed))
        .collect()
}

/// A value `sqlite3` read, as the twins write it (`bytes` as `{"$hex": ...}`).
pub fn cell_json(value: &Cell) -> Value {
    match value {
        Cell::Null => Value::Null,
        Cell::Integer(i) => Value::from(*i),
        Cell::Real(x) => to_bridge(&PyValue::Float(*x)),
        Cell::Text(t) => Value::String(t.clone()),
        Cell::Blob(b) => {
            let hex: String = b.iter().map(|byte| format!("{byte:02x}")).collect();
            serde_json::json!({ "$hex": hex })
        }
    }
}

/// `{city: sorted(names)}` of a catalogue, cities sorted.
pub fn catalog_json(catalog: &Catalog) -> Value {
    Value::Object(
        catalog
            .iter()
            .map(|(city, names)| {
                (
                    city.clone(),
                    Value::from(names.iter().cloned().collect::<Vec<_>>()),
                )
            })
            .collect(),
    )
}

/// `decode_catalog(data, kyiv)`: `_decode_catalog` with its frozensets as sorted lists.
pub fn decode_catalog(data: &Value, kyiv: &Value) -> Result<Option<Value>, String> {
    let owned;
    let value = match data {
        Value::Object(map) if map.contains_key("$bytes") => {
            let bytes: Vec<u8> = map["$bytes"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|b| b.as_u64().and_then(|b| u8::try_from(b).ok()))
                        .collect()
                })
                .unwrap_or_default();
            owned = Cell::Blob(bytes);
            ValueRef::from(&owned)
        }
        Value::String(s) => ValueRef::Text(s.as_bytes()),
        Value::Null => ValueRef::Null,
        Value::Number(n) if n.is_i64() => ValueRef::Integer(n.as_i64().unwrap_or_default()),
        Value::Number(n) if n.is_f64() => ValueRef::Real(n.as_f64().unwrap_or_default()),
        other => {
            let name = py_args::type_name(other);
            return Err(format!(
                "TypeError: the JSON object must be str, bytes or bytearray, not {name}"
            ));
        }
    };
    let catalog = api::decode_catalog(value, truthy(kyiv)).map_err(|e| error_text(&e))?;
    Ok(catalog.as_ref().map(catalog_json))
}
