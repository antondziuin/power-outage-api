//! The pure comparison of a stored state with a new observation (`_state_delta`), and the views
//! it compares: what clients show (`_client_view`), the address-only state
//! (`_without_group_schedules`) and the inputs of a reference schedule (`_reference_inputs`).

use super::{canonical, detect_address_events, equal, same_inputs, state_text};
use address_schedule_fallback_rs::port::api::{confirmed_groups, unlabelled};
use address_state_codec_rs::port::api::{Packed, pack};
use py_ops::{Dict, dict as mapping, get};
use py_value::{PyError, PyValue};
use rusqlite::types::Value;

/// The schedule fields a house shares with its group's graph.
const GROUP_SCHEDULE_FIELDS: [&str; 4] = ["days", "weekly", "time_zone", "time_type"];

/// `_StateDelta`: what depends only on the old value, the new observation and the storage mode.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StateDelta {
    pub value: Value,
    pub rewritten: bool,
    pub change_kinds: Vec<String>,
    pub client_content_changed: bool,
    pub reference_inputs_changed: bool,
    pub shared_schedule_only: bool,
}

fn is_dict(value: Option<&PyValue>) -> Option<&Dict> {
    match value {
        Some(PyValue::Dict(map)) => Some(map),
        _ => None,
    }
}

/// `_client_view(state)`: without check times, day labels and read-time derivable status.
fn client_view(state: &PyValue) -> Result<PyValue, PyError> {
    let mut view: Dict = mapping(state, "items")?
        .iter()
        .filter(|(k, _)| *k != "checked_at" && *k != "source_update")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if let Some(PyValue::Dict(outage)) = view.get_mut("outage") {
        outage.shift_remove("source_update");
    }
    if let Some(status) = is_dict(view.get("schedule_status")) {
        let derivable = match status.get("reason") {
            None | Some(PyValue::Null) => true,
            Some(PyValue::Str(reason)) => {
                reason == "schedule_not_published" || reason == "group_not_reported"
            }
            _ => false,
        };
        if derivable {
            view.shift_remove("schedule_status");
        }
    }
    if let Some(PyValue::List(lines)) = view.get_mut("lines") {
        for line in lines.iter_mut() {
            *line = unlabelled(line);
        }
    }
    Ok(PyValue::Dict(view))
}

/// `_client_content_changed(previous, current)`: a stored state differs in what clients show.
fn client_content_changed(
    previous: Option<&PyValue>,
    current: Option<&PyValue>,
) -> Result<bool, PyError> {
    match (previous, current) {
        (Some(previous), Some(current)) => {
            let before = client_view(previous)?;
            Ok(!equal(&before, &client_view(current)?))
        }
        (previous, current) => Ok(previous.is_none() != current.is_none()),
    }
}

/// `_reference_inputs(state)`: the parts of a house state its reference schedule depends on.
fn reference_inputs(state: Option<&PyValue>) -> Result<(bool, bool, PyValue), PyError> {
    let confirmed = confirmed_groups(state)?;
    let applicable = match state {
        None => PyValue::Null,
        Some(state) => get(state, "schedule_applicable")?
            .cloned()
            .unwrap_or(PyValue::Null),
    };
    Ok((state.is_none(), confirmed, applicable))
}

/// `_without_group_schedules(state)`: every address-specific field, including line identity
/// and restrictions; `None` unless the house applies its group's graph on every line.
fn without_group_schedules(state: Option<&PyValue>) -> Result<Option<PyValue>, PyError> {
    let Some(state) = state else {
        return Ok(None);
    };
    if !matches!(
        get(state, "schedule_applicable")?,
        Some(PyValue::Bool(true))
    ) {
        return Ok(None);
    }
    let Some(PyValue::List(lines)) = get(state, "lines")? else {
        return Ok(None);
    };
    if lines.is_empty() {
        return Ok(None);
    }
    let mut address_lines = Vec::new();
    for line in lines {
        let Some(map) = is_dict(Some(line)) else {
            return Ok(None);
        };
        if !matches!(map.get("group"), Some(PyValue::Str(g)) if !g.is_empty()) {
            return Ok(None);
        }
        let Some(schedule) = is_dict(map.get("schedule")) else {
            return Ok(None);
        };
        if !matches!(schedule.get("context_only"), Some(PyValue::Bool(false))) {
            return Ok(None);
        }
        let kept: Dict = schedule
            .iter()
            .filter(|(k, _)| !GROUP_SCHEDULE_FIELDS.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut line = map.clone();
        line.insert("schedule".into(), PyValue::Dict(kept));
        address_lines.push(PyValue::Dict(line));
    }
    let mut out = match state {
        PyValue::Dict(map) => map.clone(),
        _ => Dict::new(),
    };
    out.insert("lines".into(), PyValue::List(address_lines));
    Ok(Some(PyValue::Dict(out)))
}

/// `_state_delta(old_value, state, compress)`: pure work depending only on the old stored
/// value, the new observation (`None`: a freshness-only write) and the storage mode.
pub(crate) fn state_delta(
    old_value: &Value,
    state: Option<&PyValue>,
    compress: bool,
) -> Result<StateDelta, PyError> {
    let old_text = state_text(old_value)?;
    let Some(state) = state else {
        // A missing observation preserves the last good value; validate syntax without building a DOM.
        if let Some(text) = old_text.as_deref().filter(|t| !t.is_empty())
            && serde_json::from_str::<serde::de::IgnoredAny>(text).is_err()
        {
            let _ = db_rs::port::api::loads(text)?;
        }
        let kept = old_text.as_deref().is_some_and(|t| !t.is_empty());
        return Ok(StateDelta {
            value: if kept { old_value.clone() } else { Value::Null },
            rewritten: old_text.as_deref() == Some(""),
            change_kinds: Vec::new(),
            client_content_changed: false,
            reference_inputs_changed: false,
            shared_schedule_only: false,
        });
    };
    let previous = match old_text.as_deref() {
        Some(text) if !text.is_empty() => Some(db_rs::port::api::loads(text)?),
        _ => None,
    };
    let previous = previous.filter(|p| !matches!(p, PyValue::Null));
    let text = canonical(state);
    let rewritten = old_text.as_deref() != Some(text.as_str());
    let changes = detect_address_events(previous.as_ref().unwrap_or(&PyValue::Null), state)?;
    let value = if !rewritten {
        old_value.clone()
    } else if compress {
        match pack(&text) {
            Packed::Text(_) => Value::Text(text.clone()),
            Packed::Blob(blob) => Value::Blob(blob),
        }
    } else {
        Value::Text(text.clone())
    };
    let kinds: Vec<String> = changes
        .iter()
        .map(|event| match get(event, "kind") {
            Ok(Some(PyValue::Str(kind))) => kind.clone(),
            _ => String::new(),
        })
        .collect();
    let schedule_only = !kinds.is_empty() && kinds.iter().all(|k| k == "schedule_changed");
    let previous_address = if schedule_only {
        without_group_schedules(previous.as_ref())?
    } else {
        None
    };
    let shared_only = match &previous_address {
        Some(before) => {
            without_group_schedules(Some(state))?.is_some_and(|now| equal(before, &now))
        }
        None => false,
    };
    let client =
        rewritten && changes.is_empty() && client_content_changed(previous.as_ref(), Some(state))?;
    let before = reference_inputs(previous.as_ref())?;
    let reference_changed = !same_inputs(&before, &reference_inputs(Some(state))?);
    Ok(StateDelta {
        value,
        rewritten,
        change_kinds: kinds,
        client_content_changed: client,
        reference_inputs_changed: reference_changed,
        shared_schedule_only: shared_only,
    })
}
