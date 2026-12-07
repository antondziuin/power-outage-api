//! Rust twin of record-env/street_sweep_coordination_twin.py: the harness export `script`. Not a
//! function of the original, so it lives outside src/ (gate's size check counts only the port).
//! It runs the same steps on a fresh database file built from SQL statements, with the clock and
//! the tokens replaced the same way, and describes the result the same way: each step's value or
//! `[class, text]`, the schema rows of the coordination tables and their rows.

use super::api::{self, Assignment, StreetSweepCoordination};
use db_rs::port::api::{Clock, DEFAULT_SOURCE, Database};
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::Connection;
use rusqlite::types::ValueRef;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

const DEFAULT_NOW: &str = "2026-11-11T00:00:00+00:00";
const CASE: [&str; 3] = ["setup", "now", "steps"];
const CLAIM: [&str; 6] = [
    "provider",
    "mode",
    "generation",
    "pass_started_at",
    "lease_seconds",
    "valid_after",
];
const REQUIRED: [&str; 4] = ["provider", "mode", "generation", "pass_started_at"];
const TABLES: [&str; 2] = ["address_sweep_task_claims", "address_sweep_completed_tasks"];
const SCHEMA: &str = "SELECT type,name,tbl_name,sql FROM sqlite_master WHERE tbl_name LIKE 'address_sweep%' ORDER BY type,name";

fn fail(class: &str, text: &str) -> String {
    format!("{class}: harness: {text}")
}

fn str_of<'a>(value: &'a Value, what: &str) -> Result<&'a str, String> {
    value
        .as_str()
        .ok_or_else(|| fail("TypeError", &format!("{what} must be a str")))
}

fn int_of(value: &Value, what: &str) -> Result<i64, String> {
    match from_bridge(value) {
        Ok(PyValue::Int(PyInt::Small(i))) => Ok(i),
        _ => Err(fail(
            "TypeError",
            &format!("{what} must be an int of 64 bits"),
        )),
    }
}

/// A one-key `$` object other than `$dict` is a marker of another type than dict.
fn dict(value: &Value) -> Option<&Map<String, Value>> {
    match value {
        Value::Object(map)
            if !(map.len() == 1 && map.keys().all(|k| k.starts_with('$') && k != "$dict")) =>
        {
            Some(map)
        }
        _ => None,
    }
}

fn aware(value: &Value) -> Result<jiff::Timestamp, String> {
    let text = str_of(value, "now")?;
    match py_datetime::fromisoformat(text) {
        Some((local, Some(0))) => jiff::Timestamp::from_microsecond(local.unix_us()).ok(),
        _ => None,
    }
    .ok_or_else(|| fail("ValueError", "now must be an ISO time at UTC"))
}

/// `lease_seconds`: an int (converted exactly) or a float, markers included.
fn seconds(value: &Value) -> Result<f64, String> {
    match from_bridge(value) {
        Ok(PyValue::Float(x)) => Ok(x),
        Ok(PyValue::Int(PyInt::Small(i))) => Ok(i as f64),
        _ => Err(fail("TypeError", "lease_seconds must be an int of 64 bits")),
    }
}

fn kwargs<'a>(
    value: &'a Value,
    allowed: &[&str],
    required: &[&str],
) -> Result<&'a Map<String, Value>, String> {
    let map = dict(value)
        .filter(|map| map.keys().all(|k| allowed.contains(&k.as_str())))
        .ok_or_else(|| {
            fail(
                "TypeError",
                "keyword arguments must be a dict of known names",
            )
        })?;
    if required.iter().any(|k| !map.contains_key(*k)) {
        return Err(fail("TypeError", "a required keyword argument is missing"));
    }
    for key in ["provider", "mode", "pass_started_at"] {
        if let Some(value) = map.get(key) {
            str_of(value, key)?;
        }
    }
    if let Some(value) = map.get("generation") {
        int_of(value, "generation")?;
    }
    if let Some(value) = map.get("lease_seconds") {
        seconds(value)?;
    }
    if let Some(value) = map.get("valid_after").filter(|v| !v.is_null()) {
        str_of(value, "valid_after")?;
    }
    Ok(map)
}

