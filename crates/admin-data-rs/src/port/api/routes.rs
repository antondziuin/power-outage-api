//! The handlers of the seven routes (`app/main.py:695-1060`) after FastAPI validated their
//! parameters, over the door's [`Store`]. Each follows the original's Python step by step:
//! where the original raises (its 500 and log line), the port returns [`Fallback`] and the
//! original answers.

use indexmap::IndexMap;
use public_data_rs::port::api::{Fallback, Outcome};
use py_ops::py_eq;
use py_value::{PyInt, PyValue};
use rusqlite::types::{Value as Cell, ValueRef};

use super::catalog::{self, Catalog};
use super::store::{Changes, Row, Store, column, truthy};

type Dict = IndexMap<String, PyValue>;

/// The sections of `changes` (`app/db.py:109-113`).
const SECTION_PRESET: &str = "preset_schedule";
const SECTION_FACT: &str = "fact_schedule";

/// A dict in the order of its pairs.
fn dict<const N: usize>(pairs: [(&str, PyValue); N]) -> PyValue {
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

fn int(value: i64) -> PyValue {
    PyValue::Int(PyInt::Small(value))
}

/// A column the answer shows, as `sqlite3` returns it and pydantic writes it: `bytes` are
/// written as their UTF-8 text (`ser_json_bytes="utf8"`); bytes that are not UTF-8 make
/// pydantic raise, the original's 500.
pub fn shown(cell: &Cell) -> Result<PyValue, Fallback> {
    Ok(match cell {
        Cell::Null => PyValue::Null,
        Cell::Integer(i) => int(*i),
        Cell::Real(x) => PyValue::Float(*x),
        Cell::Text(t) => text(t),
        Cell::Blob(b) => match std::str::from_utf8(b) {
            Ok(t) => text(t),
            Err(_) => return Err(Fallback("bytes pydantic cannot write")),
        },
    })
}

fn shown_column(row: &Row, name: &str) -> Result<PyValue, Fallback> {
    shown(column(row, name)?)
}

/// `_stored_parts(row)`: the four JSON columns decoded in this order, `address_catalog` taken
/// out of the preset (`preset.pop`, which needs a dict).
#[derive(Debug, Clone)]
pub struct Parts {
    pub preset: Dict,
    pub fact: PyValue,
    pub messages: PyValue,
    pub flags: PyValue,
}

fn json(row: &Row, name: &str) -> Result<PyValue, Fallback> {
    db_rs::port::api::unpack_json(ValueRef::from(column(row, name)?))
        .map_err(|_| Fallback("a JSON column that does not decode"))
}

pub fn parts(row: &Row) -> Result<Parts, Fallback> {
    let mut preset = json(row, "preset_json")?
        .into_dict()
        .map_err(|_| Fallback("a preset that is not a dict"))?;
    preset.shift_remove("address_catalog");
    Ok(Parts {
        preset,
        fact: json(row, "fact_json")?,
        messages: json(row, "messages_json")?,
        flags: json(row, "flags_json")?,
    })
}

/// `snapshot_data(row)` with the catalogue: the preset gets `address_catalog` back, at its end.
fn with_catalog(mut preset: Dict, catalog: &Catalog) -> Dict {
    if let Some(native) = &catalog.address_catalog {
        preset.insert("address_catalog".to_string(), native.clone());
    }
    preset
}

/// `x or {}` where the original then uses the result as a dict (`.get`, `.items()`, `set()`
/// and `.get` of its items): a value that is truthy and not a dict makes it raise.
fn or_dict<'a>(value: Option<&'a PyValue>, empty: &'a Dict) -> Result<&'a Dict, Fallback> {
    match value {
        Some(PyValue::Dict(map)) => Ok(map),
        Some(other) if other.truthy() => Err(Fallback("a value used as a dict is not one")),
        _ => Ok(empty),
    }
}

/// `.get(key, default)` of `(preset.get(name) or {})`.
fn get_or<'a>(
    preset: &'a Dict,
    name: &str,
    key: &str,
    empty: &'a Dict,
) -> Result<Option<&'a PyValue>, Fallback> {
    Ok(or_dict(preset.get(name), empty)?.get(key))
}

