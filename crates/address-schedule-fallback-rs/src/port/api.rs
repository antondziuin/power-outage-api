//! The Rust API of `address_schedule_fallback.py`: read-only reference schedules for addresses
//! whose DTEK group is unknown (a cached group hint plus the latest regional snapshot), never a
//! house observation, and the fingerprints that decide when a reference changed.
//!
//! The clock is a parameter: `now` is what the original's `utcnow()` would read.

use std::collections::{BTreeSet, HashMap};

use address_model_rs::port::api::{ADDRESS_UNAVAILABLE, group_schedule};
use group_lookup_rs::port::api::{GroupHint, cached_group_at};
use py_datetime::{Naive, Zone};
use py_ops::{Dict, get, item, iterate_or, py_dict};
use rusqlite::{Connection, types::Value, types::ValueRef};
use scraper_rs::port::api::source_tz;

pub use config_rs::port::api::Settings;
pub use manual_group_override_rs::port::api::Key;
pub use py_value::{PyError, PyValue};
pub use schedule_fallback_rs::port::api::{Tz, When, timestamp};

/// The hour statuses a reference day may hold (`HourStatus`).
pub const STATUSES: [&str; 7] = ["yes", "no", "maybe", "first", "second", "mfirst", "msecond"];
/// `schedule_fallback_max_age_seconds` when the settings object has none.
pub const DEFAULT_MAX_AGE: f64 = 86400.0;
/// How far a publication may lie after `now`, in seconds.
pub const FUTURE_TOLERANCE: f64 = 300.0;
/// The fields a reference fingerprint covers.
#[rustfmt::skip]
pub const FIELDS: [&str; 5] = ["status", "groups", "group_confirmed", "display_schedule", "lines"];
pub const PENDING_MESSAGE: &str = "Резервний довідник вказує можливу чергу. Прив’язка потребує підтвердження ДТЕК; статус світла в будинку невідомий.";
pub const STATE_MESSAGE: &str = "Резервний довідник вказує можливу чергу. Це не змінює підтверджений статус будинку; прив’язка потребує підтвердження ДТЕК.";
pub const MANUAL_MESSAGE: &str = "Адміністратор задав чергу вручну. Прив’язка потребує підтвердження ДТЕК; це довідковий графік, а не підтверджений статус світла в будинку.";

/// What the unit reads from its `settings` argument with `getattr`: `group_lookup_enabled`
/// (default true) and `schedule_fallback_max_age_seconds` (default 86400).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReferenceSettings {
    pub group_lookup_enabled: bool,
    pub max_age_seconds: f64,
}

impl Default for ReferenceSettings {
    /// `settings=None`.
    fn default() -> Self {
        ReferenceSettings {
            group_lookup_enabled: true,
            max_age_seconds: DEFAULT_MAX_AGE,
        }
    }
}

impl From<&Settings> for ReferenceSettings {
    fn from(settings: &Settings) -> Self {
        ReferenceSettings {
            group_lookup_enabled: settings.group_lookup_enabled,
            max_age_seconds: settings.schedule_fallback_max_age_seconds,
        }
    }
}

/// `type(value).__name__` of what `sqlite3` reads, by rusqlite's `Type` (Null, Integer, Real,
/// Text, Blob).
const PY_TYPES: [&str; 5] = ["NoneType", "int", "float", "str", "bytes"];

fn sql(e: rusqlite::Error) -> PyError {
    db_rs::port::api::sqlite_error(e)
}

