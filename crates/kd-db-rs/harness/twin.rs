//! The script driver the harness exports `script` of kd-db-rs and yasno-db-rs share (their
//! Python twins are `record-env/kd_db_twin.py` and `record-env/yasno_db_twin.py`, which
//! document the steps and the encoding of results). Test scaffolding, like `tests/`: it lives
//! outside `src/` and is included with `#[path]`.
//!
//! [`Run::step`] runs every step the two stores share (clock, `MAX_PUSHES`, open and close,
//! meta, subscriptions, trace, other connections, `deep`) on any [`TwinStore`], and hands the
//! rest (the push methods) to the unit's own step function.

use crate::port::api::store::{Store, fields as dict, int};
use indexmap::IndexMap;
use py_value::bridge::{deeper_than, from_bridge, to_bridge};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value as Json;
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

thread_local! {
    static TRACE: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// The deepest value a wrapper hands back to Python (playbook section 5, "Deep values").
pub const MAX_BRIDGE_DEPTH: usize = 1000;

/// A step the script cannot run: the whole script fails.
pub struct Malformed;

/// Why a step failed: a malformed step, or the store's Python exception.
pub enum Failure {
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

/// One step's result.
pub type Step = Result<PyValue, Failure>;

/// A store a script drives: opened by the twin, its shared part reached through `Deref`.
pub trait TwinStore: std::ops::Deref<Target = Store> + Sized {
    /// The constructor, with `hook` run on the tuned connection.
    fn open_hooked(
        path: &Path,
        clock: db_rs::port::api::Clock,
        hook: impl FnOnce(&Connection),
    ) -> Result<Self, PyError>;
}

/// An int step argument in SQLite's range.
pub fn id_of(value: &PyValue) -> Result<i64, Malformed> {
    match value {
        PyValue::Int(PyInt::Small(i)) => Ok(*i),
        _ => Err(Malformed),
    }
}

/// A str step argument.
pub fn key_of(value: &PyValue) -> Result<&str, Malformed> {
    match value {
        PyValue::Str(s) => Ok(s),
        _ => Err(Malformed),
    }
}

fn hex(data: &[u8]) -> PyValue {
    PyValue::Str(data.iter().map(|b| format!("{b:02x}")).collect())
}

/// A cell as the twin's dump reads it (its `text_factory` and `cell`).
fn cell(value: ValueRef<'_>) -> PyValue {
    match value {
        ValueRef::Null => PyValue::Null,
        ValueRef::Integer(i) => int(i),
        ValueRef::Real(x) => PyValue::Float(x),
        ValueRef::Text(t) => match std::str::from_utf8(t) {
            Ok(s) => PyValue::Str(s.to_string()),
            Err(_) => dict(vec![("$badtext", hex(t))]),
        },
        ValueRef::Blob(b) => dict(vec![("$hex", hex(b))]),
    }
}

fn query(conn: &Connection, sql: &str) -> Result<(Vec<String>, Vec<Vec<PyValue>>), PyError> {
    let mut statement = conn.prepare(sql).map_err(api_error)?;
    let names: Vec<String> = statement
        .column_names()
        .iter()
        .map(|n| n.to_string())
        .collect();
    let mut rows = statement.query([]).map_err(api_error)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(api_error)? {
        let cells = (0..names.len()).map(|i| row.get_ref(i).map(cell));
        out.push(cells.collect::<Result<_, _>>().map_err(api_error)?);
    }
    Ok((names, out))
}

fn api_error(e: rusqlite::Error) -> PyError {
    db_rs::port::api::sqlite_error(e)
}

fn dump(conn: &Connection) -> Result<PyValue, PyError> {
    let (_, mut master) = query(conn, "SELECT type,name,tbl_name,sql FROM sqlite_master")?;
    let key = |r: &Vec<PyValue>| (r[0].py_str(), r[1].py_str());
    master.sort_by_key(key);
    let master = PyValue::List(master.into_iter().map(PyValue::List).collect());
    let (_, names) = query(
        conn,
        "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name",
    )?;
    let mut tables = IndexMap::new();
    for name in names {
        let Some(PyValue::Str(name)) = name.first() else {
            continue;
        };
        let (columns, rows) = query(conn, &format!("SELECT * FROM \"{name}\""))?;
        let mut texts: Vec<String> = rows
            .into_iter()
            .map(|r| db_rs::port::api::dumps(&PyValue::List(r)))
            .collect();
        texts.sort();
        let columns = PyValue::List(columns.into_iter().map(PyValue::Str).collect());
        let rows = texts.iter().map(|t| db_rs::port::api::loads(t));
        let rows = PyValue::List(rows.collect::<Result<_, _>>()?);
        tables.insert(
            name.clone(),
            dict(vec![("columns", columns), ("rows", rows)]),
        );
    }
    let (_, mode) = query(conn, "PRAGMA journal_mode")?;
    let mode = mode.into_iter().next().and_then(|r| r.into_iter().next());
    Ok(dict(vec![
        ("master", master),
        ("tables", PyValue::Dict(tables)),
        ("journal_mode", mode.unwrap_or(PyValue::Null)),
    ]))
}

fn trace_statement(event: rusqlite::trace::TraceEvent<'_>) {
    if let rusqlite::trace::TraceEvent::Stmt(stmt, sql) = event {
        let text = stmt.expanded_sql().unwrap_or_else(|| sql.to_string());
        TRACE.with(|t| t.borrow_mut().push(text));
    }
}

fn set_trace(conn: &Connection, on: bool) {
    let mask = rusqlite::trace::TraceEventCodes::SQLITE_TRACE_STMT;
    let callback: fn(rusqlite::trace::TraceEvent<'_>) = trace_statement;
    conn.trace_v2(mask, on.then_some(callback));
}

fn file_path(folder: &Path, file: &PyValue) -> Result<PathBuf, Malformed> {
    let file = key_of(file)?;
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
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE;
    Connection::open_with_flags(path, flags).map_err(api_error)
}

/// `executescript` on another connection.
fn run_sql(conn: &Connection, sql: &str) -> Result<(), PyError> {
    use rusqlite::fallible_iterator::FallibleIterator;
    let mut batch = rusqlite::Batch::new(conn, sql);
    while let Some(mut statement) = batch.next().map_err(api_error)? {
        let mut rows = statement.raw_query();
        while rows.next().map_err(api_error)?.is_some() {}
    }
    Ok(())
}

/// The unit's own steps (the push methods): called for every op [`Run::step`] does not know.
pub type UnitStep<S> = fn(&mut Run<S>, &str, &[PyValue]) -> Step;

/// The script's state: its folder, clock, `MAX_PUSHES` and stores.
pub struct Run<S> {
    folder: PathBuf,
    clock: Arc<Mutex<jiff::Timestamp>>,
    max_pushes: i64,
    stores: HashMap<String, S>,
    unit: UnitStep<S>,
}

impl<S: TwinStore> Run<S> {
    /// The store a step names.
    pub fn store(&self, name: &PyValue) -> Result<&S, Malformed> {
        self.stores.get(key_of(name)?).ok_or(Malformed)
    }

    /// Run one step.
    pub fn step(&mut self, op: &str, args: &[PyValue]) -> Step {
        let rows = |items: Vec<PyValue>| PyValue::List(items);
        Ok(match (op, args) {
            ("clock", [PyValue::Str(at)]) => {
                let at: jiff::Timestamp = at.parse().map_err(|_| Malformed)?;
                *self.clock.lock().unwrap_or_else(PoisonError::into_inner) = at;
                PyValue::Null
            }
            ("max_pushes", [n]) => {
                self.max_pushes = id_of(n)?;
                for store in self.stores.values() {
                    store.set_max_pushes(self.max_pushes);
                }
                PyValue::Null
            }
            ("open" | "open_traced", [PyValue::Str(name), file]) => {
                let path = file_path(&self.folder, file)?;
                let clock = Arc::clone(&self.clock);
                let clock: db_rs::port::api::Clock =
                    Arc::new(move || *clock.lock().unwrap_or_else(PoisonError::into_inner));
                let traced = op == "open_traced";
                let store = S::open_hooked(&path, clock, |conn| {
                    if traced {
                        set_trace(conn, true);
                    }
                })?;
                store.set_max_pushes(self.max_pushes);
                self.stores.insert(name.clone(), store);
                PyValue::Null
            }
            ("close", [name]) => {
                self.store(name)?.close();
                PyValue::Null
            }
            ("meta_get", [name, key]) => {
                let value = self.store(name)?.meta_get(key_of(key)?)?;
                value.unwrap_or(PyValue::Null)
            }
            ("meta_set", [name, key, value]) => {
                self.store(name)?.meta_set(key_of(key)?, value)?;
                PyValue::Null
            }
            ("meta_del", [name, PyValue::List(keys)]) => {
                let store = self.store(name)?;
                let keys = keys.iter().map(key_of).collect::<Result<Vec<_>, _>>()?;
                store.meta_del(&keys)?;
                PyValue::Null
            }
            ("upsert_sub", [name, id, payload, label @ ..]) if label.len() <= 1 => {
                let store = self.store(name)?;
                let label = match label {
                    [PyValue::Str(s)] => s.as_str(),
                    [PyValue::Null] | [] => "",
                    _ => return Err(Failure::Malformed),
                };
                let sub = store.upsert_sub(id_of(id)?, payload, label)?;
                sub.map_or_else(|| PyValue::Dict(IndexMap::new()), |s| s.to_py())
            }
            ("get_sub", [name, id]) => {
                let sub = self.store(name)?.get_sub(id_of(id)?)?;
                sub.map_or(PyValue::Null, |s| s.to_py())
            }
            ("delete_sub", [name, id]) => PyValue::Bool(self.store(name)?.delete_sub(id_of(id)?)?),
            ("list_subs", [name]) => {
                let subs = self.store(name)?.list_subs()?;
                rows(subs.iter().map(|s| s.to_py()).collect())
            }
            ("clear_subscriptions", [name]) => {
                self.store(name)?.clear_subscriptions()?;
                PyValue::Null
            }
            ("trace", [name, PyValue::Bool(on)]) => {
                self.store(name)?.with(|conn| {
                    set_trace(conn, *on);
                    Ok(())
                })?;
                PyValue::Null
            }
            ("statements", []) => {
                let trace = TRACE.with(|t| std::mem::take(&mut *t.borrow_mut()));
                rows(trace.into_iter().map(PyValue::Str).collect())
            }
            ("sql", [file, PyValue::Str(sql)]) => {
                run_sql(&connect(&file_path(&self.folder, file)?)?, sql)?;
                PyValue::Null
            }
            ("dump", [file]) => dump(&connect(&file_path(&self.folder, file)?)?)?,
            ("exists", [file]) => PyValue::Bool(file_path(&self.folder, file)?.exists()),
            ("deep", [depth, PyValue::Str(kind), PyValue::List(inner)]) => {
                let depth = id_of(depth)?;
                if !(0..=5000).contains(&depth) || !matches!(kind.as_str(), "list" | "dict") {
                    return Err(Failure::Malformed);
                }
                let wrap = |mut value: PyValue| {
                    for _ in 0..depth {
                        value = match kind.as_str() {
                            "list" => PyValue::List(vec![value]),
                            _ => PyValue::Dict(IndexMap::from([("k".to_string(), value)])),
                        };
                    }
                    value
                };
                let mut inner = inner.clone();
                let at = match inner.first() {
                    Some(PyValue::Str(op)) if op == "meta_set" || op == "upsert_sub" => 3,
                    Some(PyValue::Str(op)) if op == "add_push" => 2,
                    _ => return Err(Failure::Malformed),
                };
                match inner.get_mut(at) {
                    Some(PyValue::Dict(push)) if at == 2 => {
                        let data = push.get("data").cloned().unwrap_or(PyValue::Null);
                        push.insert("data".to_string(), wrap(data));
                    }
                    Some(value) if at == 3 => {
                        *value = wrap(std::mem::replace(value, PyValue::Null))
                    }
                    _ => return Err(Failure::Malformed),
                }
                let Some((PyValue::Str(op), args)) = inner.split_first() else {
                    return Err(Failure::Malformed);
                };
                self.step(op, args)?;
                PyValue::Null
            }
            _ => return (self.unit)(self, op, args),
        })
    }
}

/// A fresh folder for one script.
fn folder(prefix: &str) -> Result<PathBuf, String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..100 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let name = format!("{prefix}-{}-{n}-{nanos}", std::process::id());
        let path = std::env::temp_dir().join(name);
        if std::fs::create_dir(&path).is_ok() {
            return Ok(path);
        }
    }
    Err("OSError: no temporary folder".to_string())
}

/// Harness export `script(steps)`: run `steps` on fresh stores in a new folder named
/// `<prefix>-...`, with the clock at 2026-01-01T00:00:00Z and `MAX_PUSHES` at `max_pushes`,
/// the steps a unit adds run by `unit`.
pub fn script<S: TwinStore>(
    steps: &Json,
    prefix: &str,
    max_pushes: i64,
    unit: UnitStep<S>,
) -> Result<Json, String> {
    let Json::Array(steps) = steps else {
        return Err("TypeError: steps must be a list".to_string());
    };
    let start =
        jiff::Timestamp::from_second(1_767_225_600).map_err(|e| format!("ValueError: {e}"))?;
    let mut run = Run {
        folder: folder(prefix)?,
        clock: Arc::new(Mutex::new(start)),
        max_pushes,
        stores: HashMap::new(),
        unit,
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
            results.push(match run.step(op, args) {
                Ok(value) => dict(vec![("ok", value)]),
                Err(Failure::Py(e)) => dict(vec![("error", PyValue::Str(e.to_string()))]),
                Err(Failure::Malformed) => return Err(malformed()),
            });
        }
        Ok(PyValue::List(results))
    })();
    for store in run.stores.values() {
        store.close();
    }
    run.stores.clear();
    TRACE.with(|t| t.borrow_mut().clear());
    let _ = std::fs::remove_dir_all(&run.folder);
    let out = outcome?;
    if deeper_than(&out, MAX_BRIDGE_DEPTH) {
        return Err("RecursionError: maximum recursion depth exceeded".to_string());
    }
    Ok(to_bridge(&out))
}
