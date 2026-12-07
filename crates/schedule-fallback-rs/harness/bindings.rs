//! The Python-side argument handling of the wrappers in `src/port.rs`: what `parse_schedule` does
//! with each type the bindings pass (unhashable source ids, `maximum_age` of any type, a `now`
//! that cannot be a datetime), and the `Snapshot` as the recorder shows it. Outside `src/`, so
//! gate's size check does not count it (rust/notes/unit-playbook.md, section 3a).

use super::api::{self, FallbackSnapshot, When};
use py_value::PyValue;
use py_value::bridge::{deeper_than, from_bridge, to_bridge};
use serde_json::{Value, json};

/// Nesting the bindings hand to Python (scraper-rs, ADR-030).
const MAX_BRIDGE_DEPTH: usize = 1000;

/// What `now` is when `parse_schedule` reads it.
pub(crate) enum NowArg {
    Given(When),
    /// A time without a zone.
    Naive,
    /// A truthy value that is not a datetime, by its type name.
    Other(&'static str),
    Clock(f64),
}

/// `source_id not in FALLBACK_SOURCES` of any argument: the str looked up, an unhashable value's
/// `TypeError`, anything else absent.
fn source_of(value: &Value) -> Result<Option<&str>, String> {
    if let Value::String(s) = value {
        return Ok(Some(s));
    }
    let mut stack = vec![value.clone()];
    while let Some(v) = stack.pop() {
        match py_args::type_name(&v) {
            name @ ("list" | "dict" | "set") => {
                return Err(format!("TypeError: unhashable type: '{name}'"));
            }
            "tuple" => stack.extend(py_args::PyArg::of(&v).items()?),
            _ => {}
        }
    }
    Ok(None)
}

/// `maximum_age` as the checks of `parse_schedule` see it (omitted: 86400).
fn max_age_of(value: Option<&Value>) -> Result<f64, String> {
    let Some(value) = value.filter(|v| v.get("$undefined").is_none()) else {
        return Ok(86400.0);
    };
    match &from_bridge(value) {
        Ok(PyValue::Float(x)) => Ok(*x),
        Ok(PyValue::Int(py_value::PyInt::Small(i))) => Ok(*i as f64),
        Ok(PyValue::Int(py_value::PyInt::Big(text))) => match text.parse::<f64>() {
            Ok(x) if x.is_finite() => Ok(x),
            _ => Err("OverflowError: int too large to convert to float".into()),
        },
        // bool, and every other type: not a number to the isinstance check.
        _ => Ok(f64::NAN),
    }
}

/// `parse_schedule` with the arguments as the bindings pass them.
pub(crate) fn parse(
    payload: &Value,
    source_id: &Value,
    previous: Option<&Value>,
    now: NowArg,
    maximum_age: Option<&Value>,
) -> Result<FallbackSnapshot, String> {
    let source = source_of(source_id)?.unwrap_or("\0");
    if api::fallback_source(source).is_none() {
        return Err(api::schedule_error(api::NO_FALLBACK).to_string());
    }
    let max_age = max_age_of(maximum_age)?;
    api::check_arguments(source, max_age).map_err(|e| e.to_string())?;
    let now = match now {
        NowArg::Given(when) => when,
        NowArg::Clock(secs) => When::from_timestamp(secs).map_err(|e| e.to_string())?,
        NowArg::Naive => return Err("ValueError: now має містити часовий пояс".into()),
        NowArg::Other(name) => {
            return Err(format!(
                "AttributeError: '{name}' object has no attribute 'tzinfo'"
            ));
        }
    };
    // A value the decoder never builds (a tuple, bytes, a set) is not a dict here.
    let payload = from_bridge(payload).unwrap_or(PyValue::Null);
    let previous = previous.map(|p| from_bridge(p).unwrap_or(PyValue::Null));
    api::parse_schedule(&payload, source, previous.as_ref(), Some(now), max_age)
        .map_err(|e| e.to_string())
}

/// The fields of the `Snapshot` the original returns (`fetched_at` given by the caller).
pub(crate) fn snapshot_attrs(snap: &FallbackSnapshot, fetched_at: Value) -> Result<Value, String> {
    let dicts = [&snap.preset, &snap.fact];
    let deep = [&snap.messages, &snap.flags, &snap.current_week_day_index]
        .iter()
        .any(|v| deeper_than(v, MAX_BRIDGE_DEPTH))
        || dicts
            .iter()
            .flat_map(|d| d.values())
            .any(|v| deeper_than(v, MAX_BRIDGE_DEPTH - 1));
    if deep {
        return Err("RecursionError: maximum recursion depth exceeded".into());
    }
    let dict = |map: &indexmap::IndexMap<String, PyValue>| to_bridge(&PyValue::Dict(map.clone()));
    Ok(json!({
        "fetched_at": fetched_at,
        "streets": [],
        "preset": dict(&snap.preset),
        "fact": dict(&snap.fact),
        "messages": to_bridge(&snap.messages),
        "flags": to_bridge(&snap.flags),
        "current_week_day_index": to_bridge(&snap.current_week_day_index),
        "source_update": snap.source_update,
        "address_catalog": null,
    }))
}

/// `parse_schedule(...)` at `now_secs` when `now` is omitted or falsy.
pub fn parse_schedule(
    payload: &Value,
    source_id: &Value,
    previous: Option<&Value>,
    now: Option<&Value>,
    maximum_age: Option<&Value>,
    now_secs: f64,
) -> Result<Value, String> {
    let now = match now {
        Some(v) if py_value::bridge::truthy(v) => NowArg::Other(py_args::type_name(v)),
        _ => NowArg::Clock(now_secs),
    };
    let snap = parse(payload, source_id, previous, now, maximum_age)?;
    let attrs = snapshot_attrs(&snap, json!({"$repr": "datetime"}))?;
    Ok(json!({"$object": "Snapshot", "attrs": attrs}))
}

/// `script(steps)` with `time.time` of the process-wide cache at `now_secs`.
pub fn script(steps: &Value, now_secs: f64) -> Result<Value, String> {
    super::harness::script(steps, now_secs)
}
