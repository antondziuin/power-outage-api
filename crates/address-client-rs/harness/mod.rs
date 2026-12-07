//! Rust drivers of the harness exports (record-env/address_client_twin.py is the Python twin and
//! documents them). Arguments arrive in the bindings' JSON encoding.

use py_value::bridge::from_bridge;
use py_value::{PyInt, PyValue};
use serde_json::{Map, Value, json};

use crate::port::api;

mod fake;
mod script;
pub use script::script;

/// A one-key object whose key starts with `$`: a marker of the bindings.
fn marker(map: &Map<String, Value>) -> Option<(&str, &Value)> {
    let (key, inner) = map.iter().next()?;
    (map.len() == 1 && key.starts_with('$')).then_some((key.as_str(), inner))
}

/// A recorded argument as the helpers see it: tuples, sets, bytes and objects (which are no
/// `str`, `list` or `dict` to them) become an opaque int; a dict with keys that are not `str`
/// keeps its `str` keys (the helpers only look for `str` ones).
fn lenient(value: &Value) -> PyValue {
    match value {
        Value::Array(items) => PyValue::List(items.iter().map(lenient).collect()),
        Value::Object(map) => match marker(map) {
            Some(("$int" | "$float" | "$num", _)) => {
                from_bridge(value).unwrap_or(PyValue::Int(PyInt::Small(0)))
            }
            Some(("$undefined", _)) => PyValue::Null,
            Some(("$dict", Value::Array(pairs))) => PyValue::Dict(
                pairs
                    .iter()
                    .filter_map(|pair| match pair.as_array().map(Vec::as_slice) {
                        Some([Value::String(k), v]) => Some((k.clone(), lenient(v))),
                        _ => None,
                    })
                    .collect(),
            ),
            Some(_) => PyValue::Int(PyInt::Small(0)),
            None => PyValue::Dict(map.iter().map(|(k, v)| (k.clone(), lenient(v))).collect()),
        },
        other => from_bridge(other).unwrap_or(PyValue::Null),
    }
}

/// A `dict` argument with a key that is not a `str`.
fn has_foreign_key(value: &Value) -> bool {
    let Value::Object(map) = value else {
        return false;
    };
    matches!(marker(map), Some(("$dict", Value::Array(pairs)))
        if pairs.iter().any(|p| !matches!(p.as_array().map(Vec::as_slice), Some([Value::String(_), _]))))
}

pub fn constants() -> Value {
    json!({
        "ADDRESS_READY_JS": api::ADDRESS_READY_JS,
        "CONTEXT_JS": api::CONTEXT_JS,
        "LOOKUP_STATE_JS": api::LOOKUP_STATE_JS,
        "LOOKUP_JS": api::LOOKUP_JS,
    })
}

pub fn catalog_of(streets: &Value) -> Result<Value, String> {
    if has_foreign_key(streets) {
        // A key that is no `str` makes it a bad settlement catalogue.
        let bad = PyValue::Dict([(String::new(), PyValue::Null)].into());
        return api::catalog_of(Some(&bad))
            .map(|_| Value::Null)
            .map_err(|e| e.to_text());
    }
    api::catalog_of(Some(&lenient(streets)))
        .map(|v| py_value::bridge::to_bridge(&v))
        .map_err(|e| e.to_text())
}

pub fn catalog_kind(context: &Value) -> Result<String, String> {
    api::catalog_kind(&lenient(context))
        .map(str::to_string)
        .map_err(|e| e.to_text())
}

pub fn protection_body(value: &Value) -> Result<bool, String> {
    Ok(api::protection_body(&lenient(value)))
}
