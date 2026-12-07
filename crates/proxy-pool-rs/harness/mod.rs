//! The Rust drivers of the bindings: the module functions on recorder values, and the pool
//! script (`script.rs`).

mod script;

use py_value::PyValue;
use serde_json::Value;

use crate::port::api;

pub use script::pool_script;

fn entry_json(e: &api::Entry) -> Value {
    py_value::bridge::to_bridge(&PyValue::Dict(e.clone()))
}

pub fn parse_proxy_candidate(
    raw_host: &str,
    raw_port: &Value,
    raw_protocol: &str,
    source: &str,
    country: &str,
    allow_private: bool,
) -> Result<Option<Value>, String> {
    let port = py_value::bridge::from_bridge(raw_port).map_err(|e| format!("TypeError: {e}"))?;
    let item = api::parse_proxy_candidate(
        raw_host,
        &port,
        Some(raw_protocol),
        source,
        Some(country),
        allow_private,
    )
    .map_err(|e| e.to_string())?;
    Ok(item.as_ref().map(entry_json))
}

pub fn parse_discovery_payload(
    source_name: &str,
    fmt: &str,
    text: &str,
) -> Result<Vec<Value>, String> {
    let items = api::parse_discovery_payload(source_name, fmt, text).map_err(|e| e.to_string())?;
    Ok(items.iter().map(entry_json).collect())
}
