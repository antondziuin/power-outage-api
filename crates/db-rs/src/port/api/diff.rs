//! `_diff`: the changes between a stored snapshot and a new payload, with Python's semantics
//! for the shapes a provider page can hold (any JSON where dicts are expected).

use super::{Change, SECTION_FACT, SECTION_FLAGS, SECTION_MESSAGES, SECTION_PRESET};
use super::{SnapshotRow, dumps, error, row_parts, sql_py};
use indexmap::IndexMap;
use py_ops::{EMPTY_DICT, NONE, cmp_int, no_attribute, py_eq, py_eq_item, sorted as py_sorted};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::types::Value;
use std::cmp::Ordering;
use std::collections::HashSet;

/// `x or {}`.
fn or_empty(value: Option<&PyValue>) -> &PyValue {
    value.filter(|v| v.truthy()).unwrap_or(&EMPTY_DICT)
}

/// `container.get(key)` (`None` when missing): `AttributeError` when it is not a dict.
fn get<'a>(container: &'a PyValue, key: &PyValue) -> Result<&'a PyValue, PyError> {
    let PyValue::Dict(map) = container else {
        return Err(no_attribute(container, "get"));
    };
    Ok(match key {
        PyValue::Str(key) => map.get(key).unwrap_or(&NONE),
        _ => &NONE,
    })
}

/// `set(value)`: the distinct items `for x in value` visits.
fn py_set(value: &PyValue) -> Result<Vec<PyValue>, PyError> {
    let items: Vec<PyValue> = match value {
        PyValue::Dict(map) => return Ok(map.keys().cloned().map(PyValue::Str).collect()),
        PyValue::List(items) => items.clone(),
        PyValue::Str(s) => s.chars().map(|c| PyValue::Str(c.to_string())).collect(),
        other => {
            let message = format!("'{}' object is not iterable", other.type_name());
            return Err(error("TypeError", message));
        }
    };
    let mut out = Vec::new();
    union_into(&mut out, items)?;
    Ok(out)
}

