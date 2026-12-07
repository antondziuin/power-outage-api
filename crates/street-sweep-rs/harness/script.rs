//! Rust twin of record-env/street_sweep_twin.py: the harness export `script`. Not a function of
//! the original, so it lives outside src/ (gate's size check counts only the port). It runs the
//! same steps with the same fake manager, clocks, tokens and provider answers on a fresh
//! database file, and describes the result the same way: each step's value or `[class, text]`,
//! the manager calls, the log records, the schema rows of the sweep tables and their rows.

use super::api::{
    Level, Membership, Options, Patch, ProviderPause, SleepFuture, StreetRequest, StreetResult,
    StreetSweep, SweepManager, SweepSettings, SweepSource,
};
use super::time::{Moment, int_delta_us, round};
use db_rs::port::api::{Clock, DEFAULT_SOURCE, Database};
use indexmap::IndexMap;
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::Connection;
use rusqlite::types::ValueRef;
use serde_json::{Map, Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use street_sweep_coordination_rs::port::api::timedelta_us;

const DEFAULT_NOW: &str = "2026-11-11T00:00:00+00:00";
const CASE: [&str; 7] = [
    "setup", "now", "clock", "sources", "settings", "manager", "steps",
];
const CASE_TEXT: &str =
    "case must be a dict of setup, now, clock, sources, settings, manager, steps";
const TABLES: [&str; 5] = [
    "address_sweep_jobs",
    "address_sweep_health",
    "address_sweep_streets",
    "address_sweep_task_claims",
    "address_sweep_completed_tasks",
];
const SCHEMA: &str = "SELECT type,name,tbl_name,sql FROM sqlite_master WHERE tbl_name LIKE 'address_sweep%' ORDER BY type,name";
const SCHEMAS: &str = include_str!("schema.json");
const SETTINGS: [&str; 5] = [
    "address_min_delay",
    "street_sweep_min_delay",
    "street_sweep_default_delay",
    "street_sweep_startup_delay",
    "poll_timeout",
];
const SOURCE_FIELDS: [&str; 5] = ["id", "name", "region", "enabled", "adapter"];
const MANAGER: [&str; 15] = [
    "supported",
    "unsupported_reason",
    "regional",
    "request_catalog_error",
    "catalog_collection",
    "stopping",
    "using_proxy",
    "paused_for",
    "pause_errors",
    "membership",
    "active_streets",
    "backfill_pending",
    "group_controls",
    "sources",
    "settings",
];
const RAISE: [&str; 4] = ["RuntimeError", "ValueError", "KeyError", "OSError"];
#[rustfmt::skip]
const RESULT: [(&str, &[&str]); 10] = [
    ("outcome", &["str"]), ("requested", &["bool"]), ("error", &["str", "NoneType"]), ("houses", &["int"]),
    ("new_houses", &["int"]), ("grouped_houses", &["int"]), ("invalid_houses", &["int"]),
    ("new_street", &["bool"]), ("checked_at", &["str", "NoneType"]), ("duration", &["int", "float", "NoneType"]),
];
#[rustfmt::skip]
const SHAPES: [(&str, usize); 22] = [
    ("sweep", 0), ("now", 1), ("clock", 1), ("advance", 1), ("set", 2), ("sql", 1), ("start", 3), ("resume", 3),
    ("update", 3), ("pause", 2), ("stop", 2), ("refresh_catalog", 1), ("status", 1), ("overview", 0), ("limits", 0),
    ("proxy_task", 0), ("step", 2), ("drive", 4), ("run", 3), ("launch", 0), ("settle", 0), ("shutdown", 0),
];

type Dict = IndexMap<String, PyValue>;

fn fail(class: &str, text: &str) -> String {
    format!("{class}: harness: {text}")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn kwargs_of(op: &str) -> &'static [&'static str] {
    match op {
        "start" => &["delay_seconds", "period_seconds", "use_proxy", "restart"],
        _ => &["delay_seconds", "period_seconds", "use_proxy"],
    }
}

// ---------- the checks of the Python twin, with its texts ----------

fn check_str<'a>(value: &'a PyValue, what: &str) -> Result<&'a str, String> {
    match value {
        PyValue::Str(s) => Ok(s),
        _ => Err(fail("TypeError", &format!("{what} must be a str"))),
    }
}

fn check_number(value: &PyValue, what: &str) -> Result<f64, String> {
    match value {
        PyValue::Int(PyInt::Small(i)) => Ok(*i as f64),
        PyValue::Int(PyInt::Big(text)) => Ok(text.parse().unwrap_or(f64::INFINITY)),
        PyValue::Float(x) => Ok(*x),
        _ => Err(fail("TypeError", &format!("{what} must be a number"))),
    }
}

fn check_bool(value: &PyValue, what: &str) -> Result<bool, String> {
    match value {
        PyValue::Bool(b) => Ok(*b),
        _ => Err(fail("TypeError", &format!("{what} must be a bool"))),
    }
}

fn check_int(value: &PyValue, what: &str) -> Result<i64, String> {
    match value {
        PyValue::Int(PyInt::Small(i)) => Ok(*i),
        _ => Err(fail(
            "TypeError",
            &format!("{what} must be an int of 64 bits"),
        )),
    }
}

fn check_list<'a>(value: &'a PyValue, what: &str) -> Result<&'a [PyValue], String> {
    match value {
        PyValue::List(items) => Ok(items),
        _ => Err(fail("TypeError", &format!("{what} must be a list"))),
    }
}

