//! The Rust port of `scraper.py`.
//!
//! The Rust API is [`api`] (GLOSSARY: `Snapshot`, `Preset`, `Fact`); [`value`] holds the
//! ordered JSON value and the Python semantics it needs. The top-level functions are the plain
//! wrappers the Python bindings in `lib.rs` are generated from: every top-level `pub fn` here
//! becomes a Python function, so typed functions stay inside [`api`]. They take and return JSON
//! values the way the bindings pass Python objects, and return what the recorder makes of the
//! original's results: a `Snapshot` is `{"$object": "Snapshot", "attrs": {...}}` with its fields
//! in declaration order, a `datetime` is `{"$repr": "datetime"}`, a `ZoneInfo` `{"$repr":
//! "ZoneInfo"}`.
//!
//! Kept in Python by the bridge (`rust-anything.json`, `js_only`): the classes `ParseError` (in
//! `src/exceptions.rs` for the bindings) and `Snapshot` (ported as [`api::Snapshot`], its methods
//! proved by `tests/api.rs` against fixtures from the original).

#![forbid(unsafe_code)]

pub mod api;

use api::{PyInt, PyValue};
use serde_json::{Map, Number, Value, json};

/// A marker of the bindings (`{"$tuple": [...]}`, ...; see `js.rs`), with its inner value.
fn marker(value: &Value) -> Option<(&str, &Value)> {
    match value {
        Value::Object(map) if map.len() == 1 => map
            .iter()
            .next()
            .filter(|(k, _)| k.starts_with('$'))
            .map(|(k, v)| (k.as_str(), v)),
        _ => None,
    }
}

/// A Python argument as a [`PyValue`]; containers JSON cannot hold are refused (`TypeError`).
fn from_bridge(value: &Value) -> Result<PyValue, String> {
    Ok(match (value, marker(value)) {
        (_, Some(("$int", Value::String(text)))) => {
            PyValue::Int(py_value::int_from_str(text).map_err(|e| format!("TypeError: {e}"))?)
        }
        (_, Some(("$float", Value::String(text)))) => PyValue::Float(text.parse().unwrap_or(0.0)),
        (_, Some(("$num", Value::String(text)))) => PyValue::Float(match text.as_str() {
            "Infinity" => f64::INFINITY,
            "-Infinity" => f64::NEG_INFINITY,
            "-0" => -0.0,
            _ => f64::NAN,
        }),
        (_, Some((kind @ ("$tuple" | "$set" | "$bytes" | "$dict"), _))) => {
            return Err(format!(
                "TypeError: a {kind} argument is not supported by the port"
            ));
        }
        (Value::Null, _) => PyValue::Null,
        (Value::Bool(b), _) => PyValue::Bool(*b),
        (Value::Number(n), _) if n.is_f64() => PyValue::Float(n.as_f64().unwrap_or(f64::NAN)),
        (Value::Number(n), _) => PyValue::Int(match n.as_i64() {
            Some(i) => PyInt::Small(i),
            None => PyInt::Big(n.to_string()),
        }),
        (Value::String(s), _) => PyValue::Str(s.clone()),
        (Value::Array(items), _) => {
            PyValue::List(items.iter().map(from_bridge).collect::<Result<_, _>>()?)
        }
        (Value::Object(map), _) => PyValue::Dict(
            map.iter()
                .map(|(k, v)| Ok((k.clone(), from_bridge(v)?)))
                .collect::<Result<_, String>>()?,
        ),
    })
}

/// `bool(value)` of a Python argument, markers included.
fn bridge_truthy(value: &Value) -> bool {
    match marker(value) {
        Some(("$tuple" | "$set" | "$bytes" | "$dict", inner)) => {
            inner.as_array().is_some_and(|items| !items.is_empty())
        }
        _ => from_bridge(value).is_ok_and(|v| v.truthy()),
    }
}

