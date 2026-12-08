//! The Rust API of `app/db.py`: the per-source SQLite storage of snapshots, the current address
//! catalogue, changes and poll runs (GLOSSARY: `Snapshot`, `Catalog`, journal of changes).
//!
//! [`Database`] is the original's class over one rusqlite connection, shared by its per-source
//! scopes ([`Database::for_source`]) behind the connection lock of db-lock-rs. Short reads go
//! through the reference-candidates-rs trait [`ReadDb`] (`read`, `snapshot_read`); writes
//! through [`Database::transaction`], which wakes the [`ChangeSignal`] after a commit that set
//! `pending`. Errors are the original's Python exceptions ([`PyError`]: class and message),
//! `sqlite3` errors with CPython's classes (py-sqlite).

use change_signal_rs::port::api::ChangeSignal;
use db_lock_rs::port::api::{ConnectionLock, connection_lock};
use indexmap::IndexMap;
use py_value::{PyError, PyInt, PyValue};
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, OpenFlags, Params, Row, params, params_from_iter};
use scraper_rs::port::api::Snapshot;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use zlib_rs::{Inflate, InflateError, InflateFlush, Status};

mod diff;
mod migrate;
pub mod sql;

pub use reference_candidates_rs::port::api::ReadDb;
pub use sources_rs::port::api::DEFAULT_SOURCE;

/// Sections of the change history.
pub const SECTION_STREETS: &str = "streets";
pub const SECTION_PRESET: &str = "preset_schedule";
pub const SECTION_FACT: &str = "fact_schedule";
pub const SECTION_MESSAGES: &str = "messages";
pub const SECTION_FLAGS: &str = "flags";
/// SQLite's largest integer: larger ids and offsets of a request are `OverflowError`, not 404.
pub const MAX_SQL_INT: i64 = i64::MAX;

const CATALOG_INVALID: &str = "Некоректний довідник адрес";
const NAMES_INVALID: &str = "Довідник має містити списки рядків";
const REFS_INVALID: &str = "Ідентифікатори адрес довідника мають бути словником вулиць";
const FOREIGN_SNAPSHOT: &str = "Знімок не належить джерелу опитування";
const CLOSED: &str = "Cannot operate on a closed database.";
/// The exceptions `_save_catalog` treats as an unreadable stored copy (ValueError's subclasses
/// included).
const UNREADABLE: [&str; 5] = [
    "ValueError",
    "JSONDecodeError",
    "UnicodeDecodeError",
    "TypeError",
    "error",
];

/// `utcnow()`: where a database reads the time.
pub type Clock = Arc<dyn Fn() -> jiff::Timestamp + Send + Sync>;

/// The wall clock (`datetime.now(timezone.utc)`).
pub fn system_clock() -> Clock {
    Arc::new(jiff::Timestamp::now)
}

/// `utcnow()`.
pub fn utcnow() -> jiff::Timestamp {
    jiff::Timestamp::now()
}

fn error(class: &'static str, message: impl Into<String>) -> PyError {
    PyError::new(class, message)
}

/// The `sqlite3` exception of a rusqlite error.
pub fn sqlite_error(e: rusqlite::Error) -> PyError {
    py_sqlite::error(&e)
}

/// `iso(dt)` of an aware time: UTC, whole seconds, `+00:00`.
pub fn iso(at: jiff::Timestamp) -> String {
    let t = at.to_zoned(jiff::tz::TimeZone::UTC).datetime();
    let (y, mo, d) = (t.year(), t.month(), t.day());
    let (h, mi, s) = (t.hour(), t.minute(), t.second());
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}+00:00")
}

/// The `observed_at` of [`Database::save_catalog`]: text for `datetime.fromisoformat` (a `Z`
/// becomes `+00:00`, a naive time is UTC) or an instant.
#[derive(Clone, Copy, Debug)]
pub enum ObservedAt<'a> {
    Text(&'a str),
    Time(jiff::Timestamp),
}

/// `iso(datetime.fromisoformat(text.replace("Z", "+00:00")))`, with the `ValueError` texts of
/// CPython's C parser (an invalid string, an offset of a day or more, a field out of range).
pub fn iso_text(text: &str) -> Result<String, PyError> {
    let text = text.replace('Z', "+00:00");
    let (local, offset) =
        py_datetime::fromisoformat_checked(&text).map_err(|e| error("ValueError", e))?;
    let utc = match offset {
        None => local,
        Some(offset) => py_datetime::Aware { local, offset }
            .utc()
            .ok_or_else(|| error("OverflowError", py_datetime::OUT_OF_RANGE))?,
    };
    let ((y, mo, d), (h, mi, s, _)) = (utc.ymd(), utc.time());
    Ok(format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}+00:00"))
}

/// `_dumps`: `json.dumps(value, ensure_ascii=False, separators=(",", ":"), sort_keys=True)`.
pub fn dumps(value: &PyValue) -> String {
    py_json::canonical(&value.to_py_json())
}

