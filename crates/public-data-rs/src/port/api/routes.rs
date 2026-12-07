//! The bodies of `get_today`, `get_schedule`, `list_groups` and `get_messages`
//! (`app/main.py:705-879`) with their helpers `_hours_only`, `_as_int`, `_num_key`
//! (`app/db.py:241-256`), `_date_label`, `_source_date` and `_day_label` (`app/main.py:527-574`).
//!
//! The data is whatever the snapshot's JSON holds. The routes follow the original's Python step
//! by step where the data has the shapes the original writes, and give [`Fallback`] (the
//! original then answers) wherever the original raises (a 500) or where Python's dynamic typing
//! would take a path this port does not reproduce: a `.get` or `.items()` on a value that is not
//! a dict, `in` on a value that is not a dict, list or str, an hour status that is not a str
//! (a key of `_hours_only`'s result), a day label of a `today_ts` that is not an int.

use std::cmp::Ordering;

use indexmap::IndexMap;
use py_datetime::{DAY_US, Zone};
use py_value::{PyInt, PyValue};

use super::Fallback;
use super::store::Snap;

/// What a route answers: its result, or the original's `HTTPException`.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// The returned dict, which FastAPI writes with pydantic ([`super::json::dump`]).
    Data(PyValue),
    /// `HTTPException(status, detail)`.
    Error(u16, String),
}

fn not_a_dict() -> Fallback {
    Fallback("a value the route reads as a dict is not one")
}

fn dict(pairs: Vec<(&str, PyValue)>) -> PyValue {
    PyValue::Dict(
        pairs
            .into_iter()
            .map(|(key, value)| (key.to_string(), value))
            .collect(),
    )
}

fn text(value: &str) -> PyValue {
    PyValue::Str(value.to_string())
}

/// `value or {}`.
fn or_empty(value: Option<&PyValue>) -> PyValue {
    match value {
        Some(value) if value.truthy() => value.clone(),
        _ => PyValue::Dict(IndexMap::new()),
    }
}

/// `container.get(key)`: only a dict has `.get`.
fn get<'a>(container: &'a PyValue, key: &str) -> Result<Option<&'a PyValue>, Fallback> {
    match container {
        PyValue::Dict(map) => Ok(map.get(key)),
        _ => Err(not_a_dict()),
    }
}

/// `container.items()`.
fn items(container: &PyValue) -> Result<&IndexMap<String, PyValue>, Fallback> {
    match container {
        PyValue::Dict(map) => Ok(map),
        _ => Err(not_a_dict()),
    }
}

/// `key in container` for a str key: a dict's keys, a list's items (`==`), a substring.
fn contains(container: &PyValue, key: &str) -> Result<bool, Fallback> {
    match container {
        PyValue::Dict(map) => Ok(map.contains_key(key)),
        PyValue::List(list) => Ok(list
            .iter()
            .any(|item| matches!(item, PyValue::Str(s) if s == key))),
        PyValue::Str(s) => Ok(s.contains(key)),
        _ => Err(Fallback("`in` on a value that is not a container")),
    }
}

/// `_as_int(value)` of a str: Python's `int()`, `None` where it raises.
pub fn as_int(value: &str) -> Option<PyInt> {
    py_text::parse_int(value).ok()
}

/// Python's order of two ints.
fn int_cmp(a: &PyInt, b: &PyInt) -> Ordering {
    let sign = |i: &PyInt| match i {
        PyInt::Small(v) => v.signum(),
        PyInt::Big(t) if t.starts_with('-') => -1,
        PyInt::Big(_) => 1,
    };
    match (a, b) {
        (PyInt::Small(a), PyInt::Small(b)) => a.cmp(b),
        _ => {
            let (sa, sb) = (sign(a), sign(b));
            if sa != sb {
                return sa.cmp(&sb);
            }
            let digits = |i: &PyInt| i.to_string().trim_start_matches('-').to_string();
            let (da, db) = (digits(a), digits(b));
            let magnitude = da.len().cmp(&db.len()).then_with(|| da.cmp(&db));
            if sa < 0 {
                magnitude.reverse()
            } else {
                magnitude
            }
        }
    }
}

/// `_num_key(k)` of a str: `(0, int(s), "")` or `(1, 0, s)`.
fn num_key_cmp(a: &str, b: &str) -> Ordering {
    match (as_int(a), as_int(b)) {
        (Some(x), Some(y)) => int_cmp(&x, &y),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => a.cmp(b),
    }
}

/// `sorted(keys, key=_num_key)` (stable).
fn sorted_keys<'a>(keys: impl Iterator<Item = &'a String>) -> Vec<&'a String> {
    let mut keys: Vec<&String> = keys.collect();
    keys.sort_by(|a, b| num_key_cmp(a, b));
    keys
}

