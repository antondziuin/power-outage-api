//! The door's own read-only connection to the original's database (ADR-013: the original stays
//! the only writer; WAL lets this reader see its commits). The reads are those of `app/db.py`
//! that the four routes and the public cache make, with its SQL: `latest_snapshot`,
//! `latest_snapshot_id`, `latest_catalog_id`, and `_stored_parts`/`snapshot_data` with
//! `include_catalog=False` (db-rs's `unpack_json` decodes the JSON columns).
//!
//! What `sqlite3` hands the original is reproduced where the routes show it: a column's value
//! keeps its SQLite type (`fetched_at`, `source_update`, `today_ts`, `today_date`). Where the
//! original raises (any TEXT of the row or a catalogue revision that is not UTF-8, a JSON column
//! that does not decode, a `preset` that is not a dict, a BLOB the answer would have to show,
//! any SQLite error) the reader returns [`Fallback`] and the original answers.

use std::path::Path;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use indexmap::IndexMap;
use py_value::{PyInt, PyValue};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row};

use super::Fallback;

/// `sqlite3.connect`'s default `timeout` (5 s): how long a read waits for a lock.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The newest snapshot of a source (`_require_snapshot` with `include_catalog=False`).
#[derive(Debug, Clone)]
pub struct Snap {
    pub id: i64,
    pub fetched_at: Shown,
    pub source_update: Shown,
    /// A BLOB here is the original's 500 on `/api/v1/today` (`fromtimestamp(bytes)`, or the
    /// value shown): [`Fallback`] as well.
    pub today_ts: Shown,
    pub today_date: Shown,
    /// `unpack_json(preset_json)` without `address_catalog` (`preset.pop`).
    pub preset: IndexMap<String, PyValue>,
    pub fact: PyValue,
    pub messages: PyValue,
    pub flags: PyValue,
}

/// One read-only connection, shared by every source as the original shares its own.
#[derive(Debug)]
pub struct Store {
    conn: Mutex<Connection>,
}

/// The revision of a source's data the public cache keys on: the newest snapshot's id and the
/// catalogue's revision, each as SQLite gave it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Revision {
    pub snapshot: Option<Scalar>,
    pub catalog: Option<Scalar>,
}

/// A SQLite value as a key: Python compares `5` and `5.0` equal, which [`Scalar::of`] keeps.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Scalar {
    Null,
    Int(i64),
    Real(u64),
    Text(Vec<u8>),
    Blob(Vec<u8>),
}

impl Scalar {
    /// The value `sqlite3` fetches: a TEXT that is not UTF-8 makes the fetch raise
    /// (`OperationalError: Could not decode to UTF-8`), inside `PublicResponseCache` the
    /// original's 500.
    fn of(value: ValueRef<'_>) -> Result<Scalar, Fallback> {
        Ok(match value {
            ValueRef::Null => Scalar::Null,
            ValueRef::Integer(i) => Scalar::Int(i),
            ValueRef::Real(x) if x.fract() == 0.0 && x.abs() < 9.0e15 => Scalar::Int(x as i64),
            ValueRef::Real(x) => Scalar::Real((x + 0.0).to_bits()),
            ValueRef::Text(t) if std::str::from_utf8(t).is_err() => {
                return Err(Fallback("TEXT that is not UTF-8"));
            }
            ValueRef::Text(t) => Scalar::Text(t.to_vec()),
            ValueRef::Blob(b) => Scalar::Blob(b.to_vec()),
        })
    }
}

fn sqlite(_: rusqlite::Error) -> Fallback {
    Fallback("a SQLite error")
}

/// A column an answer shows, as `sqlite3` returns it and pydantic writes it: `bytes` are written
/// as their UTF-8 text (`ser_json_bytes="utf8"`), and bytes that are not UTF-8 make pydantic
/// raise, which is the original's 500 only for the routes that show the column.
pub type Shown = Result<PyValue, Fallback>;

fn shown(value: ValueRef<'_>) -> Shown {
    let utf8 = |data: &[u8]| std::str::from_utf8(data).map(|text| PyValue::Str(text.to_string()));
    match value {
        ValueRef::Null => Ok(PyValue::Null),
        ValueRef::Integer(i) => Ok(PyValue::Int(PyInt::Small(i))),
        ValueRef::Real(x) => Ok(PyValue::Float(x)),
        ValueRef::Text(t) => utf8(t).map_err(|_| Fallback("TEXT that is not UTF-8")),
        ValueRef::Blob(b) => utf8(b).map_err(|_| Fallback("bytes pydantic cannot write")),
    }
}

