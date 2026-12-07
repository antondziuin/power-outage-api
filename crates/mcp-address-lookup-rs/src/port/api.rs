//! Bounded public address discovery over cached provider facts (`app/mcp_address_lookup.py`).
//!
//! One read-only snapshot of the power database per call, through the MCP reader's limits and
//! authorizer, restricted to the public tables: the street catalogue, the shared projection, the
//! cached street responses and their heads, street checks and regional snapshots. The clock is a
//! parameter `now` (the original's `datetime.now`); the scan deadline is a monotonic clock.

use address_model_rs::port::api::{ADDRESS_UNAVAILABLE, At, Query, Regional};
use address_model_rs::port::api::{current_schedule_state, normalize_building};
use address_service_rs::port::api::{compose_context, normalization_response};
use address_state_view_rs::port::api::freshness_metadata;
use indexmap::IndexMap;
use jiff::Timestamp;
use mcp_data_rs::port::api::{Authorizer, McpReader, Schema, integer, query_slot, schema};
use py_sqlite_rows::{Cell, SqlError, each};
use py_value::{PyError, PyValue};
use rusqlite::limits::Limit;
use rusqlite::{Connection, OpenFlags, ToSql};
use sources_rs::port::api::Source;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use zlib_rs::{Inflate, InflateFlush, Status};

pub mod text;
pub use text::{normalized_building, words};

pub const MAX_SCAN_SECONDS: f64 = 5.0;
pub const MAX_SCAN_ROWS: i64 = 100_000;
pub const MAX_SCAN_BYTES: i64 = 32 * 1024 * 1024;
pub const MAX_STREET_CANDIDATES: i64 = 100;
pub const MAX_SUGGESTED_STREETS: i64 = 20;
pub const MIN_STREET_SCORE: f64 = 0.88;
pub const MIN_SUGGESTED_STREET_SCORE: f64 = 0.75;
pub const PARTIAL_STREET_SCORE: f64 = 0.95;
pub const MAX_SUGGESTED_HOUSE_DISTANCE: u32 = 5;
pub const MAX_STATE_FEEDS: i64 = 32;
pub const MAX_PUBLIC_STATE_BYTES: i64 = 256 * 1024;
pub const ADDRESS_LOOKUP_UNAVAILABLE: &str = "AddressLookupUnavailable";
/// `_PUBLIC_CONTEXT_SQL`: only the normalization inputs of a cached request record.
pub const PUBLIC_CONTEXT_SQL: &str = "json_extract(r.latest_request_json,\n    '$.context.fact', '$.context.preset', '$.context.messages.under-discon',\n    '$.context.cekText', '$.context.flags.showCurOutage'),\n    json_type(r.latest_request_json, '$.context.messages'),\n    json_type(r.latest_request_json, '$.context.flags')";
pub const PUBLIC_TABLES: [&str; 7] = [
    "source_catalogs",
    "integration_addresses",
    "address_building_heads",
    "address_street_heads",
    "address_street_responses",
    "address_street_checks",
    "snapshots",
];
pub const NOTICE: &str = "Cached public provider information only. Schedules are plans, not measured electricity. Ask the user to select an address when ambiguous or suggested; never choose a nearby house. Saving an address or choosing notification destinations uses the bot's verified current-user setup flow.";
const LOCATION_NOTICE: &str = "Location matches come from the configured source and cached settlement catalogues. Unknown means unconfirmed, never unsupported. Do not ask for a provider when one source is resolved.";
const UNAVAILABLE_NOTICE: &str = "Cached address lookup is temporarily unavailable. Keep the previously selected address; do not ask the user to rewrite it.";
const READ_LIMIT: &str =
    "Public cached address search exceeded its read limit; specify a source and settlement";
const NOT_FINISHED: &str =
    "Public cached address search could not finish; specify a source and settlement";
const FEEDS_LIMIT: &str = "Cached public address feeds exceed the read limit";
pub const CATALOG_SQL: &str = "SELECT data FROM source_catalogs WHERE source_id=?";
pub const VIEWS_SQL: &str = "SELECT name FROM sqlite_master WHERE type='view'";
pub const PROJECTION_SQL: &str = "SELECT building,state_json,last_checked_at,updated_at,is_stale,availability\n            FROM integration_addresses WHERE source_id=? AND settlement=? AND street=?";
pub const SNAPSHOT_SQL: &str = "SELECT\n                id,source_update,fact_json,preset_json,flags_json,messages_json\n                FROM snapshots WHERE source_id=? ORDER BY id DESC LIMIT 1";
pub const STREET_HEAD_SQL: &str = "SELECT\n                r.id,h.observed_buildings_json,r.last_checked_at,r.fetched_at\n                FROM address_street_heads h JOIN address_street_responses r ON r.id=h.response_id\n                AND r.source_id=h.source_id AND r.settlement=h.settlement AND r.street=h.street\n                WHERE h.source_id=? AND h.settlement=? AND h.street=?";
pub const CHECKS_SQL: &str = "SELECT last_attempted_at,last_error\n                FROM address_street_checks WHERE source_id=? AND settlement=? AND street=?";
pub const BUILDING_HEADS_SQL: &str = "SELECT h.building,h.response_id,h.last_checked_at,r.fetched_at FROM address_building_heads h\n            JOIN address_street_responses r ON r.id=h.response_id AND r.source_id=h.source_id\n                AND r.settlement=h.settlement AND r.street=h.street\n            WHERE h.source_id=? AND h.settlement=? AND h.street=?";
/// The response query: `SELECT r.raw_json,{_PUBLIC_CONTEXT_SQL}` and its filter.
pub static RESPONSE_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT r.raw_json,{PUBLIC_CONTEXT_SQL}\n                FROM address_street_responses r WHERE r.id=? AND r.source_id=?\n                    AND r.settlement=? AND r.street=?"
    )
});
const STATUSES: [&str; 7] = ["yes", "no", "maybe", "first", "second", "mfirst", "msecond"];

pub type Dict = IndexMap<String, PyValue>;
/// `(source_id, settlement, street)`.
pub type Key = (String, String, String);

/// An exception of the original: its class, `str(exc)` and, for `AddressLookupUnavailable`,
/// its `reason`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub class: &'static str,
    pub message: String,
    pub reason: Option<&'static str>,
}

impl Error {
    pub fn new(class: &'static str, message: impl Into<String>) -> Error {
        let message = message.into();
        Error {
            class,
            message,
            reason: None,
        }
    }

    /// `AddressLookupUnavailable(message, reason=reason)`.
    pub fn unavailable(message: impl Into<String>, reason: &'static str) -> Error {
        Error {
            reason: Some(reason),
            ..Error::new(ADDRESS_LOOKUP_UNAVAILABLE, message)
        }
    }

    fn value(message: impl Into<String>) -> Error {
        Error::new("ValueError", message)
    }

    /// `exc.result()` of an `AddressLookupUnavailable`.
    pub fn result(&self) -> Option<PyValue> {
        let reason = self.reason?;
        let fields = [
            ("lookup_status", s("unavailable")),
            ("reason", s(reason)),
            ("matches", PyValue::List(Vec::new())),
            ("ambiguous", PyValue::Bool(false)),
            ("has_more", PyValue::Bool(false)),
            ("clarification_fields", PyValue::List(Vec::new())),
            ("retry_after_seconds", int(60)),
            ("next_action", s("retry_cached_read")),
            ("notice", s(UNAVAILABLE_NOTICE)),
        ];
        Some(dict(fields))
    }
}

impl From<PyError> for Error {
    fn from(e: PyError) -> Error {
        Error::new(e.class, e.message)
    }
}

impl From<address_service_rs::port::api::Error> for Error {
    fn from(e: address_service_rs::port::api::Error) -> Error {
        Error::new(e.class, e.message)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.class, self.message)
    }
}

impl std::error::Error for Error {}

/// A failure inside the snapshot: an exception of the original, or a `sqlite3.Error`.
enum Fail {
    Sql,
    Py(Error),
}

impl From<SqlError> for Fail {
    fn from(_: SqlError) -> Self {
        Fail::Sql
    }
}

