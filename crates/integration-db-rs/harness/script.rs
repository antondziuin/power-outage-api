//! The harness export `script` (`src/port.rs`): the Rust twin of
//! `record-env/integration_db_twin.py`, which documents the steps and the encoding of results.
//! Test scaffolding, like `tests/`: it lives outside `src/` and is included with `#[path]`.

use super::api::{
    self, AddressQuery, Codec, Env, IntegrationStore, Interest, JournalError, Projection,
    ReferenceSettings, StoreSettings, When,
};
use db_rs::port::api::Database;
use indexmap::IndexMap;
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::Connection;
use rusqlite::types::{Value as Cell, ValueRef};
use serde_json::Value as Json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const LONG: usize = 300;
const FEED_LONG: usize = 4000;
const EPOCH_STEP: u128 = 0x9_E377_9B97_F4A7;
const STORE_OPS: [&str; 5] = ["close", "call", "regional_version", "exec", "dump"];
const SETTINGS: [&str; 3] = [
    "group_lookup_enabled",
    "schedule_fallback_max_age_seconds",
    "integration_grouped_journal_sources",
];
/// The script's clock at the start (`START` of the twin).
const START: &str = "2026-11-20T08:00:00Z";
const DEFAULT_SOURCE: &str = "dtek-kyiv";

/// Each method: its positional-or-keyword parameters, `|`, its keyword-only ones; `=` marks
/// a default.
#[rustfmt::skip]
const METHODS: [(&str, &str); 27] = [
    ("rotate_feed_epoch", "reason= |"),
    ("grouped_journal_sources", "|"),
    ("write_feed_high_water", "|"),
    ("save_schedule_fallback", "key reference | create="),
    ("materialize_reference", "key | create= now="),
    ("refresh_references", "source_ids | now= batch= budget= clock="),
    ("repair_untracked", "| limit= budget= chunk= clock="),
    ("set_references_materialized", "|"),
    ("project_street", "source_id settlement street states | checked_at invalid_buildings= checked= mark_missing= stale_cache= checked_buildings= checked_at_by_building= stale_buildings= waiting_buildings= checked_scope= expected_region= shared_schedule_buildings= regional_recompute="),
    ("expire_states", "max_age_seconds limit= |"),
    ("mark_street_stale", "source_id settlement street | checked="),
    ("register_watches", "client_id watches max_watches replace= | ttl_seconds= authorize="),
    ("watches", "client_id |"),
    ("delete_watch", "client_id watch_id |"),
    ("watched_streets", "|"),
    ("watches_street", "source_id settlement street |"),
    ("addresses", "source_ids | source_id= settlement= street= limit= offset= current_catalog_only= with_states="),
    ("states", "address_ids source_ids | reference_settings="),
    ("changes", "after source_ids limit= |"),
    ("prune_events", "retention_days= |"),
    ("install_journal_dictionary", "source_id zdict | expected_newest sample_events sample_bytes probe="),
    ("maintain_journal_codec", "source_ids |"),
    ("journal_codec_status", "|"),
    ("status", "source_ids |"),
    ("stats", "source_ids |"),
    ("feed", "after source_ids | since= limit="),
    ("feed_by_address", "after_id source_ids | limit="),
];

/// A step the script cannot run: the whole script fails.
struct Malformed;

enum Failure {
    Malformed,
    Py(PyError),
    Grouped(Vec<String>),
}

impl From<PyError> for Failure {
    fn from(e: PyError) -> Self {
        Failure::Py(e)
    }
}

impl From<Malformed> for Failure {
    fn from(_: Malformed) -> Self {
        Failure::Malformed
    }
}

type Step = Result<PyValue, Failure>;

fn check(condition: bool) -> Result<(), Malformed> {
    condition.then_some(()).ok_or(Malformed)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn fnv64(data: &[u8]) -> String {
    let mut value: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in data {
        value = (value ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{value:016x}")
}

fn int(i: i64) -> PyValue {
    PyValue::Int(PyInt::Small(i))
}

fn dict<const N: usize>(items: [(&str, PyValue); N]) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn shrink_to(text: &str, limit: usize) -> PyValue {
    let n = text.chars().count();
    if n > limit {
        let n = i64::try_from(n).unwrap_or(i64::MAX);
        return dict([
            ("$len", int(n)),
            ("$fnv", PyValue::Str(fnv64(text.as_bytes()))),
        ]);
    }
    PyValue::Str(text.to_string())
}

fn shrink(text: &str) -> PyValue {
    shrink_to(text, LONG)
}

/// `enc` of the twin: long strings shrunk.
fn enc(value: &PyValue) -> PyValue {
    match value {
        PyValue::Str(s) => shrink(s),
        PyValue::List(items) => PyValue::List(items.iter().map(enc).collect()),
        PyValue::Dict(map) => PyValue::Dict(map.iter().map(|(k, v)| (k.clone(), enc(v))).collect()),
        other => other.clone(),
    }
}

/// `enc` of bytes: the feed's body.
fn feed_bytes(body: &[u8]) -> Result<PyValue, PyError> {
    let text =
        std::str::from_utf8(body).map_err(|e| PyError::new("UnicodeDecodeError", e.to_string()))?;
    Ok(dict([("$feed", shrink_to(text, FEED_LONG))]))
}

/// `enc` of a value `sqlite3` returned.
fn cell_value(value: Cell) -> Result<PyValue, PyError> {
    Ok(match value {
        Cell::Null => PyValue::Null,
        Cell::Integer(i) => int(i),
        Cell::Real(x) => PyValue::Float(x),
        Cell::Text(s) => shrink(&s),
        Cell::Blob(b) => feed_bytes(&b)?,
    })
}

fn level_name(level: log::Level) -> &'static str {
    match level {
        log::Level::Error => "ERROR",
        log::Level::Warn => "WARNING",
        log::Level::Info => "INFO",
        log::Level::Debug | log::Level::Trace => "DEBUG",
    }
}

/// The error text without the script's folder (the twin's `scrub`).
fn scrub(text: &str, folder: &str) -> String {
    let back = char::from(92).to_string();
    let doubled = folder.replace(&back, &back.repeat(2));
    text.replace(&doubled, "<tmp>").replace(folder, "<tmp>")
}

/// The single key of a marker dict (`{"$dt": ...}`) and its value.
fn marker(value: &PyValue) -> Option<(&str, &PyValue)> {
    match value {
        PyValue::Dict(map) if map.len() == 1 => map.iter().next().map(|(k, v)| (k.as_str(), v)),
        _ => None,
    }
}

/// `isinstance(value, int) and not isinstance(value, bool)`, saturated to i64.
fn int_of(value: &PyValue) -> Option<i64> {
    match value {
        PyValue::Int(i) => Some(i.saturating_i64()),
        _ => None,
    }
}

fn big(value: &PyValue) -> bool {
    matches!(value, PyValue::Int(PyInt::Big(_)))
}

fn str_of(value: &PyValue) -> Option<&str> {
    match value {
        PyValue::Str(s) => Some(s),
        _ => None,
    }
}

fn truthy(value: &PyValue) -> bool {
    py_ops::truthy(Some(value))
}

fn not_iterable(value: &PyValue) -> PyError {
    let message = format!("'{}' object is not iterable", value.type_name());
    PyError::new("TypeError", message)
}

/// The str items of `iter(value)` (a list or a str); other items are an argument this harness
/// does not pass.
fn strings(value: &PyValue) -> Result<Vec<String>, Failure> {
    match value {
        PyValue::List(items) => items
            .iter()
            .map(|i| str_of(i).map(String::from).ok_or(Failure::Malformed))
            .collect(),
        PyValue::Str(s) => Ok(s.chars().map(String::from).collect()),
        PyValue::Dict(map) => Ok(map.keys().cloned().collect()),
        other => Err(not_iterable(other).into()),
    }
}

/// `_sources(source_ids)` up to the str check of each item: `None` and a str are refused,
/// a non-str item is an invalid source_id.
fn sources_of(value: &PyValue) -> Result<Vec<String>, PyError> {
    let items: Vec<&PyValue> = match value {
        PyValue::Null | PyValue::Str(_) => {
            return Err(PyError::new("ValueError", api::SOURCES_REQUIRED));
        }
        PyValue::List(items) => items.iter().collect(),
        PyValue::Dict(map) => {
            return Ok(map.keys().cloned().collect());
        }
        other => return Err(not_iterable(other)),
    };
    let mut out = Vec::new();
    for item in items {
        match item {
            PyValue::Str(s) => out.push(s.clone()),
            _ => return Err(PyError::new("ValueError", "Invalid source_id")),
        }
    }
    Ok(out)
}

/// `_text(value, name, empty=...)` of any value.
fn text_of<'a>(value: &'a PyValue, name: &str, empty: bool) -> Result<&'a str, PyError> {
    match value {
        PyValue::Str(s) => api::text(s, name, empty),
        _ => Err(PyError::new("ValueError", format!("Invalid {name}"))),
    }
}