fn json(row: &Row<'_>, name: &str) -> Result<PyValue, Fallback> {
    let value = row.get_ref(name).map_err(sqlite)?;
    db_rs::port::api::unpack_json(value).map_err(|_| Fallback("a JSON column that does not decode"))
}

impl Store {
    /// Opens `path` read-only. The original created the file and its schema at import, before
    /// the door opens it (ADR-025 start order).
    pub fn open(path: &Path) -> Result<Store, String> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(path, flags).map_err(|e| e.to_string())?;
        conn.busy_timeout(BUSY_TIMEOUT).map_err(|e| e.to_string())?;
        Ok(Store {
            conn: Mutex::new(conn),
        })
    }

    fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T, Fallback>) -> Result<T, Fallback> {
        let conn = self.conn.lock().unwrap_or_else(PoisonError::into_inner);
        f(&conn)
    }

    fn first_value(&self, sql: &str, source_id: &str) -> Result<Option<Scalar>, Fallback> {
        self.read(|conn| {
            conn.query_row(sql, [source_id], |row| Ok(Scalar::of(row.get_ref(0)?)))
                .optional()
                .map_err(sqlite)?
                .transpose()
        })
    }

    /// `latest_snapshot_id()` and `latest_catalog_id()` (`_public_revision`, `app/main.py:132-138`).
    pub fn revision(&self, source_id: &str) -> Result<Revision, Fallback> {
        let snapshot = self.first_value(
            "SELECT id FROM snapshots WHERE source_id = ? ORDER BY id DESC LIMIT 1",
            source_id,
        )?;
        let catalog = self.first_value(
            "SELECT revision FROM source_catalogs WHERE source_id = ?",
            source_id,
        )?;
        Ok(Revision { snapshot, catalog })
    }

    /// `latest_snapshot()` and `snapshot_data(row, include_catalog=False)`.
    pub fn latest_snapshot(&self, source_id: &str) -> Result<Option<Snap>, Fallback> {
        let sql = "SELECT * FROM snapshots WHERE source_id = ? ORDER BY id DESC LIMIT 1";
        self.read(|conn| {
            let mut statement = conn.prepare(sql).map_err(sqlite)?;
            let mut rows = statement.query([source_id]).map_err(sqlite)?;
            let Some(row) = rows.next().map_err(sqlite)? else {
                return Ok(None);
            };
            snap(row).map(Some)
        })
    }
}

fn snap(row: &Row<'_>) -> Result<Snap, Fallback> {
    // `sqlite3` decodes every TEXT of the row when it is fetched.
    for at in 0..row.as_ref().column_count() {
        if let ValueRef::Text(t) = row.get_ref(at).map_err(sqlite)?
            && std::str::from_utf8(t).is_err()
        {
            return Err(Fallback("TEXT that is not UTF-8"));
        }
    }
    let id = match row.get_ref("id").map_err(sqlite)? {
        ValueRef::Integer(id) => id,
        _ => return Err(Fallback("a snapshot id that is not an integer")),
    };
    // `_stored_parts`: the four JSON columns are decoded in this order, then `preset.pop`.
    let preset = json(row, "preset_json")?;
    let fact = json(row, "fact_json")?;
    let messages = json(row, "messages_json")?;
    let flags = json(row, "flags_json")?;
    let mut preset = preset
        .into_dict()
        .map_err(|_| Fallback("a preset that is not a dict"))?;
    preset.shift_remove("address_catalog");
    Ok(Snap {
        id,
        fetched_at: shown(row.get_ref("fetched_at").map_err(sqlite)?),
        source_update: shown(row.get_ref("source_update").map_err(sqlite)?),
        today_ts: match row.get_ref("today_ts").map_err(sqlite)? {
            ValueRef::Blob(_) => Err(Fallback("a BLOB today_ts")),
            value => shown(value),
        },
        today_date: shown(row.get_ref("today_date").map_err(sqlite)?),
        preset,
        fact,
        messages,
        flags,
    })
}