/// Adds `items` to the distinct values `out` (equal values: `1 == 1.0 == True`, NaN items).
fn union_into(out: &mut Vec<PyValue>, items: Vec<PyValue>) -> Result<(), PyError> {
    let mut texts: HashSet<String> = out
        .iter()
        .filter_map(|v| match v {
            PyValue::Str(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    for item in items {
        match &item {
            PyValue::List(_) | PyValue::Dict(_) => {
                let message = format!("unhashable type: '{}'", item.type_name());
                return Err(error("TypeError", message));
            }
            PyValue::Str(s) if !texts.insert(s.clone()) => {}
            PyValue::Str(_) => out.push(item),
            other if out.iter().any(|seen| py_eq_item(seen, other)) => {}
            _ => out.push(item),
        }
    }
    Ok(())
}

/// `set(a) | set(b)`.
fn union(a: &PyValue, b: &PyValue) -> Result<Vec<PyValue>, PyError> {
    let mut out = py_set(a)?;
    union_into(&mut out, py_set(b)?)?;
    Ok(out)
}

/// `_num_key`: numbers by value (Python's `int(str(k))`), the rest by text after them.
enum NumKey {
    Int(PyInt),
    Text(String),
}

fn num_key(key: &PyValue) -> NumKey {
    let text = key.py_str();
    match py_text::parse_int(&text) {
        Ok(value) => NumKey::Int(value),
        Err(_) => NumKey::Text(text),
    }
}

/// `sorted(keys, key=_num_key)`: stable, so equal numbers keep the set's order.
fn sorted_by_number(keys: Vec<PyValue>) -> Vec<PyValue> {
    let mut keyed: Vec<_> = keys.into_iter().map(|k| (num_key(&k), k)).collect();
    keyed.sort_by(|(a, _), (b, _)| match (a, b) {
        (NumKey::Int(x), NumKey::Int(y)) => cmp_int(x, y),
        (NumKey::Int(_), NumKey::Text(_)) => Ordering::Less,
        (NumKey::Text(_), NumKey::Int(_)) => Ordering::Greater,
        (NumKey::Text(x), NumKey::Text(y)) => x.cmp(y),
    });
    keyed.into_iter().map(|(_, k)| k).collect()
}

/// `_ch`: a value that is not a `str` is stored as its JSON text.
fn ch(
    section: &'static str,
    change_type: &'static str,
    entity: Option<String>,
    old: &PyValue,
    new: &PyValue,
) -> Change {
    let norm = |v: &PyValue| match v {
        PyValue::Null => None,
        PyValue::Str(s) => Some(s.clone()),
        other => Some(dumps(other)),
    };
    Change {
        section,
        change_type,
        entity,
        old_value: norm(old),
        new_value: norm(new),
    }
}

/// The hour-level changes under one key path (`hour_changed`).
fn hours(
    out: &mut Vec<Change>,
    section: &'static str,
    prefix: &str,
    old: &PyValue,
    new: &PyValue,
) -> Result<(), PyError> {
    for hour in sorted_by_number(union(old, new)?) {
        let (o, n) = (get(old, &hour)?, get(new, &hour)?);
        if !py_eq(o, n) {
            let entity = format!("{prefix}/{}", hour.py_str());
            out.push(ch(section, "hour_changed", Some(entity), o, n));
        }
    }
    Ok(())
}

/// `x != y` of a stored SQLite value and a page value.
fn sql_ne(stored: &Value, value: &PyValue) -> bool {
    match sql_py(stored) {
        Ok(stored) => !py_eq(&stored, value),
        Err(_) => true,
    }
}

/// `_diff`: changes in schedules, messages and flags; catalogues have no change history.
pub(super) fn diff(
    prev: &SnapshotRow,
    payload: &IndexMap<String, PyValue>,
) -> Result<Vec<Change>, PyError> {
    let (stored, _) = row_parts(prev)?;
    let field = |key: &str| payload.get(key).unwrap_or(&NONE);
    let mut out = Vec::new();

    // preset.data: group -> weekday -> hour -> status
    let old_sched = or_empty(stored.preset.get("data"));
    let new_sched = or_empty(field("preset").get("data"));
    let mut groups = py_sorted(union(old_sched, new_sched)?)?;
    for group in groups.drain(..) {
        let old_days = or_empty(Some(get(old_sched, &group)?));
        let new_days = or_empty(Some(get(new_sched, &group)?));
        let name = group.py_str();
        // Both are dicts here: `get` refused anything else.
        let has = |sched: &PyValue| matches!((sched, &group), (PyValue::Dict(m), PyValue::Str(k)) if m.contains_key(k));
        if !has(old_sched) {
            out.push(ch(SECTION_PRESET, "group_added", Some(name), &NONE, &group));
            continue;
        }
        if !has(new_sched) {
            out.push(ch(
                SECTION_PRESET,
                "group_removed",
                Some(name),
                &group,
                &NONE,
            ));
            continue;
        }
        for day in sorted_by_number(union(old_days, new_days)?) {
            let old_hours = or_empty(Some(get(old_days, &day)?));
            let new_hours = or_empty(Some(get(new_days, &day)?));
            let prefix = format!("{name}/{}", day.py_str());
            hours(&mut out, SECTION_PRESET, &prefix, old_hours, new_hours)?;
        }
    }

    // fact.data: unix_date -> group -> hour -> status (today/tomorrow)
    let old_fact = or_empty(Some(get(&stored.fact, &PyValue::Str("data".into()))?));
    let new_fact = or_empty(field("fact").get("data"));
    for day in sorted_by_number(union(old_fact, new_fact)?) {
        let old_groups = or_empty(Some(get(old_fact, &day)?));
        let new_groups = or_empty(Some(get(new_fact, &day)?));
        for group in py_sorted(union(old_groups, new_groups)?)? {
            let old_hours = or_empty(Some(get(old_groups, &group)?));
            let new_hours = or_empty(Some(get(new_groups, &group)?));
            let prefix = format!("{}/{}", day.py_str(), group.py_str());
            hours(&mut out, SECTION_FACT, &prefix, old_hours, new_hours)?;
        }
    }

    let messages = field("messages");
    if !py_eq(&stored.messages, messages) {
        let (old, new) = (dumps(&stored.messages), dumps(messages));
        let (old, new) = (PyValue::Str(old), PyValue::Str(new));
        out.push(ch(SECTION_MESSAGES, "messages_changed", None, &old, &new));
    }

    // interface flags
    let (old_flags, new_flags) = (&stored.flags, field("flags"));
    for key in py_sorted(union(old_flags, new_flags)?)? {
        let (o, n) = (get(old_flags, &key)?, get(new_flags, &key)?);
        if !py_eq(o, n) {
            let (o, n) = (PyValue::Str(dumps(o)), PyValue::Str(dumps(n)));
            out.push(ch(
                SECTION_FLAGS,
                "flag_changed",
                Some(key.py_str()),
                &o,
                &n,
            ));
        }
    }

    // currentWeekDayIndex is a flag too, stored in its own column.
    let new_index = field("current_week_day_index");
    if sql_ne(&stored.week_day_index, new_index) {
        let old = PyValue::Str(dumps(&sql_py(&stored.week_day_index)?));
        let new = PyValue::Str(dumps(new_index));
        let entity = Some("currentWeekDayIndex".to_string());
        out.push(ch(SECTION_FLAGS, "flag_changed", entity, &old, &new));
    }
    Ok(out)
}