/// `_hours_only(status)`: `{state: sorted hours}`. `setdefault` runs before `int(hour)`, so a
/// state whose hours are not numbers keeps an empty list.
fn hours_only(hours: &IndexMap<String, PyValue>) -> Result<PyValue, Fallback> {
    let mut out: IndexMap<String, Vec<PyInt>> = IndexMap::new();
    for (hour, state) in hours {
        let PyValue::Str(state) = state else {
            return Err(Fallback("an hour status that is not a str"));
        };
        let list = out.entry(state.clone()).or_default();
        if let Some(hour) = as_int(hour) {
            list.push(hour);
        }
    }
    Ok(PyValue::Dict(
        out.into_iter()
            .map(|(state, mut values)| {
                values.sort_by(int_cmp);
                (
                    state,
                    PyValue::List(values.into_iter().map(PyValue::Int).collect()),
                )
            })
            .collect(),
    ))
}

fn optional_int(value: Option<PyInt>) -> PyValue {
    value.map_or(PyValue::Null, PyValue::Int)
}

/// The hours of one group and day: `hours`, `intervals` and `legend` (the same in both routes).
fn legend(
    hours: &IndexMap<String, PyValue>,
    time_zone: &PyValue,
    time_type: &PyValue,
) -> Result<PyValue, Fallback> {
    let mut entries = Vec::with_capacity(hours.len());
    for hour in sorted_keys(hours.keys()) {
        let status = &hours[hour.as_str()];
        let PyValue::Str(state) = status else {
            return Err(Fallback("an hour status that is not a str"));
        };
        entries.push(dict(vec![
            ("hour", optional_int(as_int(hour))),
            ("status", status.clone()),
            (
                "window",
                get(time_zone, hour)?.cloned().unwrap_or(PyValue::Null),
            ),
            (
                "label",
                get(time_type, state)?.cloned().unwrap_or(PyValue::Null),
            ),
        ]));
    }
    Ok(PyValue::List(entries))
}

/// `_source_date(ts)`: the Kyiv date of a timestamp, as days since 0001-01-01 and its ISO text;
/// `None` where `datetime.fromtimestamp` raises (`OverflowError`, `OSError`, `ValueError`).
fn source_date(ts: &PyInt) -> Option<(i64, String)> {
    let PyInt::Small(seconds) = ts else {
        return None;
    };
    let local = Zone(scraper_rs::port::api::source_tz())
        .fromtimestamp(*seconds, 0)?
        .local;
    Some((local.0.div_euclid(DAY_US), local.date_iso()))
}

/// `_day_label(ts, today_ts)` for a `ts` whose date is known.
fn day_label(day: i64, today_ts: &PyValue) -> Result<String, Fallback> {
    let today = match today_ts {
        PyValue::Null => return Ok(String::new()),
        PyValue::Int(today) => {
            source_date(today)
                .ok_or(Fallback("today_ts out of range"))?
                .0
        }
        _ => return Err(Fallback("a today_ts that is not an int")),
    };
    Ok(match day - today {
        0 => "today".to_string(),
        1 => "tomorrow".to_string(),
        -1 => "yesterday".to_string(),
        offset if offset < 0 => format!("today{offset}"),
        offset => format!("today+{offset}"),
    })
}

/// `preset.get("schedule_source", {"kind": "primary", "name": <the source's provider>})`.
fn schedule_source(preset: &IndexMap<String, PyValue>, provider: &str) -> PyValue {
    preset
        .get("schedule_source")
        .cloned()
        .unwrap_or_else(|| dict(vec![("kind", text("primary")), ("name", text(provider))]))
}

fn slot_minutes(preset: &IndexMap<String, PyValue>) -> PyValue {
    preset
        .get("slot_minutes")
        .cloned()
        .unwrap_or(PyValue::Int(PyInt::Small(60)))
}

/// `get_today(db_, group)`.
pub fn today(snap: &Snap, provider: &str, group: Option<&str>) -> Result<Outcome, Fallback> {
    let preset = &snap.preset;
    let fact_data = or_empty(get(&snap.fact, "data")?);
    let names = or_empty(preset.get("sch_names"));
    let time_zone = or_empty(preset.get("time_zone"));
    let time_type = or_empty(preset.get("time_type"));
    let fact_data = items(&fact_data)?;
    let mut days = IndexMap::new();
    for day_ts in sorted_keys(fact_data.keys()) {
        let Some(ts) = as_int(day_ts) else {
            continue;
        };
        let Some((day, date_label)) = source_date(&ts) else {
            continue;
        };
        let by_group = &fact_data[day_ts.as_str()];
        if let Some(group) = group
            && !contains(by_group, group)?
        {
            continue;
        }
        let label = day_label(day, snap.today_ts.as_ref().map_err(|e| *e)?)?;
        let by_group = items(by_group)?;
        let chosen: Vec<(&String, &PyValue)> = match group {
            Some(group) if !group.is_empty() => by_group.get_key_value(group).into_iter().collect(),
            _ => by_group.iter().collect(),
        };
        let mut groups = IndexMap::new();
        for (code, hours) in chosen {
            let hours_map = items(hours)?;
            let name = get(&names, code)?.cloned().unwrap_or_else(|| text(code));
            let entry = dict(vec![
                ("name", name),
                ("intervals", hours_only(hours_map)?),
                ("hours", hours.clone()),
                ("legend", legend(hours_map, &time_zone, &time_type)?),
            ]);
            groups.insert(code.clone(), entry);
        }
        days.insert(
            day_ts.clone(),
            dict(vec![
                ("date_ts", PyValue::Int(ts)),
                ("date", PyValue::Str(date_label)),
                ("label", PyValue::Str(label)),
                ("groups", PyValue::Dict(groups)),
            ]),
        );
    }
    if let Some(group) = group
        && days.is_empty()
    {
        return Ok(Outcome::Error(
            404,
            format!("Для черги {group} немає фактичного графіка"),
        ));
    }
    Ok(Outcome::Data(dict(vec![
        ("snapshot_id", PyValue::Int(PyInt::Small(snap.id))),
        ("fetched_at", snap.fetched_at.clone()?),
        ("source_update", snap.source_update.clone()?),
        ("today_ts", snap.today_ts.clone()?),
        ("today_date", snap.today_date.clone()?),
        ("time_zone", time_zone),
        ("time_type", time_type),
        ("slot_minutes", slot_minutes(preset)),
        ("flags", snap.flags.clone()),
        ("schedule_source", schedule_source(preset, provider)),
        ("days", PyValue::Dict(days)),
    ])))
}