impl From<rusqlite::Error> for Fail {
    fn from(_: rusqlite::Error) -> Self {
        Fail::Sql
    }
}

impl From<Error> for Fail {
    fn from(e: Error) -> Self {
        Fail::Py(e)
    }
}

impl From<PyError> for Fail {
    fn from(e: PyError) -> Self {
        Fail::Py(e.into())
    }
}

fn s(text: &str) -> PyValue {
    PyValue::Str(text.to_string())
}

fn int(n: i64) -> PyValue {
    PyValue::Int(py_value::PyInt::Small(n))
}

fn dict<'a>(items: impl IntoIterator<Item = (&'a str, PyValue)>) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn list(items: impl IntoIterator<Item = String>) -> PyValue {
    PyValue::List(items.into_iter().map(PyValue::Str).collect())
}

/// The module's limits; `Limits::default()` is the original's.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limits {
    pub scan_seconds: f64,
    pub scan_rows: i64,
    pub scan_bytes: i64,
    pub street_candidates: i64,
    pub suggested_streets: i64,
    pub state_feeds: i64,
    pub public_state_bytes: i64,
    /// `MAX_RESULT_BYTES` (mcp_data's), the bound of a decompressed cell; at least 1.
    pub result_bytes: i64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            scan_seconds: MAX_SCAN_SECONDS,
            scan_rows: MAX_SCAN_ROWS,
            scan_bytes: MAX_SCAN_BYTES,
            street_candidates: MAX_STREET_CANDIDATES,
            suggested_streets: MAX_SUGGESTED_STREETS,
            state_feeds: MAX_STATE_FEEDS,
            public_state_bytes: MAX_PUBLIC_STATE_BYTES,
            result_bytes: mcp_data_rs::port::api::MAX_RESULT_BYTES,
        }
    }
}

/// `time.monotonic()`.
fn monotonic() -> f64 {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().as_secs_f64()
}

/// `_text(value, name, empty=..., maximum=...)`.
fn text_arg<'v>(
    value: &'v PyValue,
    name: &str,
    empty: bool,
    maximum: usize,
) -> Result<&'v str, Error> {
    match value {
        PyValue::Str(v)
            if v.chars().count() <= maximum
                && (empty || !py_text::strip(v).is_empty())
                && !v.chars().any(|c| u32::from(c) < 32) =>
        {
            Ok(v)
        }
        _ => Err(Error::value(format!("Invalid {name}"))),
    }
}

/// `_Budget`: the scan's deadline, rows and decoded bytes.
struct Budget {
    deadline: f64,
    rows: i64,
    bytes: i64,
    limits: Limits,
}

impl Budget {
    fn check(&self) -> Result<(), Error> {
        let l = &self.limits;
        if monotonic() > self.deadline || self.rows > l.scan_rows || self.bytes > l.scan_bytes {
            return Err(Error::unavailable(READ_LIMIT, "read_limit"));
        }
        Ok(())
    }

    /// One row of `budget.read(cursor)`, or one counted item.
    fn row(&mut self) -> Result<(), Error> {
        self.rows += 1;
        self.check()
    }

    /// `budget.parsed(value)`: a cached JSON cell, zlib-compressed or text.
    fn parsed(&mut self, value: &Cell) -> Result<PyValue, Error> {
        let unreadable = || Error::unavailable(UNREADABLE, "cache_read_unavailable");
        let decoded = match value {
            Cell::Null => return Ok(PyValue::Null),
            Cell::Blob(blob) => {
                let limit = usize::try_from(self.limits.result_bytes).unwrap_or(usize::MAX);
                let (out, ended) =
                    inflate(blob, limit.saturating_add(1)).map_err(|_| unreadable())?;
                if out.len() > limit {
                    let message = "Cached public address data exceeds the read limit";
                    return Err(Error::unavailable(message, "read_limit"));
                }
                if !ended {
                    return Err(unreadable());
                }
                self.bytes += out.len() as i64;
                self.check()?;
                py_codecs::json::loads_bytes(&out)
            }
            Cell::Text(text) => {
                self.bytes += text.len() as i64;
                self.check()?;
                py_value::loads(text).map_err(|e| match e {
                    py_value::DecodeError::Json(message) => {
                        PyError::new("JSONDecodeError", message)
                    }
                    py_value::DecodeError::Other(e) => e,
                })
            }
            Cell::Int(_) | Cell::Real(_) => {
                return Err(Error::unavailable(
                    "Invalid public cache",
                    "cache_read_unavailable",
                ));
            }
        };
        decoded.map_err(|e| match e.class {
            "JSONDecodeError" | "UnicodeDecodeError" | "RecursionError" => unreadable(),
            _ => e.into(),
        })
    }
}

const UNREADABLE: &str = "Cached public address data could not be read";

/// `zlib.decompressobj().decompress(value, limit)`: the output and whether the stream ended;
/// `Err` where CPython raises `zlib.error` (a preset dictionary included).
fn inflate(value: &[u8], limit: usize) -> Result<(Vec<u8>, bool), ()> {
    let mut stream = Inflate::new(true, 15);
    let (mut out, mut chunk) = (Vec::new(), vec![0; 64 * 1024]);
    while out.len() < limit {
        let consumed = usize::try_from(stream.total_in()).map_err(|_| ())?;
        let room = (limit - out.len()).min(chunk.len());
        let before = stream.total_out();
        let status = stream.decompress(
            &value[consumed..],
            &mut chunk[..room],
            InflateFlush::SyncFlush,
        );
        let produced = usize::try_from(stream.total_out() - before).map_err(|_| ())?;
        out.extend_from_slice(&chunk[..produced]);
        match status {
            Ok(Status::StreamEnd) => return Ok((out, true)),
            Err(_) => return Err(()),
            Ok(_) if produced == 0 && stream.total_in() == consumed as u64 => break,
            Ok(_) => {}
        }
    }
    Ok((out, false))
}

/// `reader._connection("power")`: a read-only handle with the MCP limits and the reader's
/// deadline (mcp-data-rs keeps its own private; mcp-building-stats-rs repeats it too).
fn connection(reader: &McpReader) -> Result<Connection, Fail> {
    let value_error = |m: &str| Fail::Py(Error::value(m));
    let path = (reader.paths.get("power"))
        .ok_or_else(|| value_error("Unknown database; use list_databases"))?;
    let path = std::path::absolute(path).unwrap_or_else(|_| path.clone());
    if !path.is_file() {
        return Err(value_error("Database is not available yet"));
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&path, flags)?;
    conn.busy_timeout(Duration::from_secs(1))?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF")?;
    conn.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, 16384)?;
    let result_bytes = mcp_data_rs::port::api::MAX_RESULT_BYTES as i32;
    conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, result_bytes)?;
    conn.set_limit(Limit::SQLITE_LIMIT_LIKE_PATTERN_LENGTH, 256)?;
    let columns = mcp_data_rs::port::api::MAX_COLUMNS as i32;
    conn.set_limit(Limit::SQLITE_LIMIT_COLUMN, columns)?;
    conn.set_limit(Limit::SQLITE_LIMIT_EXPR_DEPTH, 50)?;
    conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)?;
    let now = Instant::now();
    let deadline = match Duration::try_from_secs_f64(reader.query_seconds) {
        Ok(seconds) => now.checked_add(seconds),
        Err(_) if reader.query_seconds > 0.0 => None,
        Err(_) => Some(now),
    };
    conn.progress_handler(
        1000,
        Some(move || deadline.is_some_and(|d| Instant::now() > d)),
    );
    Ok(conn)
}

/// A key cell of the public tables (TEXT NOT NULL); other storage classes are not ported.
fn text_cell(cell: Cell) -> Result<String, Fail> {
    match cell {
        Cell::Text(text) => Ok(text),
        other => {
            let message = format!("a cached address key is {}, not str", other.type_name());
            Err(Fail::Py(Error::new("TypeError", message)))
        }
    }
}