/// `_limit(value, maximum=...)` of any value.
fn limit_of(value: Option<&PyValue>, default: i64, maximum: i64) -> Result<i64, PyError> {
    let Some(value) = value else {
        return api::limit(default, maximum);
    };
    match int_of(value) {
        Some(v) => api::limit(v, maximum),
        None => api::limit(0, maximum),
    }
}

fn settings_of(value: &PyValue) -> Result<StoreSettings, Malformed> {
    let PyValue::Dict(map) = value else {
        return Err(Malformed);
    };
    let mut out = StoreSettings::default();
    for (name, value) in map {
        check(SETTINGS.contains(&name.as_str()))?;
        match name.as_str() {
            "group_lookup_enabled" => out.reference.group_lookup_enabled = truthy(value),
            "schedule_fallback_max_age_seconds" => {
                out.reference.max_age_seconds = match value {
                    PyValue::Int(i) => i.saturating_i64() as f64,
                    PyValue::Float(x) => *x,
                    _ => return Err(Malformed),
                };
            }
            _ => {
                let PyValue::List(items) = value else {
                    return Err(Malformed);
                };
                let names = items.iter().map(|i| str_of(i).map(String::from));
                out.grouped_journal_sources = names.collect::<Option<_>>().ok_or(Malformed)?;
            }
        }
    }
    Ok(out)
}

/// `reference_settings` of `open`: null, a settings dict or `{"$callable": dict}`.
fn store_settings(value: Option<&PyValue>) -> Result<StoreSettings, Malformed> {
    match value {
        None | Some(PyValue::Null) => Ok(StoreSettings::default()),
        Some(value) => match marker(value) {
            Some(("$callable", inner)) => settings_of(inner),
            _ => settings_of(value),
        },
    }
}

fn when_of(value: &PyValue) -> Result<Option<When>, Failure> {
    if matches!(value, PyValue::Null) {
        return Ok(None);
    }
    match marker(value) {
        Some(("$dt", PyValue::Str(text))) => Ok(Some(api::parse_iso(text)?)),
        _ => Err(Failure::Malformed),
    }
}

/// A `clock` argument: `{"$clock": step}` ticks 0, step, 2*step, ...; none never advances.
fn clock_of(value: Option<&PyValue>) -> Result<Box<dyn FnMut() -> f64>, Malformed> {
    let step = match value.map(marker) {
        None => return Ok(Box::new(|| 0.0)),
        Some(Some(("$clock", PyValue::Int(i)))) => i.saturating_i64() as f64,
        Some(Some(("$clock", PyValue::Float(x)))) => *x,
        _ => return Err(Malformed),
    };
    let mut tick = 0.0;
    Ok(Box::new(move || {
        let value = tick * step;
        tick += 1.0;
        value
    }))
}

fn key_of(value: &PyValue) -> Result<api::Key, Malformed> {
    let PyValue::List(items) = value else {
        return Err(Malformed);
    };
    check(items.len() == 4)?;
    let text = |i: usize| str_of(&items[i]).map(String::from).ok_or(Malformed);
    Ok([text(0)?, text(1)?, text(2)?, text(3)?])
}

fn number(value: &PyValue) -> Option<f64> {
    match value {
        PyValue::Int(i) => Some(i.saturating_i64() as f64),
        PyValue::Float(x) => Some(*x),
        PyValue::Bool(b) => Some(f64::from(u8::from(*b))),
        _ => None,
    }
}

/// The bound arguments of one call.
struct Bound(HashMap<String, PyValue>);

impl Bound {
    fn get(&self, name: &str) -> Option<&PyValue> {
        self.0.get(name)
    }

    fn need(&self, name: &str) -> Result<&PyValue, Malformed> {
        self.0.get(name).ok_or(Malformed)
    }

    fn flag(&self, name: &str, default: bool) -> bool {
        self.get(name).map_or(default, truthy)
    }

    /// An argument that is None or absent.
    fn none(&self, name: &str) -> bool {
        matches!(self.get(name), None | Some(PyValue::Null))
    }
}

