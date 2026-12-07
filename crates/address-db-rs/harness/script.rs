//! The harness export `script` (`src/port.rs`): the Rust twin of
//! `record-env/address_db_twin.py`, which documents the steps, the kinds of arguments and the
//! encoding of results. Test scaffolding, like `tests/`: it lives outside `src/` and is included
//! with `#[path]`.

use super::api::{self, AddressStore, NewSnapshot, ObservedAt, Record};
use db_rs::port::api::{self as db, Clock, Database};
use indexmap::IndexMap;
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::Connection;
use rusqlite::types::Value;
use serde_json::Value as Json;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

const LONG: usize = 300;

/// The argument kinds of the twin (`any`, `int`, ...).
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Any,
    Int,
    OptInt,
    Str,
    OptStr,
    Bool,
    Time,
    Strs,
    OptStrs,
    Events,
    Page,
}

use Kind::*;

/// A method's keyword arguments: name, kind and whether it is required.
type Spec = &'static [(&'static str, Kind, bool)];

/// `METHODS` of the twin.
#[rustfmt::skip]
const METHODS: &[(&str, Spec)] = &[
    ("upsert_subscription", &[("settlement", Any, true), ("street", Any, true), ("building", Any, true), ("label", Any, false), ("enabled", Any, false)]),
    ("subscription", &[("subscription_id", Int, true)]),
    ("subscriptions", &[("include_archived", Bool, false)]),
    ("update_subscription", &[("subscription_id", Int, true)]),
    ("save_street_response", &[("settlement", Any, true), ("street", Any, true), ("raw", Any, true), ("fetched_at", Time, true), ("request_data", Any, false), ("observed_buildings", OptStrs, false)]),
    ("seed_building_heads", &[("response_id", Int, true), ("buildings", Strs, true), ("checked_at", OptStr, false)]),
    ("street_response", &[("response_id", Int, true)]),
    ("building_responses", &[("settlement", Str, true), ("street", Str, true)]),
    ("cached_building_keys", &[("settlement", Str, true), ("street", Str, true)]),
    ("stored_address_inventory", &[]),
    ("record_street_attempt", &[("settlement", Str, true), ("street", Str, true), ("error", OptStr, true), ("attempted_at", Time, false)]),
    ("street_attempted_at", &[("settlement", Str, true), ("street", Str, true)]),
    ("street_checked_at", &[("settlement", Str, true), ("street", Str, true)]),
    ("latest_street_response", &[("settlement", Str, true), ("street", Str, true)]),
    ("save_address_snapshot", &[("subscription_id", Int, true), ("street_response_id", Int, true), ("state", Any, true), ("fetched_at", Time, true), ("regional_snapshot_id", OptInt, false), ("events", Events, false), ("replace_latest", Bool, false), ("checked", Bool, false)]),
    ("latest_address_snapshot", &[("subscription_id", Int, true)]),
    ("address_snapshots", &[("subscription_id", Int, true), ("limit", Page, false), ("offset", Page, false)]),
    ("events", &[("subscription_id", Int, true), ("limit", Page, false), ("offset", Page, false)]),
    ("record_check", &[("subscription_id", Int, true), ("error", Any, false), ("checked_at", Time, false), ("checked", Bool, false)]),
];

/// The hooked calls of the one active hook (`["hook", ...]`), and their results.
type Hooked = Box<dyn FnOnce() -> Vec<PyValue>>;