/// A cell the result shows (times, availability); `bytes` are not ported.
fn shown(cell: &Cell) -> Result<PyValue, Fail> {
    cell.to_value().ok_or_else(|| {
        Fail::Py(Error::new(
            "TypeError",
            "a cached value is bytes, which the port does not show",
        ))
    })
}

/// The byte length of `json.dumps(value, ensure_ascii=False)` in UTF-8.
fn dumps_len(value: &PyValue) -> usize {
    let separators = |n: usize| 2 * n.saturating_sub(1);
    let str_len = |text: &str| {
        let escaped = |c: char| match u32::from(c) {
            0x22 | 0x5c | 0x0a | 0x0d | 0x09 | 0x08 | 0x0c => 2,
            0..0x20 => 6,
            _ => c.len_utf8(),
        };
        2 + text.chars().map(escaped).sum::<usize>()
    };
    match value {
        PyValue::Null | PyValue::Bool(true) => 4,
        PyValue::Bool(false) => 5,
        PyValue::Int(i) => i.to_string().len(),
        PyValue::Float(x) => py_codecs::json::json_float(*x).len(),
        PyValue::Str(text) => str_len(text),
        PyValue::List(items) => {
            2 + separators(items.len()) + items.iter().map(dumps_len).sum::<usize>()
        }
        PyValue::Dict(map) => {
            let items = map.iter().map(|(k, v)| str_len(k) + 2 + dumps_len(v));
            2 + separators(map.len()) + items.sum::<usize>()
        }
    }
}

fn scalar(value: &PyValue) -> bool {
    !matches!(value, PyValue::List(_) | PyValue::Dict(_))
}

fn text_or_none(value: &PyValue) -> bool {
    matches!(value, PyValue::Str(_) | PyValue::Null)
}

/// `{name: value[name] for name in names if name in value and keep(value[name])}`.
fn pick(map: &Dict, names: &[&str], keep: fn(&PyValue) -> bool) -> Dict {
    let found = names
        .iter()
        .filter_map(|n| Some((*n, map.get(*n).filter(|v| keep(v))?)));
    found.map(|(n, v)| (n.to_string(), v.clone())).collect()
}

/// `re.fullmatch(r"\d{lo,hi}", key)`.
fn decimal_key(key: &str, lo: usize, hi: usize) -> bool {
    (lo..=hi).contains(&key.chars().count()) && key.chars().all(py_text::is_decimal)
}

fn hours(value: Option<&PyValue>) -> PyValue {
    let Some(PyValue::Dict(map)) = value else {
        return PyValue::Dict(Dict::new());
    };
    let status = |v: &PyValue| matches!(v, PyValue::Str(s) if STATUSES.contains(&s.as_str()));
    let kept = map
        .iter()
        .filter(|(h, v)| decimal_key(h, 1, 2) && status(v));
    PyValue::Dict(kept.map(|(k, v)| (k.clone(), v.clone())).collect())
}

fn entries(value: Option<&PyValue>) -> impl Iterator<Item = (&String, &PyValue)> {
    match value {
        Some(PyValue::Dict(map)) => Some(map.iter()),
        _ => None,
    }
    .into_iter()
    .flatten()
}

fn schedule(schedule: &Dict) -> Dict {
    let days = entries(schedule.get("days")).filter_map(|(ts, day)| {
        let PyValue::Dict(day) = day else { return None };
        decimal_key(ts, 9, 13).then_some(())?;
        let mut kept = pick(day, &["date", "label"], text_or_none);
        kept.insert("hours".into(), hours(day.get("hours")));
        Some((ts.clone(), PyValue::Dict(kept)))
    });
    let weekdays = |d: &str| d.chars().count() == 1 && d.chars().all(|c| ('1'..='7').contains(&c));
    let weekly = (entries(schedule.get("weekly")).filter(|(d, _)| weekdays(d)))
        .map(|(d, v)| (d.clone(), hours(Some(v))));
    let texts = |v: &PyValue| matches!(v, PyValue::List(p) if p.iter().all(|x| matches!(x, PyValue::Str(_))));
    let windows = (entries(schedule.get("time_zone"))
        .filter(|(k, v)| decimal_key(k, 1, 2) && texts(v)))
    .map(|(k, v)| (k.clone(), v.clone()));
    let legend = entries(schedule.get("time_type"))
        .filter(|(k, v)| STATUSES.contains(&k.as_str()) && matches!(v, PyValue::Str(_)))
        .map(|(k, v)| (k.clone(), v.clone()));
    let mut out = Dict::new();
    out.insert("days".into(), PyValue::Dict(days.collect()));
    out.insert("weekly".into(), PyValue::Dict(weekly.collect()));
    out.insert("time_zone".into(), PyValue::Dict(windows.collect()));
    out.insert("time_type".into(), PyValue::Dict(legend.collect()));
    if let Some(PyValue::Bool(b)) = schedule.get("context_only") {
        out.insert("context_only".into(), PyValue::Bool(*b));
    }
    out
}

/// `_public_state(state, key)`: an explicit projection of the public fields, `None` for a state
/// that is not a dict.
pub fn public_state(
    state: &PyValue,
    key: [&str; 4],
    limits: &Limits,
) -> Result<Option<Dict>, Error> {
    let PyValue::Dict(state) = state else {
        return Ok(None);
    };
    #[rustfmt::skip]
    let sections: [(&str, &[&str]); 4] = [
        ("outage", &["reported", "kind", "reason", "sub_type", "start_at", "end_at", "start_text", "end_text", "source_update"]),
        ("schedule_status", &["availability", "reason", "message"]),
        ("schedule_source", &["kind", "name", "source_id", "source_label"]),
        ("provider_flags", &["voluntarily", "cek", "showCurOutageParam", "showCurSchedule", "showTableSchedule", "showTablePlan", "showTableFact", "showUserGroup"]),
    ];
    let names = [
        "address_available",
        "building_scope",
        "source_update",
        "summary",
        "schedule_applicable",
    ];
    let mut result = pick(state, &names, scalar);
    for (name, fields) in sections {
        if let Some(PyValue::Dict(value)) = state.get(name) {
            result.insert(name.into(), PyValue::Dict(pick(value, fields, scalar)));
        }
    }
    let address = ["source_id", "settlement", "street", "building"]
        .into_iter()
        .zip(key);
    result.insert("address".into(), dict(address.map(|(k, v)| (k, s(v)))));
    let lines = match state.get("lines") {
        None => &[][..],
        Some(PyValue::List(lines)) => lines.as_slice(),
        Some(_) => return Err(Error::value(FEEDS_LIMIT)),
    };
    if lines.len() as i64 > limits.state_feeds {
        return Err(Error::value(FEEDS_LIMIT));
    }
    let mut out = Vec::new();
    for line in lines {
        let PyValue::Dict(line) = line else { continue };
        let mut item = pick(line, &["id", "label", "group", "group_name"], text_or_none);
        if let Some(PyValue::Dict(plan)) = line.get("schedule") {
            item.insert("schedule".into(), PyValue::Dict(schedule(plan)));
        }
        out.push(PyValue::Dict(item));
    }
    result.insert("lines".into(), PyValue::List(out));
    let result = PyValue::Dict(result);
    if dumps_len(&result) as i64 > limits.public_state_bytes {
        return Err(Error::value(
            "Cached public address state exceeds the read limit",
        ));
    }
    Ok(result.into_dict().ok())
}

/// One house of `_preview`: its public state and freshness.
#[derive(Debug)]
pub struct Preview {
    pub state: PyValue,
    pub last_checked_at: PyValue,
    pub observed_at: PyValue,
    pub is_stale: bool,
    /// The shown availability: the caller's value, or the name that replaced it.
    pub availability: PyValue,
    pub data_status: address_state_view_rs::port::api::DataStatus,
}

impl Preview {
    /// `preview.update(freshness_metadata(state, last_checked_at, is_stale=..., availability=...))`.
    fn refresh(&mut self, is_stale: bool, availability: PyValue, now: Timestamp) {
        let checked = match &self.last_checked_at {
            PyValue::Str(text) => Some(text.as_str()),
            _ => None,
        };
        let available = matches!(&availability, PyValue::Str(a) if a == "available");
        let age = int(600);
        let f = freshness_metadata(
            !matches!(self.state, PyValue::Null),
            checked,
            is_stale,
            available,
            &age,
            now,
        );
        self.is_stale = f.is_stale;
        self.availability = f.replaced.map_or(availability, s);
        self.data_status = f.data_status;
    }