fn check(steps: &Value) -> Result<&Vec<Value>, String> {
    let steps = steps
        .as_array()
        .ok_or_else(|| fail("TypeError", "steps must be a list"))?;
    let shapes = [
        ("open", 1),
        ("coordination", 2),
        ("now", 1),
        ("claim", 5),
        ("renew", 3),
        ("abandon", 2),
        ("release", 2),
        ("finish", 3),
        ("sql", 1),
    ];
    for step in steps {
        let items = step.as_array().map(Vec::as_slice).unwrap_or_default();
        let shape = items.first().and_then(Value::as_str).and_then(|op| {
            let found = shapes.iter().find(|(name, _)| *name == op);
            found.filter(|(_, count)| items.len() == count + 1)
        });
        let Some((op, _)) = shape else {
            return Err(fail("TypeError", "malformed step"));
        };
        let args = &items[1..];
        match *op {
            "now" => aware(&args[0]).map(drop)?,
            "claim" => {
                for (i, what) in ["name", "source_id", "settlement", "street"]
                    .iter()
                    .enumerate()
                {
                    str_of(&args[i], what)?;
                }
                kwargs(&args[4], &CLAIM, &REQUIRED).map(drop)?;
            }
            "renew" => {
                str_of(&args[0], "name")?;
                str_of(&args[1], "token")?;
                kwargs(&args[2], &["lease_seconds"], &[]).map(drop)?;
            }
            "finish" => {
                str_of(&args[0], "name")?;
                str_of(&args[1], "token")?;
                if !args[2].is_boolean() {
                    return Err(fail("TypeError", "success must be a bool"));
                }
            }
            op => {
                for (i, value) in args.iter().enumerate() {
                    str_of(value, &format!("{op} argument {i}"))?;
                }
            }
        }
    }
    Ok(steps)
}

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
fn rows(conn: &Connection, sql: &str) -> Result<Vec<Value>, PyError> {
    let mut prepared = py_sqlite::prepare(conn, sql)?;
    let mut cursor = prepared.execute(&PyValue::List(Vec::new()))?;
    let mut out = Vec::new();
    while let Some(row) = cursor.next_row()? {
        out.push(Value::Array(row.iter().map(|v| cell(v.into())).collect()));
    }
    Ok(out)
}

fn dump(path: &Path) -> Result<Value, String> {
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
    Ok(json!({ "schema": schema, "tables": tables }))
}

