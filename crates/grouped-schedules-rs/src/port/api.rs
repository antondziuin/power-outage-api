//! The Rust API of `grouped_schedules.py`: versions of the shared group schedules read from the
//! regional snapshot history (GLOSSARY: grouped schedule, group version). A version is the id of
//! the last complete regional observation of a group; a change is emitted only when a group's
//! schedule or its schedule source differs from the previous complete observation.
//!
//! Rows are read with `py_sqlite` (CPython's cursor: the one-row lookahead, TEXT that is not
//! UTF-8 failing when its row is handed out, the `sqlite3` exception classes). Values are
//! `py_value::PyValue` dicts in the original's key order. `now` is the clock `_schedule_date`
//! falls back to; the day labels it feeds are removed, so it never reaches a result.

use std::collections::BTreeSet;

use address_model_rs::port::api::{At, group_schedule, mapping, schedule_date};
use db_rs::port::api::unpack_json;
use indexmap::IndexMap;
use py_ops::{Dict, py_dict, py_eq, skip_chars};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::Connection;
use rusqlite::types::{Value, ValueRef};

/// `GROUP_SNAPSHOT_LIMIT`: the largest page of `group_changes`.
pub const GROUP_SNAPSHOT_LIMIT: i64 = 100;
/// The `kind` of every event `group_changes` emits.
pub const GROUP_SCHEDULE_CHANGED: &str = "group_schedule_changed";
const SOURCE_FIELDS: [&str; 4] = ["kind", "name", "source_id", "url"];
const LAST: &str = "SELECT id FROM snapshots WHERE source_id=? ORDER BY id DESC LIMIT 1";
const UNTIL: &str = "SELECT id,fetched_at,fact_json,preset_json,flags_json FROM snapshots
        WHERE source_id=? AND id<=? ORDER BY id DESC";
const AFTER: &str = "SELECT id,fetched_at,fact_json,preset_json,flags_json FROM snapshots
        WHERE source_id=? AND id>? ORDER BY id LIMIT ?";

/// One group of an observation: `{"group_name", "schedule", "schedule_source"}`. In an event of
/// a removed group, `schedule` and `schedule_source` are `None` and the name is the last one.
#[derive(Clone, Debug)]
pub struct GroupEntry {
    pub group_name: String,
    /// `_group_schedule`'s dict without day labels, plus `context_only`.
    pub schedule: PyValue,
    /// The `kind`, `name`, `source_id` and `url` of the schedule source that are `str`.
    pub schedule_source: PyValue,
}

/// The groups of one observation, sorted by group.
pub type Groups = IndexMap<String, GroupEntry>;

/// An item of `current_groups` (`{"source_id", "group", "version", **entry}`), or an event of
/// `group_changes` with `occurred_at` (the snapshot's `fetched_at` as SQLite stores it).
#[derive(Clone, Debug)]
pub struct GroupVersion {
    pub source_id: String,
    pub group: String,
    pub version: i64,
    pub occurred_at: Option<Value>,
    pub entry: GroupEntry,
}

impl GroupVersion {
    /// The original's dict. A BLOB `occurred_at` (only outside SQL writes one) shows as `None`.
    pub fn to_py(&self) -> PyValue {
        let mut item = Dict::new();
        if self.occurred_at.is_some() {
            item.insert("kind".into(), text(GROUP_SCHEDULE_CHANGED));
        }
        item.insert("source_id".into(), text(&self.source_id));
        item.insert("group".into(), text(&self.group));
        item.insert("version".into(), int(self.version));
        if let Some(at) = &self.occurred_at {
            item.insert("occurred_at".into(), cell(at));
        }
        item.insert("group_name".into(), text(&self.entry.group_name));
        item.insert("schedule".into(), self.entry.schedule.clone());
        item.insert("schedule_source".into(), self.entry.schedule_source.clone());
        PyValue::Dict(item)
    }
}

/// A column value as Python sees it; a BLOB reads as `None` (`_timestamp` finds no time in it).
fn cell(value: &Value) -> PyValue {
    match value {
        Value::Integer(i) => int(*i),
        Value::Real(x) => PyValue::Float(*x),
        Value::Text(value) => text(value),
        Value::Null | Value::Blob(_) => PyValue::Null,
    }
}

fn text(value: &str) -> PyValue {
    PyValue::Str(value.to_string())
}

fn int(value: i64) -> PyValue {
    PyValue::Int(PyInt::Small(value))
}

/// `Ok(None)` for an error `caught` accepts (as the original's `except` clause), else the error.
fn none_if<T>(result: Result<T, PyError>, caught: &[&str]) -> Result<Option<T>, PyError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if caught.contains(&e.class) => Ok(None),
        Err(e) => Err(e),
    }
}