    /// The original's dict: state, summary, groups, times and freshness, in its key order.
    pub fn to_value(&self) -> PyValue {
        let state = match &self.state {
            PyValue::Dict(map) if !map.is_empty() => Some(map),
            _ => None,
        };
        let summary = state
            .and_then(|m| m.get("summary"))
            .map_or(PyValue::Null, clone);
        let mut groups: Vec<PyValue> = Vec::new();
        let lines = state.and_then(|m| m.get("lines"));
        for line in lines
            .into_iter()
            .flat_map(|l| l.iter_items().unwrap_or_default())
        {
            let group = line.get("group").filter(|g| g.truthy());
            if let Some(group) = group.filter(|g| !groups.iter().any(|x| py_ops::py_eq(x, g))) {
                groups.push(clone(group));
            }
        }
        let status = self.data_status;
        dict([
            ("state", clone(&self.state)),
            ("summary", summary),
            ("groups", PyValue::List(groups)),
            ("last_checked_at", clone(&self.last_checked_at)),
            ("observed_at", clone(&self.observed_at)),
            ("is_stale", PyValue::Bool(self.is_stale)),
            ("availability", clone(&self.availability)),
            (
                "data_status",
                dict([
                    ("status", s(status.as_str())),
                    ("message", s(status.message())),
                ]),
            ),
        ])
    }
}

fn clone(value: &PyValue) -> PyValue {
    value.clone()
}

/// `_preview(state, key, checked, observed, stale=..., availability=...)`.
fn preview(
    limits: &Limits,
    now: Timestamp,
    state: &PyValue,
    key: [&str; 4],
    times: (&Cell, &Cell),
    stale: bool,
    availability: PyValue,
) -> Result<Preview, Fail> {
    let at = At::Value(&PyValue::Null);
    let state = match public_state(state, key, limits)? {
        Some(public) => current_schedule_state(&PyValue::Dict(public), &at, now)?,
        None => PyValue::Null,
    };
    let mut preview = Preview {
        state,
        last_checked_at: shown(times.0)?,
        observed_at: shown(times.1)?,
        is_stale: false,
        availability: PyValue::Null,
        data_status: address_state_view_rs::port::api::DataStatus::Pending,
    };
    preview.refresh(stale, availability, now);
    Ok(preview)
}

/// `house_predicate`: whether a cached house is offered (it may raise).
type Predicate<'f> = &'f mut dyn FnMut(&str) -> Result<bool, Error>;

/// What `_street_houses` keeps: the requested building, the normalized house, a predicate.
#[derive(Default)]
struct Filter<'f> {
    requested: Option<&'f str>,
    normalized: Option<&'f str>,
    predicate: Option<Predicate<'f>>,
}

impl Filter<'_> {
    /// The checks every source of houses applies, in the original's order.
    fn keeps(&mut self, building: &str) -> Result<bool, Error> {
        if self
            .normalized
            .is_some_and(|n| normalized_building(building) != n)
        {
            return Ok(false);
        }
        match &mut self.predicate {
            Some(predicate) => predicate(building),
            None => Ok(true),
        }
    }
}

type Response = Rc<(PyValue, Dict)>;

/// The street a house comes from, with what `_street_houses` read about it.
struct Street<'k> {
    key: &'k Key,
    regional: Option<Rc<Dict>>,
    failed_at: Cell,
    observed: Option<HashSet<String>>,
}

/// One read transaction (`_snapshot`): the connection, the budget, the exported tables and
/// the parsed responses and snapshots `_street_houses` memoizes.
struct Scan<'c> {
    conn: &'c Connection,
    budget: Budget,
    tables: Schema,
    limits: Limits,
    now: Timestamp,
    responses: HashMap<Key, HashMap<Cell, Response>>,
    snapshots: HashMap<String, Option<Rc<Dict>>>,
}