/// `content_hash`: SHA-256 of the canonical JSON text, in hex.
pub fn content_hash(payload: &PyValue) -> String {
    Sha256::digest(dumps(payload).as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `pack_json`: one zlib stream (level 6) of the canonical JSON text. The bytes may differ from
/// CPython's zlib; the decoded text is the same (ADR-012).
pub fn pack_json(value: &PyValue) -> Vec<u8> {
    journal_codec_rs::port::api::encode(&dumps(value), None)
}

/// Maximum decompressed payload size accepted by [`decompress`] (32 MiB decompression-bomb cap).
pub const MAX_DECOMPRESSED_BYTES: usize = 32 * 1024 * 1024;

/// `zlib.decompress(data)` with CPython's `zlib.error` texts, capped at
/// [`MAX_DECOMPRESSED_BYTES`]. Data after the end of the stream is ignored, as CPython ignores it.
pub fn decompress(data: &[u8]) -> Result<Vec<u8>, PyError> {
    decompress_bounded(data, MAX_DECOMPRESSED_BYTES)
}

/// Streaming `zlib.decompress(data)` rejecting streams whose inflated output exceeds `max_bytes`.
pub fn decompress_bounded(data: &[u8], max_bytes: usize) -> Result<Vec<u8>, PyError> {
    let fail = |code: i32, reason: Option<&str>| {
        let message = match reason {
            Some(reason) => format!("Error {code} while decompressing data: {reason}"),
            None => format!("Error {code} while decompressing data"),
        };
        error("error", message)
    };
    let limit = max_bytes.saturating_add(1);
    let mut inflate = Inflate::new(true, 15);
    let (mut out, mut chunk, mut rest) = (Vec::new(), vec![0u8; limit.min(1 << 16)], data);
    loop {
        let room = (limit - out.len()).min(chunk.len());
        let (read, written) = (inflate.total_in(), inflate.total_out());
        let status = inflate.decompress(rest, &mut chunk[..room], InflateFlush::Finish);
        let used = usize::try_from(inflate.total_in() - read).unwrap_or(rest.len());
        let made = usize::try_from(inflate.total_out() - written).unwrap_or(0);
        rest = &rest[used.min(rest.len())..];
        if out.len().saturating_add(made) > max_bytes {
            return Err(fail(
                -4,
                Some(&format!(
                    "decompressed data exceeds maximum size of {max_bytes} bytes"
                )),
            ));
        }
        out.extend_from_slice(&chunk[..made]);
        match status {
            Ok(Status::StreamEnd) => return Ok(out),
            Ok(_) if made == room && made > 0 => {}
            Ok(_) => return Err(fail(-5, Some("incomplete or truncated stream"))),
            Err(InflateError::NeedDict { .. }) => return Err(fail(2, None)),
            Err(e) => {
                let (code, fallback) = match e {
                    InflateError::StreamError => (-2, "inconsistent stream state"),
                    InflateError::MemError => (-4, "out of memory"),
                    _ => (-3, "invalid input data"),
                };
                return Err(fail(
                    code,
                    Some(inflate.error_message().unwrap_or(fallback)),
                ));
            }
        }
    }
}

/// `json.loads(text)` keeping dict order.
pub fn loads(text: &str) -> Result<PyValue, PyError> {
    py_value::loads(text).map_err(|e| match e {
        py_value::DecodeError::Json(message) => error("JSONDecodeError", message),
        py_value::DecodeError::Other(e) => e,
    })
}

/// The Python type name of a value SQLite hands back.
fn sql_type(value: ValueRef<'_>) -> &'static str {
    match value {
        ValueRef::Null => "NoneType",
        ValueRef::Integer(_) => "int",
        ValueRef::Real(_) => "float",
        ValueRef::Text(_) => "str",
        ValueRef::Blob(_) => "bytes",
    }
}

/// `unpack_json`: a JSON column, a zlib BLOB or the text of rows written before compression.
pub fn unpack_json(value: ValueRef<'_>) -> Result<PyValue, PyError> {
    match value {
        ValueRef::Blob(data) => {
            let raw = decompress(data)?;
            let text = py_codecs::decode(&raw, "utf-8")
                .map_err(|message| error("UnicodeDecodeError", message))?;
            loads(&text)
        }
        ValueRef::Text(text) => loads(&String::from_utf8_lossy(text)),
        other => Err(error(
            "TypeError",
            format!(
                "the JSON object must be str, bytes or bytearray, not {}",
                sql_type(other)
            ),
        )),
    }
}

/// `_escape_like`: LIKE wildcards (`%`, `_`) and the escape character `\` as literals.
pub fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// `entity_pattern`: the exact LIKE pattern of a group's changes in a section (preset entities
/// are `group/day/hour`, fact entities `date/group/hour`).
pub fn entity_pattern(section: &str, group: &str) -> String {
    let name = escape_like(group);
    if section == SECTION_FACT {
        format!("%/{name}/%")
    } else {
        format!("{name}/%")
    }
}

/// A value SQLite returned, as the Python value `json.dumps` sees (`bytes` cannot be dumped).
fn sql_py(value: &Value) -> Result<PyValue, PyError> {
    Ok(match value {
        Value::Null => PyValue::Null,
        Value::Integer(i) => PyValue::Int(PyInt::Small(*i)),
        Value::Real(x) => PyValue::Float(*x),
        Value::Text(s) => PyValue::Str(s.clone()),
        Value::Blob(_) => {
            let message = "Object of type bytes is not JSON serializable";
            return Err(error("TypeError", message));
        }
    })
}

/// A Python value bound as parameter `index` (1-based) of a statement, as CPython binds it.
fn bind(value: &PyValue, index: usize) -> Result<Value, PyError> {
    Ok(match value {
        PyValue::Null => Value::Null,
        PyValue::Bool(b) => Value::Integer(i64::from(*b)),
        PyValue::Int(PyInt::Small(i)) => Value::Integer(*i),
        PyValue::Int(PyInt::Big(_)) => {
            let message = "Python int too large to convert to SQLite INTEGER";
            return Err(error("OverflowError", message));
        }
        PyValue::Float(x) => Value::Real(*x),
        PyValue::Str(s) => Value::Text(s.clone()),
        other => {
            let class = other.type_name();
            let message =
                format!("Error binding parameter {index}: type '{class}' is not supported");
            return Err(error("ProgrammingError", message));
        }
    })
}

/// Runs one statement to its end, like `conn.execute(sql, params)` followed by reading every
/// row. Returns `sqlite3_changes`.
fn exec(conn: &Connection, sql: &str, params: impl Params) -> Result<u64, PyError> {
    let mut statement = conn.prepare_cached(sql).map_err(sqlite_error)?;
    let mut rows = statement.query(params).map_err(sqlite_error)?;
    while rows.next().map_err(sqlite_error)?.is_some() {}
    Ok(conn.changes())
}

/// The first row of a query (`.fetchone()`), read with `f`.
fn first<T>(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    f: impl FnOnce(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Option<T>, PyError> {
    let mut statement = conn.prepare_cached(sql).map_err(sqlite_error)?;
    let mut rows = statement.query(params).map_err(sqlite_error)?;
    match rows.next().map_err(sqlite_error)? {
        Some(row) => f(row).map(Some).map_err(sqlite_error),
        None => Ok(None),
    }
}

/// Every row of a query, read with `f`.
fn all<T>(
    conn: &Connection,
    sql: &str,
    params: impl Params,
    f: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, PyError> {
    let mut statement = conn.prepare_cached(sql).map_err(sqlite_error)?;
    let rows = statement.query_map(params, f).map_err(sqlite_error)?;
    rows.collect::<Result<_, _>>().map_err(sqlite_error)
}

/// A row as `dict(row)`: column name to value.
type RowMap = IndexMap<String, Value>;

fn row_map(row: &Row<'_>) -> rusqlite::Result<RowMap> {
    let statement = row.as_ref();
    (0..statement.column_count())
        .map(|i| Ok((statement.column_name(i)?.to_string(), row.get(i)?)))
        .collect()
}

/// `row[name]` of a `sqlite3.Row`.
fn column<'r>(row: &'r RowMap, name: &str) -> Result<&'r Value, PyError> {
    row.get(name)
        .ok_or_else(|| error("IndexError", "No item with that key"))
}

/// `conn.executescript(sql)`: every statement, each run to its end.
pub(crate) fn executescript(conn: &Connection, sql: &str) -> Result<(), PyError> {
    use rusqlite::fallible_iterator::FallibleIterator;
    let mut batch = rusqlite::Batch::new(conn, sql);
    while let Some(mut statement) = batch.next().map_err(sqlite_error)? {
        let mut rows = statement.raw_query();
        while rows.next().map_err(sqlite_error)?.is_some() {}
    }
    Ok(())
}

/// `names` of `_normalize_catalog`: a list of strings, sorted, without repeats.
fn names(value: &PyValue) -> Result<Vec<String>, PyError> {
    let invalid = || error("ValueError", NAMES_INVALID);
    let PyValue::List(items) = value else {
        return Err(invalid());
    };
    let mut set = BTreeSet::new();
    for item in items {
        let PyValue::Str(name) = item else {
            return Err(invalid());
        };
        set.insert(name.as_str());
    }
    Ok(set.into_iter().map(str::to_string).collect())
}

fn list(names: &[String]) -> PyValue {
    PyValue::List(names.iter().cloned().map(PyValue::Str).collect())
}

/// The address catalogue of a source (GLOSSARY: `Catalog`), validated and normalised
/// (`_normalize_catalog`): every list sorted and without repeats, maps sorted by key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Catalog {
    pub streets: Vec<String>,
    pub address_catalog: Option<AddressCatalog>,
    /// The regional provider's address ids: settlement -> street -> ids.
    pub address_refs: Option<BTreeMap<String, BTreeMap<String, Vec<String>>>>,
}

/// `address_catalog`: a list of names, or settlement -> names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AddressCatalog {
    Names(Vec<String>),
    Settlements(BTreeMap<String, Vec<String>>),
}

impl AddressCatalog {
    pub fn to_py(&self) -> PyValue {
        match self {
            Self::Names(names) => list(names),
            Self::Settlements(map) => PyValue::Dict(
                map.iter()
                    .map(|(key, names)| (key.clone(), list(names)))
                    .collect(),
            ),
        }
    }
}

impl Catalog {
    /// `_normalize_catalog`: validate a provider catalogue before it replaces the last good copy.
    /// Keys other than `streets`, `address_catalog` and `address_refs` are dropped.
    pub fn normalize(value: &PyValue) -> Result<Self, PyError> {
        let (PyValue::Dict(map), Some(streets)) = (value, value.get("streets")) else {
            return Err(error("ValueError", CATALOG_INVALID));
        };
        let mut catalog = Catalog {
            streets: names(streets)?,
            ..Catalog::default()
        };
        if let Some(native) = map.get("address_catalog") {
            catalog.address_catalog = Some(match native {
                PyValue::Dict(settlements) => AddressCatalog::Settlements(
                    sorted(settlements)
                        .map(|(key, value)| Ok((key.clone(), names(value)?)))
                        .collect::<Result<_, PyError>>()?,
                ),
                other => AddressCatalog::Names(names(other)?),
            });
        }
        if let Some(refs) = map.get("address_refs") {
            let invalid = || error("ValueError", REFS_INVALID);
            let PyValue::Dict(refs) = refs else {
                return Err(invalid());
            };
            let mut out = BTreeMap::new();
            for (settlement, streets) in refs {
                let PyValue::Dict(streets) = streets else {
                    return Err(invalid());
                };
                out.insert(settlement.clone(), streets);
            }
            let mut built = BTreeMap::new();
            for (settlement, streets) in out {
                let streets = sorted(streets)
                    .map(|(street, ids)| Ok((street.clone(), names(ids)?)))
                    .collect::<Result<_, PyError>>()?;
                built.insert(settlement, streets);
            }
            catalog.address_refs = Some(built);
        }
        Ok(catalog)
    }

    /// The catalogue as the original's dict (`streets`, then `address_catalog` and
    /// `address_refs` when present).
    pub fn to_py(&self) -> PyValue {
        let mut map = IndexMap::from([("streets".to_string(), list(&self.streets))]);
        if let Some(native) = &self.address_catalog {
            map.insert("address_catalog".to_string(), native.to_py());
        }
        if let Some(refs) = &self.address_refs {
            let refs = refs.iter().map(|(settlement, streets)| {
                let streets = streets.iter().map(|(s, ids)| (s.clone(), list(ids)));
                (settlement.clone(), PyValue::Dict(streets.collect()))
            });
            map.insert("address_refs".to_string(), PyValue::Dict(refs.collect()));
        }
        PyValue::Dict(map)
    }
}

/// `sorted(map.items())` of a dict with `str` keys.
fn sorted(map: &IndexMap<String, PyValue>) -> impl Iterator<Item = (&String, &PyValue)> {
    let mut items: Vec<_> = map.iter().collect();
    items.sort_by(|a, b| a.0.cmp(b.0));
    items.into_iter()
}

/// One row of `snapshots` (`SELECT *`). The columns the original fills from page values
/// (`source_update`, `week_day_index`) and the JSON columns keep SQLite's value as stored.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotRow {
    pub id: i64,
    pub source_id: String,
    pub fetched_at: String,
    pub content_hash: Value,
    pub changed: i64,
    pub source_update: Value,
    pub today_ts: Option<i64>,
    pub today_date: Option<String>,
    pub streets_json: Value,
    pub preset_json: Value,
    pub fact_json: Value,
    pub messages_json: Value,
    pub flags_json: Value,
    pub week_day_index: Value,
    pub raw_html: Option<String>,
    pub catalog_version_id: Option<i64>,
}

impl SnapshotRow {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            source_id: row.get("source_id")?,
            fetched_at: row.get("fetched_at")?,
            content_hash: row.get("content_hash")?,
            changed: row.get("changed")?,
            source_update: row.get("source_update")?,
            today_ts: row.get("today_ts")?,
            today_date: row.get("today_date")?,
            streets_json: row.get("streets_json")?,
            preset_json: row.get("preset_json")?,
            fact_json: row.get("fact_json")?,
            messages_json: row.get("messages_json")?,
            flags_json: row.get("flags_json")?,
            week_day_index: row.get("week_day_index")?,
            raw_html: row.get("raw_html")?,
            catalog_version_id: row.get("catalog_version_id")?,
        })
    }
}

