//! The Rust side of the harness exports (rust/notes/unit-playbook.md, section 3a): argument
//! conversion from the bindings' JSON encoding and the observed results, as
//! `record-env/mykolaiv_twin.py` returns them from the original.

use serde_json::{Value, json};

use super::api::{self, DateTime, PyValue, TzKind};
use py_value::bridge::{from_bridge, repr, to_bridge};

fn text(e: py_value::PyError) -> String {
    e.to_string()
}

/// A Python argument as a `PyValue`; a value it cannot hold (a tuple, set, bytes, a dict with
/// keys that are not `str`) is never a str and never prints as digits, so each helper refuses it
/// with the same `ParseError` the original gives, naming the value's `repr`.
fn argument(value: &Value, refused: &str) -> Result<PyValue, String> {
    from_bridge(value)
        .map_err(|_| format!("ParseError: Миколаївобленерго: {refused} {}", repr(value)))
}

fn pairs(list: &[(&str, &str)]) -> Value {
    Value::Object(
        list.iter()
            .map(|(k, v)| (k.to_string(), json!(v)))
            .collect(),
    )
}

pub fn constants() -> Value {
    json!({
        "ENDPOINTS": pairs(&api::ENDPOINTS),
        "STATUS_TYPES": pairs(&api::STATUS_TYPES),
        "STATUS_NAMES": pairs(&api::STATUS_NAMES),
        "name": api::MykolaivFetcher::NAME,
        "provides_catalog": api::MykolaivAdapter::PROVIDES_CATALOG,
        "fetch_default_url": api::DEFAULT_URL,
        "build_fetcher": ["MykolaivFetcher", true, null],
        "logger": "dtek.mykolaiv",
    })
}

pub fn parse(html: &str, now: jiff::Timestamp) -> Result<Value, String> {
    let parsed = api::parse_at(html, now).map_err(text)?;
    let s = &parsed.snapshot;
    let dict = |map: &indexmap::IndexMap<String, PyValue>| to_bridge(&PyValue::Dict(map.clone()));
    Ok(json!({
        "fetched_at": parsed.fetched_at.iso(),
        "streets": s.streets,
        "preset": dict(&s.preset),
        "fact": dict(&s.fact),
        "messages": to_bridge(&s.messages),
        "flags": dict(&s.flags),
        "current_week_day_index": to_bridge(&s.current_week_day_index),
        "source_update": to_bridge(&s.source_update),
        "address_catalog": to_bridge(&s.address_catalog),
    }))
}

pub fn id_text(value: &Value) -> Result<String, String> {
    api::id(&argument(value, "некоректний ID")?).map_err(text)
}

pub fn datetime_text(value: &Value) -> Result<Value, String> {
    let DateTime { at, tz } = api::datetime(&argument(value, "некоректна дата")?).map_err(text)?;
    let kind = match tz {
        TzKind::Zone => "zone",
        TzKind::Utc => "utc",
        TzKind::Fixed => "fixed",
    };
    Ok(json!([at.iso(), kind]))
}

pub fn minute_of(value: &Value) -> Result<i64, String> {
    api::minute(&argument(value, "некоректний проміжок")?).map_err(text)
}