/// A [`PyValue`] as the bindings return it to Python.
fn to_bridge(value: &PyValue) -> Value {
    match value {
        PyValue::Null => Value::Null,
        PyValue::Bool(b) => Value::Bool(*b),
        PyValue::Int(PyInt::Small(i)) => Value::from(*i),
        PyValue::Int(PyInt::Big(text)) => match text.parse::<u64>() {
            Ok(u) => Value::from(u),
            Err(_) => json!({ "$int": text }),
        },
        PyValue::Float(x) if x.is_nan() => json!({"$num": "NaN"}),
        PyValue::Float(x) if x.is_infinite() => {
            json!({"$num": if *x > 0.0 { "Infinity" } else { "-Infinity" }})
        }
        PyValue::Float(x) if *x == 0.0 && x.is_sign_negative() => json!({"$num": "-0"}),
        PyValue::Float(x) => Number::from_f64(*x).map_or(Value::Null, Value::Number),
        PyValue::Str(s) => Value::String(s.clone()),
        PyValue::List(items) => Value::Array(items.iter().map(to_bridge).collect()),
        PyValue::Dict(map) => Value::Object(dict_to_bridge(map)),
    }
}

fn dict_to_bridge(map: &indexmap::IndexMap<String, PyValue>) -> Map<String, Value> {
    map.iter().map(|(k, v)| (k.clone(), to_bridge(v))).collect()
}

/// Nesting the bindings hand to Python. Deeper values cannot reach Python through them: the
/// conversion in `lib.rs` recurses once per level on Python's stack. Python cannot use such a
/// value either: its recursion limit (1000) stops `repr`, `json.dumps` and the recorder first.
const MAX_BRIDGE_DEPTH: usize = 1000;

/// Whether `value` nests deeper than `limit` levels.
fn deeper_than(value: &PyValue, limit: usize) -> bool {
    match value {
        _ if limit == 0 => true,
        PyValue::List(items) => items.iter().any(|v| deeper_than(v, limit - 1)),
        PyValue::Dict(map) => map.values().any(|v| deeper_than(v, limit - 1)),
        _ => false,
    }
}

/// Port of `source_tz` (`scraper.py:20`): the zone, as the recorder shows a tzinfo.
pub fn source_tz() -> Result<serde_json::Value, String> {
    let zone = api::source_tz();
    let class = if zone.iana_name().is_some() {
        "ZoneInfo"
    } else {
        "timezone"
    };
    Ok(json!({ "$repr": class }))
}

/// Port of `parse` (`scraper.py:201`).
///
/// `fetched_at` defaults to `None` in the source.
///
/// `messages` defaults to `None` in the source.
pub fn parse(
    html: String,
    fetched_at: Option<serde_json::Value>,
    messages: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let messages = messages.as_ref().map(from_bridge).transpose()?;
    let snapshot = api::parse(&html, None, messages.as_ref()).map_err(|e| e.to_string())?;
    let fields = [&snapshot.messages, &snapshot.address_catalog];
    let dicts = [&snapshot.preset, &snapshot.fact];
    if fields.iter().any(|v| deeper_than(v, MAX_BRIDGE_DEPTH))
        || dicts
            .iter()
            .flat_map(|d| d.values())
            .any(|v| deeper_than(v, MAX_BRIDGE_DEPTH - 1))
    {
        return Err("RecursionError: maximum recursion depth exceeded".to_string());
    }
    // `fetched_at or datetime.now(timezone.utc)`: a given truthy value is kept as it is.
    let fetched_at = match fetched_at {
        Some(given) if bridge_truthy(&given) => given,
        _ => json!({"$repr": "datetime"}),
    };
    let streets: Vec<Value> = snapshot
        .streets
        .iter()
        .cloned()
        .map(Value::String)
        .collect();
    Ok(json!({
        "$object": "Snapshot",
        "attrs": {
            "fetched_at": fetched_at,
            "streets": streets,
            "preset": dict_to_bridge(&snapshot.preset),
            "fact": dict_to_bridge(&snapshot.fact),
            "messages": to_bridge(&snapshot.messages),
            "flags": dict_to_bridge(&snapshot.flags),
            "current_week_day_index": to_bridge(&snapshot.current_week_day_index),
            "source_update": to_bridge(&snapshot.source_update),
            "address_catalog": to_bridge(&snapshot.address_catalog),
        }
    }))
}
