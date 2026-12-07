//! The Rust API of `app/yasno_db.py`: the YASNO store (GLOSSARY: YASNO store) of the session
//! meta (JSON values by key), the monitored addresses and the push (outage) history.
//!
//! `yasno_db.py` is a copy of `kd_db.py` with other table names, another notification-key
//! pattern and other push columns, so [`YasnoStore`] is kd-db-rs's shared
//! [`Store`](kd_db_rs::port::api::store::Store) (connection, lock, clock, meta and
//! subscriptions; [`YasnoStore`] dereferences to it) with the YASNO schema and push methods.
//! Errors are the original's Python exceptions ([`PyError`]: class and message).

use db_rs::port::api::{Clock, system_clock};
use indexmap::IndexMap;
use kd_db_rs::port::api::store::{
    Found, Store, Tables, cell_int, cell_text, execute, fields, int, loads, opt, push_get, push_or,
    text,
};
use py_value::{PyError, PyValue};
use rusqlite::Connection;
use rusqlite::types::Value;
use std::path::{Path, PathBuf};

pub mod sql;

pub use kd_db_rs::port::api::store::{Sub, dumps};
pub use sql::SCHEMA;

/// The newest pushes `add_push` keeps.
pub const MAX_PUSHES: i64 = 2000;
/// The YASNO tables and notification-settings keys.
pub const TABLES: Tables = Tables {
    meta: "yasno_meta",
    subs: "yasno_subs",
    notifications: "notif_*",
};
const INSERT_PUSH: &str = "INSERT INTO yasno_pushes (received_at, kind, is_outage, \
                           navigation_type, message_id, persistent_id, account_id, \
                           account_region, title, body, data_json) VALUES (?, ?, ?, ?, \
                           ?, ?, ?, ?, ?, ?, ?)";
const PRUNE_PUSHES: &str = "DELETE FROM yasno_pushes WHERE id NOT IN \
                            (SELECT id FROM yasno_pushes ORDER BY id DESC LIMIT ?)";

/// One stored push (`_push_row`).
#[derive(Clone, Debug, PartialEq)]
pub struct Push {
    pub id: i64,
    pub received_at: String,
    pub kind: String,
    /// `bool(row["is_outage"])`.
    pub is_outage: bool,
    /// `data["outageInference"]["inferred"] is True`.
    pub outage_inferred: bool,
    /// `data["outageInference"].get("source")`: any JSON value, `None` when missing.
    pub outage_source: PyValue,
    pub navigation_type: Option<String>,
    pub message_id: Option<String>,
    pub persistent_id: Option<String>,
    /// The INTEGER column as stored: an int, or what SQLite's INTEGER affinity keeps of
    /// another value (a float such as 1.5, a str that is no number, `None`).
    pub account_id: PyValue,
    pub account_region: Option<String>,
    pub title: Option<String>,
    pub body: Option<String>,
    pub data: PyValue,
}

impl Push {
    /// The original's dict.
    pub fn to_py(&self) -> PyValue {
        fields(vec![
            ("id", int(self.id)),
            ("received_at", text(self.received_at.as_str())),
            ("kind", text(self.kind.as_str())),
            ("is_outage", PyValue::Bool(self.is_outage)),
            ("outage_inferred", PyValue::Bool(self.outage_inferred)),
            ("outage_source", self.outage_source.clone()),
            ("navigation_type", opt(&self.navigation_type)),
            ("message_id", opt(&self.message_id)),
            ("persistent_id", opt(&self.persistent_id)),
            ("account_id", self.account_id.clone()),
            ("account_region", opt(&self.account_region)),
            ("title", opt(&self.title)),
            ("body", opt(&self.body)),
            ("data", self.data.clone()),
        ])
    }
}

/// `bool(cell)` of a value read from SQLite.
fn cell_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Integer(i) => *i != 0,
        Value::Real(x) => *x != 0.0,
        Value::Text(s) => !s.is_empty(),
        Value::Blob(b) => !b.is_empty(),
    }
}

/// A cell of the INTEGER column `account_id`; a BLOB (only other SQL writes one) is refused.
fn cell_any(value: &Value) -> Result<PyValue, PyError> {
    Ok(match value {
        Value::Null => PyValue::Null,
        Value::Integer(i) => int(*i),
        Value::Real(x) => PyValue::Float(*x),
        Value::Text(s) => text(s.as_str()),
        Value::Blob(_) => {
            let message = "unexpected SQLite type in an integer column";
            return Err(PyError::new("TypeError", message));
        }
    })
}

fn push_row(found: &Found, at: usize) -> Result<Push, PyError> {
    let data = loads(found.get(at, "data_json")?)?;
    // `data.get("outageInference") or {}`, `{}` again when it is not a dict.
    let PyValue::Dict(map) = &data else {
        let message = format!("'{}' object has no attribute 'get'", data.type_name());
        return Err(PyError::new("AttributeError", message));
    };
    let inference = map
        .get("outageInference")
        .filter(|v| v.truthy() && matches!(v, PyValue::Dict(_)));
    let inferred = inference.and_then(|i| i.get("inferred"));
    let source = inference.and_then(|i| i.get("source")).cloned();
    let text = |name| cell_text(found.get(at, name)?, true);
    Ok(Push {
        id: cell_int(found.get(at, "id")?)?,
        received_at: text("received_at")?.unwrap_or_default(),
        kind: text("kind")?.unwrap_or_default(),
        is_outage: cell_truthy(found.get(at, "is_outage")?),
        outage_inferred: matches!(inferred, Some(PyValue::Bool(true))),
        outage_source: source.unwrap_or(PyValue::Null),
        navigation_type: text("navigation_type")?,
        message_id: text("message_id")?,
        persistent_id: text("persistent_id")?,
        account_id: cell_any(found.get(at, "account_id")?)?,
        account_region: text("account_region")?,
        title: text("title")?,
        body: text("body")?,
        data,
    })
}