/// `snapshot_groups(fact, preset, flags, fetched_at)`: a saved regional graph normalized per
/// group; `None` when the observation is incomplete or damaged. An `OverflowError` of
/// `_schedule_date` (a naive time in the first hours of year 1) is raised, as in the original.
pub fn snapshot_groups(
    fact: &PyValue,
    preset: &PyValue,
    flags: &PyValue,
    fetched_at: &PyValue,
    now: jiff::Timestamp,
) -> Result<Option<Groups>, PyError> {
    // `except (ValueError, TypeError)`, with the ValueError `AddressUnavailable`.
    let caught = ["ValueError", "TypeError", "AddressUnavailable"];
    none_if(groups_of([fact, preset, flags, fetched_at], now), &caught).map(Option::flatten)
}

fn groups_of(args: [&PyValue; 4], now: jiff::Timestamp) -> Result<Option<Groups>, PyError> {
    let [fact, preset, flags, fetched_at] = args;
    let (fact, preset) = (mapping(fact, "fact")?, mapping(preset, "preset")?);
    let (Some(fact_data), Some(preset_data)) = (fact.get("data"), preset.get("data")) else {
        return Ok(None);
    };
    let fact_data = mapping(fact_data, "fact.data")?;
    let mut groups: BTreeSet<&str> = mapping(preset_data, "preset.data")?
        .keys()
        .map(String::as_str)
        .collect();
    for (ts, day) in fact_data {
        groups.extend(
            mapping(day, &format!("fact.data.{ts}"))?
                .keys()
                .map(String::as_str),
        );
    }
    let empty = PyValue::Dict(Dict::new());
    let names = preset.get("sch_names").filter(|v| v.truthy());
    let names = mapping(names.unwrap_or(&empty), "preset.sch_names")?;
    let primary = py_dict! {"kind" => "primary", "name" => "ДТЕК"};
    let origin = preset.get("schedule_source").filter(|v| v.truthy());
    let origin = mapping(origin.unwrap_or(&primary), "schedule_source")?;
    let source = SOURCE_FIELDS
        .iter()
        .filter_map(|name| match origin.get(*name) {
            Some(value @ PyValue::Str(_)) => Some((name.to_string(), value.clone())),
            _ => None,
        });
    let source = PyValue::Dict(source.collect());
    let today = schedule_date(&At::Value(fetched_at), now)?;
    let hidden = matches!(flags.get("showCurSchedule"), Some(PyValue::Bool(false)));
    let mut result = Groups::new();
    for group in groups {
        let mut schedule = group_schedule(Some(group), fact, preset, &today)?;
        if let PyValue::Dict(parts) = &mut schedule {
            if let Some(PyValue::Dict(days)) = parts.get_mut("days") {
                for day in days.values_mut() {
                    if let PyValue::Dict(day) = day {
                        // Callers derive day labels in their timezone from the actual dates.
                        day.shift_remove("label");
                    }
                }
            }
            parts.insert("context_only".into(), PyValue::Bool(hidden));
        }
        let group_name = match names.get(group) {
            Some(PyValue::Str(name)) if !name.is_empty() => name.clone(),
            _ if group.starts_with("GPV") => format!("Черга {}", skip_chars(group, 3)),
            _ => group.to_string(),
        };
        let schedule_source = source.clone();
        let entry = GroupEntry {
            group_name,
            schedule,
            schedule_source,
        };
        result.insert(group.to_string(), entry);
    }
    Ok(Some(result))
}

/// `_snapshot_groups(row)`: the groups of a row of `id,fetched_at,fact_json,preset_json,flags_json`.
fn row_groups(row: &[Value], now: jiff::Timestamp) -> Result<Option<Groups>, PyError> {
    // `except (ValueError, TypeError, zlib.error)`, with their subclasses unpack_json raises.
    let caught = [
        "ValueError",
        "TypeError",
        "error",
        "JSONDecodeError",
        "UnicodeDecodeError",
    ];
    let mut parts = Vec::with_capacity(3);
    for cell in &row[2..5] {
        match none_if(unpack_json(ValueRef::from(cell)), &caught)? {
            Some(value) => parts.push(value),
            None => return Ok(None),
        }
    }
    snapshot_groups(&parts[0], &parts[1], &parts[2], &cell(&row[1]), now)
}

/// The snapshot id of a row (an `INTEGER PRIMARY KEY`, never another type).
fn id_of(row: &[Value]) -> i64 {
    match row.first() {
        Some(Value::Integer(id)) => *id,
        _ => 0,
    }
}