impl Scan<'_> {
    fn has(&self, tables: &[&str]) -> bool {
        tables.iter().all(|t| self.tables.contains_key(*t))
    }

    /// `_streets(conn, budget, tables, source_ids)`: every street key, and the cached ones.
    fn streets(&mut self, source_ids: &[String]) -> Result<(BTreeSet<Key>, BTreeSet<Key>), Fail> {
        let (mut catalog, mut cached) = (BTreeSet::new(), BTreeSet::new());
        let conn = self.conn;
        for source_id in source_ids {
            if self.tables.contains_key("source_catalogs") {
                each::<1, Fail>(conn, CATALOG_SQL, &[source_id], |[raw]| {
                    self.budget.row()?;
                    let parsed = self.budget.parsed(&raw)?;
                    for (settlement, street) in catalog_streets(&parsed)? {
                        catalog.insert((source_id.clone(), settlement, street));
                        self.budget.row()?;
                    }
                    Ok(true)
                })?;
            }
            for table in [
                "integration_addresses",
                "address_building_heads",
                "address_street_heads",
            ] {
                if self.tables.contains_key(table) {
                    let sql =
                        format!("SELECT DISTINCT settlement,street FROM {table} WHERE source_id=?");
                    each::<2, Fail>(conn, &sql, &[source_id], |[settlement, street]| {
                        self.budget.row()?;
                        cached.insert((
                            source_id.clone(),
                            text_cell(settlement)?,
                            text_cell(street)?,
                        ));
                        Ok(true)
                    })?;
                }
            }
        }
        catalog.extend(cached.iter().cloned());
        Ok((catalog, cached))
    }

    /// `response(response_id)` of `_street_houses`: the raw answer and its public context.
    fn response(&mut self, key: &Key, id: &Cell) -> Result<Response, Fail> {
        if let Some(found) = self.responses.get(key).and_then(|m| m.get(id)) {
            return Ok(Rc::clone(found));
        }
        let mut record = None;
        let params: [&dyn ToSql; 4] = [id, &key.0, &key.1, &key.2];
        each::<4, Fail>(self.conn, &RESPONSE_SQL, &params, |row| {
            self.budget.row()?;
            record = Some(row);
            Ok(false)
        })?;
        let (mut raw, mut context) = (PyValue::Null, Dict::new());
        if let Some([raw_cell, public, messages, flags]) = record {
            raw = self.budget.parsed(&raw_cell)?;
            let public = self.budget.parsed(&public)?;
            if let Ok(public) = public.into_list()
                && let Ok([fact, preset, message, cek_text, outage_flag]) =
                    <[PyValue; 5]>::try_from(public)
            {
                for (name, value) in [("fact", fact), ("preset", preset)] {
                    if matches!(value, PyValue::Dict(_)) {
                        context.insert(name.into(), value);
                    }
                }
                let object = |cell: &Cell| matches!(cell, Cell::Text(t) if t == "object");
                if object(&messages) {
                    context.insert("messages".into(), dict([("under-discon", message)]));
                }
                if let PyValue::Str(_) = cek_text {
                    context.insert("cekText".into(), cek_text);
                }
                if object(&flags) {
                    context.insert("flags".into(), dict([("showCurOutage", outage_flag)]));
                }
            }
        }
        let found = Rc::new((raw, context));
        let cache = self.responses.entry(key.clone()).or_default();
        cache.insert(id.clone(), Rc::clone(&found));
        Ok(found)
    }

    /// The newest regional snapshot of a source, read once per transaction.
    fn regional(&mut self, source_id: &str) -> Result<Option<Rc<Dict>>, Fail> {
        if let Some(found) = self.snapshots.get(source_id) {
            return Ok(found.clone());
        }
        if !self.tables.contains_key("snapshots") {
            return Ok(None);
        }
        let mut regional = None;
        each::<6, Fail>(
            self.conn,
            SNAPSHOT_SQL,
            &[&source_id],
            |[id, update, fact, preset, flags, messages]| {
                self.budget.row()?;
                let mut found = Dict::new();
                found.insert("id".into(), shown(&id)?);
                found.insert("source_update".into(), shown(&update)?);
                for (name, cell) in [
                    ("fact", fact),
                    ("preset", preset),
                    ("flags", flags),
                    ("messages", messages),
                ] {
                    found.insert(name.into(), self.budget.parsed(&cell)?);
                }
                regional = Some(Rc::new(found));
                Ok(true)
            },
        )?;
        self.snapshots
            .insert(source_id.to_string(), regional.clone());
        Ok(regional)
    }

    /// `_street_houses(conn, budget, tables, street_key, ...)`: the houses of one street, from
    /// the shared projection, then validated house heads, then the street head.
    fn houses(
        &mut self,
        key: &Key,
        filter: &mut Filter<'_>,
    ) -> Result<IndexMap<String, Preview>, Fail> {
        let (conn, requested) = (self.conn, filter.requested);
        let mut result: IndexMap<String, Preview> = IndexMap::new();
        if self.tables.contains_key("integration_addresses") {
            let mut sql = PROJECTION_SQL.to_string();
            let mut params: Vec<&dyn ToSql> = vec![&key.0, &key.1, &key.2];
            if let Some(requested) = &requested {
                sql.push_str(" AND building=?");
                params.push(requested);
            }
            each::<6, Fail>(
                conn,
                &sql,
                &params,
                |[building, raw, checked, observed, stale, availability]| {
                    self.budget.row()?;
                    let building = text_cell(building)?;
                    if !filter.keeps(&building)? || building.is_empty() || building == "-" {
                        return Ok(true);
                    }
                    let state = self.budget.parsed(&raw)?;
                    let address = [key.0.as_str(), &key.1, &key.2, &building];
                    let shown_availability = shown(&availability)?;
                    let times = (&checked, &observed);
                    let preview = preview(
                        &self.limits,
                        self.now,
                        &state,
                        address,
                        times,
                        stale.truthy(),
                        shown_availability,
                    )?;
                    result.insert(building, preview);
                    Ok(true)
                },
            )?;
        }
        let regional = self.regional(&key.0)?;
        let mut street = Street {
            key,
            regional,
            failed_at: Cell::Null,
            observed: None,
        };
        let mut latest = None;
        if self.has(&["address_street_heads", "address_street_responses"]) {
            each::<4, Fail>(
                conn,
                STREET_HEAD_SQL,
                &[&key.0, &key.1, &key.2],
                |[id, observed_json, checked, observed]| {
                    self.budget.row()?;
                    let response = self.response(key, &id)?;
                    if let Some(data) = data_of(&response.0) {
                        let parsed = self.budget.parsed(&observed_json)?;
                        street.observed = Some(match parsed.into_list() {
                            Ok(items) => hashable_strings(&items)?,
                            Err(_) => data.keys().cloned().collect(),
                        });
                    }
                    latest = Some((response, checked, observed));
                    Ok(true)
                },
            )?;
        }
        if let Some(observed) = &street.observed {
            for (_, preview) in result.iter_mut().filter(|(b, _)| !observed.contains(*b)) {
                let availability = clone(&preview.availability);
                preview.refresh(true, availability, self.now);
            }
        }
        if self.tables.contains_key("address_street_checks") {
            each::<2, Fail>(
                conn,
                CHECKS_SQL,
                &[&key.0, &key.1, &key.2],
                |[attempted, error]| {
                    self.budget.row()?;
                    street.failed_at = if error.truthy() {
                        attempted
                    } else {
                        Cell::Null
                    };
                    Ok(true)
                },
            )?;
        }
        if self.has(&["address_building_heads", "address_street_responses"]) {
            let mut sql = BUILDING_HEADS_SQL.to_string();
            let mut params: Vec<&dyn ToSql> = vec![&key.0, &key.1, &key.2];
            if let Some(requested) = &requested {
                sql.push_str(" AND h.building=?");
                params.push(requested);
            }
            each::<4, Fail>(conn, &sql, &params, |[building, id, checked, observed]| {
                self.budget.row()?;
                let building = text_cell(building)?;
                if !filter.keeps(&building)?
                    || result
                        .get(&building)
                        .is_some_and(|p| !matches!(p.state, PyValue::Null))
                {
                    return Ok(true);
                }
                let response = self.response(key, &id)?;
                self.add(
                    &mut result,
                    filter,
                    &street,
                    &building,
                    &response,
                    (&checked, &observed),
                )?;
                Ok(true)
            })?;
        }
        if let Some((response, checked, observed)) = latest
            && let Some(data) = data_of(&response.0)
        {
            for building in data.keys() {
                self.budget.row()?;
                self.add(
                    &mut result,
                    filter,
                    &street,
                    building,
                    &response,
                    (&checked, &observed),
                )?;
            }
        }
        Ok(result)
    }

    /// `add(building, raw, context, checked, observed)` of `_street_houses`.
    fn add(
        &mut self,
        result: &mut IndexMap<String, Preview>,
        filter: &mut Filter<'_>,
        street: &Street<'_>,
        building: &str,
        response: &Response,
        times: (&Cell, &Cell),
    ) -> Result<(), Fail> {
        if building.is_empty()
            || building == "-"
            || filter.requested.is_some_and(|r| r != building)
            || !filter.keeps(building)?
            || result
                .get(building)
                .is_some_and(|p| !matches!(p.state, PyValue::Null))
        {
            return Ok(());
        }
        let (raw, context) = (&response.0, &response.1);
        let entry = match raw {
            PyValue::Dict(raw) => match raw.get("data") {
                Some(PyValue::Dict(data)) => data.get(building),
                _ => None,
            },
            _ => None,
        };
        if let Some(PyValue::Dict(entry)) = entry
            && let Some(PyValue::List(groups)) = entry.get("sub_type_reason")
            && groups.len() as i64 > self.limits.state_feeds
        {
            return Err(Error::value(FEEDS_LIMIT).into());
        }
        let key = street.key;
        let regional = street.regional.as_deref();
        let (combined, _, _) =
            compose_context(regional, &PyValue::Dict(context.clone()), raw).map_err(Error::from)?;
        let changed = normalization_response(raw, &combined).map_err(Error::from)?;
        let query = Query {
            regional_snapshot: Regional::Dict(&combined),
            source_id: Cow::Owned(s(&key.0)),
            settlement: Cow::Owned(s(&key.1)),
            street: Cow::Owned(s(&key.2)),
            checked_at: At::Value(&PyValue::Null),
        };
        let state = match normalize_building(
            changed.as_ref().unwrap_or(raw),
            &s(building),
            &query,
            self.now,
        ) {
            Err(e) if e.class == ADDRESS_UNAVAILABLE => return Ok(()),
            other => other?,
        };
        let (checked, failed) = (times.0, &street.failed_at);
        let failed_late = failed.truthy()
            && (!checked.truthy() || failed.py_cmp(">=", checked)?.is_some_and(Ordering::is_ge));
        let unobserved = street
            .observed
            .as_ref()
            .is_some_and(|o| !o.contains(building));
        let address = [key.0.as_str(), &key.1, &key.2, building];
        let stale = failed_late || unobserved;
        let preview = preview(
            &self.limits,
            self.now,
            &state,
            address,
            times,
            stale,
            s("available"),
        )?;
        result.insert(building.to_string(), preview);
        Ok(())
    }
}

/// `raw.get("data")` when `raw` is a dict whose `result` is `True` and whose `data` is a dict.
fn data_of(raw: &PyValue) -> Option<&Dict> {
    let PyValue::Dict(raw) = raw else { return None };
    match (raw.get("result"), raw.get("data")) {
        (Some(PyValue::Bool(true)), Some(PyValue::Dict(data))) => Some(data),
        _ => None,
    }
}

/// The `str` items of `set(items)`, with `set()`'s `TypeError` for an unhashable item.
fn hashable_strings(items: &[PyValue]) -> Result<HashSet<String>, Error> {
    let mut out = HashSet::new();
    for item in items {
        match item {
            PyValue::List(_) | PyValue::Dict(_) => {
                let message = format!("unhashable type: '{}'", item.type_name());
                return Err(Error::new("TypeError", message));
            }
            PyValue::Str(text) => {
                out.insert(text.clone());
            }
            _ => {}
        }
    }
    Ok(out)
}