/// `latest_snapshot_info`: the last snapshot's id, time and source label, without its content.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotInfo {
    pub id: i64,
    pub fetched_at: String,
    pub source_update: Value,
}

/// One row of `changes`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeRow {
    pub id: i64,
    pub source_id: String,
    pub snapshot_id: i64,
    pub detected_at: String,
    pub section: String,
    pub change_type: String,
    pub entity: Option<String>,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
    pub prev_snapshot_id: Option<i64>,
}

impl ChangeRow {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            source_id: row.get("source_id")?,
            snapshot_id: row.get("snapshot_id")?,
            detected_at: row.get("detected_at")?,
            section: row.get("section")?,
            change_type: row.get("change_type")?,
            entity: row.get("entity")?,
            old_value: row.get("old_value")?,
            new_value: row.get("new_value")?,
            prev_snapshot_id: row.get("prev_snapshot_id")?,
        })
    }
}

/// One row of `streets`: the index of the current catalogue's streets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreetRow {
    pub source_id: String,
    pub name: String,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub active: i64,
}

/// One row of `poll_runs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PollRun {
    pub id: i64,
    pub source_id: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub ok: i64,
    pub duration_ms: Option<i64>,
    pub http_status: Option<i64>,
    pub error: Option<String>,
    pub snapshot_id: Option<i64>,
}

/// The keyword arguments of `record_poll_end`.
#[derive(Clone, Copy, Debug, Default)]
pub struct PollEnd<'a> {
    pub ok: bool,
    pub duration_ms: Option<i64>,
    pub http_status: Option<i64>,
    pub error: Option<&'a str>,
    pub snapshot_id: Option<i64>,
}

/// One change `save_snapshot` records (`_ch`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub section: &'static str,
    pub change_type: &'static str,
    pub entity: Option<String>,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
}

/// What `save_snapshot` returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveResult {
    pub source_id: String,
    pub snapshot_id: i64,
    pub content_hash: String,
    pub changed: bool,
    pub changes: Vec<Change>,
    pub previous_snapshot_id: Option<i64>,
    pub catalog_changed: bool,
}

/// `snapshot_data`: a stored snapshot with the source's current catalogue.
#[derive(Clone, Debug)]
pub struct SnapshotData {
    pub streets: Vec<String>,
    pub preset: IndexMap<String, PyValue>,
    pub fact: PyValue,
    pub messages: PyValue,
    pub flags: PyValue,
}

/// The filters of `changes()` (an empty text filters nothing, as in the original).
#[derive(Clone, Copy, Debug)]
pub struct ChangeQuery<'a> {
    pub section: Option<&'a str>,
    /// Substring of the entity (LIKE wildcards escaped).
    pub entity: Option<&'a str>,
    /// A ready LIKE pattern ([`entity_pattern`]); wins over `entity`.
    pub entity_pattern: Option<&'a str>,
    pub since: Option<&'a str>,
    pub until: Option<&'a str>,
    pub limit: i64,
}

impl Default for ChangeQuery<'_> {
    fn default() -> Self {
        Self {
            section: None,
            entity: None,
            entity_pattern: None,
            since: None,
            until: None,
            limit: 200,
        }
    }
}

/// The filters of `streets()` and `count_streets()`.
#[derive(Clone, Copy, Debug)]
pub struct StreetQuery<'a> {
    pub q: Option<&'a str>,
    pub active_only: bool,
    pub limit: i64,
    pub offset: i64,
}

impl Default for StreetQuery<'_> {
    fn default() -> Self {
        Self {
            q: None,
            active_only: true,
            limit: 100,
            offset: 0,
        }
    }
}

/// `stats()`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stats {
    pub snapshots: i64,
    pub changes: i64,
    pub streets_active: i64,
    pub streets_total: i64,
    pub last_change_at: Option<String>,
}

/// A stored snapshot's content without the catalogue (`_stored_parts`).
pub(crate) struct Stored {
    pub preset: IndexMap<String, PyValue>,
    pub fact: PyValue,
    pub messages: PyValue,
    pub flags: PyValue,
    pub week_day_index: Value,
    pub source_update: Value,
}

