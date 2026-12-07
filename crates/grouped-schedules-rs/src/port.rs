//! The Rust port of `grouped_schedules.py`.
//!
//! The Rust API is [`api`]. `snapshot_groups` is bridged as is. `current_groups` and
//! `group_changes` take a `sqlite3.Connection` and stay in Python; the harness exports
//! `current_groups_in` and `group_changes_in` prove their ports: their Python twins are in
//! record-env/grouped_schedules_twin.py, their Rust twins in harness/twin.rs.

#![forbid(unsafe_code)]

pub mod api;
#[path = "../harness/twin.rs"]
mod twin;

use py_value::PyValue;
use py_value::bridge::{deeper_than, from_bridge, to_bridge};
use serde_json::Value;

/// Results nested this deep cannot cross the bindings or the recorder (unit playbook, "Deep
/// values").
const MAX_BRIDGE_DEPTH: usize = 1000;
const TOO_DEEP: &str = "RecursionError: maximum recursion depth exceeded";

/// An argument as a `PyValue`. A tuple, set or bytes is neither a dict nor a time, which is all
/// `snapshot_groups` asks of each argument, so it reads as `None` does.
fn arg(value: &Value) -> Result<PyValue, String> {
    if let Value::Object(map) = value
        && map.len() == 1
        && ["$tuple", "$set", "$bytes"]
            .iter()
            .any(|k| map.contains_key(*k))
    {
        return Ok(PyValue::Null);
    }
    from_bridge(value)
        .map_err(|class| format!("TypeError: a {class} argument is not supported by the port"))
}

/// Port of `snapshot_groups` (`grouped_schedules.py:17`).
pub fn snapshot_groups(
    fact: serde_json::Value,
    preset: serde_json::Value,
    flags: serde_json::Value,
    fetched_at: serde_json::Value,
) -> Result<Option<serde_json::Value>, String> {
    let [fact, preset, flags, at] = [&fact, &preset, &flags, &fetched_at].map(arg);
    let now = jiff::Timestamp::now();
    let groups = api::snapshot_groups(&fact?, &preset?, &flags?, &at?, now);
    let Some(groups) = groups.map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let entry = |e: &api::GroupEntry| {
        py_ops::py_dict! {"group_name" => e.group_name.as_str(),
        "schedule" => e.schedule.clone(), "schedule_source" => e.schedule_source.clone()}
    };
    let groups = groups.iter().map(|(group, e)| (group.clone(), entry(e)));
    let result = PyValue::Dict(groups.collect());
    if deeper_than(&result, MAX_BRIDGE_DEPTH) {
        return Err(TOO_DEEP.to_string());
    }
    Ok(Some(to_bridge(&result)))
}

/// Harness export `current_groups_in` (record-env/grouped_schedules_twin.py).
pub fn current_groups_in(case: serde_json::Value) -> Result<serde_json::Value, String> {
    twin::current_groups_in(&case)
}

/// Harness export `group_changes_in` (record-env/grouped_schedules_twin.py).
pub fn group_changes_in(case: serde_json::Value) -> Result<serde_json::Value, String> {
    twin::group_changes_in(&case)
}
