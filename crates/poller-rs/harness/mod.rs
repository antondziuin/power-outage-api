//! Rust drivers of the harness exports (record-env/poller_twin.py is the Python twin and
//! documents `script`). Arguments arrive in the bindings' JSON encoding.

use py_args::PyArg;
use py_value::bridge::truthy;
use serde_json::{Value, json};

mod script;
pub use script::script;

/// `value.<method>` of a dict: its items as `[key, value]` pairs, or the `AttributeError`.
fn dict_items<'a>(value: &'a Value, method: &str) -> Result<Vec<(Value, &'a Value)>, String> {
    match PyArg::of(value) {
        PyArg::Dict(map) => Ok(map.iter().map(|(k, v)| (json!(k), v)).collect()),
        PyArg::Pairs(pairs) => Ok(pairs
            .iter()
            .filter_map(|p| Some((p.get(0)?.clone(), p.get(1)?)))
            .collect()),
        other => Err(format!(
            "AttributeError: '{}' object has no attribute '{method}'",
            other.type_name()
        )),
    }
}

/// `value.get("data")`.
fn get_data(value: &Value) -> Result<Option<&Value>, String> {
    let items = dict_items(value, "get")?;
    Ok(items.into_iter().find(|(k, _)| k == "data").map(|(_, v)| v))
}

fn is_dict(value: &Value) -> bool {
    matches!(PyArg::of(value), PyArg::Dict(_) | PyArg::Pairs(_))
}

/// `snapshot_metrics(preset, fact, streets)` of any Python values, in the original's order of
/// evaluation (fact, then preset, then the fact groups, then streets).
pub fn snapshot_metrics(preset: &Value, fact: &Value, streets: &Value) -> Result<Value, String> {
    let days = match get_data(fact)? {
        Some(data) if truthy(data) => dict_items(data, "values")?,
        _ => Vec::new(),
    };
    let groups = match get_data(preset)? {
        Some(data) if truthy(data) => PyArg::of(data).py_len()?,
        _ => 0,
    };
    let fact_groups = (days.iter())
        .filter(|(_, groups)| is_dict(groups))
        .map(|(_, groups)| PyArg::of(groups).py_len().unwrap_or(0))
        .max()
        .unwrap_or(0);
    let streets = PyArg::of(streets).py_len()?;
    Ok(json!({"groups": groups, "fact_groups": fact_groups, "streets": streets}))
}