impl Stored {
    /// The dict `_stored_parts` returns, as `content_hash` hashes it.
    fn payload(&self) -> Result<PyValue, PyError> {
        Ok(PyValue::Dict(IndexMap::from([
            ("preset".to_string(), PyValue::Dict(self.preset.clone())),
            ("fact".to_string(), self.fact.clone()),
            ("messages".to_string(), self.messages.clone()),
            ("flags".to_string(), self.flags.clone()),
            (
                "current_week_day_index".to_string(),
                sql_py(&self.week_day_index)?,
            ),
            ("source_update".to_string(), sql_py(&self.source_update)?),
        ])))
    }
}

/// `_stored_parts`: the content of a stored snapshot (as `Snapshot.content()` without the
/// catalogue) and the catalogue an old row embedded in its preset (`None` when absent or null).
fn stored_parts(
    json: [&Value; 4],
    week_day_index: &Value,
    source_update: &Value,
) -> Result<(Stored, Option<PyValue>), PyError> {
    let mut preset = match unpack_json(json[0].into())?.into_dict() {
        Ok(map) => map,
        Err(PyValue::List(_)) => {
            let message = "pop expected at most 1 argument, got 2";
            return Err(error("TypeError", message));
        }
        Err(other) => return Err(py_ops::no_attribute(&other, "pop")),
    };
    let embedded = preset
        .shift_remove("address_catalog")
        .filter(|v| !matches!(v, PyValue::Null));
    let stored = Stored {
        preset,
        fact: unpack_json(json[1].into())?,
        messages: unpack_json(json[2].into())?,
        flags: unpack_json(json[3].into())?,
        week_day_index: week_day_index.clone(),
        source_update: source_update.clone(),
    };
    Ok((stored, embedded))
}

fn row_parts(row: &SnapshotRow) -> Result<(Stored, Option<PyValue>), PyError> {
    let json = [
        &row.preset_json,
        &row.fact_json,
        &row.messages_json,
        &row.flags_json,
    ];
    stored_parts(json, &row.week_day_index, &row.source_update)
}

const MAX_READER_POOL: usize = 6;
type ReaderInit = Arc<dyn Fn(&Connection) -> Result<(), PyError> + Send + Sync>;

struct Shared {
    path: PathBuf,
    conn: Mutex<Option<Connection>>,
    readers: Mutex<Vec<Connection>>,
    reader_inits: Mutex<Vec<ReaderInit>>,
    reader_pool_enabled: AtomicBool,
    closed: AtomicBool,
    settings: Option<sqlite_tuning_rs::port::api::SqliteSettings>,
    lock: ConnectionLock,
    signal: ChangeSignal,
}

/// RAII checkout of a read-only WAL connection from [`Shared::readers`].
struct PooledReader<'a> {
    shared: &'a Shared,
    conn: Option<Connection>,
}

impl PooledReader<'_> {
    fn conn(&self) -> Result<&Connection, PyError> {
        self.conn
            .as_ref()
            .ok_or_else(|| error("ProgrammingError", CLOSED))
    }
}

impl Drop for PooledReader<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            if !conn.is_autocommit() {
                let _ = conn.execute_batch("ROLLBACK");
            }
            if !self.shared.closed.load(Ordering::Acquire) {
                let mut pool = lock(&self.shared.readers);
                if pool.len() < MAX_READER_POOL {
                    pool.push(conn);
                }
            }
        }
    }
}

/// The connection, held under the connection lock; dropping it releases the lock.
struct Locked<'a> {
    shared: &'a Shared,
    conn: MutexGuard<'a, Option<Connection>>,
}

impl Locked<'_> {
    fn conn(&self) -> Result<&Connection, PyError> {
        self.conn
            .as_ref()
            .ok_or_else(|| error("ProgrammingError", CLOSED))
    }
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        // The lock is held: entered by `Database::locked`, released once here.
        let _ = self.shared.lock.exit();
    }
}

/// Rolls back an open transaction when a closure panics or `COMMIT` fails without auto-rollback
/// (such as `SQLITE_BUSY` or deferred `SQLITE_CONSTRAINT`), as Python's context managers roll back
/// on any exception: the connection must not stay inside it (every later `BEGIN` would fail with
/// "cannot start a transaction within a transaction").
struct RollbackGuard<'a> {
    conn: &'a Connection,
    armed: bool,
}