fn check_dict<'a>(value: &'a PyValue, what: &str) -> Result<&'a Dict, String> {
    match value {
        PyValue::Dict(items) => Ok(items),
        _ => Err(fail("TypeError", &format!("{what} must be a dict"))),
    }
}

fn aware(value: &PyValue) -> Result<Moment, String> {
    let text = check_str(value, "now")?;
    match py_datetime::fromisoformat(text) {
        Some((local, Some(0))) => Ok(Moment {
            local,
            offset: Some(0),
        }),
        _ => Err(fail("ValueError", "now must be an ISO time at UTC")),
    }
}

fn check_strs(value: &PyValue, what: &str) -> Result<(), String> {
    for item in check_list(value, what)? {
        check_str(item, &format!("{what} item"))?;
    }
    Ok(())
}

fn per_source(
    value: &PyValue,
    what: &str,
    check: impl Fn(&PyValue, &str) -> Result<(), String>,
) -> Result<(), String> {
    for item in check_dict(value, what)?.values() {
        check(item, &format!("{what} value"))?;
    }
    Ok(())
}

fn check_membership(value: &PyValue, what: &str) -> Result<(), String> {
    if *value == PyValue::Null {
        return Ok(());
    }
    let value = check_dict(value, what)?;
    if value.keys().any(|k| k != "revision" && k != "keys") {
        return Err(fail("TypeError", &format!("{what} has an unknown key")));
    }
    if let Some(revision) = value.get("revision").filter(|v| **v != PyValue::Null) {
        check_int(revision, "revision")?;
    }
    if let Some(keys) = value.get("keys").filter(|v| **v != PyValue::Null) {
        for key in check_list(keys, "keys")? {
            match key {
                PyValue::List(pair) if pair.len() == 2 => {
                    check_str(&pair[0], "settlement")?;
                    check_str(&pair[1], "street")?;
                }
                _ => return Err(fail("TypeError", "a catalogue key must be a pair")),
            }
        }
    }
    Ok(())
}

fn check_error(value: &PyValue, what: &str) -> Result<(), String> {
    match value {
        PyValue::List(items)
            if items.len() == 2
                && matches!(&items[0], PyValue::Str(c) if RAISE.contains(&c.as_str())) =>
        {
            check_str(&items[1], what).map(drop)
        }
        _ => Err(fail("TypeError", &format!("{what} must be [class, text]"))),
    }
}

fn check_source(value: &PyValue) -> Result<(), String> {
    let value = check_dict(value, "source")?;
    let exact =
        value.len() == SOURCE_FIELDS.len() && SOURCE_FIELDS.iter().all(|f| value.contains_key(*f));
    if !exact {
        return Err(fail(
            "TypeError",
            "a source needs exactly id, name, region, enabled, adapter",
        ));
    }
    for name in ["id", "name", "region", "adapter"] {
        check_str(&value[name], name)?;
    }
    check_bool(&value["enabled"], "enabled").map(drop)
}

fn check_manager(key: &str, value: &PyValue) -> Result<(), String> {
    if !MANAGER.contains(&key) {
        return Err(fail("TypeError", "unknown manager field"));
    }
    match key {
        "supported" if *value == PyValue::Null => Ok(()),
        "supported" | "regional" | "group_controls" => check_strs(value, key),
        "unsupported_reason" | "catalog_collection" => {
            if *value == PyValue::Null {
                return Ok(());
            }
            check_dict(value, key)?;
            if key == "unsupported_reason" {
                per_source(value, key, |item, what| match item {
                    PyValue::Null => Ok(()),
                    _ => check_str(item, what).map(drop),
                })?;
            }
            Ok(())
        }
        "request_catalog_error" => per_source(value, key, check_error),
        "stopping" | "backfill_pending" => check_bool(value, key).map(drop),
        "using_proxy" => per_source(value, key, |item, what| check_bool(item, what).map(drop)),
        "paused_for" => per_source(value, key, |item, what| check_number(item, what).map(drop)),
        "pause_errors" => per_source(value, key, |item, what| check_str(item, what).map(drop)),
        "membership" => per_source(value, key, check_membership),
        "active_streets" => {
            for item in check_list(value, key)? {
                match item {
                    PyValue::List(parts) if parts.len() == 3 => check_strs(item, key)?,
                    _ => {
                        let text = "an active street must be [source_id, settlement, street]";
                        return Err(fail("TypeError", text));
                    }
                }
            }
            Ok(())
        }
        "sources" => {
            for item in check_list(value, key)? {
                check_source(item)?;
            }
            Ok(())
        }
        _ => {
            for (name, item) in check_dict(value, key)? {
                if name == "street_sweep_enabled" {
                    check_bool(item, name)?;
                } else if SETTINGS.contains(&name.as_str()) {
                    check_number(item, name)?;
                } else {
                    return Err(fail("TypeError", "unknown setting"));
                }
            }
            Ok(())
        }
    }
}

fn check_responses(value: &PyValue) -> Result<(), String> {
    for response in check_list(value, "responses")? {
        let response = check_dict(response, "response")?;
        let known = response
            .keys()
            .all(|k| ["sql", "set", "raise", "result"].contains(&k.as_str()));
        if !known || (response.contains_key("raise") && response.contains_key("result")) {
            return Err(fail("TypeError", "malformed response"));
        }
        check_strs(
            response.get("sql").unwrap_or(&PyValue::List(Vec::new())),
            "sql",
        )?;
        let empty = PyValue::Dict(Dict::new());
        for (key, item) in check_dict(response.get("set").unwrap_or(&empty), "set")? {
            check_manager(key, item)?;
        }
        if let Some(class) = response.get("raise")
            && !matches!(class, PyValue::Str(c) if RAISE.contains(&c.as_str()))
        {
            return Err(fail("TypeError", "unknown exception class"));
        }
        for (key, item) in check_dict(response.get("result").unwrap_or(&empty), "result")? {
            let allowed = RESULT
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, types)| *types);
            let small = !matches!(item, PyValue::Int(PyInt::Big(_)));
            if !allowed.is_some_and(|types| types.contains(&item.type_name()) && small) {
                return Err(fail("TypeError", "malformed result field"));
            }
        }
    }
    Ok(())
}