/// Python's binding of `args` and `kwargs` to a method's parameters, with its `TypeError`s.
fn bind(method: &str, spec: &str, args: Vec<PyValue>, kwargs: Dict) -> Result<Bound, PyError> {
    let (positional, keyword) = spec.split_once('|').unwrap_or((spec, ""));
    let parse = |part: &str| -> Vec<(String, bool)> {
        part.split_whitespace()
            .map(|p| (p.trim_end_matches('=').to_string(), p.ends_with('=')))
            .collect()
    };
    let (positional, keyword) = (parse(positional), parse(keyword));
    let name = if method == "stats" { "status" } else { method };
    let error = |m: String| PyError::new("TypeError", format!("IntegrationStore.{name}() {m}"));
    if args.len() > positional.len() {
        return Err(error(format!(
            "takes {} positional arguments but {} were given",
            positional.len() + 1,
            args.len() + 1
        )));
    }
    let mut bound = HashMap::new();
    for ((name, _), value) in positional.iter().zip(args) {
        bound.insert(name.clone(), value);
    }
    for (key, value) in kwargs {
        let known = positional.iter().chain(&keyword).any(|(n, _)| *n == key);
        if !known {
            return Err(error(format!("got an unexpected keyword argument '{key}'")));
        }
        if bound.insert(key.clone(), value).is_some() {
            return Err(error(format!("got multiple values for argument '{key}'")));
        }
    }
    for (list, kind) in [(&positional, "positional"), (&keyword, "keyword-only")] {
        let missing: Vec<&String> = list
            .iter()
            .filter(|(n, default)| !default && !bound.contains_key(n))
            .map(|(n, _)| n)
            .collect();
        if let Some(first) = missing.first() {
            let s = if missing.len() > 1 { "s" } else { "" };
            return Err(error(format!(
                "missing {} required {kind} argument{s}: '{first}'",
                missing.len()
            )));
        }
    }
    Ok(Bound(bound))
}

type Dict = IndexMap<String, PyValue>;

/// The twin's `masked`: the "id" of a watch row is `<id>`.
fn masked(rows: Vec<api::WatchRow>) -> PyValue {
    let rows = rows.into_iter().map(|row| {
        let mut row = row.to_py();
        if let PyValue::Dict(map) = &mut row {
            map.insert("id".into(), PyValue::Str("<id>".into()));
        }
        row
    });
    PyValue::List(rows.collect())
}

fn sql_param(value: &PyValue) -> Result<Cell, Malformed> {
    Ok(match value {
        PyValue::Null => Cell::Null,
        PyValue::Bool(b) => Cell::Integer(i64::from(*b)),
        PyValue::Int(i) => Cell::Integer(i.saturating_i64()),
        PyValue::Float(x) => Cell::Real(*x),
        PyValue::Str(s) => Cell::Text(s.clone()),
        PyValue::Dict(_) => match marker(value) {
            Some(("$blob", PyValue::Str(hex))) => Cell::Blob(hex_bytes(hex)?),
            Some(("$pack", packed)) => Cell::Blob(db_rs::port::api::pack_json(packed)),
            _ => return Err(Malformed),
        },
        PyValue::List(_) => return Err(Malformed),
    })
}

fn hex_bytes(hex: &str) -> Result<Vec<u8>, Malformed> {
    check(hex.len().is_multiple_of(2) && hex.is_ascii())?;
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).map_err(|_| Malformed))
        .collect()
}

/// `conn.execute(sql, params).fetchall()` with rows as dicts.
fn execute(conn: &Connection, sql: &str, params: &[Cell]) -> Result<PyValue, PyError> {
    let mut prepared = py_sqlite::prepare(conn, sql)?;
    let count = prepared.stmt.parameter_count();
    if params.len() != count {
        return Err(PyError::new(
            "ProgrammingError",
            format!(
                "Incorrect number of bindings supplied. The current statement uses {count}, and there are {} supplied.",
                params.len()
            ),
        ));
    }
    for (i, value) in params.iter().enumerate() {
        prepared
            .stmt
            .raw_bind_parameter(i + 1, value)
            .map_err(|e| py_sqlite::error(&e))?;
    }
    if prepared.empty {
        return Ok(PyValue::List(Vec::new()));
    }
    let names: Vec<String> = prepared
        .stmt
        .column_names()
        .into_iter()
        .map(String::from)
        .collect();
    let mut rows = prepared.stmt.raw_query();
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(|e| py_sqlite::error(&e))? {
        let mut item = Dict::new();
        for (i, name) in names.iter().enumerate() {
            let cell = row.get_ref(i).map_err(|e| py_sqlite::error(&e))?;
            item.entry(name.clone())
                .or_insert(cell_value(py_sqlite::owned(cell))?);
        }
        out.push(PyValue::Dict(item));
    }
    Ok(PyValue::List(out))
}

/// The twin's `journal_text`: a compressed journal payload decoded with any dictionary of
/// that key, `None` when it cannot be.
fn journal_text(conn: &Connection, value: &[u8]) -> PyValue {
    let lookup = |key: u32| {
        let sql = "SELECT zdict FROM integration_codec_dicts WHERE adler32=?";
        conn.query_row(sql, [key], |r| r.get::<_, Vec<u8>>(0)).ok()
    };
    let stored = journal_codec_rs::port::api::Stored::Bytes(value);
    match journal_codec_rs::port::api::decode(
        stored,
        lookup,
        journal_codec_rs::port::api::MAX_TEXT_BYTES,
    ) {
        Ok(Some(text)) => shrink(&text),
        _ => PyValue::Null,
    }
}

fn hex(value: &[u8]) -> String {
    value.iter().map(|b| format!("{b:02x}")).collect()
}

/// The twin's `cell` of a dump.
fn dump_cell(conn: &Connection, table: &str, column: &str, value: ValueRef<'_>) -> PyValue {
    if table == "integration_watches" && column == "id" {
        return PyValue::Str("<id>".into());
    }
    match value {
        ValueRef::Blob(bytes) => match (table, column) {
            ("integration_addresses", "state_json") => {
                let stored = journal_codec_rs::port::api::Stored::Bytes(bytes);
                match address_state_codec_rs::port::api::text(stored) {
                    Ok(Some(text)) => dict([("$state", shrink(&text))]),
                    _ => dict([("$hex", shrink(&hex(bytes)))]),
                }
            }
            ("integration_events", "payload_json") => {
                dict([("$journal", journal_text(conn, bytes))])
            }
            ("integration_codec_dicts", "zdict") => {
                let n = i64::try_from(bytes.len()).unwrap_or(i64::MAX);
                dict([("$len", int(n)), ("$fnv", PyValue::Str(fnv64(bytes)))])
            }
            _ => dict([("$hex", shrink(&hex(bytes)))]),
        },
        ValueRef::Text(text) => shrink(&String::from_utf8_lossy(text)),
        ValueRef::Integer(i) => int(i),
        ValueRef::Real(x) => PyValue::Float(x),
        ValueRef::Null => PyValue::Null,
    }
}

