//! The store core that `app/kd_db.py` and `app/yasno_db.py` share line for line: one connection
//! with a lock, the meta table (JSON values by key), the subscriptions table, and the helpers
//! their push tables use. The two originals differ only in table names, the notification-key
//! pattern `clear_subscriptions` removes, and the push columns, so each unit names its
//! [`Tables`] and writes its own push methods over [`Store::with`] and the helpers here.
//!
//! [`Store`] is the original's class over one rusqlite connection behind a mutex (the
//! original's `threading.Lock`), in autocommit mode (`isolation_level=None`): every statement
//! commits on its own. Statements are run like CPython's `Connection.execute` (py-sqlite: the
//! same checks, binding and exception classes), so errors are the original's Python exceptions
//! ([`PyError`]: class and message).

use db_rs::port::api::{Clock, iso, sqlite_error};
use indexmap::IndexMap;
use py_value::{PyError, PyInt, PyValue};
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Mutex, PoisonError};

const CLOSED: &str = "Cannot operate on a closed database.";

/// The names that tell the two stores apart.
#[derive(Clone, Copy, Debug)]
pub struct Tables {
    /// The meta table (`kd_meta`, `yasno_meta`).
    pub meta: &'static str,
    /// The subscriptions table (`kd_subs`, `yasno_subs`).
    pub subs: &'static str,
    /// The GLOB pattern of the notification-settings keys `clear_subscriptions` deletes
    /// (`notifications_*`, `notif_*`).
    pub notifications: &'static str,
}

/// One subscribed address (`_sub_row`).
#[derive(Clone, Debug, PartialEq)]
pub struct Sub {
    /// The address id in the provider's API (KD: aoid, YASNO: addressId).
    pub id: i64,
    pub label: String,
    /// The address object of the provider's API, as stored.
    pub payload: PyValue,
    pub created_at: String,
    pub updated_at: String,
}

/// A dict of `items` in their order.
pub fn fields(items: Vec<(&str, PyValue)>) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// A Python `int`.
pub fn int(i: i64) -> PyValue {
    PyValue::Int(PyInt::Small(i))
}

/// A Python `str`.
pub fn text(s: impl Into<String>) -> PyValue {
    PyValue::Str(s.into())
}

/// A `str` or `None`.
pub fn opt(value: &Option<String>) -> PyValue {
    value.as_ref().map_or(PyValue::Null, |s| text(s.as_str()))
}

impl Sub {
    /// The original's dict.
    pub fn to_py(&self) -> PyValue {
        fields(vec![
            ("id", int(self.id)),
            ("label", text(self.label.as_str())),
            ("payload", self.payload.clone()),
            ("created_at", text(self.created_at.as_str())),
            ("updated_at", text(self.updated_at.as_str())),
        ])
    }
}

/// A JSON string as `json.dumps(..., ensure_ascii=False)` writes it.
fn json_str(s: &str) -> String {
    py_json::canonical(&py_json::PyJson::Str(s.to_string()))
}

/// The `RecursionError` text of CPython's JSON encoder.
pub const ENCODE_DEPTH: &str = "maximum recursion depth exceeded while encoding a JSON object";