/// `get_schedule(db_, day, group)`.
pub fn schedule(
    snap: &Snap,
    provider: &str,
    day: Option<i64>,
    group: Option<&str>,
) -> Result<Outcome, Fallback> {
    let preset = &snap.preset;
    let schedule = or_empty(preset.get("data"));
    let names = or_empty(preset.get("sch_names"));
    let days = or_empty(preset.get("days"));
    let time_zone = or_empty(preset.get("time_zone"));
    let chosen: Vec<(String, PyValue)> = match group {
        Some(group) if !group.is_empty() => {
            if !contains(&schedule, group)? {
                let dated = matches!(preset.get("schedule_kind"), Some(PyValue::Str(kind)) if kind == "dated");
                if !dated || !contains(&names, group)? {
                    return Ok(Outcome::Error(404, format!("Чергу {group} не знайдено")));
                }
                Vec::new()
            } else {
                let value = items(&schedule)?.get(group).ok_or_else(not_a_dict)?;
                vec![(group.to_string(), value.clone())]
            }
        }
        _ => items(&schedule)?
            .iter()
            .map(|(code, value)| (code.clone(), value.clone()))
            .collect(),
    };
    let time_type = or_empty(preset.get("time_type"));
    let mut result = IndexMap::new();
    for (code, by_day) in chosen {
        let name = get(&names, &code)?.cloned().unwrap_or_else(|| text(&code));
        let mut entry_days = IndexMap::new();
        for (d, hours) in items(&by_day)? {
            if let Some(day) = day
                && as_int(d) != Some(PyInt::Small(day))
            {
                continue;
            }
            let hours_map = items(hours)?;
            entry_days.insert(
                d.clone(),
                dict(vec![
                    ("weekday", get(&days, d)?.cloned().unwrap_or(PyValue::Null)),
                    ("hours", hours.clone()),
                    ("intervals", hours_only(hours_map)?),
                    ("legend", legend(hours_map, &time_zone, &time_type)?),
                ]),
            );
        }
        result.insert(
            code,
            dict(vec![("name", name), ("days", PyValue::Dict(entry_days))]),
        );
    }
    Ok(Outcome::Data(dict(vec![
        ("fetched_at", snap.fetched_at.clone()?),
        ("source_update", snap.source_update.clone()?),
        ("days", or_empty(preset.get("days"))),
        ("time_zone", time_zone),
        ("time_type", time_type),
        (
            "schedule_kind",
            preset
                .get("schedule_kind")
                .cloned()
                .unwrap_or_else(|| text("weekly")),
        ),
        ("schedule_source", schedule_source(preset, provider)),
        ("slot_minutes", slot_minutes(preset)),
        ("groups", PyValue::Dict(result)),
    ])))
}

/// `list_groups(db_)`.
pub fn groups(snap: &Snap) -> Result<Outcome, Fallback> {
    let names = or_empty(snap.preset.get("sch_names"));
    let names = items(&names)?;
    let mut sorted: Vec<(&String, &PyValue)> = names.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let groups = sorted
        .into_iter()
        .map(|(code, name)| dict(vec![("code", text(code)), ("name", name.clone())]))
        .collect();
    Ok(Outcome::Data(dict(vec![
        ("count", PyValue::Int(PyInt::Small(names.len() as i64))),
        ("groups", PyValue::List(groups)),
    ])))
}

/// `get_messages(db_)`.
pub fn messages(snap: &Snap) -> Result<Outcome, Fallback> {
    Ok(Outcome::Data(dict(vec![
        ("fetched_at", snap.fetched_at.clone()?),
        ("messages", snap.messages.clone()),
    ])))
}