fn sql_error(e: rusqlite::Error) -> PyError {
    py_sqlite::error(&e)
}

/// The twin's `dump`: sqlite_master rows and every row of the integration tables, sorted.
fn dump(conn: &Connection) -> Result<PyValue, PyError> {
    let sql = "SELECT type,name,tbl_name,sql FROM sqlite_master WHERE tbl_name LIKE 'integration%'";
    let mut stmt = conn.prepare(sql).map_err(sql_error)?;
    let mut master = stmt
        .query_map([], |r| {
            Ok([
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ])
        })
        .map_err(sql_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql_error)?;
    master.sort_by(|a, b| (&a[0], &a[1]).cmp(&(&b[0], &b[1])));
    let master = master.iter().map(|row| {
        PyValue::List(
            row.iter()
                .map(|v| v.as_deref().map_or(PyValue::Null, shrink))
                .collect(),
        )
    });
    let sql = "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'integration%' ORDER BY name";
    let mut stmt = conn.prepare(sql).map_err(sql_error)?;
    let names = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(sql_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sql_error)?;
    let mut tables = Dict::new();
    for name in names {
        let mut stmt = conn
            .prepare(&format!("SELECT * FROM \"{name}\""))
            .map_err(sql_error)?;
        let columns: Vec<String> = stmt.column_names().into_iter().map(String::from).collect();
        let mut rows = stmt.query([]).map_err(sql_error)?;
        let mut texts = Vec::new();
        while let Some(row) = rows.next().map_err(sql_error)? {
            let mut cells = Vec::new();
            for (i, column) in columns.iter().enumerate() {
                let value = row.get_ref(i).map_err(sql_error)?;
                cells.push(dump_cell(conn, &name, column, value));
            }
            texts.push(api::canonical(&PyValue::List(cells)));
        }
        texts.sort();
        let rows = texts
            .iter()
            .map(|t| py_value::loads(t).map_err(|e| PyError::new("ValueError", format!("{e:?}"))))
            .collect::<Result<Vec<_>, _>>()?;
        let columns = columns.into_iter().map(PyValue::Str).collect();
        let table = dict([
            ("columns", PyValue::List(columns)),
            ("rows", PyValue::List(rows)),
        ]);
        tables.insert(name, table);
    }
    Ok(dict([
        ("master", PyValue::List(master.collect())),
        ("tables", PyValue::Dict(tables)),
    ]))
}

/// The state of one script.
struct Run {
    folder: PathBuf,
    clock: Arc<Mutex<jiff::Timestamp>>,
    tokens: Arc<AtomicU64>,
    epochs: Arc<AtomicU64>,
    log: Arc<Mutex<Vec<(String, String)>>>,
    stores: HashMap<String, IntegrationStore>,
}

impl Run {
    fn env(&self) -> Env {
        let clock = Arc::clone(&self.clock);
        let tokens = Arc::clone(&self.tokens);
        let epochs = Arc::clone(&self.epochs);
        let log = Arc::clone(&self.log);
        Env {
            clock: Arc::new(move || *lock(&clock)),
            token: Arc::new(move || format!("{:032x}", tokens.fetch_add(1, Ordering::SeqCst) + 1)),
            random_bits: Arc::new(move || {
                let n = u128::from(epochs.fetch_add(1, Ordering::SeqCst) + 1);
                Ok(u64::try_from((n * EPOCH_STEP) % (1 << 52)).unwrap_or(0))
            }),
            log: Arc::new(move |level, text| {
                lock(&log).push((level_name(level).to_string(), text.to_string()));
            }),
        }
    }

    fn path(&self, file: &PyValue) -> Result<PathBuf, Malformed> {
        let file = str_of(file).ok_or(Malformed)?;
        if file == ":memory:" {
            return Ok(PathBuf::from(file));
        }
        let back = char::from(92);
        check(!file.is_empty() && !file.starts_with(['/', back]))?;
        check(!file.contains("..") && !file.contains(':'))?;
        let mut path = self.folder.clone();
        for part in file.split('/') {
            path.push(part);
        }
        Ok(path)
    }

    fn store(&self, name: &PyValue) -> Result<&IntegrationStore, Malformed> {
        str_of(name)
            .and_then(|n| self.stores.get(n))
            .ok_or(Malformed)
    }

    fn open(&mut self, args: &[PyValue]) -> Step {
        let [PyValue::Str(name), file, PyValue::Dict(options)] = args else {
            return Err(Failure::Malformed);
        };
        check(
            options
                .keys()
                .all(|k| k == "journal_codec" || k == "reference_settings"),
        )?;
        let settings = store_settings(options.get("reference_settings"))?;
        let path = self.path(file)?;
        let clock = Arc::clone(&self.clock);
        let db = Database::open_with(&path, DEFAULT_SOURCE, Arc::new(move || *lock(&clock)))?;
        let codec = match options.get("journal_codec") {
            None => "text",
            Some(PyValue::Str(name)) => name.as_str(),
            Some(_) => return Err(PyError::new("ValueError", api::CODEC_INVALID).into()),
        };
        let store =
            IntegrationStore::with_env(Arc::new(db), codec, api::fixed(settings), self.env())?;
        self.stores.insert(name.clone(), store);
        Ok(PyValue::Null)
    }

