//! The Rust port of `app/db.py` (rust/notes/unit-playbook.md, ADR-026).
//!
//! The typed Rust API is [`api`]: [`api::Database`] and the module's functions. The bindings
//! in `lib.rs` are generated from the top-level functions here: the wrappers of the bridged
//! functions `content_hash`, `unpack_json` and `entity_pattern`, and the harness export
//! `script`, which drives [`api::Database`] as `record-env/db_twin.py` drives the original
//! class (its driver is harness/script.rs, outside `src/`).
#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/script.rs"]
mod harness;

use py_value::bridge::{deeper_than, from_bridge, to_bridge};

/// The deepest value a wrapper hands back to Python (playbook section 5, "Deep values").
pub const MAX_BRIDGE_DEPTH: usize = 1000;

/// The Python type name of an argument the bindings pass.
fn type_name(value: &serde_json::Value) -> &str {
    use serde_json::Value;
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(map) => match map.keys().next().map(String::as_str) {
            Some("$int") if map.len() == 1 => "int",
            Some("$num" | "$float") if map.len() == 1 => "float",
            Some(marker @ ("$tuple" | "$set" | "$bytes")) if map.len() == 1 => &marker[1..],
            _ => "dict",
        },
    }
}

/// Port of `content_hash` (`db.py:126`).
pub fn content_hash(payload: serde_json::Value) -> Result<String, String> {
    let value = from_bridge(&payload)
        .map_err(|t| format!("TypeError: Object of type {t} is not JSON serializable"))?;
    Ok(api::content_hash(&value))
}

/// Port of `unpack_json` (`db.py:138`): `bytes` arrive as `{"$bytes": [...]}`.
pub fn unpack_json(value: serde_json::Value) -> Result<serde_json::Value, String> {
    use rusqlite::types::Value;
    let stored = match &value {
        serde_json::Value::String(text) => Value::Text(text.clone()),
        serde_json::Value::Object(map) if type_name(&value) == "bytes" => {
            let bytes = map.get("$bytes").and_then(|b| b.as_array());
            let bytes = bytes.into_iter().flatten();
            Value::Blob(bytes.filter_map(|b| b.as_u64()).map(|b| b as u8).collect())
        }
        other => {
            let message = "the JSON object must be str, bytes or bytearray, not";
            return Err(format!("TypeError: {message} {}", type_name(other)));
        }
    };
    let out = api::unpack_json((&stored).into()).map_err(|e| e.to_string())?;
    if deeper_than(&out, MAX_BRIDGE_DEPTH) {
        return Err("RecursionError: maximum recursion depth exceeded".to_string());
    }
    Ok(to_bridge(&out))
}

/// Port of `entity_pattern` (`db.py:260`).
pub fn entity_pattern(section: String, group: String) -> Result<String, String> {
    Ok(api::entity_pattern(&section, &group))
}

/// Harness export: run `steps` on fresh databases (`record-env/db_twin.py` documents them).
pub fn script(steps: serde_json::Value) -> Result<serde_json::Value, String> {
    harness::script(&steps)
}