/// `set(value)` of a catalogue field: the `str` items, or the `TypeError` of `set()`.
fn set_of(value: &PyValue) -> Result<HashSet<String>, Error> {
    match value {
        PyValue::List(items) => hashable_strings(items),
        PyValue::Dict(map) => Ok(map.keys().cloned().collect()),
        PyValue::Str(text) => Ok(text.chars().map(String::from).collect()),
        other => {
            let message = format!("'{}' object is not iterable", other.type_name());
            Err(Error::new("TypeError", message))
        }
    }
}

/// The `(settlement, street)` pairs of a cached catalogue, as `_streets` reads them.
fn catalog_streets(catalog: &PyValue) -> Result<Vec<(String, String)>, Error> {
    let PyValue::Dict(catalog) = catalog else {
        return Ok(Vec::new());
    };
    let native = catalog.get("address_catalog");
    if let Some(PyValue::Dict(native)) = native {
        let pairs = native.iter().flat_map(|(settlement, streets)| {
            let streets = match streets {
                PyValue::List(items) => items.as_slice(),
                _ => &[],
            };
            let texts = streets.iter().filter_map(|s| match s {
                PyValue::Str(street) => Some(street.clone()),
                _ => None,
            });
            texts.map(|street| (settlement.clone(), street))
        });
        return Ok(pairs.collect());
    }
    let empty = PyValue::List(Vec::new());
    let streets = catalog
        .get("streets")
        .filter(|v| v.truthy())
        .unwrap_or(&empty);
    let names = || -> Result<HashSet<String>, Error> {
        let mut all = set_of(streets)?;
        if let Some(native @ PyValue::List(_)) = native {
            all.extend(set_of(native)?);
        }
        Ok(all)
    };
    // A catalogue whose street list cannot form a set is a damaged cache.
    let invalid = |_| Error::unavailable("Invalid public cache", "cache_read_unavailable");
    let mut all: Vec<String> = names().map_err(invalid)?.into_iter().collect();
    all.sort();
    Ok(all
        .into_iter()
        .map(|street| (String::new(), street))
        .collect())
}

/// The cached address lookups with their limits; `Lookup::default()` is the original's.
#[derive(Clone, Copy, Debug, Default)]
pub struct Lookup {
    pub limits: Limits,
    pub subscriptions_only: bool,
}

/// A match of `search_cached_addresses` before its private fields are dropped.
struct Found {
    key: Key,
    building: String,
    kind: &'static str,
    preview: Preview,
    rank: Rank,
    same_house: bool,
}

/// `_rank`: `(-score, *house_rank, key, _building_order(building))`; the exact pass ranks by
/// key and building order, which the zeros leave in charge.
struct Rank(f64, i64, i64, f64, Key, (text::Number, String, String));

impl Rank {
    fn cmp(&self, other: &Rank) -> Ordering {
        let float = |a: f64, b: f64| a.partial_cmp(&b).unwrap_or(Ordering::Equal);
        float(self.0, other.0)
            .then(self.1.cmp(&other.1))
            .then(self.2.cmp(&other.2))
            .then(float(self.3, other.3))
            .then_with(|| self.4.cmp(&other.4))
            .then_with(|| self.5.cmp(&other.5))
    }
}