    fn step(&mut self, op: &str, args: &[PyValue]) -> Step {
        match (op, args) {
            ("clock", [PyValue::Str(text)]) => {
                let (local, offset) = py_datetime::fromisoformat(text).ok_or(Malformed)?;
                let offset = offset.ok_or(Malformed)?;
                let at = jiff::Timestamp::from_microsecond(
                    py_datetime::Naive(local.0 - offset).unix_us(),
                )
                .map_err(|_| Malformed)?;
                *lock(&self.clock) = at;
                Ok(PyValue::Null)
            }
            ("open", _) => self.open(args),
            ("close", [name]) => {
                self.store(name)?.db.close();
                Ok(PyValue::Null)
            }
            (
                "call",
                [
                    name,
                    PyValue::Str(method),
                    PyValue::List(args),
                    PyValue::Dict(kwargs),
                ],
            ) => {
                let store = self.store(name)?;
                call(store, method, args.clone(), kwargs.clone())
            }
            ("regional_version", [name, source_id]) => {
                let store = self.store(name)?;
                let source_id = str_of(source_id).ok_or(Malformed)?;
                let (a, b) = store
                    .db
                    .read(|conn| api::regional_version(conn, source_id))?;
                Ok(PyValue::List(vec![
                    a.map_or(PyValue::Null, int),
                    b.map_or(PyValue::Null, int),
                ]))
            }
            ("exec", [name, PyValue::List(items)]) => {
                let store = self.store(name)?;
                let mut statements = Vec::new();
                for item in items {
                    let PyValue::List(pair) = item else {
                        return Err(Failure::Malformed);
                    };
                    let [PyValue::Str(sql), PyValue::List(params)] = pair.as_slice() else {
                        return Err(Failure::Malformed);
                    };
                    let params = params
                        .iter()
                        .map(sql_param)
                        .collect::<Result<Vec<_>, _>>()?;
                    statements.push((sql.clone(), params));
                }
                let out = store.db.transaction(|conn| {
                    let results = statements.iter().map(|(sql, p)| execute(conn, sql, p));
                    results.collect::<Result<Vec<_>, _>>()
                })?;
                Ok(PyValue::List(out))
            }
            ("sql", [file, PyValue::Str(script)]) => {
                let path = self.path(file)?;
                let conn = Connection::open(&path).map_err(|e| {
                    let mut e = py_sqlite::error(&e);
                    if let Some(at) = e.message.find(": ") {
                        e.message.truncate(at);
                    }
                    e
                })?;
                conn.execute_batch(script).map_err(sql_error)?;
                Ok(PyValue::Null)
            }
            ("file", [file, text]) => {
                let path = self.path(file)?;
                let os = |e: std::io::Error| {
                    let e = py_os::OsError::open(&e, &path);
                    PyError::new(e.class, e.to_string())
                };
                match text {
                    PyValue::Null => {
                        if path.exists() {
                            std::fs::remove_file(&path).map_err(os)?;
                        }
                    }
                    PyValue::Str(text) => std::fs::write(&path, text).map_err(os)?,
                    _ => return Err(Failure::Malformed),
                }
                Ok(PyValue::Null)
            }
            ("read_file", [file]) => {
                let path = self.path(file)?;
                if !path.exists() {
                    return Ok(PyValue::Null);
                }
                let bytes = std::fs::read(&path).map_err(|e| {
                    let e = py_os::OsError::open(&e, &path);
                    PyError::new(e.class, e.to_string())
                })?;
                let text = String::from_utf8(bytes)
                    .map_err(|e| PyError::new("UnicodeDecodeError", e.to_string()))?;
                Ok(PyValue::Str(text))
            }
            ("dump", [name]) => Ok(self.store(name)?.db.read(dump)?),
            _ => Err(Failure::Malformed),
        }
    }
}