/// `confirmed_groups(state)`: the state has a line with a non-blank `str` group.
pub fn confirmed_groups(state: Option<&PyValue>) -> Result<bool, PyError> {
    let Some(state) = state.filter(|s| s.truthy()) else {
        return Ok(false);
    };
    let empty = PyValue::List(Vec::new());
    let lines = get(state, "lines")?.unwrap_or(&empty);
    for line in py_ops::iterate(lines)? {
        if let Some(PyValue::Str(group)) = get(&line, "group")?
            && !py_text::strip(group).is_empty()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `reference_buildings(conn, source_id, settlement, street, settings=...)`: the buildings of a
/// street with a cached or manual group hint that is still valid at `now`, sorted.
pub fn reference_buildings(
    conn: &Connection,
    source_id: &str,
    settlement: &str,
    street: &str,
    settings: &ReferenceSettings,
    now: jiff::Timestamp,
) -> Result<Vec<String>, PyError> {
    if !settings.group_lookup_enabled {
        return Ok(Vec::new());
    }
    let (mut candidates, mut types) = (BTreeSet::new(), BTreeSet::new());
    for table in ["address_group_lookup_cache", "address_group_overrides"] {
        let exists = "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?";
        if query_row(conn, exists, &table)?.is_none() {
            continue;
        }
        let query = format!(
            "SELECT building FROM {table}
                WHERE source_id=? AND settlement=? AND street=? AND group_code IS NOT NULL"
        );
        let mut statement = conn.prepare(&query).map_err(sql)?;
        let rows = statement.query_map([source_id, settlement, street], |r| r.get::<_, Value>(0));
        for building in rows.map_err(sql)? {
            let building = building.map_err(sql)?;
            types.insert(PY_TYPES[building.data_type() as usize]);
            // A building that is not text has no valid hint (`_supported`).
            if let Value::Text(building) = building {
                candidates.insert(building);
            }
        }
    }
    // `sorted(candidates)` orders numbers among themselves only. Which pair of types Python
    // meets first depends on string hashes; the message names the two first in name order.
    let kind = |t: &&'static str| if *t == "float" { "int" } else { *t };
    if let Some(a) = types.first()
        && let Some(b) = types.iter().find(|b| kind(b) != kind(a))
    {
        let message = format!("'<' not supported between instances of '{a}' and '{b}'");
        return Err(PyError::new("TypeError", message));
    }
    let now = group_lookup_rs::port::api::naive(now);
    let mut out = Vec::new();
    for building in candidates {
        let key = [source_id, settlement, street, &building].map(str::to_string);
        if cached_group_at(conn, &key, now)?.is_some() {
            out.push(building);
        }
    }
    Ok(out)
}

/// A row as `sqlite3.Row` reads it: columns by name, ignoring ASCII case.
#[derive(Clone, Debug, PartialEq)]
pub struct Row(pub Vec<(String, Value)>);

impl Row {
    fn read(row: &rusqlite::Row<'_>) -> Result<Row, PyError> {
        let statement = row.as_ref();
        let mut out = Vec::new();
        for (i, name) in statement.column_names().into_iter().enumerate() {
            out.push((name.to_string(), row.get::<_, Value>(i).map_err(sql)?));
        }
        Ok(Row(out))
    }

    /// `row[name]` (`IndexError` when the row has no such column).
    pub fn get(&self, name: &str) -> Result<&Value, PyError> {
        self.0
            .iter()
            .find(|(column, _)| column.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
            .ok_or_else(|| PyError::new("IndexError", "No item with that key"))
    }
}

fn query_row(
    conn: &Connection,
    query: &str,
    param: &dyn rusqlite::ToSql,
) -> Result<Option<Row>, PyError> {
    let mut statement = conn.prepare(query).map_err(sql)?;
    let mut rows = statement.query([param]).map_err(sql)?;
    rows.next().map_err(sql)?.map(Row::read).transpose()
}

/// The latest regional snapshot of a source with its unpacked preset and fact (`_regional`).
#[derive(Clone, Debug, PartialEq)]
pub struct Regional {
    pub row: Row,
    pub preset: PyValue,
    pub fact: PyValue,
}

impl Regional {
    fn unpack(row: Row) -> Result<Regional, PyError> {
        let unpack = |name| db_rs::port::api::unpack_json(ValueRef::from(row.get(name)?));
        let preset = unpack("preset_json")?;
        let fact = unpack("fact_json")?;
        Ok(Regional { row, preset, fact })
    }
}

/// The `regional` memo dict: the unpacked regional snapshot per source, shared between houses
/// and read again only when a newer snapshot row exists.
#[derive(Clone, Debug, Default)]
pub struct RegionalMemo(pub HashMap<String, Regional>);

/// `_regional(conn, source_id, memo)`.
pub fn regional(
    conn: &Connection,
    source_id: &str,
    memo: Option<&mut RegionalMemo>,
) -> Result<Option<Regional>, PyError> {
    let Some(memo) = memo else {
        let query = "SELECT * FROM snapshots WHERE source_id=? ORDER BY id DESC LIMIT 1";
        return query_row(conn, query, &source_id)?
            .map(Regional::unpack)
            .transpose();
    };
    let query = "SELECT id FROM snapshots WHERE source_id=? ORDER BY id DESC LIMIT 1";
    let Some(latest) = query_row(conn, query, &source_id)? else {
        return Ok(None);
    };
    let latest = latest.0.into_iter().next().map_or(Value::Null, |(_, v)| v);
    if let Some(cached) = memo.0.get(source_id)
        && *cached.row.get("id")? == latest
    {
        return Ok(Some(cached.clone()));
    }
    let query =
        "SELECT id,source_update,fetched_at,preset_json,fact_json FROM snapshots WHERE id=?";
    let row = query_row(conn, query, &latest)?;
    // INFALLIBLE: the row whose id was just read; the original would fail on None[...] too.
    let row =
        row.ok_or_else(|| PyError::new("TypeError", "'NoneType' object is not subscriptable"))?;
    let cached = Regional::unpack(row)?;
    memo.0.insert(source_id.to_string(), cached.clone());
    Ok(Some(cached))
}

fn kyiv_date(now: &When) -> Result<(i64, i64, i64), PyError> {
    if now.tz == Tz::Kyiv {
        return Ok(now.local.ymd());
    }
    let aware = py_datetime::Aware {
        local: now.local,
        offset: now.offset,
    };
    Zone(source_tz())
        .astimezone(aware)
        .map(|at| at.local.ymd())
        .ok_or_else(|| PyError::new("OverflowError", py_datetime::OUT_OF_RANGE))
}

/// `_timestamp(row["source_update"]) or _timestamp(row["fetched_at"])`.
fn published(row: &Row) -> Result<Option<When>, PyError> {
    let at = |name| -> Result<Option<When>, PyError> {
        Ok(match row.get(name)? {
            Value::Text(text) => timestamp(Some(&PyValue::Str(text.clone()))),
            _ => None,
        })
    };
    Ok(match at("source_update")? {
        Some(at) => Some(at),
        None => at("fetched_at")?,
    })
}

/// `set(hours) == {"1", ..., "24"}` and every value a status.
fn complete_day(hours: Option<&PyValue>) -> bool {
    let Some(PyValue::Dict(hours)) = hours else {
        return false;
    };
    hours.len() == 24
        && hours.iter().all(|(k, v)| {
            (1..=24).any(|h: u32| h.to_string() == *k)
                && matches!(v, PyValue::Str(s) if STATUSES.contains(&s.as_str()))
        })
}

/// `reference_schedule(conn, key, state, settings=..., now=..., regional=...)`: the reference
/// graph of a house whose group is only hinted, or `None` (lookup disabled, a confirmed group,
/// no valid hint). `now` is the caller's time (`utcnow()` when the original gets `None`).
pub fn reference_schedule(
    conn: &Connection,
    key: &Key,
    state: Option<&PyValue>,
    settings: &ReferenceSettings,
    now: &When,
    memo: Option<&mut RegionalMemo>,
) -> Result<Option<PyValue>, PyError> {
    let state = state.filter(|s| !matches!(s, PyValue::Null));
    if !settings.group_lookup_enabled || confirmed_groups(state)? {
        return Ok(None);
    }
    let utc = Naive(now.local.0 - now.offset);
    let Some(hint) = cached_group_at(conn, key, utc)? else {
        return Ok(None);
    };
    let hint_value = hint.to_py();
    let group = hint.group().to_string();
    let message = match (&hint, state) {
        (GroupHint::Manual(_), _) => MANUAL_MESSAGE,
        (_, Some(_)) => STATE_MESSAGE,
        _ => PENDING_MESSAGE,
    };
    let mut result = py_dict! {
        "status" => "schedule_pending", "groups" => PyValue::List(vec![PyValue::Str(group.clone())]),
        "group_confirmed" => false, "group_source" => item(&hint_value, "provenance")?.clone(),
        "schedule_source" => PyValue::Null, "display_schedule" => false,
        "lines" => PyValue::List(Vec::new()), "message" => message,
    };
    let Some(snapshot) = regional(conn, &key[0], memo)? else {
        return Ok(Some(result));
    };
    let (PyValue::Dict(preset), PyValue::Dict(fact)) = (&snapshot.preset, &snapshot.fact) else {
        return Ok(Some(result));
    };
    let Some(PyValue::Dict(data)) = fact.get("data") else {
        return Ok(Some(result));
    };
    let (y, m, d) = kyiv_date(now)?;
    // INFALLIBLE: a date of years 1..=9999 at midnight.
    let midnight = Naive::new(y, m, d, 0, 0, 0, 0).unwrap_or(Naive(0));
    let today = When::kyiv(midnight);
    let today_ts = Naive(today.local.0 - today.offset)
        .unix_us()
        .div_euclid(1_000_000);
    let hours = match data.get(&today_ts.to_string()) {
        Some(PyValue::Dict(groups)) => groups.get(&group),
        _ => None,
    };
    let published = published(&snapshot.row)?;
    // `timedelta.total_seconds()`; written as the original's `>` so a NaN limit compares alike.
    let stale = published.is_none_or(|p| {
        now.minus(&p) as f64 / 1e6 > settings.max_age_seconds
            || p.minus(now) as f64 / 1e6 > FUTURE_TOLERANCE
    });
    if stale || !complete_day(hours) {
        return Ok(Some(result));
    }
    // `{**fact, "today": ...}`: _group_schedule reads only fact["data"].
    let schedule = match group_schedule(Some(&group), fact, preset, &midnight.date_iso()) {
        Ok(schedule) => schedule,
        Err(e) if [ADDRESS_UNAVAILABLE, "TypeError", "ValueError"].contains(&e.class) => {
            return Ok(Some(result));
        }
        Err(e) => return Err(e),
    };
    let mut schedule = schedule.into_dict().unwrap_or_default();
    schedule.insert("context_only".into(), PyValue::Bool(true));
    let group_name = match preset.get("sch_names") {
        Some(PyValue::Dict(names)) => names
            .get(&group)
            .cloned()
            .unwrap_or(PyValue::Str(group.clone())),
        _ => PyValue::Str(group.clone()),
    };
    let source = match preset.get("schedule_source") {
        Some(source) if source.truthy() => source.clone(),
        _ => py_dict! {"kind" => "primary", "name" => "ДТЕК"},
    };
    let applicable_false = match state {
        Some(state) if state.truthy() => matches!(
            get(state, "schedule_applicable")?,
            Some(PyValue::Bool(false))
        ),
        _ => false,
    };
    let line = py_dict! {
        "id" => "reference-1", "label" => "Довідковий графік черги", "group" => group.as_str(),
        "group_name" => group_name, "schedule" => PyValue::Dict(schedule),
    };
    if let PyValue::Dict(map) = &mut result {
        map.insert("status".into(), PyValue::Str("available".into()));
        map.insert("schedule_source".into(), source);
        map.insert("display_schedule".into(), PyValue::Bool(!applicable_false));
        map.insert("lines".into(), PyValue::List(vec![line]));
    }
    Ok(Some(result))
}

fn content_hash(fields: Dict) -> String {
    db_rs::port::api::content_hash(&PyValue::Dict(fields))
}

/// `reference_fingerprint(reference)`: the hash of the fields API and MQTT clients see change
/// (status, groups, group_confirmed, display_schedule, lines), not of collection metadata.
pub fn reference_fingerprint(reference: Option<&PyValue>) -> Result<Option<String>, PyError> {
    let Some(reference) = reference else {
        return Ok(None);
    };
    let mut fields = Dict::new();
    for name in FIELDS {
        fields.insert(name.into(), item(reference, name)?.clone());
    }
    Ok(Some(content_hash(fields)))
}

/// A line without the `label` of its schedule's days (`unlabelled`).
pub fn unlabelled(line: &PyValue) -> PyValue {
    let mut line = line.clone();
    if let PyValue::Dict(map) = &mut line
        && let Some(PyValue::Dict(schedule)) = map.get_mut("schedule")
        && let Some(PyValue::Dict(days)) = schedule.get_mut("days")
    {
        for day in days.values_mut() {
            if let PyValue::Dict(day) = day {
                day.shift_remove("label");
            }
        }
    }
    line
}

/// `reference_content_fingerprint(reference)`: [`reference_fingerprint`] without day labels, so
/// a Kyiv date change with the same hours is not a change (materialized references and their
/// journal events; MQTT keeps the labelled one).
pub fn reference_content_fingerprint(
    reference: Option<&PyValue>,
) -> Result<Option<String>, PyError> {
    let Some(reference) = reference else {
        return Ok(None);
    };
    let field = |name| -> Result<PyValue, PyError> {
        Ok(get(reference, name)?.cloned().unwrap_or(PyValue::Null))
    };
    let mut fields = Dict::new();
    for name in &FIELDS[..4] {
        fields.insert(name.to_string(), field(name)?);
    }
    let lines = iterate_or(get(reference, "lines")?)?;
    let lines = lines.iter().map(|line| unlabelled(line)).collect();
    fields.insert("lines".into(), PyValue::List(lines));
    Ok(Some(content_hash(fields)))
}