fn check(steps: &PyValue) -> Result<&[PyValue], String> {
    let steps = check_list(steps, "steps")?;
    for (index, step) in steps.iter().enumerate() {
        let items = match step {
            PyValue::List(items) => items.as_slice(),
            _ => &[],
        };
        let op = match items.first() {
            Some(PyValue::Str(op)) => op.as_str(),
            _ => "",
        };
        let shape = SHAPES.iter().find(|(name, _)| *name == op);
        if !shape.is_some_and(|(_, count)| items.len() == count + 1) {
            return Err(fail("TypeError", "malformed step"));
        }
        if index == 0 && op != "sweep" {
            return Err(fail("TypeError", "the first step must be sweep"));
        }
        let args = &items[1..];
        match op {
            "now" => aware(&args[0]).map(drop)?,
            "clock" | "advance" => check_number(&args[0], op).map(drop)?,
            "set" => check_manager(check_str(&args[0], "key")?, &args[1])?,
            "sql" => check_str(&args[0], "statement").map(drop)?,
            "start" | "resume" | "update" => {
                check_str(&args[0], "source_id")?;
                check_str(&args[1], "mode")?;
                let names = kwargs_of(op);
                if check_dict(&args[2], "kwargs")?
                    .keys()
                    .any(|k| !names.contains(&k.as_str()))
                {
                    return Err(fail("TypeError", "unknown keyword argument"));
                }
            }
            "pause" | "stop" => {
                check_str(&args[0], "source_id")?;
                check_str(&args[1], "mode")?;
            }
            "refresh_catalog" | "status" => check_str(&args[0], "source_id").map(drop)?,
            "step" => {
                check_str(&args[0], "source_id")?;
                check_responses(&args[1])?;
            }
            "drive" => {
                check_str(&args[0], "source_id")?;
                check_int(&args[1], "limit")?;
                check_responses(&args[2])?;
                check_strs(&args[3], "actions")?;
            }
            "run" => {
                check_str(&args[0], "source_id")?;
                if check_int(&args[1], "sleeps")? < 1 {
                    return Err(fail("ValueError", "sleeps must be at least 1"));
                }
                check_responses(&args[2])?;
            }
            _ => {}
        }
    }
    Ok(steps)
}

// ---------- the database file ----------

fn hex(raw: &[u8]) -> String {
    raw.iter().map(|b| format!("{b:02x}")).collect()
}

fn cell(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(x) => to_bridge(&PyValue::Float(x)),
        ValueRef::Text(raw) => {
            std::str::from_utf8(raw).map_or_else(|_| json!(["text", hex(raw)]), |t| json!(t))
        }
        ValueRef::Blob(raw) => json!(["blob", hex(raw)]),
    }
}

fn open(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    // rusqlite's bundled SQLite turns foreign keys on; CPython's sqlite3 leaves them off.
    conn.execute_batch("PRAGMA foreign_keys=OFF")?;
    Ok(conn)
}

/// `conn.execute(sql).fetchall()` with CPython's checks, as cells.
fn rows(path: &Path, sql: &str) -> Result<Vec<Value>, PyError> {
    let conn = open(path).map_err(|e| py_sqlite::error(&e))?;
    let mut prepared = py_sqlite::prepare(&conn, sql)?;
    let mut cursor = prepared.execute(&PyValue::List(Vec::new()))?;
    let mut out = Vec::new();
    while let Some(row) = cursor.next_row()? {
        out.push(Value::Array(row.iter().map(|v| cell(v.into())).collect()));
    }
    Ok(out)
}

fn dump(path: &Path) -> Result<(Value, Value), String> {
    let broken = |e: rusqlite::Error| fail("RuntimeError", &format!("dump failed: {e}"));
    let conn = open(path).map_err(broken)?;
    let query = |sql: &str| -> rusqlite::Result<Vec<Value>> {
        let mut stmt = conn.prepare(sql)?;
        let width = stmt.column_count();
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let cells: rusqlite::Result<Vec<Value>> =
                (0..width).map(|i| row.get_ref(i).map(cell)).collect();
            out.push(Value::Array(cells?));
        }
        Ok(out)
    };
    let mut tables = Map::new();
    for name in TABLES {
        let found = format!("SELECT 1 FROM sqlite_master WHERE type='table' AND name='{name}'");
        if query(&found).map_err(broken)?.is_empty() {
            continue;
        }
        let columns = query(&format!("PRAGMA table_info(\"{name}\")")).map_err(broken)?;
        let order: Vec<String> = (1..=columns.len()).map(|i| i.to_string()).collect();
        let sql = format!("SELECT * FROM \"{name}\" ORDER BY {}", order.join(","));
        tables.insert(name.into(), Value::Array(query(&sql).map_err(broken)?));
    }
    let schema = query(SCHEMA).map_err(broken)?;
    Ok((Value::Array(schema), Value::Object(tables)))
}