/// `["call", name, method, args, kwargs]`: the method with Python's argument semantics.
fn call(store: &IntegrationStore, method: &str, args: Vec<PyValue>, kwargs: Dict) -> Step {
    let spec = METHODS
        .iter()
        .find(|(name, _)| *name == method)
        .ok_or(Malformed)?
        .1;
    for value in args.iter().chain(kwargs.values()) {
        check_marker(value)?;
    }
    let a = bind(method, spec, args, kwargs)?;
    let out = match method {
        "rotate_feed_epoch" => {
            let reason = a
                .get("reason")
                .map_or("operator request".to_string(), PyValue::py_str);
            let epoch = store.rotate_feed_epoch(&reason)?;
            epoch.map_or(PyValue::Null, int)
        }
        "grouped_journal_sources" => {
            let found = store.grouped_journal_sources()?;
            PyValue::List(found.into_iter().map(PyValue::Str).collect())
        }
        "write_feed_high_water" => match store.write_feed_high_water()? {
            Some(hw) => dict([("epoch", int(hw.epoch)), ("high_water", int(hw.high_water))]),
            None => PyValue::Null,
        },
        "save_schedule_fallback" => {
            let key = key_of(a.need("key")?)?;
            let reference = a.need("reference")?;
            let reference = (!matches!(reference, PyValue::Null)).then_some(reference);
            PyValue::Bool(store.save_schedule_fallback(&key, reference, a.flag("create", true))?)
        }
        "materialize_reference" => {
            let key = key_of(a.need("key")?)?;
            let now = match a.get("now") {
                Some(value) => when_of(value)?,
                None => None,
            };
            PyValue::Bool(store.materialize_reference(&key, a.flag("create", true), now)?)
        }
        "refresh_references" => {
            let sources = sources_of(a.need("source_ids")?)?;
            let now = match a.get("now") {
                Some(value) => when_of(value)?,
                None => None,
            };
            let batch = a.get("batch").map_or(Some(50), int_of).ok_or(Malformed)?;
            let budget = a.get("budget").map_or(Some(api::REPAIR_BUDGET), number);
            let mut clock = clock_of(a.get("clock"))?;
            let budget = budget.ok_or(Malformed)?;
            int(store.refresh_references(&sources, now, batch, budget, &mut clock)?)
        }
        "repair_untracked" => {
            let rows = if a.none("limit") {
                None
            } else {
                let value = a.need("limit")?;
                Some(int_of(value).map_or_else(|| api::limit(0, 1000), |v| api::limit(v, 1000))?)
            };
            let budget = a.get("budget").map_or(Some(api::REPAIR_BUDGET), number);
            let chunk = a.get("chunk").map_or(Some(50), int_of).ok_or(Malformed)?;
            let mut clock = clock_of(a.get("clock"))?;
            let budget = budget.ok_or(Malformed)?;
            int(store.repair_untracked(rows, budget, chunk, &mut clock)?)
        }
        "set_references_materialized" => {
            store.set_references_materialized()?;
            PyValue::Null
        }
        "project_street" => project_street(store, &a)?,
        "expire_states" => {
            let age = a.need("max_age_seconds")?;
            let invalid = "Observation age must be a positive finite number";
            let age = match age {
                PyValue::Int(i) => i.saturating_i64() as f64,
                PyValue::Float(x) => *x,
                _ => return Err(PyError::new("ValueError", invalid).into()),
            };
            if !age.is_finite() || age <= 0.0 {
                return Err(PyError::new("ValueError", invalid).into());
            }
            let rows = limit_of(a.get("limit"), 1000, 1000)?;
            int(store.expire_states(age, rows)?)
        }
        "mark_street_stale" => {
            let place = ["source_id", "settlement", "street"].map(|n| a.get(n).and_then(str_of));
            let [Some(source), Some(settlement), Some(street)] = place else {
                return Err(Failure::Malformed);
            };
            int(store.mark_street_stale(source, settlement, street)?)
        }
        "register_watches" => register_watches(store, &a)?,
        "watches" => {
            let client = a.get("client_id").and_then(str_of).ok_or(Malformed)?;
            masked(store.watches(client)?)
        }
        "delete_watch" => {
            let client = a.get("client_id").and_then(str_of).ok_or(Malformed)?;
            let id = a.get("watch_id").and_then(str_of).ok_or(Malformed)?;
            PyValue::Bool(store.delete_watch(client, id)?)
        }
        "watched_streets" => {
            let streets = store.watched_streets()?;
            PyValue::List(streets.iter().map(Interest::to_py).collect())
        }
        "watches_street" => {
            let place = ["source_id", "settlement", "street"].map(|n| a.get(n).and_then(str_of));
            let [Some(source), Some(settlement), Some(street)] = place else {
                return Err(Failure::Malformed);
            };
            PyValue::Bool(store.watches_street(source, settlement, street)?)
        }
        "addresses" => addresses(store, &a)?,
        "states" => {
            let sources = sources_of(a.need("source_ids")?)?;
            let ids = match a.need("address_ids")? {
                PyValue::List(items) if items.len() <= 100 => items,
                _ => {
                    api::sources(&sources)?;
                    let message = "At most 100 addresses per request";
                    return Err(PyError::new("ValueError", message).into());
                }
            };
            let ids: Option<Vec<String>> =
                ids.iter().map(|i| str_of(i).map(String::from)).collect();
            let Some(ids) = ids else {
                api::sources(&sources)?;
                return Err(PyError::new("ValueError", "Invalid address_id").into());
            };
            let settings = match a.get("reference_settings") {
                None | Some(PyValue::Null) => ReferenceSettings::default(),
                Some(value) => settings_of(value)?.reference,
            };
            store.states(&ids, &sources, &settings)?.to_py()
        }
        "changes" => {
            let sources = sources_of(a.need("source_ids")?)?;
            let page_limit = limit_of(a.get("limit"), 100, 100);
            let after = match a.need("after")? {
                PyValue::Int(i) => i.saturating_i64(),
                _ => {
                    api::sources(&sources)?;
                    page_limit?;
                    return Err(PyError::new("ValueError", "Invalid event cursor").into());
                }
            };
            let page_limit = match page_limit {
                Ok(v) => v,
                Err(e) => {
                    api::sources(&sources)?;
                    return Err(e.into());
                }
            };
            match store.changes(after, &sources, page_limit) {
                Ok(page) => page.to_py(),
                Err(JournalError::GroupedJournalRequired(found)) => {
                    return Err(Failure::Grouped(found));
                }
                Err(JournalError::Py(e)) => return Err(e.into()),
            }
        }
        "prune_events" => {
            let days = match a.get("retention_days") {
                None => 30,
                Some(PyValue::Int(i)) => i.saturating_i64(),
                Some(_) => {
                    let message = "Retention must be at least one day";
                    return Err(PyError::new("ValueError", message).into());
                }
            };
            int(store.prune_events(days)?)
        }
        "install_journal_dictionary" => install(store, &a)?,
        "maintain_journal_codec" => {
            let sources = if store.journal_codec == Codec::Zdict {
                sources_of(a.need("source_ids")?)?
            } else {
                Vec::new()
            };
            let r = store.maintain_journal_codec(&sources)?;
            dict([
                ("sources", int(r.sources)),
                ("due", int(r.due)),
                ("installed", int(r.installed)),
                ("rejected", int(r.rejected)),
            ])
        }
        "journal_codec_status" => {
            let (codec, status) = store.journal_codec_status()?;
            let sources = status.sources.iter().map(|s| {
                dict([
                    ("source_id", PyValue::Str(s.source_id.clone())),
                    ("text_rows", int(s.text_rows)),
                    ("text_bytes", int(s.text_bytes)),
                    ("zlib_rows", int(s.zlib_rows)),
                    ("zlib_bytes", compressed(s.zlib_bytes)),
                    ("zdict_rows", int(s.zdict_rows)),
                    ("zdict_bytes", compressed(s.zdict_bytes)),
                    ("dictionaries", int(s.dictionaries)),
                    ("dictionary_bytes", int(s.dictionary_bytes)),
                ])
            });
            dict([
                ("codec", PyValue::Str(codec.into())),
                ("sources", PyValue::List(sources.collect())),
                ("text_fallbacks", int(status.text_fallbacks)),
            ])
        }
        "status" | "stats" => store.status(&sources_of(a.need("source_ids")?)?)?.to_py(),
        // Bytes are encoded once, as the feed's body (not shrunk again).
        "feed" => return feed(store, &a),
        "feed_by_address" => {
            let sources = sources_of(a.need("source_ids")?)?;
            let page_limit = limit_of(a.get("limit"), 100, api::FEED_MAX_LIMIT);
            let Some(after_id) = str_of(a.need("after_id")?) else {
                api::sources(&sources)?;
                page_limit?;
                return Err(PyError::new("ValueError", "Invalid after_id").into());
            };
            let page_limit = match page_limit {
                Ok(v) => v,
                Err(e) => {
                    api::sources(&sources)?;
                    return Err(e.into());
                }
            };
            return Ok(feed_bytes(
                &store.feed_by_address(after_id, &sources, page_limit)?,
            )?);
        }
        _ => return Err(Failure::Malformed),
    };
    Ok(enc(&out))
}

/// The twin's `compressed`: the size of compressed rows (ADR-012: the bytes may differ).
fn compressed(size: i64) -> PyValue {
    if size == 0 {
        int(0)
    } else {
        PyValue::Str("<compressed>".into())
    }
}

/// The twin's `arg()` refuses a marker with a value of the wrong type.
fn check_marker(value: &PyValue) -> Result<(), Malformed> {
    match marker(value) {
        Some(("$dt" | "$deny" | "$blob", v)) => check(matches!(v, PyValue::Str(_))),
        Some(("$region", v)) => check(matches!(v, PyValue::List(l) if l.len() == 2)),
        Some(("$clock", v)) => check(matches!(v, PyValue::Int(_) | PyValue::Float(_))),
        _ => Ok(()),
    }
}

