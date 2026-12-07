//! The harness export `script` (`src/port.rs`): the Rust twin of `record-env/db_twin.py`, which
//! documents the steps and the encoding of results. Test scaffolding, like `tests/`: it lives
//! outside `src/` and is included with `#[path]`.

use super::api::{
    self, Catalog, ChangeQuery, ChangeRow, Database, ObservedAt, PollEnd, PollRun, SaveResult,
    SnapshotData, SnapshotInfo, SnapshotRow, Stats, StreetQuery, StreetRow,
};
use indexmap::IndexMap;
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags};
use scraper_rs::port::api::Snapshot;
use serde_json::Value as Json;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const LONG: usize = 300;
const SIGNAL: [&str; 9] = [
    "save_snapshot",
    "save_catalog",
    "poll_start",
    "poll_end",
    "call",
    "snapshot_data",
    "tx",
    "read",
    "snapshot_read",
];
const FIELDS: [&str; 9] = [
    "fetched_at",
    "streets",
    "preset",
    "fact",
    "messages",
    "flags",
    "current_week_day_index",
    "source_update",
    "address_catalog",
];
const SET_RUNS: [&str; 2] = [
    "INSERT INTO streets(source_id,name,",
    "DELETE FROM streets WHERE source_id=",
];

thread_local! {
    static TRACE: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// A step the script cannot run: the whole script fails.
struct Malformed;

enum Failure {
    Malformed,
    Py(PyError),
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

fn fnv64(data: &[u8]) -> String {
    let mut value: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in data {
        value = (value ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{value:016x}")
}

fn shrink(text: &str) -> PyValue {
    let n = text.chars().count();
    if n > LONG {
        return dict([
            ("$len", PyValue::Int(PyInt::Small(n as i64))),
            ("$fnv", PyValue::Str(fnv64(text.as_bytes()))),
        ]);
    }
    PyValue::Str(text.to_string())
}

fn dict<const N: usize>(items: [(&str, PyValue); N]) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn int(i: i64) -> PyValue {
    PyValue::Int(PyInt::Small(i))
}

fn text(value: Option<&str>) -> PyValue {
    value.map_or(PyValue::Null, shrink)
}

/// `enc` of the twin for a Python value: long strings shrunk.
fn enc(value: &PyValue) -> PyValue {
    match value {
        PyValue::Str(s) => shrink(s),
        PyValue::List(items) => PyValue::List(items.iter().map(enc).collect()),
        PyValue::Dict(map) => PyValue::Dict(map.iter().map(|(k, v)| (k.clone(), enc(v))).collect()),
        PyValue::Null => PyValue::Null,
        PyValue::Bool(b) => PyValue::Bool(*b),
        PyValue::Int(i) => PyValue::Int(i.clone()),
        PyValue::Float(x) => PyValue::Float(*x),
    }
}

/// `enc` of a value SQLite returned: bytes as decoded zlib text or hex.
fn sql(value: &Value) -> PyValue {
    match value {
        Value::Null => PyValue::Null,
        Value::Integer(i) => int(*i),
        Value::Real(x) => PyValue::Float(*x),
        Value::Text(s) => shrink(s),
        Value::Blob(data) => match api::decompress(data)
            .ok()
            .and_then(|raw| String::from_utf8(raw).ok())
        {
            Some(text) => dict([("$zlib", shrink(&text))]),
            None => {
                let hex: String = data.iter().map(|b| format!("{b:02x}")).collect();
                dict([("$hex", shrink(&hex))])
            }
        },
    }
}

/// A row as the twin encodes a `sqlite3.Row`: keys sorted.
fn row(mut pairs: Vec<(&str, PyValue)>) -> PyValue {
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    PyValue::Dict(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn opt_int(value: Option<i64>) -> PyValue {
    value.map_or(PyValue::Null, int)
}

fn snapshot_row(r: &SnapshotRow) -> PyValue {
    row(vec![
        ("id", int(r.id)),
        ("source_id", shrink(&r.source_id)),
        ("fetched_at", shrink(&r.fetched_at)),
        ("content_hash", sql(&r.content_hash)),
        ("changed", int(r.changed)),
        ("source_update", sql(&r.source_update)),
        ("today_ts", opt_int(r.today_ts)),
        ("today_date", text(r.today_date.as_deref())),
        ("streets_json", sql(&r.streets_json)),
        ("preset_json", sql(&r.preset_json)),
        ("fact_json", sql(&r.fact_json)),
        ("messages_json", sql(&r.messages_json)),
        ("flags_json", sql(&r.flags_json)),
        ("week_day_index", sql(&r.week_day_index)),
        ("raw_html", text(r.raw_html.as_deref())),
        ("catalog_version_id", opt_int(r.catalog_version_id)),
    ])
}

fn info_row(r: &SnapshotInfo) -> PyValue {
    row(vec![
        ("id", int(r.id)),
        ("fetched_at", shrink(&r.fetched_at)),
        ("source_update", sql(&r.source_update)),
    ])
}

fn change_row(r: &ChangeRow) -> PyValue {
    row(vec![
        ("id", int(r.id)),
        ("source_id", shrink(&r.source_id)),
        ("snapshot_id", int(r.snapshot_id)),
        ("detected_at", shrink(&r.detected_at)),
        ("section", shrink(&r.section)),
        ("change_type", shrink(&r.change_type)),
        ("entity", text(r.entity.as_deref())),
        ("old_value", text(r.old_value.as_deref())),
        ("new_value", text(r.new_value.as_deref())),
        ("prev_snapshot_id", opt_int(r.prev_snapshot_id)),
    ])
}

fn street_row(r: &StreetRow) -> PyValue {
    row(vec![
        ("source_id", shrink(&r.source_id)),
        ("name", shrink(&r.name)),
        ("first_seen_at", shrink(&r.first_seen_at)),
        ("last_seen_at", shrink(&r.last_seen_at)),
        ("active", int(r.active)),
    ])
}

fn poll_row(r: &PollRun) -> PyValue {
    row(vec![
        ("id", int(r.id)),
        ("source_id", shrink(&r.source_id)),
        ("started_at", shrink(&r.started_at)),
        ("finished_at", text(r.finished_at.as_deref())),
        ("ok", int(r.ok)),
        ("duration_ms", opt_int(r.duration_ms)),
        ("http_status", opt_int(r.http_status)),
        ("error", text(r.error.as_deref())),
        ("snapshot_id", opt_int(r.snapshot_id)),
    ])
}

fn rows<T>(items: &[T], f: fn(&T) -> PyValue) -> PyValue {
    PyValue::List(items.iter().map(f).collect())
}

fn saved(result: &SaveResult) -> PyValue {
    let changes = result.changes.iter().map(|c| {
        dict([
            ("section", PyValue::Str(c.section.into())),
            ("change_type", PyValue::Str(c.change_type.into())),
            ("entity", text(c.entity.as_deref())),
            ("old_value", text(c.old_value.as_deref())),
            ("new_value", text(c.new_value.as_deref())),
        ])
    });
    dict([
        ("source_id", shrink(&result.source_id)),
        ("snapshot_id", int(result.snapshot_id)),
        ("content_hash", shrink(&result.content_hash)),
        ("changed", PyValue::Bool(result.changed)),
        ("changes_count", int(result.changes.len() as i64)),
        ("changes", PyValue::List(changes.collect())),
        ("previous_snapshot_id", opt_int(result.previous_snapshot_id)),
        ("catalog_changed", PyValue::Bool(result.catalog_changed)),
    ])
}

fn data(d: &SnapshotData) -> PyValue {
    let streets = PyValue::List(d.streets.iter().map(|s| shrink(s)).collect());
    dict([
        ("streets", streets),
        ("preset", enc(&PyValue::Dict(d.preset.clone()))),
        ("fact", enc(&d.fact)),
        ("messages", enc(&d.messages)),
        ("flags", enc(&d.flags)),
    ])
}

fn stats(s: &Stats) -> PyValue {
    dict([
        ("snapshots", int(s.snapshots)),
        ("changes", int(s.changes)),
        ("streets_active", int(s.streets_active)),
        ("streets_total", int(s.streets_total)),
        ("last_change_at", text(s.last_change_at.as_deref())),
    ])
}

/// `datetime.fromisoformat(text)` as an instant (a naive time is UTC, as `iso` reads it).
fn moment(value: Option<&PyValue>) -> Result<jiff::Timestamp, Malformed> {
    let Some(PyValue::Str(text)) = value else {
        return Err(Malformed);
    };
    let (local, offset) = py_datetime::fromisoformat(text).ok_or(Malformed)?;
    let utc = local.unix_us() - offset.unwrap_or(0);
    jiff::Timestamp::from_microsecond(utc).map_err(|_| Malformed)
}

fn kwargs<'a>(
    value: &'a PyValue,
    allowed: &[&str],
) -> Result<&'a IndexMap<String, PyValue>, Malformed> {
    match value {
        PyValue::Dict(map) if map.keys().all(|k| allowed.contains(&k.as_str())) => Ok(map),
        _ => Err(Malformed),
    }
}

fn opt_str<'a>(
    map: &'a IndexMap<String, PyValue>,
    key: &str,
) -> Result<Option<&'a str>, Malformed> {
    match map.get(key) {
        None | Some(PyValue::Null) => Ok(None),
        Some(PyValue::Str(s)) => Ok(Some(s)),
        _ => Err(Malformed),
    }
}

fn opt_i64(map: &IndexMap<String, PyValue>, key: &str) -> Result<Option<i64>, Malformed> {
    match map.get(key) {
        None | Some(PyValue::Null) => Ok(None),
        Some(PyValue::Int(PyInt::Small(i))) => Ok(Some(*i)),
        _ => Err(Malformed),
    }
}

fn req_i64(
    map: &IndexMap<String, PyValue>,
    key: &str,
    default: Option<i64>,
) -> Result<i64, Malformed> {
    match (map.get(key), default) {
        (None, Some(d)) => Ok(d),
        (Some(PyValue::Int(PyInt::Small(i))), _) => Ok(*i),
        _ => Err(Malformed),
    }
}

fn flag(map: &IndexMap<String, PyValue>, key: &str, default: bool) -> Result<bool, Malformed> {
    match map.get(key) {
        None => Ok(default),
        Some(PyValue::Bool(b)) => Ok(*b),
        _ => Err(Malformed),
    }
}

fn make_snapshot(spec: &PyValue) -> Result<Snapshot, Failure> {
    let spec = kwargs(spec, &["html", "fetched_at", "fields", "set"])?;
    let mut snap = match (spec.get("html"), spec.get("fields")) {
        (Some(PyValue::Str(html)), None) => {
            let at = moment(spec.get("fetched_at"))?;
            scraper_rs::port::api::parse(html, Some(at), None)?
        }
        (None, Some(PyValue::Dict(fields))) => {
            if !fields.keys().all(|k| FIELDS.contains(&k.as_str())) {
                return Err(Failure::Malformed);
            }
            let Some(PyValue::List(streets)) = fields.get("streets") else {
                return Err(Failure::Malformed);
            };
            let streets = streets
                .iter()
                .map(|s| match s {
                    PyValue::Str(s) => Ok(s.clone()),
                    _ => Err(Malformed),
                })
                .collect::<Result<_, _>>()?;
            let map = |key: &str, required: bool| match fields.get(key) {
                Some(PyValue::Dict(map)) => Ok(map.clone()),
                None if !required => Ok(IndexMap::new()),
                _ => Err(Malformed),
            };
            let value = |key: &str| fields.get(key).cloned().unwrap_or(PyValue::Null);
            Snapshot {
                fetched_at: moment(fields.get("fetched_at"))?,
                streets,
                preset: map("preset", true)?,
                fact: map("fact", true)?,
                messages: fields
                    .get("messages")
                    .cloned()
                    .unwrap_or_else(|| PyValue::List(Vec::new())),
                flags: map("flags", false)?,
                current_week_day_index: value("current_week_day_index"),
                source_update: value("source_update"),
                address_catalog: value("address_catalog"),
            }
        }
        _ => return Err(Failure::Malformed),
    };
    let assignments = match spec.get("set") {
        None => &Vec::new(),
        Some(PyValue::List(items)) => items,
        Some(_) => return Err(Failure::Malformed),
    };
    for item in assignments {
        assign(&mut snap, item)?;
    }
    Ok(snap)
}

/// One `[path, value]` of `set`: an attribute, then dict keys.
fn assign(snap: &mut Snapshot, item: &PyValue) -> Result<(), Malformed> {
    let PyValue::List(pair) = item else {
        return Err(Malformed);
    };
    let [PyValue::List(path), value] = pair.as_slice() else {
        return Err(Malformed);
    };
    let path: Vec<&str> = path
        .iter()
        .map(|k| match k {
            PyValue::Str(s) => Ok(s.as_str()),
            _ => Err(Malformed),
        })
        .collect::<Result<_, _>>()?;
    let Some((&first, rest)) = path.split_first() else {
        return Err(Malformed);
    };
    let value = value.clone();
    let root: &mut IndexMap<String, PyValue> = match first {
        "preset" => &mut snap.preset,
        "fact" => &mut snap.fact,
        "flags" => &mut snap.flags,
        other => {
            let attribute = match other {
                "messages" => &mut snap.messages,
                "current_week_day_index" => &mut snap.current_week_day_index,
                "source_update" => &mut snap.source_update,
                "address_catalog" => &mut snap.address_catalog,
                _ => return Err(Malformed),
            };
            if rest.is_empty() {
                *attribute = value;
                return Ok(());
            }
            match attribute {
                PyValue::Dict(map) => map,
                _ => return Err(Malformed),
            }
        }
    };
    let Some((last, middle)) = rest.split_last() else {
        *root = value.into_dict().map_err(|_| Malformed)?;
        return Ok(());
    };
    let mut target = root;
    for key in middle {
        target = match target.get_mut(*key) {
            Some(PyValue::Dict(inner)) => inner,
            _ => return Err(Malformed),
        };
    }
    target.insert((*last).to_string(), value);
    Ok(())
}

/// The rows of `conn.execute(sql).fetchall()` for each statement, as the twin encodes them.
fn run_statements(conn: &Connection, statements: &[String]) -> Result<PyValue, PyError> {
    let mut out = Vec::new();
    for statement in statements {
        let mut prepared = py_sqlite::prepare(conn, statement)?;
        let mut cursor = prepared.execute(&PyValue::List(Vec::new()))?;
        let names: Vec<String> = cursor.names().to_vec();
        let mut found = Vec::new();
        while let Some(values) = cursor.next_row()? {
            let mut keys: Vec<usize> = (0..names.len()).collect();
            keys.sort_by(|a, b| names[*a].cmp(&names[*b]));
            let mut map = IndexMap::new();
            for i in keys {
                map.entry(names[i].clone())
                    .or_insert_with(|| sql(&values[i]));
            }
            found.push(PyValue::Dict(map));
        }
        out.push(PyValue::List(found));
    }
    Ok(PyValue::List(out))
}

fn dump(conn: &Connection) -> Result<PyValue, PyError> {
    let query = |sql_text: &str| -> Result<(Vec<String>, Vec<Vec<Value>>), PyError> {
        let mut prepared = py_sqlite::prepare(conn, sql_text)?;
        let mut cursor = prepared.execute(&PyValue::List(Vec::new()))?;
        let names = cursor.names().to_vec();
        let mut rows = Vec::new();
        while let Some(values) = cursor.next_row()? {
            rows.push(values);
        }
        Ok((names, rows))
    };
    let (_, mut master) = query("SELECT type,name,tbl_name,sql FROM sqlite_master")?;
    let key = |r: &Vec<Value>| match (&r[0], &r[1]) {
        (Value::Text(a), Value::Text(b)) => (a.clone(), b.clone()),
        _ => (String::new(), String::new()),
    };
    master.sort_by_key(key);
    let master = PyValue::List(
        master
            .iter()
            .map(|r| PyValue::List(r.iter().map(sql).collect()))
            .collect(),
    );
    let (_, names) = query("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")?;
    let mut tables = IndexMap::new();
    for name in names {
        let Value::Text(name) = &name[0] else {
            continue;
        };
        let (columns, rows) = query(&format!("SELECT * FROM \"{name}\""))?;
        let mut texts: Vec<String> = rows
            .iter()
            .map(|r| api::dumps(&PyValue::List(r.iter().map(sql).collect())))
            .collect();
        texts.sort();
        let columns = PyValue::List(columns.into_iter().map(PyValue::Str).collect());
        let rows = texts
            .iter()
            .map(|t| api::loads(t))
            .collect::<Result<_, _>>()?;
        let rows = PyValue::List(rows);
        tables.insert(name.clone(), dict([("columns", columns), ("rows", rows)]));
    }
    let (_, mode) = query("PRAGMA journal_mode")?;
    let mode = mode.first().map_or(PyValue::Null, |r| sql(&r[0]));
    Ok(dict([
        ("master", master),
        ("tables", PyValue::Dict(tables)),
        ("journal_mode", mode),
    ]))
}

/// The traced statements with blob literals blanked, and runs that iterate a set sorted.
fn statements(trace: Vec<String>) -> PyValue {
    fn blank(sql: &str) -> String {
        let b = sql.as_bytes();
        let (mut out, mut i, mut last) = (String::new(), 0, 0);
        while i + 1 < b.len() {
            if matches!(b[i], b'X' | b'x') && b[i + 1] == b'\'' {
                let mut j = i + 2;
                while j < b.len() && b[j].is_ascii_hexdigit() {
                    j += 1;
                }
                if j < b.len() && b[j] == b'\'' {
                    out.push_str(&sql[last..i]);
                    out.push_str("X''");
                    i = j + 1;
                    last = i;
                    continue;
                }
            }
            i += 1;
        }
        out.push_str(&sql[last..]);
        out
    }
    let head = |s: &str| s.split('\'').next().unwrap_or("").to_string();
    let (mut out, mut run): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    let flush = |out: &mut Vec<String>, run: &mut Vec<String>| {
        if run
            .first()
            .is_some_and(|f| SET_RUNS.iter().any(|p| f.starts_with(p)))
        {
            run.sort();
        }
        out.append(run);
    };
    for sql in trace.iter().map(|s| blank(s)) {
        if run.first().is_some_and(|f| head(f) != head(&sql)) {
            flush(&mut out, &mut run);
        }
        run.push(sql);
    }
    flush(&mut out, &mut run);
    PyValue::List(out.iter().map(|s| shrink(s)).collect())
}

fn trace_statement(event: rusqlite::trace::TraceEvent<'_>) {
    if let rusqlite::trace::TraceEvent::Stmt(stmt, sql) = event {
        let text = stmt.expanded_sql().unwrap_or_else(|| sql.to_string());
        TRACE.with(|t| t.borrow_mut().push(text));
    }
}

fn file_path(folder: &Path, file: &PyValue) -> Result<PathBuf, Malformed> {
    let PyValue::Str(file) = file else {
        return Err(Malformed);
    };
    if file == ":memory:" {
        return Ok(PathBuf::from(file));
    }
    if file.is_empty() || file.starts_with(['/', '\\']) || file.contains("..") || file.contains(':')
    {
        return Err(Malformed);
    }
    Ok(file
        .split('/')
        .fold(folder.to_path_buf(), |p, part| p.join(part)))
}

fn connect(path: &Path) -> Result<Connection, PyError> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_CREATE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    Connection::open_with_flags(path, flags).map_err(api::sqlite_error)
}

/// The script's state: its folder, clock and databases.
struct Run {
    folder: PathBuf,
    clock: Arc<Mutex<jiff::Timestamp>>,
    dbs: HashMap<String, Arc<Database>>,
}

impl Run {
    fn db(&self, name: &PyValue) -> Result<Arc<Database>, Malformed> {
        match name {
            PyValue::Str(name) => self.dbs.get(name).cloned().ok_or(Malformed),
            _ => Err(Malformed),
        }
    }

    fn step(&mut self, op: &str, args: &[PyValue]) -> Step {
        match (op, args) {
            ("clock", [at]) => {
                let at = moment(Some(at))?;
                *self
                    .clock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = at;
                Ok(PyValue::Null)
            }
            ("open" | "open_traced", [PyValue::Str(name), file, source]) => {
                let source = match source {
                    PyValue::Null => api::DEFAULT_SOURCE,
                    PyValue::Str(s) => s.as_str(),
                    _ => return Err(Failure::Malformed),
                };
                let path = file_path(&self.folder, file)?;
                let clock = Arc::clone(&self.clock);
                let clock: api::Clock = Arc::new(move || {
                    *clock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                });
                let traced = op == "open_traced";
                let db = Database::open_hooked(&path, source, clock, |conn| {
                    if traced {
                        let mask = rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT;
                        let callback: fn(rusqlite::trace::TraceEvent<'_>) = trace_statement;
                        conn.trace_v2(mask, Some(callback));
                    }
                })?;
                self.dbs.insert(name.clone(), Arc::new(db));
                Ok(PyValue::Null)
            }
            ("scope", [PyValue::Str(name), base, PyValue::Str(source)]) => {
                let base = self.db(base)?;
                self.dbs
                    .insert(name.clone(), Arc::new(base.for_source(source)));
                Ok(PyValue::Bool(*source == base.source_id))
            }
            ("close", [name]) => {
                self.db(name)?.close();
                Ok(PyValue::Null)
            }
            ("save_snapshot", [name, spec, options]) => {
                let db = self.db(name)?;
                let options = kwargs(options, &["raw_html", "update_catalog"])?;
                let raw_html = opt_str(options, "raw_html")?;
                let update = flag(options, "update_catalog", true)?;
                let snap = make_snapshot(spec)?;
                Ok(saved(&db.save_snapshot(&snap, raw_html, update)?))
            }
            ("save_catalog", [name, catalog, at]) => {
                let db = self.db(name)?;
                let at = match at {
                    PyValue::Null => None,
                    PyValue::Str(s) => Some(ObservedAt::Text(s)),
                    PyValue::Dict(map) if map.len() == 1 && map.contains_key("$datetime") => {
                        Some(ObservedAt::Time(moment(map.get("$datetime"))?))
                    }
                    _ => return Err(Failure::Malformed),
                };
                let catalog = Catalog::normalize(catalog)?;
                Ok(int(db.save_catalog(&catalog, at)?))
            }
            ("poll_start", [name]) => Ok(int(self.db(name)?.record_poll_start()?)),
            ("poll_end", [name, PyValue::Int(PyInt::Small(run)), options]) => {
                let db = self.db(name)?;
                let o = kwargs(
                    options,
                    &["ok", "duration_ms", "http_status", "error", "snapshot_id"],
                )?;
                let Some(PyValue::Bool(ok)) = o.get("ok") else {
                    return Err(Failure::Malformed);
                };
                let end = PollEnd {
                    ok: *ok,
                    duration_ms: opt_i64(o, "duration_ms")?,
                    http_status: opt_i64(o, "http_status")?,
                    error: opt_str(o, "error")?,
                    snapshot_id: opt_i64(o, "snapshot_id")?,
                };
                db.record_poll_end(*run, &end)?;
                Ok(PyValue::Null)
            }
            ("call", [name, PyValue::Str(method), options]) => {
                let db = self.db(name)?;
                call(&db, method, options)
            }
            ("snapshot_data", [name, of, id, options]) => {
                let (db, of) = (self.db(name)?, self.db(of)?);
                let options = kwargs(options, &["current_catalog", "include_catalog"])?;
                flag(options, "current_catalog", false)?;
                let include = flag(options, "include_catalog", true)?;
                let row = match id {
                    PyValue::Null => of.latest_snapshot()?,
                    PyValue::Int(PyInt::Small(id)) => of.snapshot(*id)?,
                    _ => return Err(Failure::Malformed),
                };
                match row {
                    None => Ok(PyValue::Null),
                    Some(row) => Ok(data(&db.snapshot_data(&row, include)?)),
                }
            }
            ("tx" | "read" | "snapshot_read", [name, PyValue::List(list), options]) => {
                let db = self.db(name)?;
                let statements = list
                    .iter()
                    .map(|s| match s {
                        PyValue::Str(s) => Ok(s.clone()),
                        _ => Err(Malformed),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let allowed: &[&str] = if op == "tx" {
                    &["raise", "pending"]
                } else {
                    &["raise"]
                };
                let options = kwargs(options, allowed)?;
                let raise = match options.get("raise") {
                    None => None,
                    Some(PyValue::Str(s)) => Some(s.clone()),
                    Some(_) => return Err(Failure::Malformed),
                };
                let pending = flag(options, "pending", false)?;
                let body = |conn: &Connection| {
                    let rows = run_statements(conn, &statements)?;
                    if pending {
                        db.change_signal().pending.store(true, Ordering::SeqCst);
                    }
                    match &raise {
                        Some(text) => Err(PyError::new("RuntimeError", text.clone())),
                        None => Ok(rows),
                    }
                };
                Ok(match op {
                    "tx" => db.transaction(body)?,
                    "read" => db.read(body)?,
                    _ => db.snapshot_read(body)?,
                })
            }
            ("total_changes", [name]) => {
                let db = self.db(name)?;
                let n = db.read(|conn| Ok(conn.total_changes()))?;
                Ok(int(i64::try_from(n).unwrap_or(i64::MAX)))
            }
            ("trace", [name, PyValue::Bool(on)]) => {
                let db = self.db(name)?;
                db.read(|conn| {
                    let mask = rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT;
                    let callback: fn(rusqlite::trace::TraceEvent<'_>) = trace_statement;
                    conn.trace_v2(mask, on.then_some(callback));
                    Ok(())
                })?;
                Ok(PyValue::Null)
            }
            ("statements", []) => Ok(statements(
                TRACE.with(|t| std::mem::take(&mut *t.borrow_mut())),
            )),
            ("sql", [file, PyValue::Str(script)]) => {
                let conn = connect(&file_path(&self.folder, file)?)?;
                let flags = rusqlite::functions::FunctionFlags::SQLITE_UTF8;
                let argument =
                    |ctx: &rusqlite::functions::Context<'_>| -> rusqlite::Result<PyValue> {
                        let text: String = ctx.get(0)?;
                        api::loads(&text)
                            .map_err(|e| rusqlite::Error::UserFunctionError(e.to_string().into()))
                    };
                conn.create_scalar_function("pack", 1, flags, move |ctx| {
                    Ok(api::pack_json(&argument(ctx)?))
                })
                .map_err(api::sqlite_error)?;
                conn.create_scalar_function("hash", 1, flags, move |ctx| {
                    Ok(api::content_hash(&argument(ctx)?))
                })
                .map_err(api::sqlite_error)?;
                api::executescript(&conn, script)?;
                Ok(PyValue::Null)
            }
            ("dump", [name]) => Ok(self.db(name)?.read(dump)?),
            ("dump_file", [file]) => {
                let conn = connect(&file_path(&self.folder, file)?)?;
                Ok(dump(&conn)?)
            }
            _ => Err(Failure::Malformed),
        }
    }
}

/// `["call", name, method, kwargs]`.
fn call(db: &Database, method: &str, options: &PyValue) -> Step {
    let allowed: &[&str] = match method {
        "catalog" => &["version_id"],
        "snapshot" => &["snapshot_id"],
        "snapshots_between" => &["since", "until", "limit"],
        "changes" => &[
            "section",
            "entity",
            "entity_pattern",
            "since",
            "until",
            "limit",
        ],
        "streets" => &["q", "active_only", "limit", "offset"],
        "count_streets" => &["q", "active_only"],
        "recent_runs" => &["limit"],
        _ => &[],
    };
    let o = kwargs(options, allowed)?;
    Ok(match method {
        "latest_snapshot_id" => opt_int(db.latest_snapshot_id()?),
        "latest_snapshot_info" => db
            .latest_snapshot_info()?
            .as_ref()
            .map_or(PyValue::Null, info_row),
        "latest_catalog_id" => opt_int(db.latest_catalog_id()?),
        "catalog_observed_at" => text(db.catalog_observed_at()?.as_deref()),
        "current_catalog" => match db.current_catalog()? {
            Some((revision, catalog)) => PyValue::List(vec![int(revision), enc(&catalog.to_py())]),
            None => PyValue::List(vec![PyValue::Null, PyValue::Null]),
        },
        "catalog" => enc(&db.catalog(req_i64(o, "version_id", None)?)?.to_py()),
        "latest_snapshot" => db
            .latest_snapshot()?
            .as_ref()
            .map_or(PyValue::Null, snapshot_row),
        "snapshot" => {
            let found = db.snapshot(req_i64(o, "snapshot_id", None)?)?;
            found.as_ref().map_or(PyValue::Null, snapshot_row)
        }
        "snapshots_between" => {
            let Some(PyValue::Str(since)) = o.get("since") else {
                return Err(Failure::Malformed);
            };
            let found =
                db.snapshots_between(since, opt_str(o, "until")?, req_i64(o, "limit", Some(500))?)?;
            rows(&found, snapshot_row)
        }
        "changes" => {
            let query = ChangeQuery {
                section: opt_str(o, "section")?,
                entity: opt_str(o, "entity")?,
                entity_pattern: opt_str(o, "entity_pattern")?,
                since: opt_str(o, "since")?,
                until: opt_str(o, "until")?,
                limit: req_i64(o, "limit", Some(200))?,
            };
            rows(&db.changes(&query)?, change_row)
        }
        "streets" => {
            let query = StreetQuery {
                q: opt_str(o, "q")?,
                active_only: flag(o, "active_only", true)?,
                limit: req_i64(o, "limit", Some(100))?,
                offset: req_i64(o, "offset", Some(0))?,
            };
            rows(&db.streets(&query)?, street_row)
        }
        "count_streets" => int(db.count_streets(opt_str(o, "q")?, flag(o, "active_only", true)?)?),
        "last_ok_poll_at" => text(db.last_ok_poll_at()?.as_deref()),
        "recent_runs" => rows(&db.recent_runs(req_i64(o, "limit", Some(20))?)?, poll_row),
        "stats" => stats(&db.stats()?),
        "init_schema" => {
            db.init_schema()?;
            PyValue::Null
        }
        "compact_legacy_history" => {
            db.compact_legacy_history()?;
            PyValue::Dict(IndexMap::new())
        }
        _ => return Err(Failure::Malformed),
    })
}

/// A fresh folder for one script.
fn folder() -> Result<PathBuf, String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..100 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let path = std::env::temp_dir().join(format!("db-twin-{}-{n}-{nanos}", std::process::id()));
        if std::fs::create_dir(&path).is_ok() {
            return Ok(path);
        }
    }
    Err("OSError: no temporary folder".to_string())
}

/// The two type names of a sort's `TypeError` in alphabetical order, as the Python twin reports
/// them: which pair the original names depends on its set's iteration order (string hashing,
/// `PYTHONHASHSEED`), so only the class and the two types are compared.
fn unordered(text: String) -> String {
    const AT: &str = "not supported between instances of '";
    let Some(start) = text.find(AT).map(|at| at + AT.len()) else {
        return text;
    };
    let Some((x, y)) = text[start..]
        .strip_suffix('\'')
        .and_then(|rest| rest.split_once("' and '"))
    else {
        return text;
    };
    let (x, y) = if y < x { (y, x) } else { (x, y) };
    format!("{}{x}' and '{y}'", &text[..start])
}

/// Harness export `script(steps)`.
pub fn script(steps: &Json) -> Result<Json, String> {
    let Json::Array(steps) = steps else {
        return Err("TypeError: steps must be a list".to_string());
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .map_err(|e| format!("RuntimeError: {e}"))?;
    let start =
        jiff::Timestamp::from_second(1_767_225_600).map_err(|e| format!("ValueError: {e}"))?;
    let mut run = Run {
        folder: folder()?,
        clock: Arc::new(Mutex::new(start)),
        dbs: HashMap::new(),
    };
    TRACE.with(|t| t.borrow_mut().clear());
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
                Some(PyValue::Str(name)) if SIGNAL.contains(&op.as_str()) => {
                    run.dbs.get(name).cloned()
                }
                _ => None,
            };
            let _entered = runtime.enter();
            let listener = watched.as_ref().map(|db| db.change_signal().listen());
            let mut result = match run.step(op, args) {
                Ok(value) => IndexMap::from([("ok".to_string(), value)]),
                Err(Failure::Py(e)) => {
                    IndexMap::from([("error".to_string(), PyValue::Str(unordered(e.to_string())))])
                }
                Err(Failure::Malformed) => return Err(malformed()),
            };
            if let Some(listener) = listener {
                let woken = listener.is_ok_and(|l| l.event().is_set());
                result.insert("signal".to_string(), PyValue::Bool(woken));
            }
            results.push(PyValue::Dict(result));
        }
        Ok(PyValue::List(results))
    })();
    for db in run.dbs.values() {
        db.close();
    }
    run.dbs.clear();
    let _ = std::fs::remove_dir_all(&run.folder);
    outcome.map(|v| to_bridge(&v))
}