thread_local! {
    static HOOK: RefCell<Option<(String, Hooked)>> = const { RefCell::new(None) };
    static DONE: RefCell<Vec<PyValue>> = const { RefCell::new(Vec::new()) };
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

fn dict<const N: usize>(items: [(&str, PyValue); N]) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn int(i: i64) -> PyValue {
    PyValue::Int(PyInt::Small(i))
}

fn shrink(text: &str) -> PyValue {
    let n = text.chars().count();
    if n > LONG {
        let hash = PyValue::Str(fnv64(text.as_bytes()));
        return dict([("$len", int(n as i64)), ("$fnv", hash)]);
    }
    PyValue::Str(text.to_string())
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

fn record(row: Record) -> PyValue {
    enc(&PyValue::Dict(row))
}

fn records(rows: Vec<Record>) -> PyValue {
    PyValue::List(rows.into_iter().map(record).collect())
}

/// `enc` of a value SQLite returned.
fn sql(value: &Value) -> PyValue {
    match value {
        Value::Null => PyValue::Null,
        Value::Integer(i) => int(*i),
        Value::Real(x) => PyValue::Float(*x),
        Value::Text(s) => shrink(s),
        Value::Blob(data) => {
            let hex: String = data.iter().map(|b| format!("{b:02x}")).collect();
            dict([("$hex", shrink(&hex))])
        }
    }
}

/// `datetime.fromisoformat(text)` as an instant (a naive time is UTC, as `iso` reads it).
fn moment(value: &PyValue) -> Result<jiff::Timestamp, Malformed> {
    let PyValue::Str(text) = value else {
        return Err(Malformed);
    };
    let (local, offset) = py_datetime::fromisoformat(text).ok_or(Malformed)?;
    let utc = local.unix_us() - offset.unwrap_or(0);
    jiff::Timestamp::from_microsecond(utc).map_err(|_| Malformed)
}

fn is_strs(value: &PyValue) -> bool {
    matches!(value, PyValue::List(items) if items.iter().all(|i| matches!(i, PyValue::Str(_))))
}

/// The twin's `argument`: whether a value has its kind (a `{"$datetime": ...}` must parse).
fn argument(kind: Kind, value: &PyValue) -> Result<(), Malformed> {
    let small = matches!(value, PyValue::Int(PyInt::Small(_)));
    let ok = match kind {
        Any | Time => true,
        Int => small,
        OptInt => small || matches!(value, PyValue::Null),
        Str => matches!(value, PyValue::Str(_)),
        OptStr => matches!(value, PyValue::Str(_) | PyValue::Null),
        Bool => matches!(value, PyValue::Bool(_)),
        Strs => is_strs(value),
        OptStrs => is_strs(value) || matches!(value, PyValue::Null),
        Events => matches!(value, PyValue::List(_) | PyValue::Null),
        Page => !matches!(value, PyValue::Int(PyInt::Big(_))),
    };
    if !ok {
        return Err(Malformed);
    }
    match value {
        PyValue::Dict(map) if kind == Time && map.contains_key("$datetime") => {
            if map.len() != 1 {
                return Err(Malformed);
            }
            moment(&map["$datetime"]).map(|_| ())
        }
        _ => Ok(()),
    }
}

/// The checked keyword arguments of one call.
struct Args<'a> {
    kwargs: &'a IndexMap<String, PyValue>,
}

static NULL: PyValue = PyValue::Null;

impl<'a> Args<'a> {
    fn new(method: &str, kwargs: &'a IndexMap<String, PyValue>) -> Result<Self, Malformed> {
        let (_, spec) = METHODS
            .iter()
            .find(|(m, _)| *m == method)
            .ok_or(Malformed)?;
        for (name, value) in kwargs {
            match spec.iter().find(|(n, _, _)| n == name) {
                Some((_, kind, _)) => argument(*kind, value)?,
                None if method == "update_subscription" && name != "self" => {}
                None => return Err(Malformed),
            }
        }
        if spec
            .iter()
            .any(|(n, _, required)| *required && !kwargs.contains_key(*n))
        {
            return Err(Malformed);
        }
        Ok(Args { kwargs })
    }

    fn any(&self, name: &str) -> &'a PyValue {
        self.kwargs.get(name).unwrap_or(&NULL)
    }

    fn or<'b>(&self, name: &str, default: &'b PyValue) -> &'b PyValue
    where
        'a: 'b,
    {
        self.kwargs.get(name).unwrap_or(default)
    }

    fn int(&self, name: &str) -> Result<i64, Malformed> {
        match self.any(name) {
            PyValue::Int(PyInt::Small(i)) => Ok(*i),
            _ => Err(Malformed),
        }
    }

    fn opt_int(&self, name: &str) -> Option<i64> {
        match self.any(name) {
            PyValue::Int(PyInt::Small(i)) => Some(*i),
            _ => None,
        }
    }

    fn str(&self, name: &str) -> &'a str {
        match self.any(name) {
            PyValue::Str(s) => s,
            _ => "",
        }
    }

    fn opt_str(&self, name: &str) -> Option<&'a str> {
        match self.any(name) {
            PyValue::Str(s) => Some(s),
            _ => None,
        }
    }

    fn flag(&self, name: &str, default: bool) -> bool {
        match self.any(name) {
            PyValue::Bool(b) => *b,
            _ => default,
        }
    }

    fn strs(&self, name: &str) -> Option<Vec<String>> {
        match self.any(name) {
            PyValue::List(items) => Some(items.iter().map(PyValue::py_str).collect()),
            _ => None,
        }
    }

    /// `_time`'s argument: `None`, a str, a datetime, or its `TypeError`.
    fn time(&self, name: &str) -> Result<Option<ObservedAt<'a>>, Failure> {
        match self.any(name) {
            PyValue::Null => Ok(None),
            PyValue::Str(text) => Ok(Some(ObservedAt::Text(text))),
            PyValue::Dict(map) if map.contains_key("$datetime") => {
                Ok(Some(ObservedAt::Time(moment(&map["$datetime"])?)))
            }
            _ => Err(PyError::new("TypeError", api::TIME_TYPE).into()),
        }
    }

    /// `_page(limit, offset)` on any values, then the ints.
    fn page(&self) -> Result<(i64, i64), Failure> {
        let value = |name: &str, default: i64| match self.kwargs.get(name) {
            None => Some(default),
            Some(PyValue::Int(PyInt::Small(i))) => Some(*i),
            Some(_) => None,
        };
        // `_page` checks the limit, then the offset. A limit that is no int fails as limit 0
        // does, an offset that is no int as offset -1.
        let limit = value("limit", 100).unwrap_or(0);
        api::check_page(limit, 0)?;
        let offset = value("offset", 0).unwrap_or(-1);
        api::check_page(limit, offset)?;
        Ok((limit, offset))
    }
}