fn project_street(store: &IntegrationStore, a: &Bound) -> Result<PyValue, Failure> {
    let source_id = text_of(a.need("source_id")?, "source_id", false)?;
    let settlement = text_of(a.need("settlement")?, "settlement", true)?;
    let street = text_of(a.need("street")?, "street", !settlement.is_empty())?;
    let PyValue::Dict(states) = a.need("states")? else {
        return Err(Failure::Malformed);
    };
    let checked_at = match a.need("checked_at")? {
        PyValue::Null => None,
        PyValue::Str(s) => Some(s.as_str()),
        _ => return Err(Failure::Malformed),
    };
    let list = |name: &str| -> Result<Vec<String>, Failure> {
        match a.get(name) {
            None => Ok(Vec::new()),
            Some(value) => strings(value),
        }
    };
    let optional = |name: &str| -> Result<Option<Vec<String>>, Failure> {
        if a.none(name) {
            return Ok(None);
        }
        Ok(Some(list(name)?))
    };
    let mut p = Projection::new(checked_at);
    p.invalid_buildings = list("invalid_buildings")?;
    p.checked = a.flag("checked", true);
    p.mark_missing = a.flag("mark_missing", true);
    p.stale_cache = a.flag("stale_cache", false);
    p.checked_buildings = optional("checked_buildings")?;
    p.checked_at_by_building = match a.get("checked_at_by_building") {
        Some(PyValue::Dict(map)) if !map.is_empty() => {
            let mut times = IndexMap::new();
            for (building, at) in map {
                let at = match at {
                    PyValue::Null => None,
                    PyValue::Str(s) => Some(s.clone()),
                    _ => return Err(Failure::Malformed),
                };
                times.insert(building.clone(), at);
            }
            Some(times)
        }
        None | Some(PyValue::Null) | Some(PyValue::Dict(_)) => None,
        Some(_) => return Err(Failure::Malformed),
    };
    p.stale_buildings = list("stale_buildings")?;
    p.waiting_buildings = list("waiting_buildings")?;
    p.checked_scope = optional("checked_scope")?;
    p.shared_schedule_buildings = list("shared_schedule_buildings")?;
    p.regional_recompute = a.flag("regional_recompute", false);
    p.expected_region = match a.get("expected_region") {
        None | Some(PyValue::Null) => None,
        Some(value) => Some(match marker(value) {
            Some(("$region", PyValue::List(pair))) => {
                let part = |v: &PyValue| match v {
                    PyValue::Null => Ok(None),
                    PyValue::Int(i) => Ok(Some(i.saturating_i64())),
                    _ => Err(()),
                };
                match (part(&pair[0]), part(&pair[1])) {
                    (Ok(a), Ok(b)) => (a, b),
                    // A tuple with other items never equals regional_version's.
                    _ => (Some(i64::MIN), Some(i64::MIN)),
                }
            }
            // A list never equals the tuple regional_version returns.
            _ => (Some(i64::MIN), Some(i64::MIN)),
        }),
    };
    Ok(int(store.project_street(
        source_id, settlement, street, states, &p,
    )?))
}

fn register_watches(store: &IntegrationStore, a: &Bound) -> Result<PyValue, Failure> {
    let client_id = text_of(a.need("client_id")?, "client_id", false)?;
    let max_watches = match a.need("max_watches")? {
        PyValue::Int(i) if i.saturating_i64() >= 0 => i.saturating_i64(),
        _ => return Err(PyError::new("ValueError", "Invalid watch allowance").into()),
    };
    let items = match a.need("watches")? {
        PyValue::List(items) if items.len() <= 100 => items,
        _ => {
            let message = "At most 100 watches per request";
            return Err(PyError::new("ValueError", message).into());
        }
    };
    let ttl = match a.get("ttl_seconds") {
        None | Some(PyValue::Null) => None,
        Some(PyValue::Int(i)) if (60..=3600).contains(&i.saturating_i64()) => {
            Some(i.saturating_i64())
        }
        Some(_) => {
            let message = "Temporary street demand must last between 60 and 3600 seconds";
            return Err(PyError::new("ValueError", message).into());
        }
    };
    let mut watches = Vec::new();
    for item in items {
        let PyValue::Dict(map) = item else {
            let message = match item {
                PyValue::Str(_) => "string indices must be integers, not 'str'".to_string(),
                PyValue::List(_) => "list indices must be integers or slices, not str".to_string(),
                other => format!("'{}' object is not subscriptable", other.type_name()),
            };
            return Err(PyError::new("TypeError", message).into());
        };
        let key_error = |k: &str| PyError::new("KeyError", py_text::repr(k));
        let source = map.get("source_id").ok_or_else(|| key_error("source_id"))?;
        let source = text_of(source, "source_id", false)?;
        let empty = PyValue::Str(String::new());
        let settlement = text_of(map.get("settlement").unwrap_or(&empty), "settlement", true)?;
        let street = map.get("street").ok_or_else(|| key_error("street"))?;
        let street = text_of(street, "street", !settlement.is_empty())?;
        watches.push(Interest {
            source_id: source.into(),
            settlement: settlement.into(),
            street: street.into(),
        });
    }
    type Authorize = Box<dyn Fn(&Connection) -> Result<(), PyError>>;
    let authorize: Option<Authorize> = match a.get("authorize") {
        None | Some(PyValue::Null) => None,
        Some(value) => match marker(value) {
            Some(("$deny", PyValue::Str(text))) => {
                let text = text.clone();
                Some(Box::new(move |_: &Connection| {
                    Err(PyError::new("PermissionError", text.clone()))
                }))
            }
            Some(("$allow", _)) => Some(Box::new(|_: &Connection| Ok(()))),
            _ => return Err(Failure::Malformed),
        },
    };
    let rows = store.register_watches(
        client_id,
        &watches,
        max_watches,
        a.flag("replace", false),
        ttl,
        authorize.as_deref(),
    )?;
    Ok(masked(rows))
}

fn addresses(store: &IntegrationStore, a: &Bound) -> Result<PyValue, Failure> {
    let sources = sources_of(a.need("source_ids")?)?;
    let page_limit = limit_of(a.get("limit"), 100, 100);
    let checked = |e: PyError| -> Failure {
        match api::sources(&sources) {
            Err(first) => first.into(),
            Ok(_) => e.into(),
        }
    };
    let page_limit = page_limit.map_err(checked)?;
    let offset = match a.get("offset") {
        None => 0,
        Some(value) if big(value) && int_of(value).is_some_and(|v| v > 0) => {
            api::sources(&sources)?;
            let message = "Python int too large to convert to SQLite INTEGER";
            return Err(PyError::new("OverflowError", message).into());
        }
        Some(PyValue::Int(i)) => i.saturating_i64(),
        Some(_) => {
            api::sources(&sources)?;
            return Err(PyError::new("ValueError", "Invalid offset").into());
        }
    };
    let field = |name: &str| -> Result<Option<String>, Malformed> {
        match a.get(name) {
            None | Some(PyValue::Null) => Ok(None),
            Some(PyValue::Str(s)) => Ok(Some(s.clone())),
            Some(_) => Err(Malformed),
        }
    };
    let (source_id, settlement, street) =
        (field("source_id")?, field("settlement")?, field("street")?);
    let query = AddressQuery {
        source_id: source_id.as_deref(),
        settlement: settlement.as_deref(),
        street: street.as_deref(),
        limit: page_limit,
        offset,
        current_catalog_only: a.flag("current_catalog_only", false),
        with_states: a.flag("with_states", true),
    };
    Ok(store.addresses(&sources, &query)?.to_py())
}