fn seed(path: &Path, setup: Option<&PyValue>) -> Result<(), String> {
    let setup: Vec<&str> = match setup {
        None => Vec::new(),
        Some(PyValue::List(items)) if items.iter().all(|i| matches!(i, PyValue::Str(_))) => items
            .iter()
            .filter_map(|i| {
                if let PyValue::Str(s) = i {
                    Some(s.as_str())
                } else {
                    None
                }
            })
            .collect(),
        Some(_) => return Err(fail("TypeError", "setup must be a list of str")),
    };
    let schemas: Map<String, Value> = serde_json::from_str(SCHEMAS).unwrap_or_default();
    let mut statements = Vec::new();
    for item in setup {
        match schemas.get(item).and_then(Value::as_array) {
            Some(list) => statements.extend(list.iter().filter_map(Value::as_str)),
            None => statements.push(item),
        }
    }
    let failed = |_| fail("ValueError", "setup failed");
    let conn = open(path).map_err(failed)?;
    for sql in statements {
        let run = || -> rusqlite::Result<()> {
            let mut stmt = conn.prepare(sql)?;
            let mut rows = stmt.query([])?;
            while rows.next()?.is_some() {}
            Ok(())
        };
        run().map_err(failed)?;
    }
    Ok(())
}

// ---------- the fake manager ----------

fn naive_ts(at: Moment) -> jiff::Timestamp {
    jiff::Timestamp::from_microsecond(at.local.unix_us()).unwrap_or(jiff::Timestamp::MAX)
}

struct Clocks {
    wall: Moment,
    mono: f64,
}

impl Clocks {
    /// Both clocks forward (`timedelta(seconds=x)` of an int or a float on the wall clock).
    fn advance(&mut self, seconds: &PyValue) -> Result<(), PyError> {
        let wall = match seconds {
            PyValue::Int(PyInt::Small(i)) => {
                let us = i64::try_from(int_delta_us(*i)?).map_err(|_| out_of_range())?;
                self.wall.local.checked_add(us)
            }
            other => {
                let x = number(other);
                let us = i64::try_from(timedelta_us(x)?).map_err(|_| out_of_range())?;
                self.wall.local.checked_add(us)
            }
        };
        self.mono += number(seconds);
        self.wall.local = wall.ok_or_else(out_of_range)?;
        Ok(())
    }
}

fn out_of_range() -> PyError {
    PyError::new("OverflowError", py_datetime::OUT_OF_RANGE)
}

fn number(value: &PyValue) -> f64 {
    match value {
        PyValue::Int(PyInt::Small(i)) => *i as f64,
        PyValue::Int(PyInt::Big(text)) => text.parse().unwrap_or(f64::INFINITY),
        PyValue::Float(x) => *x,
        _ => 0.0,
    }
}