impl Lookup {
    /// `_snapshot(reader)`: the body runs inside one read transaction of the power database.
    fn snapshot<T>(
        &self,
        reader: &McpReader,
        now: Timestamp,
        body: impl FnOnce(&mut Scan<'_>) -> Result<T, Fail>,
    ) -> Result<T, Error> {
        let budget = Budget {
            deadline: monotonic() + self.limits.scan_seconds,
            rows: 0,
            bytes: 0,
            limits: self.limits,
        };
        let run = || -> Result<T, Fail> {
            let _slot = query_slot()?;
            let conn = connection(reader)?;
            conn.execute_batch("BEGIN")?;
            let mut tables = schema(&conn, "power")?;
            tables.retain(|t, _| PUBLIC_TABLES.contains(&t.as_str()));
            let mut views = Vec::new();
            each::<1, Fail>(&conn, VIEWS_SQL, &[], |[name]| {
                views.extend(text_cell(name).ok());
                Ok(true)
            })?;
            Authorizer::new(&tables, &views).install(&conn)?;
            let deadline = budget.deadline;
            conn.progress_handler(1000, Some(move || monotonic() > deadline));
            let mut scan = Scan {
                conn: &conn,
                budget,
                tables,
                limits: self.limits,
                now,
                responses: HashMap::new(),
                snapshots: HashMap::new(),
            };
            let value = body(&mut scan)?;
            scan.budget.check()?;
            Ok(value)
        };
        run().map_err(|fail| match fail {
            Fail::Py(e)
                if !(e.class == "ValueError" && e.message == "Database is not available yet") =>
            {
                e
            }
            _ => Error::unavailable(NOT_FINISHED, "cache_read_unavailable"),
        })
    }

    /// `resolve_cached_location(reader, sources, query, limit=limit)`: a town or region from
    /// the configured sources' names, else from the cached settlement catalogues.
    pub fn resolve_cached_location(
        &self,
        reader: &McpReader,
        sources: &[Source],
        query: &PyValue,
        limit: &PyValue,
        now: Timestamp,
    ) -> Result<PyValue, Error> {
        let text = text_arg(query, "query", false, 240)?;
        let limit = integer(limit, "limit", 1, 10)? as usize;
        let wanted = text::settlement(text);
        let mut matches = Vec::new();
        for source in sources {
            let mut aliases = vec![
                source.name.clone(),
                source.region.clone(),
                format!("{} {}", source.provider, source.name),
            ];
            aliases.extend(text::NAME_PARTS.split(&source.name));
            if !wanted.is_empty() && aliases.iter().any(|a| wanted == text::settlement(a)) {
                let found = [
                    ("source_id", s(&source.id)),
                    ("settlement", PyValue::Null),
                    ("match_kind", s("configured_region")),
                ];
                matches.push(dict(found));
            }
        }
        if matches.is_empty() {
            let (cleaned, oblasts) = text::strip_oblasts(text);
            let wanted = text::settlement(&cleaned);
            let eligible: Vec<String> = (sources.iter())
                .filter(|s| oblasts.is_empty() || oblasts.contains(s.id.as_str()))
                .map(|s| s.id.clone())
                .collect();
            let keys = self.snapshot(reader, now, |scan| Ok(scan.streets(&eligible)?.0))?;
            let places: BTreeSet<(&String, &String)> = keys
                .iter()
                .filter(|k| !k.1.is_empty())
                .map(|k| (&k.0, &k.1))
                .collect();
            for (source_id, settlement) in places {
                if !wanted.is_empty() && text::settlement(settlement) == wanted {
                    let found = [
                        ("source_id", s(source_id)),
                        ("settlement", s(settlement)),
                        ("match_kind", s("catalog_settlement")),
                    ];
                    matches.push(dict(found));
                }
            }
        }
        let (status, fields) = match matches.len() {
            1 => ("matched", Vec::new()),
            0 => ("unknown", vec!["region".to_string()]),
            _ => ("needs_selection", vec!["source_id".to_string()]),
        };
        let has_more = matches.len() > limit;
        matches.truncate(limit);
        Ok(dict([
            ("query", s(text)),
            ("lookup_status", s(status)),
            ("matches", PyValue::List(matches)),
            ("has_more", PyValue::Bool(has_more)),
            ("clarification_fields", list(fields)),
            ("notice", s(LOCATION_NOTICE)),
        ]))
    }

    /// `cached_address_preview(reader, source_id, settlement, street, building)`.
    pub fn cached_address_preview(
        &self,
        reader: &McpReader,
        address: [&PyValue; 4],
        now: Timestamp,
    ) -> Result<PyValue, Error> {
        let source_id = text_arg(address[0], "source_id", false, 64)?;
        let settlement = text_arg(address[1], "settlement", true, 512)?;
        let street = text_arg(address[2], "street", !settlement.is_empty(), 512)?;
        let building = text_arg(address[3], "building", false, 512)?;
        if py_text::strip(building) == "-" {
            return Err(Error::value("An exact cached house is required"));
        }
        let key = (
            source_id.to_string(),
            settlement.to_string(),
            street.to_string(),
        );
        let preview = self.snapshot(reader, now, |scan| {
            let mut filter = Filter {
                requested: Some(building),
                ..Filter::default()
            };
            let mut houses = scan.houses(&key, &mut filter)?;
            let preview = houses.shift_remove(building);
            preview.ok_or_else(|| {
                Fail::Py(Error::value(
                    "Exact public cached address not found; use search_addresses",
                ))
            })
        })?;
        let mut out = dict([
            ("source_id", s(source_id)),
            ("settlement", s(settlement)),
            ("street", s(street)),
            ("building", s(building)),
        ]);
        if let (PyValue::Dict(out), Ok(fields)) = (&mut out, preview.to_value().into_dict()) {
            out.extend(fields);
            out.insert("lookup_status".into(), s("found"));
            out.insert("reason".into(), s("exact_cached_house"));
            out.insert("notice".into(), s(NOTICE));
        }
        Ok(out)
    }

    /// `search_cached_addresses(reader, source_ids, query, settlement=..., limit=...,
    /// source_names=...)`: cached houses for a natural address.
    #[expect(
        clippy::too_many_arguments,
        reason = "the original's arguments and the clock"
    )]
    pub fn search_cached_addresses(
        &self,
        reader: &McpReader,
        source_ids: &[String],
        query: &PyValue,
        settlement: &PyValue,
        limit: &PyValue,
        source_names: Option<&IndexMap<String, String>>,
        now: Timestamp,
    ) -> Result<PyValue, Error> {
        let query_text = text_arg(query, "query", false, 240)?;
        let settlement = match settlement {
            PyValue::Null => None,
            other => Some(text_arg(other, "settlement", true, 512)?),
        };
        let limit = integer(limit, "limit", 1, 10)? as usize;
        let (cleaned_query, mut oblasts) = text::clean_query(query_text);
        let cleaned_settlement = settlement.map(|s| {
            let (cleaned, found) = text::strip_oblasts(s);
            oblasts.extend(found);
            cleaned
        });
        let mut source_ids = source_ids.to_vec();
        if !oblasts.is_empty() {
            let filtered: Vec<String> = source_ids
                .iter()
                .filter(|s| oblasts.contains(s.as_str()))
                .cloned()
                .collect();
            if !filtered.is_empty() {
                source_ids = filtered;
            }
        }
        let house = text::HOUSE.search(&cleaned_query);
        let wanted_house = house
            .as_ref()
            .and_then(|h| h.name("house"))
            .map(normalized_building);
        let street_query: String = match &house {
            Some(h) => cleaned_query.chars().take(h.start()).collect(),
            None => cleaned_query.clone(),
        };
        let name_of = |id: &str| {
            source_names
                .and_then(|n| n.get(id))
                .map_or("", String::as_str)
        };
        let city_of = |id: &str| {
            text::words(name_of(id))
                .iter()
                .map(|w| text::alias(w).to_string())
                .collect::<Vec<_>>()
        };
        let limits = self.limits;
        let result = self.snapshot(reader, now, |scan| {
            let (all_keys, cached_keys) = scan.streets(&source_ids)?;
            let target = cleaned_settlement.as_deref().map(text::settlement);
            let mut candidates: Vec<(f64, &Key)> = Vec::new();
            for key in &all_keys {
                if let Some(target) = &target
                    && &text::settlement(&key.1) != target
                {
                    let city = if key.1.is_empty() { city_of(&key.0) } else { Vec::new() };
                    if !(city.len() == 1 && &city == target) {
                        continue;
                    }
                }
                if key.2.is_empty() && !key.1.is_empty() {
                    // A regional catalogue can name houses by settlement with an empty street.
                    let town = text::settlement(&key.1);
                    let named_town = text::settlement(&street_query);
                    let targeted = target.as_ref().is_some_and(|t| *t == town) && named_town.is_empty();
                    if !town.is_empty() && (named_town == town || targeted) {
                        candidates.push((1.0, key));
                    }
                    continue;
                }
                let mut words = text::words(&street_query);
                let town: HashSet<String> = text::settlement(&key.1).into_iter().collect();
                if !town.is_empty() {
                    words.retain(|w| !town.contains(text::alias(w)));
                }
                let city = if key.1.is_empty() { city_of(&key.0) } else { Vec::new() };
                let start = usize::from(words.first().is_some_and(|w| ["м", "місто", "г", "город"].contains(&w.as_str())));
                let next: Vec<String> = words.iter().skip(start).take(1).map(|w| text::alias(w).to_string()).collect();
                if city.len() == 1 && next == city && words.len() > start + 1 {
                    words.drain(..=start);
                }
                words.retain(|w| !["м", "місто", "г", "город", "с", "село", "смт", "селище", "ще"].contains(&w.as_str()));
                let (query_name, query_types) = text::street(&words.join(" "));
                let (name, types) = text::street(&key.2);
                if !query_types.is_empty() && !query_types.is_subset(&types) {
                    continue;
                }
                if query_name.is_empty() || name.is_empty() {
                    continue;
                }
                if query_name == name {
                    candidates.push((1.0, key));
                    continue;
                }
                if query_name.len() == name.len() {
                    let (query_joined, name_joined) = (query_name.join(" "), name.join(" "));
                    if query_joined.chars().count().min(name_joined.chars().count()) >= 5 {
                        let minimum = if wanted_house.is_some() { MIN_SUGGESTED_STREET_SCORE } else { MIN_STREET_SCORE };
                        let score = text::ratio(&query_joined, &name_joined);
                        if score >= minimum {
                            candidates.push((score, key));
                            continue;
                        }
                    }
                }
                if text::partial_street(&query_name, &key.2) {
                    candidates.push((PARTIAL_STREET_SCORE, key));
                }
            }
            let mut exact: Vec<&Key> = candidates.iter().filter(|c| c.0 == 1.0).map(|c| c.1).collect();
            exact.sort();
            let exact_cached: Vec<&Key> = exact.iter().copied().filter(|k| cached_keys.contains(*k)).collect();
            let over = |n: usize| n as i64 > limits.street_candidates;
            if over(exact_cached.len()) || (cached_keys.is_empty() && over(exact.len())) {
                return Err(Error::value("Too many matching cached streets; specify a source and settlement").into());
            }
            let mut alternatives: Vec<(f64, &Key)> = candidates.iter().filter(|c| c.0 < 1.0).copied().collect();
            alternatives.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(Ordering::Equal).then_with(|| a.1.cmp(b.1)));
            let mut cached_alternatives: Vec<(f64, &Key)> = alternatives.iter().copied().filter(|c| cached_keys.contains(c.1)).collect();
            let suggested = |n: usize| n as i64 > limits.suggested_streets;
            let truncated = suggested(cached_alternatives.len()) || (cached_alternatives.is_empty() && suggested(alternatives.len()));
            let keep = usize::try_from(limits.suggested_streets).unwrap_or(0);
            cached_alternatives.truncate(keep);
            alternatives.truncate(keep);
            let mut matches: Vec<Found> = Vec::new();
            let mut used_alternatives = false;
            if let Some(wanted) = &wanted_house {
                for key in &exact_cached {
                    let mut filter = Filter {
                        normalized: Some(wanted),
                        ..Filter::default()
                    };
                    for (building, preview) in scan.houses(key, &mut filter)? {
                        let order = text::building_order(&building)?;
                        let rank = Rank(0.0, 0, 0, 0.0, (*key).clone(), order);
                        matches.push(Found { key: (*key).clone(), building, kind: "exact_normalized", preview, rank, same_house: false });
                    }
                }
            }
            if matches.is_empty() {
                if self.subscriptions_only {
                    // Subscription-only caches keep only subscribed houses: never list partial
                    // subscribed houses for a bare street or suggest a neighbouring house on an
                    // exact street. Only offer exact house matches on spelling/shortened street
                    // alternatives when no exact street matched.
                    if let Some(wanted) = &wanted_house
                        && exact.is_empty()
                    {
                        let mut ranks: HashMap<String, Option<(i64, i64, f64)>> = HashMap::new();
                        for (score, key) in &cached_alternatives {
                            let mut accept = |building: &str| -> Result<bool, Error> {
                                let rank = text::house_rank(wanted, building)?;
                                let stored = *ranks.entry(building.to_string()).or_insert(rank);
                                Ok(stored.is_some_and(|r| r.0 == 0))
                            };
                            let mut filter = Filter {
                                predicate: Some(&mut accept),
                                ..Filter::default()
                            };
                            for (building, preview) in scan.houses(key, &mut filter)? {
                                let house_rank = ranks
                                    .get(&building)
                                    .copied()
                                    .flatten()
                                    .unwrap_or((0, 0, 0.0));
                                let order = text::building_order(&building)?;
                                let rank = Rank(
                                    -score,
                                    house_rank.0,
                                    house_rank.1,
                                    house_rank.2,
                                    (*key).clone(),
                                    order,
                                );
                                matches.push(Found {
                                    key: (*key).clone(),
                                    building,
                                    kind: "suggestion",
                                    preview,
                                    rank,
                                    same_house: true,
                                });
                            }
                        }
                        if !matches.is_empty() {
                            used_alternatives = true;
                        }
                    }
                } else {
                    let mut ranks: HashMap<String, Option<(i64, i64, f64)>> = HashMap::new();
                    let exact_tier: Vec<(f64, &Key)> = exact_cached.iter().map(|k| (1.0, *k)).collect();
                    for (tier, alternative) in [(&exact_tier, false), (&cached_alternatives, true)] {
                        for (score, key) in tier.iter() {
                            let mut accept = |building: &str| -> Result<bool, Error> {
                                let wanted = wanted_house.as_deref().unwrap_or("");
                                let rank = text::house_rank(wanted, building)?;
                                Ok(ranks.entry(building.to_string()).or_insert(rank).is_some())
                            };
                            let mut filter = Filter::default();
                            if wanted_house.is_some() {
                                filter.predicate = Some(&mut accept);
                            }
                            let houses = scan.houses(key, &mut filter)?;
                            for (building, preview) in houses {
                                let house_rank = match wanted_house {
                                    Some(_) => ranks.get(&building).copied().flatten().unwrap_or((0, 0, 0.0)),
                                    None => (0, 0, 0.0),
                                };
                                let order = text::building_order(&building)?;
                                let rank = Rank(-score, house_rank.0, house_rank.1, house_rank.2, (*key).clone(), order);
                                let kind = if wanted_house.is_none() { "street_match" } else { "suggestion" };
                                matches.push(Found { key: (*key).clone(), building, kind, preview, rank, same_house: house_rank.0 == 0 });
                            }
                        }
                        if !matches.is_empty() {
                            used_alternatives = alternative;
                            break;
                        }
                    }
                    if wanted_house.is_some() && matches.iter().any(|m| m.same_house) {
                        matches.retain(|m| m.same_house);
                    }
                }
            }
            matches.sort_by(|a, b| a.rank.cmp(&b.rank));
            let mut catalog_streets = Vec::new();
            let mut catalog_has_more = false;
            if matches.is_empty() && (!exact.is_empty() || !alternatives.is_empty()) {
                let mut words: HashSet<String> = text::settlement(&street_query).into_iter().collect();
                words.extend(target.iter().flatten().cloned());
                let mut selected: Vec<(f64, &Key)> = match exact.is_empty() {
                    false => exact.iter().map(|k| (1.0, *k)).collect(),
                    true => alternatives.clone(),
                };
                let local = |k: &Key| {
                    let inside = || text::settlement(&k.1).iter().all(|w| words.contains(w));
                    if k.1.is_empty() || (!words.is_empty() && inside()) { 0 } else { 1 }
                };
                selected.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(Ordering::Equal).then(local(a.1).cmp(&local(b.1))).then_with(|| a.1.cmp(b.1)));
                catalog_has_more = selected.len() > limit;
                let requested = house.as_ref().and_then(|h| h.name("house")).map_or(PyValue::Null, |h| s(py_text::strip(h)));
                for (score, key) in selected.into_iter().take(limit) {
                    let kind = if score == 1.0 { "exact_street" } else { "suggested_street" };
                    catalog_streets.push(dict([
                        ("source_id", s(&key.0)),
                        ("settlement", s(&key.1)),
                        ("street", s(&key.2)),
                        ("requested_building", clone(&requested)),
                        ("match_kind", s(kind)),
                        ("houses_cached", PyValue::Bool(cached_keys.contains(key))),
                    ]));
                }
            }
            let has_more = matches.len() > limit || (used_alternatives && truncated) || catalog_has_more;
            let ambiguous = !matches.is_empty() && (wanted_house.is_none() || matches.len() > 1 || matches.iter().any(|m| m.kind == "suggestion"));
            let (status, reason, fields, action) = if !matches.is_empty() {
                let select = ambiguous || has_more;
                let fields = match (&wanted_house, select) {
                    (None, _) => vec!["building"],
                    (Some(_), true) => vec!["address_choice"],
                    (Some(_), false) => vec![],
                };
                match select {
                    true => ("needs_selection", "select_address", fields, "select_address"),
                    false => ("found", "exact_cached_house", fields, "show_address"),
                }
            } else if !catalog_streets.is_empty() {
                let suggested = |row: &PyValue| matches!(row.get("match_kind"), Some(PyValue::Str(k)) if k == "suggested_street");
                let select = catalog_streets.len() > 1 || catalog_has_more || catalog_streets.iter().any(suggested);
                let uncached = |row: &PyValue| matches!(row.get("houses_cached"), Some(PyValue::Bool(false)));
                let pending = !self.subscriptions_only && !select && catalog_streets.iter().all(uncached);
                let fields = match (select, &wanted_house) {
                    (true, _) => vec!["street_choice"],
                    (false, None) => vec!["building"],
                    (false, Some(_)) => vec![],
                };
                match (select, pending) {
                    (true, _) => ("needs_selection", "select_street", fields, "select_street"),
                    (false, true) => ("pending", "house_data_not_cached", fields, "retry_cached_read"),
                    (false, false) => (
                        "not_found",
                        if self.subscriptions_only {
                            "house_not_in_subscribed_cache"
                        } else {
                            "house_not_in_cached_response"
                        },
                        fields,
                        "use_address_setup",
                    ),
                }
            } else if !all_keys.is_empty() {
                let fields = if settlement.is_none() { vec!["settlement"] } else { vec![] };
                ("not_found", "no_cached_match", fields, "use_address_setup")
            } else {
                ("pending", "catalog_not_cached", vec![], "retry_cached_read")
            };
            let shown: Vec<PyValue> = matches.iter().take(limit).map(|m| {
                let (k, preview) = (&m.key, m.preview.to_value());
                dict([("source_id", s(&k.0)), ("settlement", s(&k.1)), ("street", s(&k.2)), ("building", s(&m.building)), ("match_kind", s(m.kind)), ("preview", preview)])
            }).collect();
            let mut out = dict([
                ("query", s(query_text)),
                ("matches", PyValue::List(shown)),
                ("has_more", PyValue::Bool(has_more)),
                ("ambiguous", PyValue::Bool(ambiguous)),
                ("notice", s(NOTICE)),
            ]);
            if let PyValue::Dict(map) = &mut out {
                if !catalog_streets.is_empty() {
                    map.insert("catalog_streets".into(), PyValue::List(catalog_streets));
                }
                map.insert("lookup_status".into(), s(status));
                map.insert("reason".into(), s(reason));
                map.insert("clarification_fields".into(), list(fields.into_iter().map(String::from)));
                map.insert("next_action".into(), s(action));
                map.insert("retry_after_seconds".into(), if status == "pending" { int(60) } else { PyValue::Null });
            }
            Ok(out)
        })?;
        Ok(result)
    }
}