/// `conn.execute(sql, params)` read up to the first row `take` refuses.
fn rows(
    conn: &Connection,
    sql: &str,
    params: Vec<PyValue>,
    mut take: impl FnMut(Vec<Value>) -> Result<bool, PyError>,
) -> Result<(), PyError> {
    let mut prepared = py_sqlite::prepare(conn, sql)?;
    let mut cursor = prepared.execute(&PyValue::List(params))?;
    while let Some(row) = cursor.next_row()? {
        if !take(row)? {
            break;
        }
    }
    Ok(())
}

/// `_last_complete_groups(conn, source_id, version)`: the newest complete observation at or
/// before `version`, `(0, {})` when there is none.
fn last_complete_groups(
    conn: &Connection,
    source_id: &str,
    version: i64,
    now: jiff::Timestamp,
) -> Result<(i64, Groups), PyError> {
    let mut found = (0, Groups::new());
    rows(conn, UNTIL, vec![text(source_id), int(version)], |row| {
        let Some(groups) = row_groups(&row, now)? else {
            return Ok(true);
        };
        found = (id_of(&row), groups);
        Ok(false)
    })?;
    Ok(found)
}

/// `current_groups(conn, source_id)`: the source cursor (its newest snapshot, `0` without one)
/// and every group at the last complete observation.
pub fn current_groups(
    conn: &Connection,
    source_id: &str,
    now: jiff::Timestamp,
) -> Result<(i64, Vec<GroupVersion>), PyError> {
    let mut last = None;
    rows(conn, LAST, vec![text(source_id)], |row| {
        Ok(last.replace(id_of(&row)).is_some())
    })?;
    let Some(cursor) = last else {
        return Ok((0, Vec::new()));
    };
    let (version, groups) = last_complete_groups(conn, source_id, cursor, now)?;
    let source_id = source_id.to_string();
    let items = groups.into_iter().map(|(group, entry)| GroupVersion {
        source_id: source_id.clone(),
        group,
        version,
        occurred_at: None,
        entry,
    });
    Ok((cursor, items.collect()))
}

/// The page size `group_changes` accepts: an `int` (not a `bool`) of 1..=[`GROUP_SNAPSHOT_LIMIT`].
pub fn page_size(limit: &PyValue) -> Result<i64, PyError> {
    match limit {
        PyValue::Int(PyInt::Small(n)) if (1..=GROUP_SNAPSHOT_LIMIT).contains(n) => Ok(*n),
        _ => Err(PyError::new(
            "ValueError",
            "Invalid grouped schedule page size",
        )),
    }
}

/// `_schedule_content(entry)`: the shared schedule and its source (the caption is presentation).
fn content(entry: Option<&GroupEntry>) -> Option<[&PyValue; 2]> {
    entry.map(|entry| [&entry.schedule, &entry.schedule_source])
}

/// `group_changes(conn, source_id, after, limit)`: `(cursor, more, events)` of at most `limit`
/// regional observations after `after`, emitting only actual group changes. The cursor also
/// passes presentation-only and incomplete observations; a page never splits one snapshot.
pub fn group_changes(
    conn: &Connection,
    source_id: &str,
    after: i64,
    limit: i64,
    now: jiff::Timestamp,
) -> Result<(i64, bool, Vec<GroupVersion>), PyError> {
    let limit = page_size(&int(limit))?;
    let mut page = Vec::new();
    let params = vec![text(source_id), int(after), int(limit + 1)];
    rows(conn, AFTER, params, |row| {
        page.push(row);
        Ok(true)
    })?;
    if page.is_empty() {
        return Ok((after, false, Vec::new()));
    }
    let (_, mut previous) = last_complete_groups(conn, source_id, after, now)?;
    let more = page.len() as i64 > limit;
    page.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    let mut events = Vec::new();
    for row in &page {
        let Some(groups) = row_groups(row, now)? else {
            continue;
        };
        for group in previous
            .keys()
            .chain(groups.keys())
            .collect::<BTreeSet<_>>()
        {
            let (before, entry) = (previous.get(group), groups.get(group));
            let same = match (content(before), content(entry)) {
                (Some([a, b]), Some([c, d])) => py_eq(a, c) && py_eq(b, d),
                (a, b) => a.is_none() && b.is_none(),
            };
            if same {
                continue;
            }
            let Some(shown) = entry.or(before) else {
                continue;
            };
            let entry = entry.cloned().unwrap_or_else(|| GroupEntry {
                group_name: shown.group_name.clone(),
                schedule: PyValue::Null,
                schedule_source: PyValue::Null,
            });
            let (version, occurred_at) = (id_of(row), Some(row[1].clone()));
            let (source_id, group) = (source_id.to_string(), group.clone());
            events.push(GroupVersion {
                source_id,
                group,
                version,
                occurred_at,
                entry,
            });
        }
        previous = groups;
    }
    Ok((page.last().map_or(after, |row| id_of(row)), more, events))
}