/// `YasnoStore` (`yasno_db.py:50`): one connection with a lock, like the project's `Database`,
/// for the YASNO database. The meta and subscription methods are [`Store`]'s.
pub struct YasnoStore {
    pub path: PathBuf,
    store: Store,
}

impl std::ops::Deref for YasnoStore {
    type Target = Store;

    fn deref(&self) -> &Store {
        &self.store
    }
}

impl YasnoStore {
    /// `YasnoStore(path)`: create the parent folder, open, tune, switch to WAL, run the schema.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, PyError> {
        Self::open_with(path, system_clock())
    }

    /// [`YasnoStore::open`] with the time (`utcnow`) read from `clock`.
    pub fn open_with(path: impl AsRef<Path>, clock: Clock) -> Result<Self, PyError> {
        Self::open_hooked(path, clock, |_| {})
    }

    /// [`YasnoStore::open_with`] with `hook` run on the tuned connection before the rest of
    /// the constructor (the harness traces the statements with it).
    pub fn open_hooked(
        path: impl AsRef<Path>,
        clock: Clock,
        hook: impl FnOnce(&Connection),
    ) -> Result<Self, PyError> {
        let path = path.as_ref().to_path_buf();
        let store = Store::open(&path, SCHEMA, TABLES, clock, MAX_PUSHES, hook)?;
        Ok(YasnoStore { path, store })
    }

    /// `has_push`: whether a push with this `persistent_id` is stored.
    pub fn has_push(&self, persistent_id: &str) -> Result<bool, PyError> {
        let sql = "SELECT 1 FROM yasno_pushes WHERE persistent_id = ?";
        let found = self.with(|conn| execute(conn, sql, vec![text(persistent_id)]))?;
        Ok(!found.rows.is_empty())
    }

    /// `add_push(push)`: store a push dict and keep the newest `MAX_PUSHES`; its id, or `None`
    /// for a repeated `persistent_id` (MCS sends it again).
    pub fn add_push(&self, push: &IndexMap<String, PyValue>) -> Result<Option<i64>, PyError> {
        let now = self.now();
        let get = |key: &str| push_get(push, key);
        let or = |key: &str, default| push_or(push, key, default);
        let params = vec![
            or("received_at", text(now)),
            or("kind", text("other")),
            int(i64::from(get("is_outage").truthy())),
            get("navigation_type"),
            or("message_id", PyValue::Null),
            or("persistent_id", PyValue::Null),
            get("account_id"),
            get("account_region"),
            get("title"),
            get("body"),
            text(dumps(&or("data", PyValue::Dict(IndexMap::new())))?),
        ];
        self.with(|conn| {
            match execute(conn, INSERT_PUSH, params) {
                Err(e) if e.class == "IntegrityError" => return Ok(None),
                other => other?,
            };
            let id = conn.last_insert_rowid();
            execute(conn, PRUNE_PUSHES, vec![int(self.max_pushes())])?;
            Ok(Some(id))
        })
    }

    /// `list_pushes(since_id=, limit=, only_outages=)`: pushes after `since_id` (only those
    /// marked as outages when `only_outages`), newest first, `limit` clamped to 1..=500.
    pub fn list_pushes(
        &self,
        since_id: i64,
        limit: i64,
        only_outages: bool,
    ) -> Result<Vec<Push>, PyError> {
        let filter = if only_outages {
            " AND is_outage = 1"
        } else {
            ""
        };
        let sql =
            format!("SELECT * FROM yasno_pushes WHERE id > ?{filter} ORDER BY id DESC LIMIT ?");
        let params = vec![int(since_id), int(limit.clamp(1, 500))];
        let found = self.with(|conn| execute(conn, &sql, params))?;
        (0..found.rows.len())
            .map(|at| push_row(&found, at))
            .collect()
    }

    /// `count_pushes(only_outages=)`.
    pub fn count_pushes(&self, only_outages: bool) -> Result<i64, PyError> {
        let filter = if only_outages {
            " WHERE is_outage = 1"
        } else {
            ""
        };
        let sql = format!("SELECT COUNT(*) AS n FROM yasno_pushes{filter}");
        let found = self.with(|conn| execute(conn, &sql, Vec::new()))?;
        cell_int(found.get(0, "n")?)
    }

    /// `last_push_id`: the largest push id, 0 when there is none.
    pub fn last_push_id(&self) -> Result<i64, PyError> {
        let sql = "SELECT MAX(id) AS m FROM yasno_pushes";
        let found = self.with(|conn| execute(conn, sql, Vec::new()))?;
        match found.get(0, "m")? {
            Value::Null => Ok(0),
            other => cell_int(other),
        }
    }
}
