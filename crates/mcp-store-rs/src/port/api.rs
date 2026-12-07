//! The Rust API of the `McpStore` of `app/mcp_auth.py`: the switch of the read-only MCP endpoint
//! and its accounts, each with one revocable bearer token `power_mcp_` stored only as its SHA-256
//! (GLOSSARY: MCP token, MCP account).
//!
//! [`McpStore`] is the original's class over db-rs's [`Database`]: it uses the database's
//! connection, lock and transactions. Methods return the original's dicts: [`Record`] is
//! `_public(row)`, in its key order. Errors are the original's Python exceptions ([`PyError`]):
//! `KeyError` of a missing account (the id's `repr`), the Ukrainian `ValueError`s, and `sqlite3`
//! errors with CPython's classes through py-sqlite. Arguments the original checks itself (names,
//! access modes, `**changes`) are Python values ([`PyValue`]), so a route hands its parsed body on
//! unchanged and gets the original's errors.

use db_rs::port::api::Database;
use indexmap::IndexMap;
use notifications_rs::port::api::{TimeClock, Tokens, all, field, iso_time, one, run, s};
use py_value::{PyError, PyValue};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub mod sql;

pub use notifications_rs::port::api::{Record, token_urlsafe};

/// `MCP_ENDPOINT`: the address the admin page shows.
pub const MCP_ENDPOINT: &str = "https://mcp.example.invalid/mcp";
/// `TOKEN_PREFIX` of every MCP token.
pub const TOKEN_PREFIX: &str = "power_mcp_";
/// The characters after the prefix (`TOKEN_PATTERN`: 43 of `[A-Za-z0-9_-]`).
pub const TOKEN_LENGTH: usize = 43;
/// The access modes (`McpAccessMode`).
pub const ACCESS_MODES: [&str; 2] = ["full", "assistant"];
/// `TOKEN_READ_ONLY` of admin.py: the 403 detail of `require_mcp_admin`.
pub const TOKEN_READ_ONLY: &str = "Токен API дає доступ лише до читання даних";
const NAME: &str =
    "Назва облікового запису MCP має містити від 1 до 100 символів без керівних знаків";
const MODE: &str = "Режим доступу MCP має бути full або assistant";
const SWITCH: &str = "Стан сервера MCP має бути true/false";
const FIELDS: &str = "Некоректні поля облікового запису MCP";
const ENABLED: &str = "Стан облікового запису MCP має бути true/false";
const DUPLICATE: &str = "Обліковий запис MCP із такою назвою вже існує";
const SELECT_ALL: &str = "SELECT * FROM mcp_accounts ORDER BY name COLLATE NOCASE,id";

fn value_error(message: &str) -> PyError {
    PyError::new("ValueError", message)
}

/// The clock and the token source of a store (`clock=`, `secrets`).
#[derive(Clone)]
pub struct McpEnv {
    pub clock: TimeClock,
    pub tokens: Tokens,
}

impl McpEnv {
    /// `time.time` and `secrets.token_urlsafe`.
    pub fn system() -> Self {
        let env = notifications_rs::port::api::Env::system();
        McpEnv {
            clock: env.clock,
            tokens: env.tokens,
        }
    }
}

/// `_name(value)`: a str of 1 to 100 characters once stripped, without control characters;
/// the stripped text.
pub fn name(value: &PyValue) -> Result<String, PyError> {
    let PyValue::Str(text) = value else {
        return Err(value_error(NAME));
    };
    let stripped = py_text::strip(text);
    let length = stripped.chars().count();
    if !(1..=100).contains(&length) || text.chars().any(|c| (c as u32) < 32 || c as u32 == 127) {
        return Err(value_error(NAME));
    }
    Ok(stripped.to_string())
}

/// `_access_mode(value)`: `full` or `assistant`.
pub fn access_mode(value: &PyValue) -> Result<&'static str, PyError> {
    match value {
        PyValue::Str(text) => ACCESS_MODES
            .into_iter()
            .find(|mode| mode == text)
            .ok_or_else(|| value_error(MODE)),
        _ => Err(value_error(MODE)),
    }
}