/// `["call", store, method, kwargs]`.
fn call(stores: &HashMap<String, Arc<AddressStore>>, args: &[PyValue]) -> Step {
    let [
        PyValue::Str(store),
        PyValue::Str(method),
        PyValue::Dict(kwargs),
    ] = args
    else {
        return Err(Failure::Malformed);
    };
    let store = stores.get(store).ok_or(Malformed)?;
    let a = Args::new(method, kwargs)?;
    let place = || (a.str("settlement"), a.str("street"));
    Ok(match method.as_str() {
        "upsert_subscription" => {
            let settlement = api::text(a.any("settlement"), "settlement", true)?;
            let named = !py_text::strip(settlement).is_empty();
            let street = api::text(a.any("street"), "street", named)?;
            let building = api::text(a.any("building"), "building", false)?;
            let empty = PyValue::Str(String::new());
            let label = api::text(a.or("label", &empty), "label", true)?;
            let enabled = api::boolean(a.or("enabled", &PyValue::Bool(true)), "enabled")?;
            record(store.upsert_subscription(settlement, street, building, label, enabled)?)
        }
        "subscription" => record(store.subscription(a.int("subscription_id")?)?),
        "subscriptions" => records(store.subscriptions(a.flag("include_archived", false))?),
        "update_subscription" => {
            let mut changes = kwargs.clone();
            changes.shift_remove("subscription_id");
            record(store.update_subscription(a.int("subscription_id")?, &changes)?)
        }
        "save_street_response" => {
            let settlement = api::text(a.any("settlement"), "settlement", true)?;
            let named = !py_text::strip(settlement).is_empty();
            let street = api::text(a.any("street"), "street", named)?;
            let at = a.time("fetched_at")?;
            let observed = a.strs("observed_buildings");
            let saved = store.save_street_response(
                settlement,
                street,
                a.any("raw"),
                at,
                a.any("request_data"),
                observed.as_deref(),
            )?;
            record(saved)
        }
        "seed_building_heads" => {
            let buildings = a.strs("buildings").unwrap_or_default();
            let at = a.opt_str("checked_at");
            store.seed_building_heads(a.int("response_id")?, &buildings, at)?;
            PyValue::Null
        }
        "street_response" => record(store.street_response(a.int("response_id")?)?),
        "building_responses" => {
            let (settlement, street) = place();
            let houses = store.building_responses(settlement, street)?;
            let houses = houses.into_iter().map(|(k, v)| (k, PyValue::Dict(v)));
            enc(&PyValue::Dict(houses.collect()))
        }
        "cached_building_keys" => {
            let (settlement, street) = place();
            let keys = store.cached_building_keys(settlement, street)?;
            PyValue::List(keys.iter().map(|k| shrink(k)).collect())
        }
        "stored_address_inventory" => enc(&store.stored_address_inventory()?.to_py()),
        "record_street_attempt" => {
            let (settlement, street) = place();
            let at = a.time("attempted_at")?;
            store.record_street_attempt(settlement, street, a.opt_str("error"), at)?;
            PyValue::Null
        }
        "street_attempted_at" | "street_checked_at" => {
            let (settlement, street) = place();
            let found = if method == "street_checked_at" {
                store.street_checked_at(settlement, street)?
            } else {
                store.street_attempted_at(settlement, street)?
            };
            found.map_or(PyValue::Null, |v| enc(&v))
        }
        "latest_street_response" => {
            let (settlement, street) = place();
            store
                .latest_street_response(settlement, street)?
                .map_or(PyValue::Null, record)
        }
        "save_address_snapshot" => {
            let events = match a.any("events") {
                PyValue::List(items) => items.as_slice(),
                _ => &[],
            };
            let new = NewSnapshot {
                fetched_at: a.time("fetched_at")?,
                regional_snapshot_id: a.opt_int("regional_snapshot_id"),
                events,
                replace_latest: a.flag("replace_latest", false),
                checked: a.flag("checked", true),
            };
            let (sid, rid) = (a.int("subscription_id")?, a.int("street_response_id")?);
            enc(&store
                .save_address_snapshot(sid, rid, a.any("state"), &new)?
                .to_py())
        }
        "latest_address_snapshot" => store
            .latest_address_snapshot(a.int("subscription_id")?)?
            .map_or(PyValue::Null, record),
        "address_snapshots" | "events" => {
            let (limit, offset) = a.page()?;
            let sid = a.int("subscription_id")?;
            records(if method == "events" {
                store.events(sid, limit, offset)?
            } else {
                store.address_snapshots(sid, limit, offset)?
            })
        }
        "record_check" => {
            let error = match a.any("error") {
                PyValue::Null => None,
                other => Some(api::text(other, "error", true)?),
            };
            let checked = a.flag("checked", true);
            let at = if checked { a.time("checked_at")? } else { None };
            record(store.record_check(a.int("subscription_id")?, error, at, checked)?)
        }
        _ => return Err(Failure::Malformed),
    })
}

