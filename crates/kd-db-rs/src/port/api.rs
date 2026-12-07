//! The Rust API of `app/kd_db.py`: the Kyiv Digital store (GLOSSARY: KD store) of the session
//! meta (JSON values by key), the address subscriptions and the push history.
//!
//! [`KdStore`] is the original's class over one rusqlite connection behind a mutex (the
//! original's `threading.Lock`), in autocommit mode (`isolation_level=None`): every statement
//! commits on its own. Statements are run like CPython's `Connection.execute` (py-sqlite: the
//! same checks, binding and exception classes), so errors are the original's Python exceptions
//! ([`PyError`]: class and message). The connection, the meta and the subscription methods are
//! [`store::Store`], which `app/yasno_db.py`'s port shares; [`KdStore`] dereferences to it.

use db_rs::port::api::{Clock, system_clock};
use indexmap::IndexMap;
use py_value::{PyError, PyValue};
use rusqlite::Connection;
use rusqlite::types::Value;
use std::path::{Path, PathBuf};
use store::{Found, Store, Tables, cell_int, cell_text, execute, fields, int, loads, opt, text};

pub mod sql;
pub mod store;

pub use sql::SCHEMA;
pub use store::{ENCODE_DEPTH, Sub, dumps};

/// The newest pushes `add_push` keeps.
pub const MAX_PUSHES: i64 = 2000;
/// The KD tables and notification-settings keys.
pub const TABLES: Tables = Tables {
    meta: "kd_meta",
    subs: "kd_subs",
    notifications: "notifications_*",
};
const INSERT_PUSH: &str = "INSERT INTO kd_pushes (received_at, kind, persistent_id, aoid, \
                           title, description, data_json) VALUES (?, ?, ?, ?, ?, ?, ?)";
const PRUNE_PUSHES: &str = "DELETE FROM kd_pushes WHERE id NOT IN \
                            (SELECT id FROM kd_pushes ORDER BY id DESC LIMIT ?)";

/// One stored push (`_push_row`).
#[derive(Clone, Debug, PartialEq)]
pub struct Push {
    pub id: i64,
    pub received_at: String,
    pub kind: String,
    pub persistent_id: Option<String>,
    pub aoid: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub data: PyValue,
}

impl Push {
    /// The original's dict.
    pub fn to_py(&self) -> PyValue {
        fields(vec![
            ("id", int(self.id)),
            ("received_at", text(self.received_at.as_str())),
            ("kind", text(self.kind.as_str())),
            ("persistent_id", opt(&self.persistent_id)),
            ("aoid", opt(&self.aoid)),
            ("title", opt(&self.title)),
            ("description", opt(&self.description)),
            ("data", self.data.clone()),
        ])
    }
}

fn push_row(found: &Found, at: usize) -> Result<Push, PyError> {
    let text = |name| cell_text(found.get(at, name)?, true);
    Ok(Push {
        id: cell_int(found.get(at, "id")?)?,
        received_at: text("received_at")?.unwrap_or_default(),
        kind: text("kind")?.unwrap_or_default(),
        persistent_id: text("persistent_id")?,
        aoid: text("aoid")?,
        title: text("title")?,
        description: text("description")?,
        data: loads(found.get(at, "data_json")?)?,
    })
}

/// `KdStore` (`kd_db.py:46`): one connection with a lock, like the project's `Database`, for the
/// Kyiv Digital database. The meta and subscription methods are [`Store`]'s.
pub struct KdStore {
    pub path: PathBuf,
    store: Store,
}

impl std::ops::Deref for KdStore {
    type Target = Store;

    fn deref(&self) -> &Store {
        &self.store
    }
}

impl KdStore {
    /// `KdStore(path)`: create the parent folder, open, tune, switch to WAL, run the schema.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, PyError> {
        Self::open_with(path, system_clock())
    }

    /// [`KdStore::open`] with the time (`utcnow`) read from `clock`.
    pub fn open_with(path: impl AsRef<Path>, clock: Clock) -> Result<Self, PyError> {
        Self::open_hooked(path, clock, |_| {})
    }

    /// [`KdStore::open_with`] with `hook` run on the tuned connection before the rest of the
    /// constructor (the harness traces the statements with it).
    pub fn open_hooked(
        path: impl AsRef<Path>,
        clock: Clock,
        hook: impl FnOnce(&Connection),
    ) -> Result<Self, PyError> {
        let path = path.as_ref().to_path_buf();
        let store = Store::open(&path, SCHEMA, TABLES, clock, MAX_PUSHES, hook)?;
        Ok(KdStore { path, store })
    }

    /// `add_push(push)`: store a push dict and keep the newest `MAX_PUSHES`; its id, or `None`
    /// for a repeated `persistent_id` (MCS sends it again).
    pub fn add_push(&self, push: &IndexMap<String, PyValue>) -> Result<Option<i64>, PyError> {
        let now = self.now();
        let get = |key: &str| store::push_get(push, key);
        let or = |key: &str, default| store::push_or(push, key, default);
        let params = vec![
            or("received_at", text(now)),
            or("kind", text("other")),
            or("persistent_id", PyValue::Null),
            get("aoid"),
            get("title"),
            get("description"),
            text(dumps(&or("data", PyValue::Dict(IndexMap::new())))?),
        ];
        self.with(|conn| {
            match execute(conn, INSERT_PUSH, params) {
                Err(e) if e.class == "IntegrityError" => return Ok(None),
                other => other?,
            };
            let id = conn.last_insert_rowid();
            let max = self.max_pushes();
            execute(conn, PRUNE_PUSHES, vec![int(max)])?;
            Ok(Some(id))
        })
    }

    /// `list_pushes(since_id=, limit=)`: pushes after `since_id`, newest first, `limit`
    /// clamped to 1..=500.
    pub fn list_pushes(&self, since_id: i64, limit: i64) -> Result<Vec<Push>, PyError> {
        let sql = "SELECT * FROM kd_pushes WHERE id > ? ORDER BY id DESC LIMIT ?";
        let params = vec![int(since_id), int(limit.clamp(1, 500))];
        let found = self.with(|conn| execute(conn, sql, params))?;
        (0..found.rows.len())
            .map(|at| push_row(&found, at))
            .collect()
    }

    /// `count_pushes`.
    pub fn count_pushes(&self) -> Result<i64, PyError> {
        let sql = "SELECT COUNT(*) AS n FROM kd_pushes";
        let found = self.with(|conn| execute(conn, sql, Vec::new()))?;
        cell_int(found.get(0, "n")?)
    }

    /// `last_push_id`: the largest push id, 0 when there is none.
    pub fn last_push_id(&self) -> Result<i64, PyError> {
        let sql = "SELECT MAX(id) AS m FROM kd_pushes";
        let found = self.with(|conn| execute(conn, sql, Vec::new()))?;
        match found.get(0, "m")? {
            Value::Null => Ok(0),
            other => cell_int(other),
        }
    }
}