impl Drop for RollbackGuard<'_> {
    fn drop(&mut self) {
        if self.armed && !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `Database` (`db.py:276`): one source's view of a SQLite file, over one connection that its
/// [`Database::for_source`] scopes share with their lock and change signal.
pub struct Database {
    pub path: PathBuf,
    pub source_id: String,
    shared: Arc<Shared>,
    owns_connection: bool,
    /// The last committed current catalogue: (revision, content_hash, data).
    cache: Arc<Mutex<Option<(i64, String, Catalog)>>>,
    clock: Clock,
}

impl Database {
    /// `Database(path, source_id=...)`: open (creating the folder), tune, lock, and run the
    /// schema and its migrations.
    pub fn open(path: impl AsRef<Path>, source_id: &str) -> Result<Self, PyError> {
        Self::open_with(path, source_id, system_clock())
    }

    /// [`Database::open`] with the time read from `clock`.
    pub fn open_with(
        path: impl AsRef<Path>,
        source_id: &str,
        clock: Clock,
    ) -> Result<Self, PyError> {
        Self::open_internal(path, source_id, clock, true, |_| {})
    }

    /// [`Database::open_with`] with `hook` run on the tuned connection before the schema (the
    /// harness traces the migrations' statements with it).
    pub(crate) fn open_hooked(
        path: impl AsRef<Path>,
        source_id: &str,
        clock: Clock,
        hook: impl FnOnce(&Connection),
    ) -> Result<Self, PyError> {
        Self::open_internal(path, source_id, clock, false, hook)
    }

    fn open_internal(
        path: impl AsRef<Path>,
        source_id: &str,
        clock: Clock,
        allow_reader_pool: bool,
        hook: impl FnOnce(&Connection),
    ) -> Result<Self, PyError> {
        let path = path.as_ref().to_path_buf();
        if path.as_os_str() != ":memory:"
            && let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
        {
            py_os::make_dirs(parent).map_err(|e| error(e.class, e.to_string()))?;
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&path, flags).map_err(|e| {
            let mut e = sqlite_error(e);
            if let Some(at) = e.message.find(": ") {
                e.message.truncate(at);
            }
            e
        })?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(sqlite_error)?;
        conn.set_prepared_statement_cache_capacity(256);
        let settings = sqlite_tuning_rs::port::api::settings()
            .map_err(|e| error("ValueError", e.0))?;
        sqlite_tuning_rs::port::api::tune_with(&conn, settings).map_err(|e| match e {
            sqlite_tuning_rs::port::api::TuneError::Settings(e) => error("ValueError", e.0),
            sqlite_tuning_rs::port::api::TuneError::Sqlite(e) => sqlite_error(e),
        })?;
        hook(&conn);
        let conn_lock = connection_lock(&path);
        let can_pool = allow_reader_pool
            && path.as_os_str() != ":memory:"
            && matches!(conn_lock, ConnectionLock::Plain(_));
        let shared = Shared {
            path: path.clone(),
            conn: Mutex::new(Some(conn)),
            readers: Mutex::new(Vec::new()),
            reader_inits: Mutex::new(Vec::new()),
            reader_pool_enabled: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            settings: Some(settings),
            lock: conn_lock,
            signal: ChangeSignal::new(),
        };
        let db = Database {
            path,
            source_id: source_id.to_string(),
            shared: Arc::new(shared),
            owns_connection: true,
            cache: Arc::default(),
            clock,
        };
        db.init_schema()?;
        if can_pool {
            // Enable the lock-free WAL reader pool only once WAL mode is confirmed active.
            let is_wal = db
                .locked()
                .conn()
                .ok()
                .and_then(|c| {
                    c.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
                        .ok()
                })
                .is_some_and(|mode| mode.eq_ignore_ascii_case("wal"));
            if is_wal {
                db.shared.reader_pool_enabled.store(true, Ordering::Release);
            }
        }
        Ok(db)
    }

    /// A reader of a database another process writes (ADR-013: the original stays the only
    /// writer; WAL lets this reader see its commits): `path` opened read-only, never created,
    /// with `sqlite3.connect`'s 5 s busy timeout, no tuning, no schema and no migrations.
    /// Reads work as on [`Database::open`]; any write fails with SQLite's read-only error.
    pub fn open_read_only(path: impl AsRef<Path>, source_id: &str) -> Result<Self, PyError> {
        let path = path.as_ref().to_path_buf();
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&path, flags).map_err(sqlite_error)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(sqlite_error)?;
        conn.set_prepared_statement_cache_capacity(256);
        let shared = Shared {
            path: path.clone(),
            conn: Mutex::new(Some(conn)),
            readers: Mutex::new(Vec::new()),
            reader_inits: Mutex::new(Vec::new()),
            reader_pool_enabled: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            settings: None,
            lock: connection_lock(&path),
            signal: ChangeSignal::new(),
        };
        Ok(Database {
            path,
            source_id: source_id.to_string(),
            shared: Arc::new(shared),
            owns_connection: true,
            cache: Arc::default(),
            clock: system_clock(),
        })
    }

    fn locked(&self) -> Locked<'_> {
        self.shared.lock.enter();
        Locked {
            shared: &self.shared,
            conn: lock(&self.shared.conn),
        }
    }

    /// Registers a per-connection initializer (such as custom SQLite scalar functions)
    /// applied to every WAL reader pool connection in addition to the writer connection.
    pub fn register_reader_init(
        &self,
        init: Arc<dyn Fn(&Connection) -> Result<(), PyError> + Send + Sync>,
    ) -> Result<(), PyError> {
        lock(&self.shared.reader_inits).push(Arc::clone(&init));
        let readers = lock(&self.shared.readers);
        for conn in readers.iter() {
            init(conn)?;
        }
        Ok(())
    }

    fn checkout_reader(&self) -> Result<Option<PooledReader<'_>>, PyError> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(error("ProgrammingError", CLOSED));
        }
        if !self.shared.reader_pool_enabled.load(Ordering::Acquire)
            || self.shared.lock.is_held_by_current_thread()
        {
            return Ok(None);
        }
        if let Some(conn) = lock(&self.shared.readers).pop() {
            return Ok(Some(PooledReader {
                shared: &self.shared,
                conn: Some(conn),
            }));
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&self.shared.path, flags).map_err(sqlite_error)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(sqlite_error)?;
        conn.set_prepared_statement_cache_capacity(256);
        if let Some(settings) = self.shared.settings {
            let pragmas = format!(
                "PRAGMA query_only = ON; PRAGMA cache_size = {}; PRAGMA mmap_size = {}; PRAGMA temp_store = MEMORY;",
                -settings.cache_mib * 1024,
                settings.mmap_mib * 1024 * 1024,
            );
            let _ = conn.execute_batch(&pragmas);
        } else {
            let _ = conn.execute_batch("PRAGMA query_only = ON; PRAGMA temp_store = MEMORY;");
        }
        let inits: Vec<ReaderInit> = lock(&self.shared.reader_inits).clone();
        for init in inits {
            init(&conn)?;
        }
        Ok(Some(PooledReader {
            shared: &self.shared,
            conn: Some(conn),
        }))
    }

    fn cache(&self) -> MutexGuard<'_, Option<(i64, String, Catalog)>> {
        lock(&self.cache)
    }

    /// The change signal of the connection (shared by the scopes).
    pub fn change_signal(&self) -> &ChangeSignal {
        &self.shared.signal
    }

    /// `init_schema`: the schema, the source and catalogue migrations, the schema again (for
    /// rebuilt tables) and the per-source indexes.
    pub fn init_schema(&self) -> Result<(), PyError> {
        let guard = self.locked();
        let conn = guard.conn()?;
        executescript(conn, sql::SCHEMA)?;
        migrate::sources(conn)?;
        if migrate::catalog(conn)? {
            *self.cache() = None;
        }
        executescript(conn, sql::SCHEMA)?;
        executescript(conn, sql::SOURCE_INDEXES)
    }

    /// `for_source`: the same connection, lock and signal for another source (`self` again
    /// for the same source, sharing its catalogue cache).
    pub fn for_source(&self, source_id: &str) -> Database {
        let same = source_id == self.source_id;
        Database {
            path: self.path.clone(),
            source_id: source_id.to_string(),
            shared: Arc::clone(&self.shared),
            owns_connection: same && self.owns_connection,
            cache: if same {
                Arc::clone(&self.cache)
            } else {
                Arc::default()
            },
            clock: Arc::clone(&self.clock),
        }
    }

    /// `transaction`: `BEGIN IMMEDIATE`, `f`, then `COMMIT` and the change signal when `f` set
    /// `change_signal().pending`, or `ROLLBACK` and `f`'s error.
    pub fn transaction<R>(
        &self,
        f: impl FnOnce(&Connection) -> Result<R, PyError>,
    ) -> Result<R, PyError> {
        let guard = self.locked();
        let conn = guard.conn()?;
        exec(conn, "BEGIN IMMEDIATE", [])?;
        let mut rollback = RollbackGuard { conn, armed: true };
        let signal = &self.shared.signal;
        signal.pending.store(false, Ordering::SeqCst);
        match f(conn) {
            Err(e) => {
                rollback.armed = false;
                exec(conn, "ROLLBACK", [])?;
                Err(e)
            }
            Ok(out) => {
                exec(conn, "COMMIT", [])?;
                rollback.armed = false;
                if signal.pending.load(Ordering::SeqCst) {
                    signal.committed();
                }
                Ok(out)
            }
        }
    }

    /// `read`: `f` on a pooled read-only WAL connection when available (concurrent with the
    /// writer), otherwise on the main connection under its lock.
    pub fn read<R>(&self, f: impl FnOnce(&Connection) -> Result<R, PyError>) -> Result<R, PyError> {
        if let Some(reader) = self.checkout_reader()? {
            return f(reader.conn()?);
        }
        let guard = self.locked();
        f(guard.conn()?)
    }

    /// `snapshot_read`: related reads on one SQLite snapshot (`BEGIN` ... `COMMIT`, or
    /// `ROLLBACK` and `f`'s error).
    pub fn snapshot_read<R>(
        &self,
        f: impl FnOnce(&Connection) -> Result<R, PyError>,
    ) -> Result<R, PyError> {
        self.read(|conn| {
            exec(conn, "BEGIN", [])?;
            let mut rollback = RollbackGuard { conn, armed: true };
            match f(conn) {
                Err(e) => {
                    rollback.armed = false;
                    exec(conn, "ROLLBACK", [])?;
                    Err(e)
                }
                Ok(out) => {
                    exec(conn, "COMMIT", [])?;
                    rollback.armed = false;
                    Ok(out)
                }
            }
        })
    }

    /// `close`: closes the connection (and any pooled WAL readers), unless this is a scope of
    /// another database.
    pub fn close(&self) {
        if self.owns_connection {
            self.shared.closed.store(true, Ordering::Release);
            let mut guard = self.locked();
            guard.conn.take();
            lock(&self.shared.readers).clear();
        }
    }

    fn now(&self) -> String {
        iso((self.clock)())
    }

    /// `record_poll_start`: a new poll run of this source; its id.
    pub fn record_poll_start(&self) -> Result<i64, PyError> {
        self.transaction(|conn| {
            let sql = "INSERT INTO poll_runs (source_id, started_at) VALUES (?,?)";
            exec(conn, sql, params![self.source_id, self.now()])?;
            Ok(conn.last_insert_rowid())
        })
    }

    /// `record_poll_end`: finish a run; the snapshot must belong to this source.
    pub fn record_poll_end(&self, run_id: i64, end: &PollEnd<'_>) -> Result<(), PyError> {
        self.transaction(|conn| {
            if let Some(id) = end.snapshot_id {
                let sql = "SELECT id FROM snapshots WHERE id = ? AND source_id = ?";
                if first(conn, sql, params![id, self.source_id], |_| Ok(()))?.is_none() {
                    return Err(error("ValueError", FOREIGN_SNAPSHOT));
                }
            }
            let (ok, source) = (i64::from(end.ok), &self.source_id);
            let values = params![
                self.now(),
                ok,
                end.duration_ms,
                end.http_status,
                end.error,
                end.snapshot_id,
                run_id,
                source
            ];
            exec(conn, sql::POLL_END, values).map(drop)
        })
    }

    /// `save_snapshot`: store a poll result, record its changes and replace the source's
    /// catalogue (`update_catalog`). A new row appears only when schedules, messages, flags or
    /// the update label changed; otherwise the last row is returned.
    pub fn save_snapshot(
        &self,
        snap: &Snapshot,
        raw_html: Option<&str>,
        update_catalog: bool,
    ) -> Result<SaveResult, PyError> {
        if update_catalog {
            let mut check = IndexMap::from([("streets".to_string(), list(&snap.streets))]);
            if !matches!(snap.address_catalog, PyValue::Null) {
                check.insert("address_catalog".into(), snap.address_catalog.clone());
            }
            Catalog::normalize(&PyValue::Dict(check))?;
        }
        let content = snap.content()?;
        let mut payload = content.clone().into_dict().unwrap_or_default();
        let streets = payload.shift_remove("streets").unwrap_or(PyValue::Null);
        let mut split = IndexMap::from([("streets".to_string(), streets)]);
        if let Some(PyValue::Dict(preset)) = payload.get_mut("preset")
            && let Some(native) = preset.shift_remove("address_catalog")
        {
            split.insert("address_catalog".to_string(), native);
        }
        let catalog = Catalog::normalize(&PyValue::Dict(split))?;
        let digest = content_hash(&PyValue::Dict(payload.clone()));
        let now = iso(snap.fetched_at);
        let today = snap.today_date()?;

        let (result, revision) = self.transaction(|conn| {
            let sql = "SELECT id, content_hash FROM snapshots WHERE source_id = ? ORDER BY id DESC LIMIT 1";
            let prev = first(conn, sql, [&self.source_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Value>(1)?))
            })?;
            let text = |hash: &Value, digest: &str| matches!(hash, Value::Text(h) if h == digest);
            let mut same = prev.as_ref().is_some_and(|(_, hash)| text(hash, &digest));
            if let Some((id, _)) = &prev
                && !same
                && let Some(full) = full_row(conn, *id)?
            {
                let (stored, _) = row_parts(&full)?;
                same = content_hash(&stored.payload()?) == digest
                    || text(&full.content_hash, &content_hash(&content));
            }
            let (revision_digest, catalog_changed) = match update_catalog {
                true => {
                    let (revision, cat_digest, changed) =
                        self.replace_catalog(conn, &catalog, &now)?;
                    (Some((revision, cat_digest)), changed)
                }
                false => (None, false),
            };
            let mut result = SaveResult {
                source_id: self.source_id.clone(),
                snapshot_id: 0,
                content_hash: digest.clone(),
                changed: false,
                changes: Vec::new(),
                previous_snapshot_id: prev.as_ref().map(|p| p.0),
                catalog_changed,
            };
            if same {
                result.snapshot_id = prev.as_ref().map_or(0, |p| p.0);
                return Ok((result, revision_digest));
            }
            let prev = match prev {
                Some((id, _)) => full_row(conn, id)?,
                None => None,
            };
            let today_ts = snap.today_timestamp()?;
            let pack = |key: &str| Value::Blob(pack_json(payload.get(key).unwrap_or(&PyValue::Null)));
            let values = [
                Value::Text(now.clone()),
                Value::Text(digest.clone()),
                bind(&snap.source_update, 3)?,
                today_ts.map_or(Value::Null, Value::Integer),
                today.map_or(Value::Null, |d| Value::Text(d.to_string())),
                Value::Text(String::new()),
                pack("preset"),
                pack("fact"),
                pack("messages"),
                pack("flags"),
                bind(&snap.current_week_day_index, 11)?,
                raw_html.map_or(Value::Null, |h| Value::Text(h.to_string())),
                Value::Text(self.source_id.clone()),
                Value::Null,
            ];
            exec(conn, sql::INSERT_SNAPSHOT, params_from_iter(values))?;
            let snapshot_id = conn.last_insert_rowid();
            self.shared.signal.pending.store(true, Ordering::SeqCst);
            let changes = match &prev {
                None => vec![Change {
                    section: "meta",
                    change_type: "baseline",
                    entity: None,
                    old_value: None,
                    new_value: Some(digest[..12].to_string()),
                }],
                Some(row) => diff::diff(row, &payload)?,
            };
            let prev_id = prev.as_ref().map(|row| row.id);
            for change in &changes {
                let values = params![
                    snapshot_id,
                    now,
                    change.section,
                    change.change_type,
                    change.entity,
                    change.old_value,
                    change.new_value,
                    prev_id,
                    self.source_id
                ];
                exec(conn, sql::INSERT_CHANGES, values)?;
            }
            let sql = "UPDATE snapshots SET changed = ? WHERE id = ?";
            exec(conn, sql, params![i64::from(!changes.is_empty()), snapshot_id])?;
            result.snapshot_id = snapshot_id;
            result.changed = !changes.is_empty();
            result.changes = changes;
            result.previous_snapshot_id = prev_id;
            Ok((result, revision_digest))
        })?;
        // Only after COMMIT: after a rollback another version could get the same revision.
        if let Some((revision, cat_digest)) = revision {
            *self.cache() = Some((revision, cat_digest, catalog));
        }
        Ok(result)
    }

    /// `_save_catalog`: replace the source's full catalogue (no history, no street events);
    /// (revision, digest, whether it changed). A good copy repairs stored bytes that no longer decode.
    fn replace_catalog(
        &self,
        conn: &Connection,
        catalog: &Catalog,
        now: &str,
    ) -> Result<(i64, String, bool), PyError> {
        let value = catalog.to_py();
        let digest = content_hash(&value);
        let use_meta_fast_path = self.shared.reader_pool_enabled.load(Ordering::Acquire);
        if use_meta_fast_path {
            // Fast path: check tiny (revision, content_hash) metadata before reading multi-MB `data`.
            let meta_sql = "SELECT revision,content_hash FROM source_catalogs WHERE source_id=?";
            let current_meta = first(conn, meta_sql, [&self.source_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Value>(1)?))
            })?;
            if let Some((revision, Value::Text(hash))) = current_meta
                && hash == digest
            {
                let verified_in_cache =
                    self.cache().as_ref().is_some_and(|(rev, cached_hash, _)| {
                        *rev == revision && !cached_hash.is_empty() && cached_hash == &digest
                    });
                if verified_in_cache {
                    return Ok((revision, digest, false));
                }
                let data_sql = "SELECT data FROM source_catalogs WHERE source_id=?";
                if let Some(data) =
                    first(conn, data_sql, [&self.source_id], |r| r.get::<_, Value>(0))?
                {
                    let readable =
                        match unpack_json((&data).into()).and_then(|v| Catalog::normalize(&v)) {
                            Ok(stored) => stored == *catalog,
                            Err(e) if UNREADABLE.contains(&e.class) => false,
                            Err(e) => return Err(e),
                        };
                    if readable {
                        return Ok((revision, digest, false));
                    }
                }
            }
        } else {
            let sql = "SELECT revision,content_hash,data FROM source_catalogs WHERE source_id=?";
            let current = first(conn, sql, [&self.source_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Value>(1)?,
                    r.get::<_, Value>(2)?,
                ))
            })?;
            if let Some((revision, Value::Text(hash), data)) = current
                && hash == digest
            {
                let readable =
                    match unpack_json((&data).into()).and_then(|v| Catalog::normalize(&v)) {
                        Ok(stored) => stored == *catalog,
                        Err(e) if UNREADABLE.contains(&e.class) => false,
                        Err(e) => return Err(e),
                    };
                if readable {
                    return Ok((revision, digest, false));
                }
            }
        }
        let sql = "SELECT COALESCE(MAX(revision),0)+1 FROM source_catalogs";
        let revision: i64 = first(conn, sql, [], |r| r.get(0))?.unwrap_or(1);
        let values = params![self.source_id, revision, now, digest, pack_json(&value)];
        exec(conn, sql::UPSERT_CATALOG, values)?;
        self.sync_streets(conn, &catalog.streets, now)?;
        Ok((revision, digest, true))
    }

    /// `_sync_streets`: the streets index mirrors only the current catalogue.
    fn sync_streets(
        &self,
        conn: &Connection,
        streets: &[String],
        now: &str,
    ) -> Result<(), PyError> {
        let current: BTreeSet<&str> = streets.iter().map(String::as_str).collect();
        let sql = "SELECT name FROM streets WHERE source_id=?";
        let known: BTreeSet<String> = all(conn, sql, [&self.source_id], |r| r.get(0))?
            .into_iter()
            .collect();
        for name in known.iter().filter(|n| !current.contains(n.as_str())) {
            let sql = "DELETE FROM streets WHERE source_id=? AND name=?";
            exec(conn, sql, params![self.source_id, name])?;
        }
        for name in current.iter().filter(|n| !known.contains(**n)) {
            let sql = "INSERT INTO streets(source_id,name,first_seen_at,last_seen_at,active) VALUES(?,?,?,?,1)";
            exec(conn, sql, params![self.source_id, name, now, now])?;
        }
        Ok(())
    }

    /// `save_catalog`: publish a validated catalogue without an energy snapshot; its revision.
    /// [`Catalog::normalize`] validates a provider's value first, as the original does.
    pub fn save_catalog(
        &self,
        catalog: &Catalog,
        observed_at: Option<ObservedAt<'_>>,
    ) -> Result<i64, PyError> {
        let now = match observed_at {
            None => self.now(),
            Some(ObservedAt::Time(at)) => iso(at),
            Some(ObservedAt::Text(text)) => iso_text(text)?,
        };
        let (revision, cat_digest) = self.transaction(|conn| {
            let (rev, digest, _) = self.replace_catalog(conn, catalog, &now)?;
            Ok((rev, digest))
        })?;
        *self.cache() = Some((revision, cat_digest, catalog.clone()));
        Ok(revision)
    }

    /// `_decode_current_catalog`: the cached copy while the revision is the same.
    fn decode_current(&self, revision: i64, data: &Value) -> Result<Catalog, PyError> {
        let mut cache = self.cache();
        if let Some((cached, _, catalog)) = &*cache
            && *cached == revision
        {
            return Ok(catalog.clone());
        }
        let catalog = Catalog::normalize(&unpack_json(data.into())?)?;
        *cache = Some((revision, String::new(), catalog.clone()));
        Ok(catalog)
    }

    /// `compact_legacy_history`: runs [`Database::init_schema`]; graph ids are never rewritten.
    pub fn compact_legacy_history(&self) -> Result<(), PyError> {
        self.init_schema()
    }

    /// `latest_snapshot_id`.
    pub fn latest_snapshot_id(&self) -> Result<Option<i64>, PyError> {
        let sql = "SELECT id FROM snapshots WHERE source_id = ? ORDER BY id DESC LIMIT 1";
        self.read(|conn| first(conn, sql, [&self.source_id], |r| r.get(0)))
    }

    /// `latest_snapshot_info`.
    pub fn latest_snapshot_info(&self) -> Result<Option<SnapshotInfo>, PyError> {
        let sql = "SELECT id, fetched_at, source_update FROM snapshots WHERE source_id = ? ORDER BY id DESC LIMIT 1";
        self.read(|conn| {
            first(conn, sql, [&self.source_id], |r| {
                Ok(SnapshotInfo {
                    id: r.get(0)?,
                    fetched_at: r.get(1)?,
                    source_update: r.get(2)?,
                })
            })
        })
    }

    /// `latest_catalog_id`: the current catalogue's revision.
    pub fn latest_catalog_id(&self) -> Result<Option<i64>, PyError> {
        let sql = "SELECT revision FROM source_catalogs WHERE source_id = ?";
        self.read(|conn| first(conn, sql, [&self.source_id], |r| r.get(0)))
    }

    /// `catalog_observed_at`: when the stored catalogue last changed.
    pub fn catalog_observed_at(&self) -> Result<Option<String>, PyError> {
        let sql = "SELECT observed_at FROM source_catalogs WHERE source_id=?";
        self.read(|conn| first(conn, sql, [&self.source_id], |r| r.get(0)))
    }

    /// `current_catalog`: the current revision and its full data, read together.
    /// Checks the cached revision before reading the multi-MB `data` BLOB from SQLite on WAL pools.
    pub fn current_catalog(&self) -> Result<Option<(i64, Catalog)>, PyError> {
        let use_meta_fast_path = self.shared.reader_pool_enabled.load(Ordering::Acquire);
        self.read(|conn| {
            if use_meta_fast_path {
                let rev_sql = "SELECT revision FROM source_catalogs WHERE source_id=?";
                let Some(revision) =
                    first(conn, rev_sql, [&self.source_id], |r| r.get::<_, i64>(0))?
                else {
                    return Ok(None);
                };
                if let Some((cached, _, catalog)) = &*self.cache()
                    && *cached == revision
                {
                    return Ok(Some((revision, catalog.clone())));
                }
            }
            let sql = "SELECT revision,data FROM source_catalogs WHERE source_id=?";
            let row = first(conn, sql, [&self.source_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Value>(1)?))
            })?;
            row.map(|(rev, data)| Ok((rev, self.decode_current(rev, &data)?)))
                .transpose()
        })
    }

    /// `catalog`: only the current revision of this source is readable (`KeyError` otherwise).
    pub fn catalog(&self, version_id: i64) -> Result<Catalog, PyError> {
        let use_meta_fast_path = self.shared.reader_pool_enabled.load(Ordering::Acquire);
        self.read(|conn| {
            if use_meta_fast_path
                && let Some((cached, _, catalog)) = &*self.cache()
                && *cached == version_id
            {
                let exists_sql =
                    "SELECT 1 FROM source_catalogs WHERE source_id=? AND revision=?";
                if first(conn, exists_sql, params![self.source_id, version_id], |_| {
                    Ok(())
                })?
                .is_some()
                {
                    return Ok(catalog.clone());
                }
            }
            let sql = "SELECT revision,data FROM source_catalogs WHERE source_id=? AND revision=?";
            let row = first(conn, sql, params![self.source_id, version_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Value>(1)?))
            })?;
            let (revision, data) = row.ok_or_else(|| error("KeyError", version_id.to_string()))?;
            self.decode_current(revision, &data)
        })
    }

    /// `snapshot_data`: a snapshot's content with the current catalogue (none, without
    /// reading it, when `include_catalog` is false).
    pub fn snapshot_data(
        &self,
        row: &SnapshotRow,
        include_catalog: bool,
    ) -> Result<SnapshotData, PyError> {
        if row.source_id != self.source_id {
            return Err(error("KeyError", row.id.to_string()));
        }
        let (stored, _) = row_parts(row)?;
        let mut preset = stored.preset;
        let current = match include_catalog {
            true => self.current_catalog()?.map(|(_, catalog)| catalog),
            false => None,
        };
        let catalog = current.unwrap_or_default();
        if let Some(native) = &catalog.address_catalog {
            preset.insert("address_catalog".to_string(), native.to_py());
        }
        Ok(SnapshotData {
            streets: catalog.streets,
            preset,
            fact: stored.fact,
            messages: stored.messages,
            flags: stored.flags,
        })
    }

    /// `latest_snapshot`.
    pub fn latest_snapshot(&self) -> Result<Option<SnapshotRow>, PyError> {
        let sql = "SELECT * FROM snapshots WHERE source_id = ? ORDER BY id DESC LIMIT 1";
        self.read(|conn| first(conn, sql, [&self.source_id], SnapshotRow::read))
    }

    /// `snapshot`: a snapshot of this source.
    pub fn snapshot(&self, snapshot_id: i64) -> Result<Option<SnapshotRow>, PyError> {
        let sql = "SELECT * FROM snapshots WHERE id = ? AND source_id = ?";
        let values = params![snapshot_id, self.source_id];
        self.read(|conn| first(conn, sql, values, SnapshotRow::read))
    }

    /// `snapshots_between`: newest first.
    pub fn snapshots_between(
        &self,
        since: &str,
        until: Option<&str>,
        limit: i64,
    ) -> Result<Vec<SnapshotRow>, PyError> {
        let mut sql = "SELECT * FROM snapshots WHERE source_id = ? AND fetched_at >= ?".to_string();
        let mut values = vec![
            Value::from(self.source_id.clone()),
            Value::Text(since.into()),
        ];
        if let Some(until) = until.filter(|u| !u.is_empty()) {
            sql += " AND fetched_at <= ?";
            values.push(Value::Text(until.into()));
        }
        sql += " ORDER BY id DESC LIMIT ?";
        values.push(limit.into());
        self.read(|conn| all(conn, &sql, params_from_iter(values), SnapshotRow::read))
    }

    /// `changes`: the change history, newest first; filters apply before the limit.
    pub fn changes(&self, query: &ChangeQuery<'_>) -> Result<Vec<ChangeRow>, PyError> {
        let given = |v: Option<&str>| v.filter(|v| !v.is_empty()).map(str::to_string);
        let mut sql = "SELECT * FROM changes WHERE source_id = ?".to_string();
        let mut values = vec![Value::from(self.source_id.clone())];
        let mut add = |clause: &str, value: String| {
            sql += clause;
            values.push(value.into());
        };
        if let Some(section) = given(query.section) {
            add(" AND section = ?", section);
        }
        if let Some(pattern) = given(query.entity_pattern) {
            add(" AND entity LIKE ? ESCAPE '\\'", pattern);
        } else if let Some(entity) = given(query.entity) {
            add(
                " AND entity LIKE ? ESCAPE '\\'",
                format!("%{}%", escape_like(&entity)),
            );
        }
        if let Some(since) = given(query.since) {
            add(" AND detected_at >= ?", since);
        }
        if let Some(until) = given(query.until) {
            add(" AND detected_at <= ?", until);
        }
        sql += " ORDER BY id DESC LIMIT ?";
        values.push(query.limit.into());
        self.read(|conn| all(conn, &sql, params_from_iter(values), ChangeRow::read))
    }

    fn streets_filter(&self, q: Option<&str>, active_only: bool) -> (String, Vec<Value>) {
        let mut sql = " FROM streets WHERE source_id = ?".to_string();
        let mut values = vec![Value::from(self.source_id.clone())];
        if active_only {
            sql += " AND active = 1";
        }
        if let Some(q) = q.filter(|q| !q.is_empty()) {
            sql += " AND name LIKE ? ESCAPE '\\'";
            values.push(format!("%{}%", escape_like(q)).into());
        }
        (sql, values)
    }

    /// `streets`: the indexed streets by name, one page.
    pub fn streets(&self, query: &StreetQuery<'_>) -> Result<Vec<StreetRow>, PyError> {
        let (filter, mut values) = self.streets_filter(query.q, query.active_only);
        let sql = format!("SELECT *{filter} ORDER BY name LIMIT ? OFFSET ?");
        values.extend([query.limit.into(), query.offset.into()]);
        self.read(|conn| {
            all(conn, &sql, params_from_iter(values), |r| {
                Ok(StreetRow {
                    source_id: r.get("source_id")?,
                    name: r.get("name")?,
                    first_seen_at: r.get("first_seen_at")?,
                    last_seen_at: r.get("last_seen_at")?,
                    active: r.get("active")?,
                })
            })
        })
    }

    /// `count_streets`: how many streets the filter of [`Database::streets`] matches.
    pub fn count_streets(&self, q: Option<&str>, active_only: bool) -> Result<i64, PyError> {
        let (filter, values) = self.streets_filter(q, active_only);
        let sql = format!("SELECT COUNT(*){filter}");
        self.read(|conn| first(conn, &sql, params_from_iter(values), |r| r.get(0)))
            .map(Option::unwrap_or_default)
    }

    /// `last_ok_poll_at`: when the last successful poll finished.
    pub fn last_ok_poll_at(&self) -> Result<Option<String>, PyError> {
        let sql = "SELECT finished_at FROM poll_runs WHERE source_id = ? AND ok = 1 ORDER BY id DESC LIMIT 1";
        self.read(|conn| first(conn, sql, [&self.source_id], |r| r.get(0)))
            .map(Option::flatten)
    }

    /// `recent_runs`: newest first.
    pub fn recent_runs(&self, limit: i64) -> Result<Vec<PollRun>, PyError> {
        let sql = "SELECT * FROM poll_runs WHERE source_id = ? ORDER BY id DESC LIMIT ?";
        self.read(|conn| {
            all(conn, sql, params![self.source_id, limit], |r| {
                Ok(PollRun {
                    id: r.get("id")?,
                    source_id: r.get("source_id")?,
                    started_at: r.get("started_at")?,
                    finished_at: r.get("finished_at")?,
                    ok: r.get("ok")?,
                    duration_ms: r.get("duration_ms")?,
                    http_status: r.get("http_status")?,
                    error: r.get("error")?,
                    snapshot_id: r.get("snapshot_id")?,
                })
            })
        })
    }

    /// `stats`.
    pub fn stats(&self) -> Result<Stats, PyError> {
        let id = [&self.source_id];
        self.read(|conn| {
            let count = |sql: &str| -> Result<i64, PyError> {
                Ok(first(conn, sql, id, |r| r.get(0))?.unwrap_or_default())
            };
            let snapshots = count("SELECT COUNT(*) c FROM snapshots WHERE source_id = ?")?;
            let changes = count("SELECT COUNT(*) c FROM changes WHERE source_id = ?")?;
            let streets_active =
                count("SELECT COUNT(*) c FROM streets WHERE source_id = ? AND active = 1")?;
            let streets_total = count("SELECT COUNT(*) c FROM streets WHERE source_id = ?")?;
            let sql = "SELECT MAX(detected_at) t FROM changes WHERE source_id = ?";
            Ok(Stats {
                snapshots,
                changes,
                streets_active,
                streets_total,
                last_change_at: first(conn, sql, id, |r| r.get(0))?.flatten(),
            })
        })
    }
}

/// `_full_row`.
fn full_row(conn: &Connection, id: i64) -> Result<Option<SnapshotRow>, PyError> {
    first(
        conn,
        "SELECT * FROM snapshots WHERE id = ?",
        [id],
        SnapshotRow::read,
    )
}

/// `read` with rusqlite's errors, for the readers of other units (reference-candidates-rs).
impl ReadDb for Database {
    fn read<R>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<R>) -> rusqlite::Result<R> {
        if let Ok(Some(reader)) = self.checkout_reader() {
            if let Some(conn) = reader.conn.as_ref() {
                return f(conn);
            }
        }
        let guard = self.locked();
        match guard.conn.as_ref() {
            Some(conn) => f(conn),
            None => Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_MISUSE),
                Some(CLOSED.to_string()),
            )),
        }
    }
}