/// `_digest(token)`: SHA-256 of the ASCII text, lowercase hex.
pub fn digest(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `TOKEN_PATTERN.fullmatch(token)`.
pub fn token_shaped(token: &str) -> bool {
    token.strip_prefix(TOKEN_PREFIX).is_some_and(|rest| {
        rest.len() == TOKEN_LENGTH
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

/// `require_mcp_admin(method)`: the admin method of `require_admin`, or the 403 detail for the
/// read-only API token (`HTTPException(403, TOKEN_READ_ONLY)`).
pub fn require_mcp_admin(method: &str) -> Result<&str, &'static str> {
    if method == "cookie" || method == "bearer" {
        Ok(method)
    } else {
        Err(TOKEN_READ_ONLY)
    }
}

/// `datetime.fromisoformat(previous).timestamp()` of `last_used_at`. A naive text is read as
/// UTC (the original reads it in local time; it writes only aware texts: README).
fn timestamp(previous: &PyValue) -> Result<f64, PyError> {
    let PyValue::Str(text) = previous else {
        return Err(PyError::new(
            "TypeError",
            "fromisoformat: argument must be str",
        ));
    };
    let (local, offset) =
        py_datetime::fromisoformat_checked(text).map_err(|e| PyError::new("ValueError", e))?;
    Ok((local.unix_us() - offset.unwrap_or(0)) as f64 / 1e6)
}

/// `_public(row)`: the account without its token hash.
fn public(row: &Record) -> Result<Record, PyError> {
    let mut out = Record::new();
    for column in ["id", "name", "enabled", "access_mode", "token_hash"] {
        let value = field(row, column)?;
        let (key, value) = match column {
            "enabled" => (column, PyValue::Bool(value.truthy())),
            "token_hash" => ("has_token", PyValue::Bool(!matches!(value, PyValue::Null))),
            _ => (column, value.clone()),
        };
        out.insert(key.to_string(), value);
    }
    for column in ["created_at", "updated_at", "last_used_at"] {
        out.insert(column.to_string(), field(row, column)?.clone());
    }
    Ok(out)
}

/// `_get(conn, account_id)`.
fn get_in(conn: &Connection, account_id: &PyValue) -> Result<Record, PyError> {
    let sql = "SELECT * FROM mcp_accounts WHERE id=?";
    match one(conn, sql, vec![account_id.clone()])? {
        Some(row) => public(&row),
        None => Err(PyError::new("KeyError", account_id.repr())),
    }
}

/// `_enabled(conn)`.
fn enabled_in(conn: &Connection) -> Result<bool, PyError> {
    let row = one(
        conn,
        "SELECT enabled FROM mcp_settings WHERE id=1",
        Vec::new(),
    )?;
    Ok(match row {
        Some(row) => field(&row, "enabled")?.truthy(),
        None => false,
    })
}

fn list_in(conn: &Connection) -> Result<Vec<Record>, PyError> {
    all(conn, SELECT_ALL, Vec::new())?
        .iter()
        .map(public)
        .collect()
}

/// An `IntegrityError` of a duplicate name (or id, or token hash) becomes the original's
/// `ValueError`.
fn unique(e: PyError) -> PyError {
    if e.class == "IntegrityError" {
        value_error(DUPLICATE)
    } else {
        e
    }
}

/// `McpStore(db, clock=..., endpoint=...)`.
pub struct McpStore {
    pub db: Arc<Database>,
    pub env: McpEnv,
    /// `endpoint`: shown by [`McpStore::status`]; `None` hides it.
    pub endpoint: Option<String>,
}

impl McpStore {
    /// `McpStore(db)`: the wall clock, OS tokens and `MCP_ENDPOINT`.
    pub fn new(db: Arc<Database>) -> Result<Self, PyError> {
        Self::with_env(db, McpEnv::system(), Some(MCP_ENDPOINT.to_string()))
    }

    /// Makes the tables in one transaction, and adds `access_mode` to a table made before it
    /// (existing accounts keep full access).
    pub fn with_env(
        db: Arc<Database>,
        env: McpEnv,
        endpoint: Option<String>,
    ) -> Result<Self, PyError> {
        db.transaction(|conn| {
            for statement in [sql::SETTINGS_TABLE, sql::SETTINGS_ROW, sql::ACCOUNTS_TABLE] {
                run(conn, statement, Vec::new())?;
            }
            let columns = all(conn, sql::ACCOUNTS_COLUMNS, Vec::new())?;
            let mut names = Vec::new();
            for row in &columns {
                names.push(field(row, "name")?.clone());
            }
            if !names.contains(&s("access_mode")) {
                run(conn, sql::ADD_ACCESS_MODE, Vec::new())?;
            }
            Ok(())
        })?;
        Ok(McpStore { db, env, endpoint })
    }

    /// `_now()`: the clock as an ISO text.
    fn now(&self) -> Result<String, PyError> {
        iso_time((self.env.clock)())
    }

    /// `enabled()`: whether the endpoint is on.
    pub fn enabled(&self) -> Result<bool, PyError> {
        self.db.read(enabled_in)
    }

    /// `set_enabled(enabled)`; then [`McpStore::status`]. [`py::switch`] is the type check.
    pub fn set_enabled(&self, enabled: bool) -> Result<PyValue, PyError> {
        self.db.transaction(|conn| {
            let sql = "UPDATE mcp_settings SET enabled=? WHERE id=1";
            run(conn, sql, vec![PyValue::Bool(enabled)])
        })?;
        self.status()
    }

    /// `status()`: the switch, the endpoint and every account, on one snapshot.
    pub fn status(&self) -> Result<PyValue, PyError> {
        let (enabled, accounts) = self
            .db
            .snapshot_read(|conn| Ok((enabled_in(conn)?, list_in(conn)?)))?;
        let mut out = IndexMap::new();
        out.insert("enabled".to_string(), PyValue::Bool(enabled));
        let endpoint = self.endpoint.as_deref().map_or(PyValue::Null, s);
        out.insert("endpoint".to_string(), endpoint);
        let accounts = accounts.into_iter().map(PyValue::Dict).collect();
        out.insert("accounts".to_string(), PyValue::List(accounts));
        Ok(PyValue::Dict(out))
    }

    /// `get(account_id)`.
    pub fn get(&self, account_id: &PyValue) -> Result<Record, PyError> {
        self.db.read(|conn| get_in(conn, account_id))
    }

    /// `list()`: by name (ASCII case folded), then id.
    pub fn list(&self) -> Result<Vec<Record>, PyError> {
        self.db.read(list_in)
    }

    /// `create(name, access_mode)`: a new account and its token, which is returned only here
    /// (`{"account": ..., "token": ...}`).
    pub fn create(&self, name: &PyValue, mode: &PyValue) -> Result<PyValue, PyError> {
        let (name, mode) = (self::name(name)?, access_mode(mode)?);
        let token = format!("{TOKEN_PREFIX}{}", (self.env.tokens)(32)?);
        let account_id = (self.env.tokens)(18)?;
        let now = self.now()?;
        let account = self
            .db
            .transaction(|conn| {
                let sql = "INSERT INTO mcp_accounts
                    (id,name,access_mode,token_hash,created_at,updated_at) VALUES(?,?,?,?,?,?)";
                let id = s(&account_id);
                let params = vec![id.clone(), s(&name), s(mode), s(&digest(&token))];
                run(conn, sql, [params, vec![s(&now), s(&now)]].concat())?;
                get_in(conn, &id)
            })
            .map_err(unique)?;
        Ok(issued(account, token))
    }

    /// `update(account_id, **changes)`: `name`, `enabled` and `access_mode`, checked as the
    /// original checks them, in the order given.
    pub fn update(
        &self,
        account_id: &PyValue,
        changes: &IndexMap<String, PyValue>,
    ) -> Result<Record, PyError> {
        let known = |key: &String| ["name", "enabled", "access_mode"].contains(&key.as_str());
        if changes.is_empty()
            || !changes.keys().all(known)
            || changes.values().any(|v| matches!(v, PyValue::Null))
        {
            return Err(value_error(FIELDS));
        }
        let mut normalized = changes.clone();
        if let Some(value) = normalized.get_mut("name") {
            *value = s(&name(value)?);
        }
        if let Some(value) = normalized.get_mut("access_mode") {
            *value = s(access_mode(value)?);
        }
        if normalized
            .get("enabled")
            .is_some_and(|v| !matches!(v, PyValue::Bool(_)))
        {
            return Err(value_error(ENABLED));
        }
        normalized.insert("updated_at".to_string(), s(&self.now()?));
        let assignments: Vec<String> = normalized.keys().map(|k| format!("{k}=?")).collect();
        let sql = format!(
            "UPDATE mcp_accounts SET {} WHERE id=?",
            assignments.join(",")
        );
        let mut params: Vec<PyValue> = normalized.into_values().collect();
        params.push(account_id.clone());
        self.db
            .transaction(|conn| {
                get_in(conn, account_id)?;
                run(conn, &sql, params)?;
                get_in(conn, account_id)
            })
            .map_err(unique)
    }

    /// `rotate(account_id)`: a new token for the account (`{"account": ..., "token": ...}`).
    pub fn rotate(&self, account_id: &PyValue) -> Result<PyValue, PyError> {
        let token = format!("{TOKEN_PREFIX}{}", (self.env.tokens)(32)?);
        let account = self.db.transaction(|conn| {
            get_in(conn, account_id)?;
            let sql = "UPDATE mcp_accounts SET token_hash=?,updated_at=? WHERE id=?";
            let params = vec![s(&digest(&token)), s(&self.now()?), account_id.clone()];
            run(conn, sql, params)?;
            get_in(conn, account_id)
        })?;
        Ok(issued(account, token))
    }

    /// `revoke(account_id)`: the account keeps no token.
    pub fn revoke(&self, account_id: &PyValue) -> Result<Record, PyError> {
        self.db.transaction(|conn| {
            get_in(conn, account_id)?;
            let sql = "UPDATE mcp_accounts SET token_hash=NULL,updated_at=? WHERE id=?";
            run(conn, sql, vec![s(&self.now()?), account_id.clone()])?;
            get_in(conn, account_id)
        })
    }

    /// `delete(account_id)`.
    pub fn delete(&self, account_id: &PyValue) -> Result<(), PyError> {
        self.db.transaction(|conn| {
            get_in(conn, account_id)?;
            run(
                conn,
                "DELETE FROM mcp_accounts WHERE id=?",
                vec![account_id.clone()],
            )?;
            Ok(())
        })
    }

    /// `authenticate(token)`: the enabled account of a token-shaped secret while the endpoint is
    /// on, or `None`. The last use is written at most once a minute, after a recheck inside the
    /// write transaction.
    pub fn authenticate(&self, token: &str) -> Result<Option<Record>, PyError> {
        if !token_shaped(token) {
            return Ok(None);
        }
        let (hash, now) = (digest(token), (self.env.clock)());
        let identified = |conn: &Connection| -> Result<Option<Record>, PyError> {
            if !enabled_in(conn)? {
                return Ok(None);
            }
            let sql = "SELECT * FROM mcp_accounts WHERE token_hash=? AND enabled=1";
            // The stored hash equals the digest (SQL `=` on text), so compare_digest holds.
            one(conn, sql, vec![s(&hash)])?
                .map(|row| public(&row))
                .transpose()
        };
        let stale = |account: &Record| -> Result<bool, PyError> {
            match field(account, "last_used_at")? {
                PyValue::Null => Ok(true),
                previous => Ok(now - timestamp(previous)? >= 60.0),
            }
        };
        let Some(account) = self.db.snapshot_read(identified)? else {
            return Ok(None);
        };
        if !stale(&account)? {
            return Ok(Some(account));
        }
        self.db.transaction(|conn| {
            let Some(mut account) = identified(conn)? else {
                return Ok(None);
            };
            if stale(&account)? {
                let at = s(&iso_time(now)?);
                account.insert("last_used_at".to_string(), at.clone());
                let sql = "UPDATE mcp_accounts SET last_used_at=? WHERE id=?";
                run(conn, sql, vec![at, field(&account, "id")?.clone()])?;
            }
            Ok(Some(account))
        })
    }
}

/// `{"account": account, "token": token}`.
fn issued(account: Record, token: String) -> PyValue {
    let mut out = IndexMap::new();
    out.insert("account".to_string(), PyValue::Dict(account));
    out.insert("token".to_string(), PyValue::Str(token));
    PyValue::Dict(out)
}

/// The checks the original makes on argument types, for a caller that holds Python values.
pub mod py {
    use super::{PyError, PyValue, SWITCH, value_error};

    /// `set_enabled`'s `type(enabled) is not bool`.
    pub fn switch(value: &PyValue) -> Result<bool, PyError> {
        match value {
            PyValue::Bool(b) => Ok(*b),
            _ => Err(value_error(SWITCH)),
        }
    }

    /// `authenticate`'s `isinstance(token, str)`: other values authenticate nobody.
    pub fn token(value: &PyValue) -> Option<&str> {
        match value {
            PyValue::Str(text) => Some(text),
            _ => None,
        }
    }
}