fn strs(value: &PyValue) -> Vec<String> {
    match value {
        PyValue::List(items) => items
            .iter()
            .filter_map(|i| {
                if let PyValue::Str(s) = i {
                    Some(s.clone())
                } else {
                    None
                }
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn opt_str(value: Option<&PyValue>) -> Option<String> {
    match value {
        Some(PyValue::Str(s)) => Some(s.clone()),
        _ => None,
    }
}

fn class(name: &str) -> &'static str {
    RAISE
        .into_iter()
        .find(|c| *c == name)
        .unwrap_or("RuntimeError")
}

#[derive(Default)]
struct State {
    values: Dict,
    sources: Vec<SweepSource>,
    settings: SweepSettings,
}

impl State {
    fn get(&self, key: &str) -> &PyValue {
        static NULL: PyValue = PyValue::Null;
        self.values.get(key).unwrap_or(&NULL)
    }
    fn lookup(&self, key: &str, id: &str) -> Option<&PyValue> {
        self.get(key).get(id)
    }
}

/// While a "run" step runs: the sleeps so far and how many end it.
struct Sleeps {
    durations: Vec<f64>,
    limit: usize,
}

struct Fake {
    path: PathBuf,
    clocks: Arc<Mutex<Clocks>>,
    state: Mutex<State>,
    calls: Mutex<Vec<Value>>,
    responses: Mutex<VecDeque<PyValue>>,
}

impl Fake {
    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn apply(&self, key: &str, value: &PyValue) {
        let mut state = self.state();
        state.values.insert(key.to_string(), value.clone());
        if key == "sources" {
            let field = |item: &PyValue, name: &str| opt_str(item.get(name)).unwrap_or_default();
            state.sources = match value {
                PyValue::List(items) => items
                    .iter()
                    .map(|item| SweepSource {
                        id: field(item, "id"),
                        name: field(item, "name"),
                        region: field(item, "region"),
                        enabled: item.get("enabled") == Some(&PyValue::Bool(true)),
                        adapter: field(item, "adapter"),
                    })
                    .collect(),
                _ => Vec::new(),
            };
        } else if key == "settings" {
            let n = |name: &str| value.get(name).map(number);
            state.settings = SweepSettings {
                address_min_delay: n("address_min_delay"),
                street_sweep_min_delay: n("street_sweep_min_delay"),
                street_sweep_default_delay: n("street_sweep_default_delay"),
                street_sweep_enabled: value.get("street_sweep_enabled").map(PyValue::truthy),
                street_sweep_startup_delay: n("street_sweep_startup_delay"),
                poll_timeout: n("poll_timeout"),
            };
        }
    }

    fn call(&self, value: Value) {
        lock(&self.calls).push(value);
    }

    fn wall(&self) -> Moment {
        lock(&self.clocks).wall
    }
}

impl SweepManager for Fake {
    fn sources(&self) -> Vec<SweepSource> {
        self.state().sources.clone()
    }
    fn settings(&self) -> SweepSettings {
        self.state().settings.clone()
    }
    fn supported(&self, source_id: &str) -> bool {
        match self.state().get("supported") {
            supported @ PyValue::List(_) => strs(supported).iter().any(|s| s == source_id),
            _ => true,
        }
    }
    fn unsupported_reason(&self, source_id: &str) -> Option<String> {
        opt_str(self.state().lookup("unsupported_reason", source_id))
    }
    fn regional(&self, source_id: &str) -> bool {
        strs(self.state().get("regional"))
            .iter()
            .any(|s| s == source_id)
    }
    fn request_catalog(&self, source_id: &str) -> Result<(), PyError> {
        self.call(json!(["request_catalog", source_id]));
        match self.state().lookup("request_catalog_error", source_id) {
            Some(PyValue::List(error)) => {
                let name = opt_str(error.first()).unwrap_or_default();
                Err(PyError::new(
                    class(&name),
                    opt_str(error.get(1)).unwrap_or_default(),
                ))
            }
            _ => Ok(()),
        }
    }
    fn catalog_collection(&self, source_id: &str) -> Option<PyValue> {
        self.state()
            .lookup("catalog_collection", source_id)
            .cloned()
    }
    fn stopping(&self) -> bool {
        self.state().get("stopping").truthy()
    }
    fn using_proxy(&self, source_id: &str) -> bool {
        self.state()
            .lookup("using_proxy", source_id)
            .is_some_and(PyValue::truthy)
    }
    fn provider_pause(&self, source_id: &str) -> ProviderPause {
        let remaining = self.paused_for(source_id);
        let resume_at = (remaining > 0.0)
            .then(|| self.wall().plus(remaining).and_then(Moment::iso).ok())
            .flatten();
        ProviderPause {
            paused: remaining > 0.0,
            paused_for_seconds: round(remaining, 1),
            resume_at,
            last_error: opt_str(self.state().lookup("pause_errors", source_id)),
        }
    }
    fn paused_for(&self, source_id: &str) -> f64 {
        self.state()
            .lookup("paused_for", source_id)
            .map_or(0.0, number)
    }
    fn catalog_membership(&self, source_id: &str) -> Result<Option<Membership>, PyError> {
        let state = self.state();
        let Some(PyValue::Dict(value)) = state.lookup("membership", source_id) else {
            return Ok(None);
        };
        let revision = match value.get("revision") {
            Some(PyValue::Int(PyInt::Small(r))) => Some(*r),
            _ => None,
        };
        let keys = match value.get("keys") {
            Some(PyValue::List(items)) => Some(
                items
                    .iter()
                    .map(|pair| {
                        let part = |i: usize| opt_str(pair.get_index(i)).unwrap_or_default();
                        (part(0), part(1))
                    })
                    .collect(),
            ),
            _ => None,
        };
        Ok(Some(Membership { revision, keys }))
    }
    fn active_street(&self, source_id: &str, settlement: &str, street: &str) -> bool {
        let wanted = [source_id, settlement, street];
        match self.state().get("active_streets") {
            PyValue::List(items) => items.iter().any(|item| strs(item) == wanted),
            _ => false,
        }
    }
    fn backfill_pending(&self) -> bool {
        self.state().get("backfill_pending").truthy()
    }
    fn monotonic(&self) -> f64 {
        lock(&self.clocks).mono
    }
    fn sleep(&self, _seconds: f64) -> SleepFuture {
        Box::pin(tokio::task::yield_now())
    }
    async fn sweep_street<'a>(
        &'a self,
        request: StreetRequest<'a>,
    ) -> Result<StreetResult, PyError> {
        self.call(json!([
            "sweep_street",
            request.source_id,
            request.settlement,
            request.street,
            request.allow_proxy,
            request.reset_proxy_session,
            request.purpose
        ]));
        let response = lock(&self.responses)
            .pop_front()
            .unwrap_or(PyValue::Dict(Dict::new()));
        if let Some(PyValue::List(statements)) = response.get("sql") {
            let conn = open(&self.path).map_err(|e| py_sqlite::error(&e))?;
            for statement in statements {
                if let PyValue::Str(sql) = statement {
                    let mut prepared = py_sqlite::prepare(&conn, sql)?;
                    let mut cursor = prepared.execute(&PyValue::List(Vec::new()))?;
                    while cursor.next_row()?.is_some() {}
                }
            }
        }
        if let Some(PyValue::Dict(set)) = response.get("set") {
            for (key, value) in set {
                self.apply(key, value);
            }
        }
        let mut result = StreetResult {
            outcome: String::new(),
            requested: false,
            error: None,
            houses: 0,
            new_houses: 0,
            grouped_houses: 0,
            new_street: false,
            duration: Some(0.0),
        };
        let done = |outcome: &str, mut result: StreetResult| {
            result.outcome = outcome.to_string();
            Ok(result)
        };
        if self.stopping() {
            return done("stopping", result);
        }
        let source = self
            .sources()
            .into_iter()
            .find(|s| s.id == request.source_id);
        let Some(source) = source else {
            return Err(PyError::new(
                "KeyError",
                PyValue::Str(request.source_id.into()).repr(),
            ));
        };
        if !source.enabled {
            result.error = Some("Опитування джерела вимкнено".into());
            return done("source_disabled", result);
        }
        if self.paused_for(request.source_id) > 0.0 {
            return done("provider_paused", result);
        }
        if !(request.eligible)()? {
            return done("skipped", result);
        }
        if !request.allow_proxy
            && !request.reset_proxy_session
            && self.using_proxy(request.source_id)
        {
            return done("proxy_session", result);
        }
        if let Some(PyValue::Str(name)) = response.get("raise") {
            return Err(PyError::new(class(name), "provider"));
        }
        result.outcome = "ok".into();
        result.requested = true;
        if let Some(PyValue::Dict(fields)) = response.get("result") {
            for (key, value) in fields {
                let int = |v: &PyValue| match v {
                    PyValue::Int(PyInt::Small(i)) => *i,
                    _ => 0,
                };
                match key.as_str() {
                    "outcome" => result.outcome = opt_str(Some(value)).unwrap_or_default(),
                    "requested" => result.requested = value.truthy(),
                    "error" => result.error = opt_str(Some(value)),
                    "houses" => result.houses = int(value),
                    "new_houses" => result.new_houses = int(value),
                    "grouped_houses" => result.grouped_houses = int(value),
                    "new_street" => result.new_street = value.truthy(),
                    "duration" => {
                        result.duration = matches!(value, PyValue::Int(_) | PyValue::Float(_))
                            .then(|| number(value));
                    }
                    _ => {}
                }
            }
        }
        Ok(result)
    }
    fn group_capture_controls(&self) {
        self.call(json!(["group", "capture_controls"]));
    }
    fn group_controls_mode(&self, mode: &str) -> bool {
        strs(self.state().get("group_controls"))
            .iter()
            .any(|m| m == mode)
    }
    fn group_status(&self) -> PyValue {
        let controls = strs(self.state().get("group_controls"));
        let list = PyValue::List(controls.into_iter().map(PyValue::Str).collect());
        PyValue::Dict([("controls".to_string(), list)].into_iter().collect())
    }
    async fn group_wake(&self) {
        self.call(json!(["group", "wake"]));
    }
    async fn group_launch(&self) {
        self.call(json!(["group", "launch"]));
    }
    async fn group_shutdown(&self) {
        self.call(json!(["group", "shutdown"]));
    }
}

// ---------- the script ----------

/// The temporary folder of a script.
fn temp_root() -> Result<PathBuf, String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let stamp = jiff::Timestamp::now().as_nanosecond();
    let n = NEXT.fetch_add(1, Ordering::SeqCst);
    let root = std::env::temp_dir().join(format!(
        "street-sweep-twin-{}-{stamp}-{n}",
        std::process::id()
    ));
    std::fs::create_dir(&root).map_err(|e| fail("OSError", &e.to_string()))?;
    Ok(root)
}

pub fn script(case: &Value) -> Result<Value, String> {
    let case = from_bridge(case).map_err(|_| fail("TypeError", CASE_TEXT))?;
    let map = match &case {
        PyValue::Dict(map) if map.keys().all(|k| CASE.contains(&k.as_str())) => map,
        _ => return Err(fail("TypeError", CASE_TEXT)),
    };
    let empty_list = PyValue::List(Vec::new());
    let empty_dict = PyValue::Dict(Dict::new());
    let steps = check(map.get("steps").unwrap_or(&empty_list))?;
    for item in check_list(map.get("sources").unwrap_or(&empty_list), "sources")? {
        check_source(item)?;
    }
    for (key, value) in check_dict(map.get("manager").unwrap_or(&empty_dict), "manager")? {
        check_manager(key, value)?;
    }
    check_manager("settings", map.get("settings").unwrap_or(&empty_dict))?;
    let now = aware(map.get("now").unwrap_or(&PyValue::Str(DEFAULT_NOW.into())))?;
    let mono = check_number(map.get("clock").unwrap_or(&PyValue::Float(1000.0)), "clock")?;
    let root = temp_root()?;
    let result = run(
        &root.join("sweep.db"),
        map,
        steps,
        Clocks { wall: now, mono },
    );
    let _ = std::fs::remove_dir_all(&root);
    result
}

fn py_error(e: &PyError) -> String {
    format!("{}: {}", e.class, e.message)
}

fn run(path: &Path, case: &Dict, steps: &[PyValue], clocks: Clocks) -> Result<Value, String> {
    seed(path, case.get("setup"))?;
    let db = Arc::new(Database::open(path, DEFAULT_SOURCE).map_err(|e| py_error(&e))?);
    let fake = Arc::new(Fake {
        path: path.to_path_buf(),
        clocks: Arc::new(Mutex::new(clocks)),
        state: Mutex::new(State::default()),
        calls: Mutex::new(Vec::new()),
        responses: Mutex::new(VecDeque::new()),
    });
    let defaults = [
        ("supported", PyValue::Null),
        ("unsupported_reason", PyValue::Null),
        ("regional", PyValue::List(Vec::new())),
        ("request_catalog_error", PyValue::Dict(Dict::new())),
        ("catalog_collection", PyValue::Null),
        ("stopping", PyValue::Bool(false)),
        ("using_proxy", PyValue::Dict(Dict::new())),
        ("paused_for", PyValue::Dict(Dict::new())),
        ("pause_errors", PyValue::Dict(Dict::new())),
        ("membership", PyValue::Dict(Dict::new())),
        ("active_streets", PyValue::List(Vec::new())),
        ("backfill_pending", PyValue::Bool(false)),
        ("group_controls", PyValue::List(Vec::new())),
    ];
    for (key, value) in defaults {
        fake.apply(key, &value);
    }
    fake.apply(
        "sources",
        case.get("sources").unwrap_or(&PyValue::List(Vec::new())),
    );
    fake.apply(
        "settings",
        case.get("settings").unwrap_or(&PyValue::Dict(Dict::new())),
    );
    if let Some(PyValue::Dict(manager)) = case.get("manager") {
        for (key, value) in manager {
            fake.apply(key, value);
        }
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|e| fail("RuntimeError", &e.to_string()))?;
    let logs = Arc::new(Mutex::new(Vec::new()));
    let results = runtime
        .block_on(Script::new(Arc::clone(&fake), Arc::clone(&db), Arc::clone(&logs)).run(steps));
    db.close();
    let (schema, tables) = dump(path)?;
    let calls = std::mem::take(&mut *lock(&fake.calls));
    let logs = std::mem::take(&mut *lock(&logs));
    Ok(
        json!({ "steps": results, "calls": calls, "logs": logs, "schema": schema, "tables": tables }),
    )
}

type Sweep = StreetSweep<Fake>;

struct Script {
    fake: Arc<Fake>,
    db: Arc<Database>,
    logs: Arc<Mutex<Vec<Value>>>,
    sweep: Option<Arc<Sweep>>,
    holder: Arc<Mutex<Weak<Sweep>>>,
    sleeps: Arc<Mutex<Option<Sleeps>>>,
    parked: Arc<AtomicUsize>,
    tokens: Arc<AtomicU64>,
}

impl Script {
    fn new(fake: Arc<Fake>, db: Arc<Database>, logs: Arc<Mutex<Vec<Value>>>) -> Script {
        Script {
            fake,
            db,
            logs,
            sweep: None,
            holder: Arc::new(Mutex::new(Weak::new())),
            sleeps: Arc::new(Mutex::new(None)),
            parked: Arc::new(AtomicUsize::new(0)),
            tokens: Arc::new(AtomicU64::new(1)),
        }
    }

    async fn run(mut self, steps: &[PyValue]) -> Vec<Value> {
        let mut results = Vec::new();
        for step in steps {
            let items = match step {
                PyValue::List(items) => items.as_slice(),
                _ => &[],
            };
            let op = opt_str(items.first()).unwrap_or_default();
            results.push(match self.step(&op, &items[1..]).await {
                Ok(value) => json!({ "ok": to_bridge(&value) }),
                Err(e) => json!({ "error": [e.class, e.message] }),
            });
        }
        if let Some(sweep) = &self.sweep
            && !sweep.runner_sources(false).is_empty()
        {
            sweep.shutdown().await;
        }
        results
    }

    fn options(&self) -> Options {
        let clocks = Arc::clone(&self.fake.clocks);
        let mono = Arc::clone(&clocks);
        let wall: Clock = Arc::new(move || naive_ts(lock(&clocks).wall));
        let (sleeps, holder, parked) = (
            Arc::clone(&self.sleeps),
            Arc::clone(&self.holder),
            Arc::clone(&self.parked),
        );
        let fake = Arc::clone(&self.fake);
        let sleep = Arc::new(move |seconds: f64| -> SleepFuture {
            let (sleeps, holder, parked, fake) = (
                Arc::clone(&sleeps),
                Arc::clone(&holder),
                Arc::clone(&parked),
                Arc::clone(&fake),
            );
            Box::pin(async move {
                let running = lock(&sleeps).is_some();
                if !running {
                    struct Parked(Arc<AtomicUsize>);
                    impl Drop for Parked {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                    parked.fetch_add(1, Ordering::SeqCst);
                    let _parked = Parked(parked);
                    std::future::pending::<()>().await;
                }
                let ended = {
                    let mut guard = lock(&sleeps);
                    let Some(sleeps) = guard.as_mut() else { return };
                    sleeps.durations.push(seconds);
                    let _ = lock(&fake.clocks).advance(&PyValue::Float(seconds));
                    sleeps.durations.len() >= sleeps.limit
                };
                if ended && let Some(sweep) = lock(&holder).upgrade() {
                    sweep.set_closing(true);
                }
            })
        });
        let tokens = Arc::clone(&self.tokens);
        let logs = Arc::clone(&self.logs);
        Options {
            clock: Some(Arc::new(move || lock(&mono).mono)),
            sleep: Some(sleep),
            now: Some(Arc::clone(&wall)),
            utcnow: Some(wall),
            tokens: Some(Arc::new(move || {
                format!("{:032x}", tokens.fetch_add(1, Ordering::SeqCst))
            })),
            log: Some(Arc::new(move |level: Level, message: &str| {
                lock(&logs).push(json!([level.name(), message]));
            })),
        }
    }

    fn sweep(&self, attribute: &str) -> Result<Arc<Sweep>, PyError> {
        self.sweep.clone().ok_or_else(|| {
            PyError::new(
                "AttributeError",
                format!("'NoneType' object has no attribute '{attribute}'"),
            )
        })
    }

    async fn step(&mut self, op: &str, args: &[PyValue]) -> Result<PyValue, PyError> {
        let text = |i: usize| opt_str(args.get(i)).unwrap_or_default();
        match op {
            "sweep" => {
                let sweep =
                    StreetSweep::new(Arc::clone(&self.fake), Arc::clone(&self.db), self.options())?;
                *lock(&self.holder) = Arc::downgrade(&sweep);
                self.sweep = Some(sweep);
                Ok(PyValue::Null)
            }
            "now" => {
                let at = aware(&args[0]).map_err(|e| PyError::new("ValueError", e))?;
                lock(&self.fake.clocks).wall = at;
                Ok(PyValue::Null)
            }
            "clock" => {
                lock(&self.fake.clocks).mono = number(&args[0]);
                Ok(PyValue::Null)
            }
            "advance" => lock(&self.fake.clocks)
                .advance(&args[0])
                .map(|()| PyValue::Null),
            "set" => {
                self.fake.apply(&text(0), &args[1]);
                Ok(PyValue::Null)
            }
            "sql" => {
                let found = rows(&self.fake.path, &text(0))?;
                Ok(from_bridge(&Value::Array(found)).unwrap_or(PyValue::Null))
            }
            "start" | "resume" | "update" => {
                let sweep = self.sweep(op)?;
                let kwargs = match &args[2] {
                    PyValue::Dict(map) => map.clone(),
                    _ => Dict::new(),
                };
                let arg = |name: &str| kwargs.get(name).cloned().unwrap_or(PyValue::Null);
                let patch = Patch {
                    delay_seconds: arg("delay_seconds"),
                    period_seconds: arg("period_seconds"),
                    use_proxy: arg("use_proxy"),
                };
                let (source, mode) = (text(0), text(1));
                match op {
                    "start" => {
                        let restart = kwargs
                            .get("restart")
                            .cloned()
                            .unwrap_or(PyValue::Bool(false));
                        sweep.start(&source, &mode, &patch, &restart).await
                    }
                    "resume" => sweep.resume(&source, &mode, &patch).await,
                    _ => sweep.update_settings(&source, &mode, &patch).await,
                }
            }
            "pause" => self.sweep(op)?.pause(&text(0), &text(1)).await,
            "stop" => self.sweep(op)?.stop(&text(0), &text(1)).await,
            "refresh_catalog" => self.sweep(op)?.refresh_catalog(&text(0)).await,
            "status" => self.sweep("source_status")?.source_status(&text(0)),
            "overview" => self.sweep(op)?.overview(),
            "limits" => Ok(self.sweep(op)?.limits()),
            "proxy_task" => Ok(self
                .sweep(op)?
                .proxy_task()?
                .map_or(PyValue::Null, |t| t.to_py())),
            "step" => {
                let sweep = self.sweep(op)?;
                *lock(&self.fake.responses) = responses(&args[1]);
                Ok(sweep
                    .step(&text(0))
                    .await?
                    .map_or(PyValue::Null, |d| d.to_py()))
            }
            "drive" => {
                let sweep = self.sweep("step")?;
                *lock(&self.fake.responses) = responses(&args[2]);
                let stop = strs(&args[3]);
                let mut decisions = Vec::new();
                for _ in 0..number(&args[1]).max(0.0) as i64 {
                    let decision = sweep.step(&text(0)).await?;
                    decisions.push(decision.as_ref().map_or(PyValue::Null, |d| d.to_py()));
                    let Some(decision) = decision else { break };
                    let action = decision
                        .to_py()
                        .get("action")
                        .and_then(|a| opt_str(Some(a)));
                    if action.is_some_and(|a| stop.contains(&a)) {
                        break;
                    }
                    if decision.seconds() != 0.0 {
                        lock(&self.fake.clocks).advance(&PyValue::Float(decision.seconds()))?;
                    }
                }
                Ok(PyValue::List(decisions))
            }
            "run" => {
                let sweep = self.sweep("_run")?;
                *lock(&self.fake.responses) = responses(&args[2]);
                let limit = usize::try_from(number(&args[1]) as i64).unwrap_or(1);
                *lock(&self.sleeps) = Some(Sleeps {
                    durations: Vec::new(),
                    limit,
                });
                let ran = sweep.run(&text(0), None).await;
                let durations = lock(&self.sleeps)
                    .take()
                    .map(|s| s.durations)
                    .unwrap_or_default();
                sweep.set_closing(false);
                ran.map(|()| PyValue::List(durations.into_iter().map(PyValue::Float).collect()))
            }
            "launch" => self.sweep(op)?.launch().await.map(|()| PyValue::Null),
            "settle" => {
                let sweep = self.sweep("_runners")?;
                let mut settled = false;
                for _ in 0..2000 {
                    let alive = sweep.runner_sources(true).len();
                    if self.parked.load(Ordering::SeqCst) >= alive {
                        settled = true;
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
                if !settled {
                    return Err(PyError::new(
                        "RuntimeError",
                        "harness: the runners did not settle",
                    ));
                }
                let runners = sweep
                    .runner_sources(true)
                    .into_iter()
                    .map(PyValue::Str)
                    .collect();
                let phases: Dict = sweep
                    .phases_by_source()
                    .into_iter()
                    .map(|(source, phases)| {
                        let phases = phases
                            .into_iter()
                            .map(|(m, p)| (m, PyValue::Str(p)))
                            .collect();
                        (source, PyValue::Dict(phases))
                    })
                    .collect();
                let value = [
                    ("runners".to_string(), PyValue::List(runners)),
                    ("phases".to_string(), PyValue::Dict(phases)),
                ];
                Ok(PyValue::Dict(value.into_iter().collect()))
            }
            _ => {
                self.sweep(op)?.shutdown().await;
                Ok(PyValue::Null)
            }
        }
    }
}

fn responses(value: &PyValue) -> VecDeque<PyValue> {
    match value {
        PyValue::List(items) => items.iter().cloned().collect(),
        _ => VecDeque::new(),
    }
}

/// A key of a dict: `PyValue::get` reads dict keys; lists are read by position here.
trait Index {
    fn get_index(&self, i: usize) -> Option<&PyValue>;
}

impl Index for PyValue {
    fn get_index(&self, i: usize) -> Option<&PyValue> {
        match self {
            PyValue::List(items) => items.get(i),
            _ => None,
        }
    }
}