/// `sorted(set(a) | set(b))` of two dicts' keys.
fn keys<'a>(a: &'a Dict, b: &'a Dict) -> Vec<&'a String> {
    let mut keys: Vec<&String> = a.keys().chain(b.keys()).collect();
    keys.sort();
    keys.dedup();
    keys
}

/// `(r["entity"] or "").split("/")`: `None` where the original raises (an int or float that is
/// not 0, or non-empty bytes: neither has a `split` taking a str).
fn entity_parts(row: &Row) -> Result<Vec<String>, Fallback> {
    match column(row, "entity")? {
        Cell::Text(entity) => Ok(entity.split('/').map(str::to_string).collect()),
        other if truthy(other) => Err(Fallback("an entity that is not a str")),
        _ => Ok(vec![String::new()]),
    }
}

/// `GET /api/v1/snapshot`: `_require_snapshot(db_, snapshot_id)` with the current catalogue.
pub fn snapshot(store: &Store, source: &str, id: Option<i64>) -> Result<Outcome, Fallback> {
    let row = match id {
        None => store.latest_snapshot(source)?,
        Some(id) => store.snapshot(id, source)?,
    };
    let Some(row) = row else {
        return Ok(match id {
            Some(_) => Outcome::Error(404, "Знімок цього джерела не знайдено".to_string()),
            None => Outcome::Error(503, "Дані ще не отримано, спробуйте пізніше".to_string()),
        });
    };
    let parts = parts(&row)?;
    let catalog = catalog::current(store.catalog(source)?.as_ref())?;
    let mut out = Dict::new();
    out.insert("source_id".to_string(), text(source));
    for name in [
        "id",
        "fetched_at",
        "content_hash",
        "source_update",
        "today_ts",
        "today_date",
        "week_day_index",
    ] {
        out.insert(name.to_string(), shown_column(&row, name)?);
    }
    let streets = catalog.streets.iter().map(|street| text(street)).collect();
    out.insert("streets".to_string(), PyValue::List(streets));
    let preset = with_catalog(parts.preset, &catalog);
    out.insert("preset".to_string(), PyValue::Dict(preset));
    out.insert("fact".to_string(), parts.fact);
    out.insert("messages".to_string(), parts.messages);
    out.insert("flags".to_string(), parts.flags);
    Ok(Outcome::Data(PyValue::Dict(out)))
}