fn seed(path: &Path, setup: Option<&Value>) -> Result<(), String> {
    let setup = match setup {
        None => Vec::new(),
        Some(Value::Array(items)) if items.iter().all(Value::is_string) => {
            items.iter().filter_map(Value::as_str).collect()
        }
        Some(_) => return Err(fail("TypeError", "setup must be a list of str")),
    };
    let failed = |_| fail("ValueError", "setup failed");
    let conn = open(path).map_err(failed)?;
    for sql in setup {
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

fn error(e: &PyError) -> Value {
    json!({ "error": [e.class, e.message] })
}

fn key_error(name: &str) -> PyError {
    PyError::new("KeyError", py_text::repr(name))
}

struct State {
    path: PathBuf,
    clock: Arc<Mutex<jiff::Timestamp>>,
    counter: Arc<AtomicU64>,
    databases: HashMap<String, Arc<Database>>,
    coordinations: HashMap<String, StreetSweepCoordination>,
}

impl State {
    fn coordination(&self, name: &Value) -> Result<&StreetSweepCoordination, PyError> {
        let name = name.as_str().unwrap_or_default();
        self.coordinations.get(name).ok_or_else(|| key_error(name))
    }

    fn step(&mut self, op: &str, args: &[Value]) -> Result<Value, PyError> {
        let text = |i: usize| args[i].as_str().unwrap_or_default();
        match op {
            "open" => {
                let db = Database::open(&self.path, DEFAULT_SOURCE)?;
                self.databases.insert(text(0).into(), Arc::new(db));
                Ok(Value::Null)
            }
            "coordination" => {
                let db = self
                    .databases
                    .get(text(1))
                    .ok_or_else(|| key_error(text(1)))?;
                let clock = Arc::clone(&self.clock);
                let now: Clock =
                    Arc::new(move || *clock.lock().unwrap_or_else(PoisonError::into_inner));
                let counter = Arc::clone(&self.counter);
                let token =
                    Arc::new(move || format!("{:032x}", counter.fetch_add(1, Ordering::SeqCst)));
                let made = StreetSweepCoordination::with_tokens(Arc::clone(db), Some(now), token)?;
                self.coordinations.insert(text(0).into(), made);
                Ok(Value::Null)
            }
            "now" => {
                let at = aware(&args[0]).map_err(|e| PyError::new("ValueError", e))?;
                *self.clock.lock().unwrap_or_else(PoisonError::into_inner) = at;
                Ok(Value::Null)
            }
            "claim" => {
                let map = dict(&args[4]).cloned().unwrap_or_default();
                let field = |k: &str| map.get(k).and_then(Value::as_str).unwrap_or_default();
                let lease = map
                    .get("lease_seconds")
                    .map_or(Ok(api::LEASE_SECONDS), seconds);
                let assignment = Assignment {
                    provider: field("provider"),
                    mode: field("mode"),
                    generation: map
                        .get("generation")
                        .map_or(Ok(0), |g| int_of(g, "generation"))
                        .unwrap_or_default(),
                    pass_started_at: field("pass_started_at"),
                    lease_seconds: lease.unwrap_or_default(),
                    valid_after: map.get("valid_after").and_then(Value::as_str),
                };
                let claim =
                    self.coordination(&args[0])?
                        .claim(text(1), text(2), text(3), &assignment)?;
                Ok(to_bridge(&claim.to_py()))
            }
            "renew" => {
                let lease = args[2]
                    .get("lease_seconds")
                    .map_or(Ok(api::LEASE_SECONDS), seconds);
                let renewed = self
                    .coordination(&args[0])?
                    .renew(text(1), lease.unwrap_or_default())?;
                Ok(json!(renewed))
            }
            "finish" => {
                let success = args[2].as_bool().unwrap_or_default();
                Ok(json!(
                    self.coordination(&args[0])?.finish(text(1), success)?
                ))
            }
            "sql" => {
                let conn = open(&self.path).map_err(|e| py_sqlite::error(&e))?;
                Ok(Value::Array(rows(&conn, text(0))?))
            }
            "abandon" => Ok(json!(self.coordination(&args[0])?.abandon(text(1))?)),
            _ => Ok(json!(self.coordination(&args[0])?.release(text(1))?)),
        }
    }
}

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
    let map = dict(case)
        .filter(|map| map.keys().all(|k| CASE.contains(&k.as_str())))
        .ok_or_else(|| fail("TypeError", "case must be a dict of setup, now and steps"))?;
    let empty = Value::Array(Vec::new());
    let steps = check(map.get("steps").unwrap_or(&empty))?;
    let now = aware(map.get("now").unwrap_or(&json!(DEFAULT_NOW)))?;
    let root = temp_root()?;
    let result = run(root.join("coordination.db"), map.get("setup"), steps, now);
    let _ = std::fs::remove_dir_all(&root);
    result
}

fn run(
    path: PathBuf,
    setup: Option<&Value>,
    steps: &[Value],
    now: jiff::Timestamp,
) -> Result<Value, String> {
    seed(&path, setup)?;
    let mut state = State {
        path,
        clock: Arc::new(Mutex::new(now)),
        counter: Arc::new(AtomicU64::new(1)),
        databases: HashMap::new(),
        coordinations: HashMap::new(),
    };
    let mut results = Vec::new();
    for step in steps {
        let items = step.as_array().map(Vec::as_slice).unwrap_or_default();
        let op = items.first().and_then(Value::as_str).unwrap_or_default();
        results.push(match state.step(op, &items[1..]) {
            Ok(value) => json!({ "ok": value }),
            Err(e) => error(&e),
        });
    }
    state.coordinations.clear();
    for db in state.databases.values() {
        db.close();
    }
    let dumped = dump(&state.path)?;
    Ok(json!({ "steps": results, "schema": dumped["schema"], "tables": dumped["tables"] }))
}
