//! `load_proxy_settings` / `save_proxy_settings` (`proxy.py:1432-1499`): the admin's proxy
//! settings in the `proxy_settings` table of the power database.

use std::path::Path;

use config_rs::port::api::Settings;
use db_rs::port::api::{Database, sqlite_error};
use py_value::PyError;
use rusqlite::types::ValueRef;

use super::config::{ProxyConfig, ProxyFields, TimeoutArg};
use super::error::ProxyError;
use super::wire::LogFn;

pub const PROXY_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS proxy_settings (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    enabled INTEGER NOT NULL,
    host TEXT NOT NULL,
    port INTEGER NOT NULL,
    proxy_type TEXT NOT NULL,
    connect_timeout REAL NOT NULL,
    read_timeout REAL NOT NULL,
    write_timeout REAL NOT NULL,
    username TEXT NOT NULL DEFAULT '',
    password TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL
)";

const SAVE: &str = "INSERT INTO proxy_settings
               (id, enabled, host, port, proxy_type, connect_timeout, read_timeout, write_timeout, updated_at, username, password)
               VALUES (1, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
               ON CONFLICT(id) DO UPDATE SET
                   enabled = excluded.enabled,
                   host = excluded.host,
                   port = excluded.port,
                   proxy_type = excluded.proxy_type,
                   connect_timeout = excluded.connect_timeout,
                   read_timeout = excluded.read_timeout,
                   write_timeout = excluded.write_timeout,
                   username = excluded.username,
                   password = excluded.password,
                   updated_at = excluded.updated_at";

/// An SQLite value of the stored row, owned.
#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Null,
    Int(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Cell {
    fn of(v: ValueRef<'_>) -> Cell {
        match v {
            ValueRef::Null => Cell::Null,
            ValueRef::Integer(i) => Cell::Int(i),
            ValueRef::Real(f) => Cell::Real(f),
            ValueRef::Text(t) => Cell::Text(String::from_utf8_lossy(t).into_owned()),
            ValueRef::Blob(b) => Cell::Blob(b.to_vec()),
        }
    }

    /// `bool(value)`.
    fn truthy(&self) -> bool {
        match self {
            Cell::Null => false,
            Cell::Int(i) => *i != 0,
            Cell::Real(f) => *f != 0.0,
            Cell::Text(t) => !t.is_empty(),
            Cell::Blob(b) => !b.is_empty(),
        }
    }

    /// `str(value)`.
    fn str(&self) -> String {
        match self {
            Cell::Null => "None".into(),
            Cell::Int(i) => i.to_string(),
            Cell::Real(f) => py_value::float_str(*f),
            Cell::Text(t) => t.clone(),
            Cell::Blob(b) => {
                let items: Vec<serde_json::Value> = b.iter().map(|&x| x.into()).collect();
                py_value::bridge::repr(&serde_json::json!({"$bytes": items}))
            }
        }
    }

    fn text_of(&self) -> Option<String> {
        match self {
            Cell::Text(t) => Some(t.clone()),
            Cell::Blob(b) => Some(b.iter().map(|&x| char::from(x)).collect()),
            _ => None,
        }
    }

    /// `int(value)`.
    fn int(&self) -> Result<Option<i64>, ProxyError> {
        match self {
            Cell::Int(i) => Ok(Some(*i)),
            Cell::Real(f) if f.is_nan() => {
                Err(ProxyError::value("cannot convert float NaN to integer"))
            }
            Cell::Real(f) if f.is_infinite() => Err(ProxyError::new(
                "OverflowError",
                "cannot convert float infinity to integer",
            )),
            Cell::Real(f) => Ok(i64::try_from(f.trunc() as i128).ok()),
            Cell::Null => Err(ProxyError::new(
                "TypeError",
                "int() argument must be a string, a bytes-like object or a real number, not 'NoneType'",
            )),
            other => {
                let text = other.text_of().unwrap_or_default();
                let n = py_text::parse_int(&text)
                    .map_err(|e| ProxyError::value(e.int_message(&text)))?;
                Ok(match n {
                    py_text::PyInt::Small(i) => Some(i),
                    py_text::PyInt::Big(_) => None,
                })
            }
        }
    }

    /// `float(value)`.
    fn float(&self) -> Result<f64, ProxyError> {
        match self {
            Cell::Int(i) => Ok(*i as f64),
            Cell::Real(f) => Ok(*f),
            Cell::Null => Err(ProxyError::new(
                "TypeError",
                "float() argument must be a string or a real number, not 'NoneType'",
            )),
            other => {
                let text = other.text_of().unwrap_or_default();
                py_text::parse_float(&text)
                    .map_err(|_| ProxyError::value(py_text::NumberError::float_message(&text)))
            }
        }
    }
}

fn py(e: PyError) -> ProxyError {
    ProxyError::new(e.class, e.message)
}

/// The stored row: column names and values, `None` when there is none (or no table).
fn stored_row(db: &Database) -> Result<Option<Vec<(String, Cell)>>, ProxyError> {
    let row = db.read(|conn| {
        let mut stmt = conn
            .prepare("SELECT * FROM proxy_settings WHERE id = 1")
            .map_err(sqlite_error)?;
        let names: Vec<String> = stmt.column_names().iter().map(|n| n.to_string()).collect();
        let mut rows = stmt.query([]).map_err(sqlite_error)?;
        let Some(row) = rows.next().map_err(sqlite_error)? else {
            return Ok(None);
        };
        let mut cells = Vec::new();
        for (i, name) in names.into_iter().enumerate() {
            cells.push((name, Cell::of(row.get_ref(i).map_err(sqlite_error)?)));
        }
        Ok(Some(cells))
    });
    match row {
        Err(e) if e.class == "OperationalError" && e.message.contains("no such table") => Ok(None),
        other => other.map_err(py),
    }
}

/// `row[name]` (`IndexError` when the row has no such column).
fn cell<'a>(row: &'a [(String, Cell)], name: &str) -> Result<&'a Cell, ProxyError> {
    row.iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, c)| c)
        .ok_or_else(|| ProxyError::new("IndexError", "No item with that key"))
}

