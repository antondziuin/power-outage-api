//! The wrappers' bodies: the bindings' argument encoding turned into the typed API's arguments,
//! and the harness export `script` (its Python twin is record-env/address_schedule_fallback_twin.py).
//!
//! A plain JSON argument goes to [`crate::port::api`] as a `PyValue`. An argument holding a
//! tuple, set or bytes (which `PyValue` cannot carry) is handled here as Python handles those
//! types: tuples iterate and serialize like lists, sets and bytes are not JSON serializable,
//! bytes iterate as ints.

pub mod script;

use crate::port::api;
use py_args::{PyArg, type_name};
use py_value::bridge::{from_bridge, truthy};
use py_value::{PyError, PyValue};
use serde_json::{Map, Value};

fn text(e: PyError) -> String {
    format!("{}: {}", e.class, e.message)
}

/// The argument as a `PyValue`, or `None` when it holds a tuple, set, bytes or a dict with keys
/// that are not `str`.
fn plain(value: &Value) -> Option<PyValue> {
    from_bridge(value).ok()
}

fn present(value: &PyValue) -> Option<&PyValue> {
    (!matches!(value, PyValue::Null)).then_some(value)
}

fn dict_of(value: &Value) -> Option<&Map<String, Value>> {
    match PyArg::of(value) {
        PyArg::Dict(map) => Some(map),
        _ => None,
    }
}

fn no_get(value: &Value) -> String {
    format!(
        "AttributeError: '{}' object has no attribute 'get'",
        type_name(value)
    )
}

/// `confirmed_groups(state)`.
pub fn confirmed_groups(state: &Value) -> Result<bool, String> {
    if let Some(state) = plain(state) {
        return api::confirmed_groups(present(&state)).map_err(text);
    }
    if !truthy(state) {
        return Ok(false);
    }
    let map = dict_of(state).ok_or_else(|| no_get(state))?;
    let empty = Value::Array(Vec::new());
    for line in PyArg::of(map.get("lines").unwrap_or(&empty)).items()? {
        let line_map = dict_of(&line).ok_or_else(|| no_get(&line))?;
        if let Some(Value::String(group)) = line_map.get("group")
            && !py_text::strip(group).is_empty()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `json.dumps(value, sort_keys=True)` sees the value: a tuple as a list; a set or bytes raises
/// at the first such value in the encoder's order (dict keys sorted).
fn json_value(value: &Value) -> Result<PyValue, String> {
    match PyArg::of(value) {
        PyArg::Seq("list" | "tuple", items) => Ok(PyValue::List(
            items.iter().map(json_value).collect::<Result<_, _>>()?,
        )),
        PyArg::Seq(name, _) => Err(format!(
            "TypeError: Object of type {name} is not JSON serializable"
        )),
        PyArg::Pairs(_) => {
            Err("TypeError: a dict with keys that are not str is not supported by the port".into())
        }
        PyArg::Dict(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = py_ops::Dict::new();
            for key in keys {
                out.insert(key.clone(), json_value(&map[key])?);
            }
            Ok(PyValue::Dict(out))
        }
        _ => from_bridge(value)
            .map_err(|name| format!("TypeError: Object of type {name} is not JSON serializable")),
    }
}

/// `content_hash` of the fields, each converted as `json.dumps` meets it (sorted by name).
fn hash(fields: Vec<(&str, Result<PyValue, String>)>) -> Result<Value, String> {
    let mut sorted = fields;
    sorted.sort_by_key(|(name, _)| *name);
    let mut out = py_ops::Dict::new();
    for (name, value) in sorted {
        out.insert(name.to_string(), value?);
    }
    Ok(Value::String(db_rs::port::api::content_hash(
        &PyValue::Dict(out),
    )))
}

const FIELDS: [&str; 5] = [
    "status",
    "groups",
    "group_confirmed",
    "display_schedule",
    "lines",
];

/// `reference_fingerprint(reference)`.
pub fn reference_fingerprint(reference: &Value) -> Result<Value, String> {
    if let Some(reference) = plain(reference) {
        let out = api::reference_fingerprint(present(&reference)).map_err(text)?;
        return Ok(out.map_or(Value::Null, Value::String));
    }
    let subscript = |name: &str| -> Result<&Value, String> {
        match PyArg::of(reference) {
            PyArg::Dict(map) => map
                .get(name)
                .ok_or_else(|| format!("KeyError: {}", py_text::repr(name))),
            PyArg::Seq(name @ ("list" | "tuple"), _) => Err(format!(
                "TypeError: {name} indices must be integers or slices, not str"
            )),
            PyArg::Seq("bytes", _) => {
                Err("TypeError: byte indices must be integers or slices, not str".into())
            }
            other => Err(format!(
                "TypeError: '{}' object is not subscriptable",
                other.type_name()
            )),
        }
    };
    let mut fields = Vec::new();
    for name in FIELDS {
        fields.push((name, json_value(subscript(name)?)));
    }
    hash(fields)
}

/// `reference_content_fingerprint(reference)`.
pub fn reference_content_fingerprint(reference: &Value) -> Result<Value, String> {
    if let Some(reference) = plain(reference) {
        let out = api::reference_content_fingerprint(present(&reference)).map_err(text)?;
        return Ok(out.map_or(Value::Null, Value::String));
    }
    let map = dict_of(reference).ok_or_else(|| no_get(reference))?;
    let null = Value::Null;
    let lines = match map.get("lines") {
        Some(lines) if truthy(lines) => PyArg::of(lines).items()?,
        _ => Vec::new(),
    };
    // `unlabelled(line)` sees a tuple inside a line as json.dumps does, as a list.
    let lines = lines
        .iter()
        .map(|line| json_value(line).map(|line| api::unlabelled(&line)))
        .collect::<Result<Vec<_>, _>>()
        .map(PyValue::List);
    let mut fields: Vec<(&str, Result<PyValue, String>)> = FIELDS[..4]
        .iter()
        .map(|name| (*name, json_value(map.get(*name).unwrap_or(&null))))
        .collect();
    fields.push(("lines", lines));
    hash(fields)
}