/// `json.dumps(value, ensure_ascii=False)`: default separators, dict order kept, Python float
/// text with `NaN`/`Infinity`. Iterative. CPython 3.13 on Windows writes 2998 nested containers
/// (as many as `json.loads` returns, `py_json::MAX_DEPTH`) and raises `RecursionError` for a
/// deeper one, as this does.
pub fn dumps(value: &PyValue) -> Result<String, PyError> {
    enum Item<'a> {
        Value(&'a PyValue),
        Text(&'static str),
        Close(&'static str),
        Key(&'a str),
    }
    let mut out = String::new();
    let mut stack = vec![Item::Value(value)];
    let mut depth = 0;
    while let Some(item) = stack.pop() {
        let value = match item {
            Item::Text(t) => {
                out.push_str(t);
                continue;
            }
            Item::Close(t) => {
                depth -= 1;
                out.push_str(t);
                continue;
            }
            Item::Key(k) => {
                out.push_str(&json_str(k));
                out.push_str(": ");
                continue;
            }
            Item::Value(value) => value,
        };
        match value {
            PyValue::Null => out.push_str("null"),
            PyValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            PyValue::Int(i) => out.push_str(&i.to_string()),
            PyValue::Float(x) => out.push_str(&py_codecs::json::json_float(*x)),
            PyValue::Str(s) => out.push_str(&json_str(s)),
            PyValue::List(_) | PyValue::Dict(_) if depth == py_json::MAX_DEPTH => {
                return Err(PyError::new("RecursionError", ENCODE_DEPTH));
            }
            PyValue::List(items) => {
                depth += 1;
                out.push('[');
                stack.push(Item::Close("]"));
                for (i, item) in items.iter().enumerate().rev() {
                    stack.push(Item::Value(item));
                    if i > 0 {
                        stack.push(Item::Text(", "));
                    }
                }
            }
            PyValue::Dict(map) => {
                depth += 1;
                out.push('{');
                stack.push(Item::Close("}"));
                for (i, (k, v)) in map.iter().enumerate().rev() {
                    stack.push(Item::Value(v));
                    stack.push(Item::Key(k));
                    if i > 0 {
                        stack.push(Item::Text(", "));
                    }
                }
            }
        }
    }
    Ok(out)
}

/// `json.loads(cell)`: TEXT, or a BLOB as `bytes`.
pub fn loads(value: &Value) -> Result<PyValue, PyError> {
    match value {
        Value::Text(t) => db_rs::port::api::loads(t),
        Value::Blob(b) => py_codecs::json::loads_bytes(b),
        other => {
            let name = match other {
                Value::Integer(_) => "int",
                Value::Real(_) => "float",
                _ => "NoneType",
            };
            let message = format!("the JSON object must be str, bytes or bytearray, not {name}");
            Err(PyError::new("TypeError", message))
        }
    }
}

/// The rows of `conn.execute(sql, params)`, read to the end.
pub struct Found {
    pub names: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

impl Found {
    /// `row[name]` of the row at `at`: `sqlite3.Row` takes the first column whose name equals
    /// `name` ignoring ASCII case (`name` is ASCII here), else raises `IndexError`.
    pub fn get(&self, at: usize, name: &str) -> Result<&Value, PyError> {
        let i = self.names.iter().position(|n| n.eq_ignore_ascii_case(name));
        i.and_then(|i| self.rows.get(at)?.get(i))
            .ok_or_else(|| PyError::new("IndexError", "No item with that key"))
    }
}

/// `conn.execute(sql, params).fetchall()` (py-sqlite: CPython's checks, binding and errors).
pub fn execute(conn: &Connection, sql: &str, params: Vec<PyValue>) -> Result<Found, PyError> {
    let mut prepared = py_sqlite::prepare(conn, sql)?;
    let mut cursor = prepared.execute(&PyValue::List(params))?;
    let names = cursor.names().to_vec();
    let mut rows = Vec::new();
    while let Some(row) = cursor.next_row()? {
        rows.push(row);
    }
    Ok(Found { names, rows })
}

/// A cell the original's writes always store as TEXT (NULL when `null`); anything else was
/// written by other SQL, which this port refuses.
pub fn cell_text(value: &Value, null: bool) -> Result<Option<String>, PyError> {
    match value {
        Value::Text(s) => Ok(Some(s.clone())),
        Value::Null if null => Ok(None),
        _ => Err(PyError::new(
            "TypeError",
            "unexpected SQLite type in a text column",
        )),
    }
}

/// A cell the original's writes always store as INTEGER.
pub fn cell_int(value: &Value) -> Result<i64, PyError> {
    match value {
        Value::Integer(i) => Ok(*i),
        _ => Err(PyError::new(
            "TypeError",
            "unexpected SQLite type in an integer column",
        )),
    }
}

/// `conn.executescript(sql)`: each statement prepared from the rest of the text and stepped to
/// its end.
pub fn executescript(conn: &Connection, sql: &str) -> Result<(), PyError> {
    use rusqlite::fallible_iterator::FallibleIterator;
    let mut batch = rusqlite::Batch::new(conn, sql);
    while let Some(mut statement) = batch.next().map_err(sqlite_error)? {
        let mut rows = statement.raw_query();
        while rows.next().map_err(sqlite_error)?.is_some() {}
    }
    Ok(())
}

/// The connection, lock, clock and `MAX_PUSHES` of a store, with its meta and subscription
/// methods.
pub struct Store {
    conn: Mutex<Option<Connection>>,
    clock: Clock,
    max_pushes: AtomicI64,
    tables: Tables,
}

impl Store {
    /// The constructor: create the parent folder, open, tune, run `hook` on the tuned
    /// connection (the harnesses trace the statements with it), switch to WAL, run `schema`.
    pub fn open(
        path: &Path,
        schema: &str,
        tables: Tables,
        clock: Clock,
        max_pushes: i64,
        hook: impl FnOnce(&Connection),
    ) -> Result<Self, PyError> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            py_os::make_dirs(parent).map_err(|e| PyError::new(e.class, e.to_string()))?;
        }
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags).map_err(|e| {
            let mut e = sqlite_error(e);
            if let Some(at) = e.message.find(": ") {
                e.message.truncate(at);
            }
            e
        })?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(sqlite_error)?;
        // CPython's sqlite3 leaves foreign keys off; the bundled SQLite turns them on (ADR-018).
        conn.execute_batch("PRAGMA foreign_keys=OFF")
            .map_err(sqlite_error)?;
        sqlite_tuning_rs::port::api::tune(&conn).map_err(|e| match e {
            sqlite_tuning_rs::port::api::TuneError::Settings(e) => PyError::new("ValueError", e.0),
            sqlite_tuning_rs::port::api::TuneError::Sqlite(e) => sqlite_error(e),
        })?;
        hook(&conn);
        execute(&conn, "PRAGMA journal_mode = WAL;", Vec::new())?;
        executescript(&conn, schema)?;
        Ok(Store {
            conn: Mutex::new(Some(conn)),
            clock,
            max_pushes: AtomicI64::new(max_pushes),
            tables,
        })
    }

    /// The module constant `MAX_PUSHES` as this store reads it (a test seam; the original's
    /// tests patch the constant).
    pub fn set_max_pushes(&self, max: i64) {
        self.max_pushes.store(max, Ordering::SeqCst);
    }

    /// `MAX_PUSHES` as `add_push` reads it.
    pub fn max_pushes(&self) -> i64 {
        self.max_pushes.load(Ordering::SeqCst)
    }

    /// `f` on the connection under the lock (`sqlite3.ProgrammingError` once closed).
    pub fn with<R>(&self, f: impl FnOnce(&Connection) -> Result<R, PyError>) -> Result<R, PyError> {
        let guard = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        let conn = guard.as_ref();
        f(conn.ok_or_else(|| PyError::new("ProgrammingError", CLOSED))?)
    }

    /// `iso(utcnow())`.
    pub fn now(&self) -> String {
        iso((self.clock)())
    }

    /// `close`.
    pub fn close(&self) {
        let mut guard = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        guard.take();
    }

    /// `meta_get`: the JSON value stored under `key`; `None` when there is none or its text is
    /// not JSON.
    pub fn meta_get(&self, key: &str) -> Result<Option<PyValue>, PyError> {
        let sql = format!("SELECT value FROM {} WHERE key = ?", self.tables.meta);
        let found = self.with(|conn| execute(conn, &sql, vec![text(key)]))?;
        if found.rows.is_empty() {
            return Ok(None);
        }
        match loads(found.get(0, "value")?) {
            Ok(value) => Ok(Some(value)),
            Err(e) if e.class == "JSONDecodeError" => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// `meta_set`: store `value` as `json.dumps(value, ensure_ascii=False)` under `key`.
    pub fn meta_set(&self, key: &str, value: &PyValue) -> Result<(), PyError> {
        let sql = format!(
            "INSERT INTO {} (key, value) VALUES (?, ?) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            self.tables.meta
        );
        let params = vec![text(key), text(dumps(value)?)];
        self.with(|conn| execute(conn, &sql, params).map(drop))
    }

    /// `meta_del(*keys)`: one `DELETE` per key (`executemany`).
    pub fn meta_del(&self, keys: &[&str]) -> Result<(), PyError> {
        let sql = format!("DELETE FROM {} WHERE key = ?", self.tables.meta);
        self.with(|conn| {
            let mut prepared = py_sqlite::prepare(conn, &sql)?;
            for key in keys {
                prepared.execute(&PyValue::List(vec![text(*key)]))?;
            }
            Ok(())
        })
    }

    /// `upsert_sub`: insert or update a subscription, keeping its `created_at` and, when
    /// `label` is empty, its label. `None` stands for the original's `{}` (the row vanished
    /// before it was read back).
    pub fn upsert_sub(
        &self,
        address_id: i64,
        payload: &PyValue,
        label: &str,
    ) -> Result<Option<Sub>, PyError> {
        let now = self.now();
        let subs = self.tables.subs;
        self.with(|conn| {
            let sql = format!("SELECT label, created_at FROM {subs} WHERE id = ?");
            let found = execute(conn, &sql, vec![int(address_id)])?;
            let row = !found.rows.is_empty();
            let stored = |name| cell_text(found.get(0, name)?, false);
            let created = if row { stored("created_at")? } else { None };
            let label = match label {
                "" if row => stored("label")?.unwrap_or_default(),
                label => label.to_string(),
            };
            let params = vec![
                int(address_id),
                text(label),
                text(dumps(payload)?),
                text(created.unwrap_or_else(|| now.clone())),
                text(now),
            ];
            let sql = format!(
                "INSERT INTO {subs} (id, label, payload, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?) ON CONFLICT(id) DO UPDATE SET \
                 label = excluded.label, payload = excluded.payload, \
                 updated_at = excluded.updated_at"
            );
            execute(conn, &sql, params).map(drop)
        })?;
        self.get_sub(address_id)
    }

    /// `get_sub`.
    pub fn get_sub(&self, address_id: i64) -> Result<Option<Sub>, PyError> {
        let sql = format!("SELECT * FROM {} WHERE id = ?", self.tables.subs);
        let found = self.with(|conn| execute(conn, &sql, vec![int(address_id)]))?;
        if found.rows.is_empty() {
            return Ok(None);
        }
        sub_row(&found, 0).map(Some)
    }

    /// `list_subs`: every subscription by id.
    pub fn list_subs(&self) -> Result<Vec<Sub>, PyError> {
        let sql = format!("SELECT * FROM {} ORDER BY id", self.tables.subs);
        let found = self.with(|conn| execute(conn, &sql, Vec::new()))?;
        (0..found.rows.len())
            .map(|at| sub_row(&found, at))
            .collect()
    }

    /// `delete_sub`: whether a row was deleted.
    pub fn delete_sub(&self, address_id: i64) -> Result<bool, PyError> {
        let sql = format!("DELETE FROM {} WHERE id = ?", self.tables.subs);
        self.with(|conn| {
            execute(conn, &sql, vec![int(address_id)])?;
            Ok(conn.changes() > 0)
        })
    }

    /// `clear_subscriptions`: the addresses and their notification settings, on logout or an
    /// account change (two statements, each committed on its own).
    pub fn clear_subscriptions(&self) -> Result<(), PyError> {
        let Tables {
            meta,
            subs,
            notifications,
        } = self.tables;
        self.with(|conn| {
            execute(conn, &format!("DELETE FROM {subs}"), Vec::new())?;
            let sql = format!("DELETE FROM {meta} WHERE key GLOB '{notifications}'");
            execute(conn, &sql, Vec::new()).map(drop)
        })
    }
}

fn sub_row(found: &Found, at: usize) -> Result<Sub, PyError> {
    let text = |name| Ok::<_, PyError>(cell_text(found.get(at, name)?, false)?.unwrap_or_default());
    Ok(Sub {
        id: cell_int(found.get(at, "id")?)?,
        label: text("label")?,
        payload: loads(found.get(at, "payload")?)?,
        created_at: text("created_at")?,
        updated_at: text("updated_at")?,
    })
}

/// `push.get(key)` of a push dict (`None` when missing).
pub fn push_get(push: &IndexMap<String, PyValue>, key: &str) -> PyValue {
    push.get(key).cloned().unwrap_or(PyValue::Null)
}

/// `push.get(key) or default`.
pub fn push_or(push: &IndexMap<String, PyValue>, key: &str, default: PyValue) -> PyValue {
    Some(push_get(push, key))
        .filter(PyValue::truthy)
        .unwrap_or(default)
}