fn has_column(row: &[(String, Cell)], name: &str) -> bool {
    row.iter().any(|(n, _)| n == name)
}

/// `load_proxy_settings(db, base_settings)`: the stored settings applied to `base`, or
/// `None` (the original returns `base_settings`) when there are none or they are invalid.
pub fn load_proxy_settings(
    db: &Database,
    base: &Settings,
    project_root: &Path,
    log: &LogFn,
) -> Result<Option<Settings>, ProxyError> {
    let Some(row) = stored_row(db)? else {
        return Ok(None);
    };
    let attempt = || -> Result<Settings, ProxyError> {
        let enabled = cell(&row, "enabled")?.truthy();
        let host = cell(&row, "host")?.str();
        let port = cell(&row, "port")?.int()?;
        let proxy_type = cell(&row, "proxy_type")?.str();
        let mut timeouts = [0.0; 3];
        for (i, name) in ["connect_timeout", "read_timeout", "write_timeout"]
            .iter()
            .enumerate()
        {
            timeouts[i] = cell(&row, name)?.float()?;
        }
        let text = |name: &str| -> Result<String, ProxyError> {
            Ok(if has_column(&row, name) {
                cell(&row, name)?.str()
            } else {
                String::new()
            })
        };
        let config = ProxyConfig::new(ProxyFields {
            enabled: Some(enabled),
            host: Ok(host),
            port,
            proxy_type: Ok(proxy_type),
            connect_timeout: TimeoutArg::Number(timeouts[0]),
            read_timeout: TimeoutArg::Number(timeouts[1]),
            write_timeout: TimeoutArg::Number(timeouts[2]),
            healthcheck_url: Some(base.proxy_healthcheck_url.clone()),
            username: Some(text("username")?),
            password: Some(text("password")?),
        })?;
        config.apply_to_settings(base, project_root)
    };
    match attempt() {
        Ok(settings) => Ok(Some(settings)),
        Err(e) if e.is_a("ValueError") => {
            log(
                "WARNING",
                "У таблиці proxy_settings збережено некоректні параметри; використано конфігурацію середовища".into(),
            );
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// `save_proxy_settings(db, config)`: the table created or migrated, the row upserted;
/// `updated_at` is `iso(now)`.
pub fn save_proxy_settings(
    db: &Database,
    config: &ProxyConfig,
    now: jiff::Timestamp,
) -> Result<(), ProxyError> {
    db.transaction(|conn| {
        conn.execute(PROXY_SCHEMA, []).map_err(sqlite_error)?;
        let mut stmt = conn
            .prepare("PRAGMA table_info(proxy_settings)")
            .map_err(sqlite_error)?;
        let columns: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .map_err(sqlite_error)?
            .collect::<Result<_, _>>()
            .map_err(sqlite_error)?;
        for name in ["username", "password"] {
            if !columns.iter().any(|c| c == name) {
                let sql = format!(
                    "ALTER TABLE proxy_settings ADD COLUMN {name} TEXT NOT NULL DEFAULT ''"
                );
                conn.execute(&sql, []).map_err(sqlite_error)?;
            }
        }
        conn.execute(
            SAVE,
            rusqlite::params![
                i64::from(config.enabled),
                config.host,
                config.port,
                config.proxy_type,
                config.connect_timeout,
                config.read_timeout,
                config.write_timeout,
                db_rs::port::api::iso(now),
                config.username,
                config.password,
            ],
        )
        .map_err(sqlite_error)?;
        Ok(())
    })
    .map_err(py)
}