fn install(store: &IntegrationStore, a: &Bound) -> Result<PyValue, Failure> {
    let source_id = text_of(a.need("source_id")?, "source_id", false)?;
    let zdict = match marker(a.need("zdict")?) {
        Some(("$blob", PyValue::Str(hex))) => hex_bytes(hex)?,
        _ => return Err(PyError::new("ValueError", "Invalid journal dictionary").into()),
    };
    let expected = match a.need("expected_newest")? {
        PyValue::Null => None,
        PyValue::Int(i) => Some(i.saturating_i64()),
        _ => return Err(Failure::Malformed),
    };
    let events = match a.need("sample_events")? {
        PyValue::Int(i) => i.saturating_i64(),
        PyValue::Float(x) if x.is_finite() => x.trunc() as i64,
        PyValue::Bool(b) => i64::from(*b),
        _ => return Err(Failure::Malformed),
    };
    let bytes = number(a.need("sample_bytes")?).ok_or(Malformed)?;
    let probe = match a.get("probe") {
        None | Some(PyValue::Null) => None,
        Some(PyValue::Str(s)) => Some(s.as_str()),
        Some(_) => return Err(Failure::Malformed),
    };
    let id = store.install_journal_dictionary(source_id, &zdict, expected, events, bytes, probe)?;
    Ok(id.map_or(PyValue::Null, int))
}

fn feed(store: &IntegrationStore, a: &Bound) -> Result<PyValue, Failure> {
    let sources = sources_of(a.need("source_ids")?)?;
    let page_limit = limit_of(a.get("limit"), 100, api::FEED_MAX_LIMIT);
    let before = |page_limit: &Result<i64, PyError>| -> Result<(), PyError> {
        api::sources(&sources)?;
        page_limit.clone().map(|_| ())
    };
    let mark = |value: Option<&PyValue>| -> Option<i64> {
        match value {
            None => Some(0),
            Some(PyValue::Int(PyInt::Small(v))) => Some(*v),
            Some(_) => None,
        }
    };
    let Some(after) = mark(a.get("after")) else {
        before(&page_limit)?;
        return Err(PyError::new("ValueError", "Invalid after").into());
    };
    let Some(since) = mark(a.get("since")) else {
        before(&page_limit)?;
        api::watermark(after, "after")?;
        return Err(PyError::new("ValueError", "Invalid since").into());
    };
    let page_limit = match page_limit {
        Ok(v) => v,
        Err(e) => {
            api::sources(&sources)?;
            return Err(e.into());
        }
    };
    Ok(feed_bytes(
        &store.feed(after, &sources, since, page_limit)?,
    )?)
}

/// Harness export `script(steps)`.
pub fn script(steps: &Json) -> Result<Json, String> {
    let Json::Array(steps) = steps else {
        return Err("TypeError: steps must be a list".to_string());
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .map_err(|e| format!("RuntimeError: {e}"))?;
    let start: jiff::Timestamp = START.parse().map_err(|e| format!("ValueError: {e}"))?;
    let folder = std::env::temp_dir().join(format!(
        "integration-db-twin-{}-{}",
        std::process::id(),
        jiff::Timestamp::now().as_nanosecond()
    ));
    std::fs::create_dir_all(&folder).map_err(|e| format!("OSError: {e}"))?;
    let folder_text = folder.to_string_lossy().into_owned();
    let mut run = Run {
        folder,
        clock: Arc::new(Mutex::new(start)),
        tokens: Arc::new(AtomicU64::new(0)),
        epochs: Arc::new(AtomicU64::new(0)),
        log: Arc::new(Mutex::new(Vec::new())),
        stores: HashMap::new(),
    };
    let outcome = (|| {
        let mut results = Vec::new();
        for (index, item) in steps.iter().enumerate() {
            let malformed = || format!("TypeError: malformed step {index}");
            let Some(item) = from_bridge(item).ok().and_then(|v| v.into_list().ok()) else {
                return Err(malformed());
            };
            let Some((PyValue::Str(op), args)) = item.split_first() else {
                return Err(malformed());
            };
            let watched = match args.first() {
                Some(PyValue::Str(name)) if STORE_OPS.contains(&op.as_str()) => {
                    run.stores.get(name).map(|s| Arc::clone(&s.db))
                }
                _ => None,
            };
            let _entered = runtime.enter();
            let listener = watched.as_ref().map(|db| db.change_signal().listen());
            lock(&run.log).clear();
            let mut result = match run.step(op, args) {
                Ok(value) => IndexMap::from([("ok".to_string(), value)]),
                Err(Failure::Py(e)) => {
                    let text = scrub(&format!("{}: {}", e.class, e.message), &folder_text);
                    IndexMap::from([("error".to_string(), PyValue::Str(text))])
                }
                Err(Failure::Grouped(sources)) => {
                    let text = format!(
                        "{}: Use the grouped journal for these sources",
                        api::GROUPED_JOURNAL_REQUIRED
                    );
                    let sources = sources.into_iter().map(PyValue::Str).collect();
                    IndexMap::from([
                        ("error".to_string(), PyValue::Str(text)),
                        ("sources".to_string(), PyValue::List(sources)),
                    ])
                }
                Err(Failure::Malformed) => return Err(malformed()),
            };
            if let Some(listener) = listener {
                let woken = listener.is_ok_and(|l| l.event().is_set());
                result.insert("signal".to_string(), PyValue::Bool(woken));
            }
            let records = std::mem::take(&mut *lock(&run.log));
            if !records.is_empty() {
                let records = records.into_iter().map(|(level, text)| {
                    PyValue::List(vec![PyValue::Str(level), PyValue::Str(text)])
                });
                result.insert("log".to_string(), PyValue::List(records.collect()));
            }
            results.push(PyValue::Dict(result));
        }
        Ok(PyValue::List(results))
    })();
    for store in run.stores.values() {
        store.db.close();
    }
    run.stores.clear();
    let _ = std::fs::remove_dir_all(&run.folder);
    outcome.map(|v| to_bridge(&v))
}