/// `GET /api/v1/streets`.
pub fn streets(
    store: &Store,
    source: &str,
    q: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<Outcome, Fallback> {
    let rows = store.streets(source, q, limit, offset)?;
    let total = store.count_streets(source, q)?;
    let streets = rows
        .iter()
        .map(|row| {
            Ok(dict([
                ("name", shown_column(row, "name")?),
                ("active", PyValue::Bool(truthy(column(row, "active")?))),
                ("status", text("present")),
                ("first_seen_at", shown_column(row, "first_seen_at")?),
                ("last_seen_at", shown_column(row, "last_seen_at")?),
            ]))
        })
        .collect::<Result<Vec<PyValue>, Fallback>>()?;
    Ok(Outcome::Data(dict([
        ("count", int(rows.len() as i64)),
        ("total", int(total)),
        ("streets", PyValue::List(streets)),
    ])))
}

/// `_change_dict(row)`.
fn change(row: &Row) -> Result<PyValue, Fallback> {
    let mut out = Dict::new();
    for name in [
        "source_id",
        "id",
        "snapshot_id",
        "prev_snapshot_id",
        "detected_at",
        "section",
        "change_type",
        "entity",
        "old_value",
        "new_value",
    ] {
        out.insert(name.to_string(), shown_column(row, name)?);
    }
    Ok(PyValue::Dict(out))
}

/// `GET /api/v1/changes`; `since` is `iso(utcnow() - timedelta(hours=hours))` when `hours`.
pub fn changes(
    store: &Store,
    source: &str,
    section: Option<&str>,
    entity: Option<&str>,
    since: Option<String>,
    limit: i64,
) -> Result<Outcome, Fallback> {
    let filter = Changes {
        section,
        entity,
        entity_pattern: None,
        since,
        limit,
    };
    let rows = store.changes(source, &filter)?;
    let changes = rows.iter().map(change).collect::<Result<Vec<_>, _>>()?;
    Ok(Outcome::Data(dict([
        ("count", int(changes.len() as i64)),
        ("changes", PyValue::List(changes)),
    ])))
}

/// `GET /api/v1/history/fact`.
pub fn fact_history(
    store: &Store,
    source: &str,
    group: Option<&str>,
    since: String,
    limit: i64,
) -> Result<Outcome, Fallback> {
    let filter = Changes {
        section: Some(SECTION_FACT),
        entity: None,
        entity_pattern: group
            .filter(|group| !group.is_empty())
            .map(|group| db_rs::port::api::entity_pattern(SECTION_FACT, group)),
        since: Some(since),
        limit,
    };
    let mut changes = Vec::new();
    for row in store.changes(source, &filter)? {
        let parts = entity_parts(&row)?;
        let [date_ts, group, hour] = parts.as_slice() else {
            continue;
        };
        changes.push(dict([
            ("detected_at", shown_column(&row, "detected_at")?),
            ("date_ts", text(date_ts)),
            ("group", text(group)),
            ("hour", text(hour)),
            ("from", shown_column(&row, "old_value")?),
            ("to", shown_column(&row, "new_value")?),
        ]));
    }
    Ok(Outcome::Data(dict([
        ("group", group.map_or(PyValue::Null, text)),
        ("count", int(changes.len() as i64)),
        ("changes", PyValue::List(changes)),
    ])))
}

/// `_as_int(value)`: CPython's `int()` of a str, `None` where it raises.
fn as_int(value: &str) -> Option<PyInt> {
    py_text::parse_int(value).ok()
}

/// `GET /api/v1/history/{group}`: the changes first, then `_require_snapshot` (503 without a
/// snapshot).
pub fn group_history(
    store: &Store,
    source: &str,
    group: &str,
    day: Option<i64>,
    limit: i64,
) -> Result<Outcome, Fallback> {
    let mut pattern = db_rs::port::api::entity_pattern(SECTION_PRESET, group);
    if let Some(day) = day {
        pattern = format!("{}{day}/%", pattern.strip_suffix('%').unwrap_or(&pattern));
    }
    let filter = Changes {
        section: Some(SECTION_PRESET),
        entity: None,
        entity_pattern: Some(pattern),
        since: None,
        limit,
    };
    let mut changes = Vec::new();
    for row in store.changes(source, &filter)? {
        let parts = entity_parts(&row)?;
        let [_, d, hour] = parts.as_slice() else {
            continue;
        };
        let (Some(d), Some(hour)) = (as_int(d), as_int(hour)) else {
            continue;
        };
        if day.is_some_and(|day| d != PyInt::Small(day)) {
            continue;
        }
        changes.push(dict([
            ("detected_at", shown_column(&row, "detected_at")?),
            ("day", PyValue::Int(d)),
            ("hour", PyValue::Int(hour)),
            ("from", shown_column(&row, "old_value")?),
            ("to", shown_column(&row, "new_value")?),
        ]));
    }
    let Some(row) = store.latest_snapshot(source)? else {
        return Ok(Outcome::Error(
            503,
            "Дані ще не отримано, спробуйте пізніше".to_string(),
        ));
    };
    let parts = parts(&row)?;
    let empty = Dict::new();
    let name = get_or(&parts.preset, "sch_names", group, &empty)?
        .map_or_else(|| text(group), Clone::clone);
    let current = get_or(&parts.preset, "data", group, &empty)?.map_or(PyValue::Null, Clone::clone);
    Ok(Outcome::Data(dict([
        ("group", text(group)),
        ("name", name),
        ("current", current),
        ("changes", PyValue::List(changes)),
    ])))
}

/// `GET /api/v1/snapshots`; `since` is `iso(utcnow() - timedelta(hours=hours or 24))`.
pub fn snapshots(
    store: &Store,
    source: &str,
    since: &str,
    only_changed: bool,
    limit: i64,
) -> Result<Outcome, Fallback> {
    let mut items = Vec::new();
    for row in store.snapshots_between(source, since, limit)? {
        let changed = truthy(column(&row, "changed")?);
        if !changed && only_changed {
            continue;
        }
        items.push(dict([
            ("id", shown_column(&row, "id")?),
            ("fetched_at", shown_column(&row, "fetched_at")?),
            ("changed", PyValue::Bool(changed)),
            ("content_hash", shown_column(&row, "content_hash")?),
            ("source_update", shown_column(&row, "source_update")?),
        ]));
    }
    Ok(Outcome::Data(dict([
        ("count", int(items.len() as i64)),
        ("snapshots", PyValue::List(items)),
    ])))
}

/// `_collect_cells(out, section, prefix, old_cells, new_cells)`.
fn collect_cells(out: &mut Vec<PyValue>, section: &str, prefix: &str, old: &Dict, new: &Dict) {
    let none = PyValue::Null;
    for slot in keys(old, new) {
        let o = old.get(slot).unwrap_or(&none);
        let n = new.get(slot).unwrap_or(&none);
        if !py_eq(o, n) {
            out.push(dict([
                ("section", text(section)),
                ("entity", PyValue::Str(format!("{prefix}/{slot}"))),
                ("from", o.clone()),
                ("to", n.clone()),
            ]));
        }
    }
}

/// `{f"{d}/{h}": s for d, hrs in days.items() for h, s in hrs.items()}`: every `hrs` must be a
/// dict.
fn flat(days: &Dict) -> Result<Dict, Fallback> {
    let mut out = Dict::new();
    for (d, hours) in days {
        let PyValue::Dict(hours) = hours else {
            return Err(Fallback("hours that are not a dict"));
        };
        for (h, status) in hours {
            out.insert(format!("{d}/{h}"), status.clone());
        }
    }
    Ok(out)
}

/// `GET /api/v1/diff`: the cells of `preset.data` and `fact.data` that differ, then the
/// messages and the flags.
pub fn diff(store: &Store, source: &str, from: i64, to: i64) -> Result<Outcome, Fallback> {
    let (a, b) = (store.snapshot(from, source)?, store.snapshot(to, source)?);
    let (Some(a), Some(b)) = (a, b) else {
        return Ok(Outcome::Error(404, "Знімок не знайдено".to_string()));
    };
    let (old, new) = (parts(&a)?, parts(&b)?);
    // `snapshot_data` reads (and checks) the current catalogue for each; the diff shows none
    // of it.
    catalog::current(store.catalog(source)?.as_ref())?;
    let empty = Dict::new();
    let mut out = Vec::new();
    let (old_data, new_data) = (
        or_dict(old.preset.get("data"), &empty)?,
        or_dict(new.preset.get("data"), &empty)?,
    );
    for group in keys(old_data, new_data) {
        let o_days = or_dict(old_data.get(group), &empty)?;
        let n_days = or_dict(new_data.get(group), &empty)?;
        collect_cells(
            &mut out,
            SECTION_PRESET,
            group,
            &flat(o_days)?,
            &flat(n_days)?,
        );
    }
    let (PyValue::Dict(old_fact), PyValue::Dict(new_fact)) = (&old.fact, &new.fact) else {
        return Err(Fallback("a fact that is not a dict"));
    };
    let (old_data, new_data) = (
        or_dict(old_fact.get("data"), &empty)?,
        or_dict(new_fact.get("data"), &empty)?,
    );
    for day_ts in keys(old_data, new_data) {
        let o_groups = or_dict(old_data.get(day_ts), &empty)?;
        let n_groups = or_dict(new_data.get(day_ts), &empty)?;
        for group in keys(o_groups, n_groups) {
            let o_cells = or_dict(o_groups.get(group), &empty)?;
            let n_cells = or_dict(n_groups.get(group), &empty)?;
            collect_cells(
                &mut out,
                SECTION_FACT,
                &format!("{day_ts}/{group}"),
                o_cells,
                n_cells,
            );
        }
    }
    for (section, o, n) in [
        ("messages", &old.messages, &new.messages),
        ("flags", &old.flags, &new.flags),
    ] {
        if !py_eq(o, n) {
            out.push(dict([
                ("section", text(section)),
                ("entity", PyValue::Null),
                ("from", o.clone()),
                ("to", n.clone()),
            ]));
        }
    }
    Ok(Outcome::Data(dict([
        ("from", int(from)),
        ("to", int(to)),
        ("identical", PyValue::Bool(out.is_empty())),
        ("count", int(out.len() as i64)),
        ("changes", PyValue::List(out)),
    ])))
}