fn observed(step: Step) -> Result<PyValue, Malformed> {
    match step {
        Ok(value) => Ok(dict([("ok", value)])),
        Err(Failure::Py(e)) => Ok(dict([("error", PyValue::Str(e.to_string()))])),
        Err(Failure::Malformed) => Err(Malformed),
    }
}

/// The trace callback of a hooked connection: the first statement that starts with the
/// prefix runs the hooked calls.
fn traced(event: rusqlite::trace::TraceEvent<'_>) {
    let rusqlite::trace::TraceEvent::Stmt(stmt, sql) = event else {
        return;
    };
    let text = stmt.expanded_sql().unwrap_or_else(|| sql.to_string());
    let hook = HOOK.with(|h| {
        let mut h = h.borrow_mut();
        let matched = h
            .as_ref()
            .is_some_and(|(p, _)| text.starts_with(p.as_str()));
        if matched { h.take() } else { None }
    });
    if let Some((_, run)) = hook {
        let results = run();
        DONE.with(|d| d.borrow_mut().extend(results));
    }
}

fn set_trace(db: &Database, on: bool) -> Result<(), PyError> {
    db.read(|conn| {
        let mask = rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT;
        let callback: fn(rusqlite::trace::TraceEvent<'_>) = traced;
        conn.trace_v2(mask, on.then_some(callback));
        Ok(())
    })
}

/// sqlite_master and the rows of the `address_*` tables, as the twin's `dump`.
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
    let tables = "tbl_name LIKE 'address\\_%' ESCAPE '\\'";
    let (_, mut master) = query(&format!(
        "SELECT type,name,tbl_name,sql FROM sqlite_master WHERE {tables}"
    ))?;
    let key = |r: &Vec<Value>| match (&r[0], &r[1]) {
        (Value::Text(a), Value::Text(b)) => (a.clone(), b.clone()),
        _ => (String::new(), String::new()),
    };
    master.sort_by_key(key);
    let master = master
        .iter()
        .map(|r| PyValue::List(r.iter().map(sql).collect()));
    let names = format!(
        "SELECT name FROM sqlite_master WHERE type='table' AND {} ORDER BY name",
        tables.replace("tbl_name", "name")
    );
    let (_, names) = query(&names)?;
    let mut out = IndexMap::new();
    for name in names {
        let Value::Text(name) = &name[0] else {
            continue;
        };
        let (columns, rows) = query(&format!("SELECT * FROM \"{name}\""))?;
        let mut texts: Vec<String> = rows
            .iter()
            .map(|r| db::dumps(&PyValue::List(r.iter().map(sql).collect())))
            .collect();
        texts.sort();
        let columns = PyValue::List(columns.into_iter().map(PyValue::Str).collect());
        let rows = texts
            .iter()
            .map(|t| db::loads(t))
            .collect::<Result<_, _>>()?;
        let rows = PyValue::List(rows);
        out.insert(name.clone(), dict([("columns", columns), ("rows", rows)]));
    }
    Ok(dict([
        ("master", PyValue::List(master.collect())),
        ("tables", PyValue::Dict(out)),
    ]))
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

/// `sqlite3.connect(path).executescript(script)`: foreign keys off, as CPython's sqlite3
/// leaves them (rusqlite's bundled SQLite turns them on).
fn sql_script(path: &Path, script: &str) -> Result<(), PyError> {
    use rusqlite::fallible_iterator::FallibleIterator;
    let conn = Connection::open(path).map_err(|e| py_sqlite::error(&e))?;
    let fail = |e: rusqlite::Error| py_sqlite::error(&e);
    conn.execute_batch("PRAGMA foreign_keys=OFF")
        .map_err(fail)?;
    let mut batch = rusqlite::Batch::new(&conn, script);
    while let Some(mut statement) = batch.next().map_err(fail)? {
        let mut rows = statement.raw_query();
        while rows.next().map_err(fail)?.is_some() {}
    }
    Ok(())
}

/// The script's state: its folder, clock, databases and stores.
struct Run {
    folder: PathBuf,
    clock: Arc<Mutex<jiff::Timestamp>>,
    dbs: HashMap<String, Arc<Database>>,
    stores: HashMap<String, Arc<AddressStore>>,
    hooked: Option<String>,
}

impl Run {
    fn db(&self, name: &PyValue) -> Result<Arc<Database>, Malformed> {
        match name {
            PyValue::Str(name) => self.dbs.get(name).cloned().ok_or(Malformed),
            _ => Err(Malformed),
        }
    }

    fn clock(&self) -> Clock {
        let clock = Arc::clone(&self.clock);
        Arc::new(move || *clock.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn step(&mut self, op: &str, args: &[PyValue]) -> Step {
        match (op, args) {
            ("clock", [at]) => {
                let at = moment(at)?;
                *self.clock.lock().unwrap_or_else(PoisonError::into_inner) = at;
                Ok(PyValue::Null)
            }
            ("open", [PyValue::Str(name), file, source]) => {
                let source = match source {
                    PyValue::Null => db::DEFAULT_SOURCE,
                    PyValue::Str(s) => s.as_str(),
                    _ => return Err(Failure::Malformed),
                };
                let path = file_path(&self.folder, file)?;
                let opened = Database::open_with(&path, source, self.clock())?;
                self.dbs.insert(name.clone(), Arc::new(opened));
                Ok(PyValue::Null)
            }
            ("scope", [PyValue::Str(name), base, PyValue::Str(source)]) => {
                let scoped = self.db(base)?.for_source(source);
                self.dbs.insert(name.clone(), Arc::new(scoped));
                Ok(PyValue::Null)
            }
            ("close", [name]) => {
                self.db(name)?.close();
                Ok(PyValue::Null)
            }
            ("store", [PyValue::Str(name), base]) => {
                let store = AddressStore::with_clock(self.db(base)?, self.clock())?;
                self.stores.insert(name.clone(), Arc::new(store));
                Ok(PyValue::Null)
            }
            ("call", args) => call(&self.stores, args),
            ("sql", [file, PyValue::Str(script)]) => {
                sql_script(&file_path(&self.folder, file)?, script)?;
                Ok(PyValue::Null)
            }
            ("dump", [name]) => Ok(self.db(name)?.read(dump)?),
            ("total_changes", [name]) => {
                let n = self.db(name)?.read(|conn| Ok(conn.total_changes()))?;
                Ok(int(i64::try_from(n).unwrap_or(i64::MAX)))
            }
            (
                "hook",
                [
                    PyValue::Str(name),
                    PyValue::Str(prefix),
                    PyValue::List(calls),
                ],
            ) => {
                let db = self.db(&PyValue::Str(name.clone()))?;
                let is_call = |c: &PyValue| matches!(c, PyValue::List(i) if matches!(i.first(), Some(PyValue::Str(op)) if op == "call"));
                if self.hooked.is_some() || !calls.iter().all(is_call) {
                    return Err(Failure::Malformed);
                }
                let (stores, calls) = (self.stores.clone(), calls.clone());
                let run: Hooked = Box::new(move || {
                    let one = |c: &PyValue| {
                        let args = match c {
                            PyValue::List(items) => &items[1..],
                            _ => &[],
                        };
                        observed(call(&stores, args)).unwrap_or_else(|Malformed| {
                            dict([("error", PyValue::Str("malformed".into()))])
                        })
                    };
                    calls.iter().map(one).collect()
                });
                HOOK.with(|h| *h.borrow_mut() = Some((prefix.clone(), run)));
                DONE.with(|d| d.borrow_mut().clear());
                set_trace(&db, true)?;
                self.hooked = Some(name.clone());
                Ok(PyValue::Null)
            }
            ("hooked", [PyValue::Str(name)]) => {
                let db = self.db(&PyValue::Str(name.clone()))?;
                set_trace(&db, false)?;
                if self.hooked.as_ref() != Some(name) {
                    return Ok(PyValue::List(Vec::new()));
                }
                self.hooked = None;
                HOOK.with(|h| h.borrow_mut().take());
                Ok(PyValue::List(
                    DONE.with(|d| std::mem::take(&mut *d.borrow_mut())),
                ))
            }
            _ => Err(Failure::Malformed),
        }
    }
}

/// A fresh folder for one script.
fn folder() -> Result<PathBuf, String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..100 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let name = format!("address-db-twin-{}-{n}-{nanos}", std::process::id());
        let path = std::env::temp_dir().join(name);
        if std::fs::create_dir(&path).is_ok() {
            return Ok(path);
        }
    }
    Err("OSError: no temporary folder".to_string())
}

/// Harness export `script(steps)`.
pub fn script(steps: &Json) -> Result<Json, String> {
    let Json::Array(steps) = steps else {
        return Err("TypeError: steps must be a list".to_string());
    };
    let start =
        jiff::Timestamp::from_second(1_767_225_600).map_err(|e| format!("ValueError: {e}"))?;
    let mut run = Run {
        folder: folder()?,
        clock: Arc::new(Mutex::new(start)),
        dbs: HashMap::new(),
        stores: HashMap::new(),
        hooked: None,
    };
    HOOK.with(|h| h.borrow_mut().take());
    DONE.with(|d| d.borrow_mut().clear());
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
            let result = observed(run.step(op, args)).map_err(|Malformed| malformed())?;
            results.push(result);
        }
        Ok(PyValue::List(results))
    })();
    if let Some(name) = run.hooked.take()
        && let Some(db) = run.dbs.get(&name)
    {
        let _ = set_trace(db, false);
    }
    HOOK.with(|h| h.borrow_mut().take());
    run.stores.clear();
    for db in run.dbs.values() {
        db.close();
    }
    run.dbs.clear();
    let _ = std::fs::remove_dir_all(&run.folder);
    outcome.map(|v| to_bridge(&v))
}
