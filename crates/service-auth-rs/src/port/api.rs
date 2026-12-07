//! The Rust API of `app/service_auth.py`: scoped, revocable credentials of independent server
//! integrations (GLOSSARY: service token `dtek_service_`).
//!
//! [`ServiceAuth`] is the original's class over db-rs's [`Database`]: the table
//! `integration_clients`, credential issue, rotation and revocation, `authenticate` with the
//! last use written at most once a minute, `authorize_mutation` inside a caller's write
//! transaction, `require` with its [`WindowLimiter`], and the one-time OE grant of the bot
//! identities. Methods return the original's dicts ([`Record`], `_public(row)` in its key
//! order). Errors are the original's Python exceptions ([`PyError`]); `require` also gives the
//! `HTTPException`s ([`HttpError`], with the private headers merged in). [`py`] holds the checks
//! the original makes on argument types, for a caller that holds Python values.

use db_rs::port::api::{self as db, Database};
use indexmap::IndexMap;
use notifications_rs::port::api::{Env, Record, all, field, int, iso_time, one, run, s, scalar};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use sources_rs::port::api::Source;
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

pub mod limiter;
pub mod original;
pub mod py;

pub use limiter::{Key, LimiterClock, WindowLimiter, monotonic};
use original::*;

/// `SCOPES`: every service permission.
#[rustfmt::skip]
pub const SCOPES: [&str; 9] = [
    "catalog:read", "states:read", "watches:write", "changes:read", "users:telegram-status",
    "users:subscriptions-import", "users:subscriptions-bootstrap", "users:read", "users:write",
];
/// `MAX_WATCHES`, `INTEGRATION_REQUESTS_PER_MINUTE`, `INTEGRATION_IP_REQUESTS_PER_MINUTE`.
pub const MAX_WATCHES: i64 = 5000;
pub const INTEGRATION_REQUESTS_PER_MINUTE: usize = 1000;
pub const INTEGRATION_IP_REQUESTS_PER_MINUTE: usize = 2000;
/// The prefix of a service token (`TOKEN_PATTERN`: the prefix and 43 URL-safe characters).
pub const TOKEN_PREFIX: &str = "dtek_service_";
/// `client_api.PRIVATE_HEADERS`.
pub const PRIVATE_HEADERS: [(&str, &str); 2] = [
    ("Cache-Control", "private, no-store"),
    ("Pragma", "no-cache"),
];
/// The `db_migrations` marker of `apply_bot_oe_defaults`.
pub const BOT_OE_MIGRATION: &str = "bot_oe_source_defaults_v1";
/// The messages of `ValueError("Unknown service permission")` and the `PermissionError`s of
/// `authorize_mutation`.
pub const UNKNOWN_SCOPE: &str = "Unknown service permission";
pub const AUTHENTICATION_CHANGED: &str = "Service authentication changed";
pub const PERMISSIONS_CHANGED: &str = "Service permissions changed";
const CHANGES: [&str; 5] = [
    "name",
    "enabled",
    "scopes",
    "allowed_sources",
    "max_watches",
];
const OE: &str = "oe_outage";

fn value_error(message: &str) -> PyError {
    PyError::new("ValueError", message)
}

/// An `HTTPException` of `require`: status, detail and headers in the original's order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpError {
    pub status: u16,
    pub detail: String,
    pub headers: Vec<(String, String)>,
}

impl HttpError {
    pub fn new(status: u16, detail: &str, headers: Vec<(String, String)>) -> Self {
        HttpError {
            status,
            detail: detail.to_string(),
            headers,
        }
    }

    /// `exc.headers = {**(exc.headers or {}), **PRIVATE_HEADERS}`.
    fn private(mut self) -> Self {
        for (name, value) in PRIVATE_HEADERS {
            match self.headers.iter_mut().find(|(n, _)| n == name) {
                Some(field) => field.1 = value.to_string(),
                None => self.headers.push((name.to_string(), value.to_string())),
            }
        }
        self
    }
}

/// Why `require` refused: an `HTTPException` or another exception of the original.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequireError {
    Http(HttpError),
    Py(PyError),
}

impl From<PyError> for RequireError {
    fn from(e: PyError) -> Self {
        RequireError::Py(e)
    }
}

/// What `require` reads of the Starlette request: the first `Authorization` field (latin-1
/// text) and `request.client.host` (`None` without a client). Its `Debug` never shows the
/// `Authorization` value.
#[derive(Clone, Copy, Default)]
pub struct Request<'a> {
    pub authorization: Option<&'a str>,
    pub client_host: Option<&'a str>,
}

impl std::fmt::Debug for Request<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let authorization = self.authorization.map(|_| "<redacted>");
        f.debug_struct("Request")
            .field("authorization", &authorization)
            .field("client_host", &self.client_host)
            .finish()
    }
}

/// `create`'s and `rotate`'s result: the client and the one-time token. Its `Debug` never shows
/// the token.
#[derive(Clone)]
pub struct Issued {
    pub client: Record,
    pub token: String,
}

impl std::fmt::Debug for Issued {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Issued")
            .field("client", &self.client)
            .field("token", &"dtek_service_<redacted>")
            .finish()
    }
}

impl Issued {
    /// `{"client": ..., "token": ...}`.
    pub fn to_py(&self) -> PyValue {
        let client = PyValue::Dict(self.client.clone());
        PyValue::Dict(IndexMap::from([
            ("client".to_string(), client),
            ("token".to_string(), s(&self.token)),
        ]))
    }
}

/// `_name(value)`: a str of 1..100 characters after `strip()`, without control characters; the
/// stripped text.
pub fn name(value: &PyValue) -> Result<String, PyError> {
    let PyValue::Str(text) = value else {
        return Err(value_error(NAME));
    };
    let stripped = py_text::strip(text);
    let control = text.chars().any(|c| (c as u32) < 32 || c as u32 == 127);
    if !(1..=100).contains(&stripped.chars().count()) || control {
        return Err(value_error(NAME));
    }
    Ok(stripped.to_string())
}

/// The str items of a list whose items must all be str, or `None`.
fn strs(values: &PyValue, max: usize) -> Option<Vec<&str>> {
    let PyValue::List(items) = values else {
        return None;
    };
    let items: Vec<&str> = items
        .iter()
        .map(|v| match v {
            PyValue::Str(t) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let unique = items.iter().collect::<HashSet<_>>().len() == items.len();
    ((1..=max).contains(&items.len()) && unique).then_some(items)
}

fn sorted(items: Vec<&str>) -> Vec<String> {
    let mut items: Vec<String> = items.into_iter().map(str::to_string).collect();
    items.sort();
    items
}

/// `_scopes(values)`: a list (or tuple) of 1..9 unique scopes of [`SCOPES`], sorted.
pub fn scopes(values: &PyValue) -> Result<Vec<String>, PyError> {
    strs(values, SCOPES.len())
        .filter(|items| items.iter().all(|t| SCOPES.contains(t)))
        .map(sorted)
        .ok_or_else(|| value_error(SCOPES_INVALID))
}

/// `SOURCE_PATTERN.fullmatch(value)`: `[a-z0-9][a-z0-9_-]{0,63}`.
pub fn is_source_id(text: &str) -> bool {
    let tail = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-';
    let bytes = text.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes.iter().all(tail)
}

/// `_sources(values)`: a list (or tuple) of 1..64 unique source ids, sorted.
pub fn sources(values: &PyValue) -> Result<Vec<String>, PyError> {
    strs(values, 64)
        .filter(|items| items.iter().all(|t| is_source_id(t)))
        .map(sorted)
        .ok_or_else(|| value_error(SOURCES_INVALID))
}

/// `_watch_limit(value)`: an int (not a bool) in 0..=5000.
pub fn watch_limit(value: &PyValue) -> Result<i64, PyError> {
    match value {
        PyValue::Int(PyInt::Small(i)) if (0..=MAX_WATCHES).contains(i) => Ok(*i),
        _ => Err(value_error(WATCHES_INVALID)),
    }
}

/// `_digest(token)`: SHA-256 of the token, lowercase hex (tokens are ASCII).
pub fn digest(token: &str) -> String {
    let hash = Sha256::digest(token.as_bytes());
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

/// `TOKEN_PATTERN.fullmatch(token)`.
pub fn is_service_token(token: &str) -> bool {
    let url_safe = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-';
    token
        .strip_prefix(TOKEN_PREFIX)
        .is_some_and(|rest| rest.len() == 43 && rest.as_bytes().iter().all(url_safe))
}

/// `json.dumps` of validated scopes or source ids (ASCII, nothing to escape).
fn dumps(items: &[String]) -> String {
    let quoted: Vec<String> = items.iter().map(|t| format!("\"{t}\"")).collect();
    format!("[{}]", quoted.join(", "))
}

/// `integration_source_ids(manager)`: the enabled sources the integration API can serve (OE
/// sources, and DTEK sources the address manager supports), sorted.
pub fn integration_source_ids(
    sources: &IndexMap<String, Source>,
    supported: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let served = |s: &&Source| s.adapter == OE || s.adapter == "dtek" && supported(&s.id);
    let ids = sources.values().filter(|s| s.enabled).filter(served);
    sorted(ids.map(|s| s.id.as_str()).collect())
}

/// `hmac.compare_digest(stored, digest)` of a stored `token_hash`.
fn compare_digest(stored: &PyValue, digest: &str) -> Result<bool, PyError> {
    match stored {
        PyValue::Str(t) if t.is_ascii() => Ok(admin_auth_rs::port::api::compare_digest(
            t.as_bytes(),
            digest.as_bytes(),
        )),
        PyValue::Str(_) => Err(PyError::new(
            "TypeError",
            "comparing strings with non-ASCII characters is not supported",
        )),
        other => Err(PyError::new(
            "TypeError",
            format!(
                "unsupported operand types(s) or combination of types: '{}' and 'str'",
                other.type_name()
            ),
        )),
    }
}

/// `item in container` for a str `item`.
pub fn contains(container: &PyValue, item: &str) -> Result<bool, PyError> {
    Ok(match container {
        PyValue::List(items) => items
            .iter()
            .any(|v| matches!(v, PyValue::Str(t) if t == item)),
        PyValue::Dict(map) => map.contains_key(item),
        PyValue::Str(text) => text.contains(item),
        other => {
            let name = other.type_name();
            let message = format!("argument of type '{name}' is not iterable");
            return Err(PyError::new("TypeError", message));
        }
    })
}

/// `json.loads(row[name])` of a TEXT column.
fn loads_field(row: &Record, name: &str) -> Result<PyValue, PyError> {
    match field(row, name)? {
        PyValue::Str(text) => db::loads(text),
        other => Err(PyError::new(
            "TypeError",
            format!(
                "the JSON object must be str, bytes or bytearray, not {}",
                other.type_name()
            ),
        )),
    }
}

/// `datetime.fromisoformat(previous).timestamp()` of `last_used_at`. A naive text is read as
/// UTC (the original reads it in local time; it writes only aware texts: README).
fn timestamp(previous: &PyValue) -> Result<f64, PyError> {
    let PyValue::Str(text) = previous else {
        let message = "fromisoformat: argument must be str";
        return Err(PyError::new("TypeError", message));
    };
    let (local, offset) =
        py_datetime::fromisoformat_checked(text).map_err(|e| PyError::new("ValueError", e))?;
    Ok((local.unix_us() - offset.unwrap_or(0)) as f64 / 1e6)
}

/// `_public(row)`: the client without its token hash.
pub fn public(row: &Record) -> Result<Record, PyError> {
    let mut out = Record::new();
    let mut put = |name: &str, value: PyValue| out.insert(name.to_string(), value);
    put("id", field(row, "id")?.clone());
    put("name", field(row, "name")?.clone());
    put("enabled", PyValue::Bool(field(row, "enabled")?.truthy()));
    put("scopes", loads_field(row, "scopes")?);
    put("allowed_sources", loads_field(row, "allowed_sources")?);
    put("max_watches", field(row, "max_watches")?.clone());
    let has_token = !matches!(field(row, "token_hash")?, PyValue::Null);
    put("has_token", PyValue::Bool(has_token));
    for name in ["created_at", "updated_at", "last_used_at"] {
        put(name, field(row, name)?.clone());
    }
    Ok(out)
}

/// `ServiceAuth.authorize_mutation(conn, client_id, token, scope)`: recheck a service identity
/// inside the caller's write transaction.
pub fn authorize_mutation(
    conn: &Connection,
    client_id: &str,
    token: &str,
    scope: &str,
) -> Result<(), PyError> {
    if !SCOPES.contains(&scope) {
        return Err(value_error(UNKNOWN_SCOPE));
    }
    if !is_service_token(token) {
        return Err(PyError::new("PermissionError", AUTHENTICATION_CHANGED));
    }
    let sql = "SELECT enabled,token_hash,scopes FROM integration_clients WHERE id=?";
    let allowed = match one(conn, sql, vec![s(client_id)])? {
        None => false,
        Some(row) => {
            field(&row, "enabled")?.truthy()
                && field(&row, "token_hash")?.truthy()
                && compare_digest(field(&row, "token_hash")?, &digest(token))?
                && contains(&loads_field(&row, "scopes")?, scope)?
        }
    };
    if allowed {
        Ok(())
    } else {
        Err(PyError::new("PermissionError", PERMISSIONS_CHANGED))
    }
}

/// `ServiceAuth(db, clock=..., limiter_clock=...)`.
pub struct ServiceAuth {
    pub db: Arc<Database>,
    env: Env,
    pub limiter: WindowLimiter,
}

impl ServiceAuth {
    /// `ServiceAuth(db)`: the wall clock, a monotonic limiter clock and OS tokens.
    pub fn new(db: Arc<Database>) -> Result<Self, PyError> {
        Self::with_env(db, Env::system(), monotonic())
    }

    /// `ServiceAuth(db, clock=env.clock, limiter_clock=limiter_clock)`, with `env.tokens` as
    /// `secrets.token_urlsafe`: makes the table in one transaction.
    pub fn with_env(
        db: Arc<Database>,
        env: Env,
        limiter_clock: LimiterClock,
    ) -> Result<Self, PyError> {
        let limiter = WindowLimiter::new(limiter_clock);
        db.transaction(|conn| run(conn, SCHEMA, Vec::new()).map(drop))?;
        Ok(ServiceAuth { db, env, limiter })
    }

    /// `_now()`.
    fn now(&self) -> Result<String, PyError> {
        iso_time((self.env.clock)())
    }

    fn token(&self) -> Result<String, PyError> {
        Ok(format!("{TOKEN_PREFIX}{}", (self.env.tokens)(32)?))
    }

    /// `apply_bot_oe_defaults(manager)`: once (marker [`BOT_OE_MIGRATION`]), grant the enabled
    /// OE sources to the bot identities; later explicit edits win.
    pub fn apply_bot_oe_defaults(
        &self,
        sources: &IndexMap<String, Source>,
        supported: &dyn Fn(&str) -> bool,
    ) -> Result<(), PyError> {
        let mut oe = Vec::new();
        for id in integration_source_ids(sources, supported) {
            let source = sources
                .get(&id)
                .ok_or_else(|| PyError::new("KeyError", py_text::repr(&id)))?;
            if source.adapter == OE {
                oe.push(id);
            }
        }
        if oe.is_empty() {
            return Ok(());
        }
        self.db.transaction(|conn| {
            let sql = "SELECT 1 FROM db_migrations WHERE name=?";
            if one(conn, sql, vec![s(BOT_OE_MIGRATION)])?.is_some() {
                return Ok(());
            }
            for row in all(conn, BOT_ROWS, Vec::new())? {
                let previous = py::source_set(&loads_field(&row, "allowed_sources")?)?;
                let mut union: BTreeSet<&str> = previous.iter().map(String::as_str).collect();
                union.extend(oe.iter().map(String::as_str));
                let union = PyValue::List(union.into_iter().map(s).collect());
                let allowed = self::sources(&union)?;
                if allowed.iter().collect::<HashSet<_>>() != previous.iter().collect() {
                    let sql =
                        "UPDATE integration_clients SET allowed_sources=?,updated_at=? WHERE id=?";
                    let id = field(&row, "id")?.clone();
                    run(conn, sql, vec![s(&dumps(&allowed)), s(&self.now()?), id])?;
                }
            }
            let sql = "INSERT INTO db_migrations(name) VALUES(?)";
            run(conn, sql, vec![s(BOT_OE_MIGRATION)]).map(drop)
        })
    }

    /// `_get(conn, client_id)`: the client, or `KeyError(client_id)`.
    pub fn get_in(conn: &Connection, client_id: &str) -> Result<Record, PyError> {
        let sql = "SELECT * FROM integration_clients WHERE id=?";
        match one(conn, sql, vec![s(client_id)])? {
            Some(row) => public(&row),
            None => Err(PyError::new("KeyError", py_text::repr(client_id))),
        }
    }

    /// `get(client_id)`.
    pub fn get(&self, client_id: &str) -> Result<Record, PyError> {
        self.db.read(|conn| Self::get_in(conn, client_id))
    }

    /// `list(limit=..., offset=...)`: ints, `limit` in 1..=500 and `offset` not negative.
    pub fn list(&self, limit: &PyValue, offset: &PyValue) -> Result<Vec<Record>, PyError> {
        let limit_ok = matches!(limit, PyValue::Int(PyInt::Small(1..=500)));
        let offset_ok = match offset {
            PyValue::Int(PyInt::Small(i)) => *i >= 0,
            PyValue::Int(PyInt::Big(text)) => !text.starts_with('-'),
            _ => false,
        };
        if !limit_ok || !offset_ok {
            return Err(value_error(PAGE_INVALID));
        }
        let sql =
            "SELECT * FROM integration_clients ORDER BY name COLLATE NOCASE,id LIMIT ? OFFSET ?";
        self.db.read(|conn| {
            let rows = all(conn, sql, vec![limit.clone(), offset.clone()])?;
            rows.iter().map(public).collect()
        })
    }

    /// `count()`.
    pub fn count(&self) -> Result<PyValue, PyError> {
        let sql = "SELECT count(*) FROM integration_clients";
        self.db.read(|conn| scalar(conn, sql, Vec::new()))
    }

    /// `active_client_ids()`: enabled clients with a token.
    pub fn active_client_ids(&self) -> Result<BTreeSet<String>, PyError> {
        let sql = "SELECT id FROM integration_clients WHERE enabled=1 AND token_hash IS NOT NULL";
        let rows = self.db.read(|conn| all(conn, sql, Vec::new()))?;
        let ids = rows.iter().map(|row| match field(row, "id")? {
            PyValue::Str(id) => Ok(id.clone()),
            other => Ok(other.repr()),
        });
        ids.collect()
    }

    /// `create(name, scopes, allowed_sources, max_watches=100)`: a new client and its token.
    pub fn create(
        &self,
        name: &PyValue,
        scopes: &PyValue,
        allowed_sources: &PyValue,
        max_watches: &PyValue,
    ) -> Result<Issued, PyError> {
        let (name, scopes) = (self::name(name)?, self::scopes(scopes)?);
        let allowed_sources = self::sources(allowed_sources)?;
        let max_watches = watch_limit(max_watches)?;
        let token = self.token()?;
        let client_id = (self.env.tokens)(18)?;
        let at = s(&self.now()?);
        let params = vec![
            s(&client_id),
            s(&name),
            s(&dumps(&scopes)),
            s(&dumps(&allowed_sources)),
            int(max_watches),
            s(&digest(&token)),
            at.clone(),
            at,
        ];
        let client = self.db.transaction(|conn| {
            run(conn, INSERT, params)?;
            Self::get_in(conn, &client_id)
        });
        Ok(Issued {
            client: name_taken(client)?,
            token,
        })
    }

    /// `update(client_id, **changes)`: the changed client.
    pub fn update(
        &self,
        client_id: &str,
        changes: &IndexMap<String, PyValue>,
    ) -> Result<Record, PyError> {
        let unknown = changes.keys().any(|k| !CHANGES.contains(&k.as_str()));
        let none = changes.values().any(|v| matches!(v, PyValue::Null));
        if changes.is_empty() || unknown || none {
            return Err(value_error(FIELDS_INVALID));
        }
        let mut normalized = changes.clone();
        if let Some(value) = changes.get("name") {
            normalized.insert("name".into(), s(&self::name(value)?));
        }
        if changes
            .get("enabled")
            .is_some_and(|v| !matches!(v, PyValue::Bool(_)))
        {
            return Err(value_error(ENABLED_INVALID));
        }
        if let Some(value) = changes.get("scopes") {
            normalized.insert("scopes".into(), s(&dumps(&self::scopes(value)?)));
        }
        if let Some(value) = changes.get("allowed_sources") {
            let ids = self::sources(value)?;
            normalized.insert("allowed_sources".into(), s(&dumps(&ids)));
        }
        if let Some(value) = changes.get("max_watches") {
            normalized.insert("max_watches".into(), int(watch_limit(value)?));
        }
        normalized.insert("updated_at".into(), s(&self.now()?));
        let assignments: Vec<String> = normalized.keys().map(|k| format!("{k}=?")).collect();
        let sql = format!(
            "UPDATE integration_clients SET {} WHERE id=?",
            assignments.join(",")
        );
        let mut params: Vec<PyValue> = normalized.into_values().collect();
        params.push(s(client_id));
        name_taken(self.db.transaction(|conn| {
            Self::get_in(conn, client_id)?;
            run(conn, &sql, params)?;
            Self::get_in(conn, client_id)
        }))
    }

    /// `rotate(client_id)`: a new token; the old one stops working at once.
    pub fn rotate(&self, client_id: &str) -> Result<Issued, PyError> {
        let token = self.token()?;
        self.db.transaction(|conn| {
            Self::get_in(conn, client_id)?;
            let sql = "UPDATE integration_clients SET token_hash=?,updated_at=? WHERE id=?";
            let params = vec![s(&digest(&token)), s(&self.now()?), s(client_id)];
            run(conn, sql, params)?;
            let client = Self::get_in(conn, client_id)?;
            Ok(Issued {
                client,
                token: token.clone(),
            })
        })
    }

    /// `revoke(client_id)`: the client without a token.
    pub fn revoke(&self, client_id: &str) -> Result<Record, PyError> {
        self.db.transaction(|conn| {
            Self::get_in(conn, client_id)?;
            let sql = "UPDATE integration_clients SET token_hash=NULL,updated_at=? WHERE id=?";
            run(conn, sql, vec![s(&self.now()?), s(client_id)])?;
            Self::get_in(conn, client_id)
        })
    }

    /// The enabled client of a token hash (`identified(conn)`).
    fn identified(conn: &Connection, token_hash: &str) -> Result<Option<Record>, PyError> {
        let sql = "SELECT * FROM integration_clients WHERE token_hash=? AND enabled=1";
        match one(conn, sql, vec![s(token_hash)])? {
            Some(row) if compare_digest(field(&row, "token_hash")?, token_hash)? => {
                public(&row).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// `authenticate(token)`: the enabled client of a service token, or `None`. The last use is
    /// written at most once a minute, after the identity is checked again inside the write.
    pub fn authenticate(&self, token: &str) -> Result<Option<Record>, PyError> {
        if !is_service_token(token) {
            return Ok(None);
        }
        let (token_hash, now) = (digest(token), (self.env.clock)());
        let fresh = |client: &Record| -> Result<bool, PyError> {
            match field(client, "last_used_at")? {
                PyValue::Null => Ok(false),
                previous => Ok(now - timestamp(previous)? < 60.0),
            }
        };
        let Some(client) = self.db.read(|conn| Self::identified(conn, &token_hash))? else {
            return Ok(None);
        };
        if fresh(&client)? {
            return Ok(Some(client));
        }
        self.db.transaction(|conn| {
            let Some(mut client) = Self::identified(conn, &token_hash)? else {
                return Ok(None);
            };
            if !fresh(&client)? {
                let at = s(&iso_time(now)?);
                client.insert("last_used_at".into(), at.clone());
                let sql = "UPDATE integration_clients SET last_used_at=? WHERE id=?";
                run(conn, sql, vec![at, field(&client, "id")?.clone()])?;
            }
            Ok(Some(client))
        })
    }

    /// `require(request, scope)`: the client of the request's bearer token with `scope`,
    /// counted by the limiter per client address (2000 a minute), per address for unknown
    /// tokens (30) and per client (1000). `HTTPException`s carry the private headers.
    pub fn require(&self, request: &Request<'_>, scope: &str) -> Result<Record, RequireError> {
        if !SCOPES.contains(&scope) {
            return Err(value_error(UNKNOWN_SCOPE).into());
        }
        self.screen(request, scope).map_err(|e| match e {
            RequireError::Http(e) => RequireError::Http(e.private()),
            other => other,
        })
    }

    fn screen(&self, request: &Request<'_>, scope: &str) -> Result<Record, RequireError> {
        let http = RequireError::Http;
        let ip_key = admin_auth_rs::port::api::client_key(request.client_host);
        let key = |kind: &str, value: &str| (kind.to_string(), value.to_string());
        let ip_limit = INTEGRATION_IP_REQUESTS_PER_MINUTE;
        self.limiter
            .check(key("ip", &ip_key), ip_limit, 60)
            .map_err(|e| http(limiter::too_many(e)))?;
        let authorization = request.authorization.unwrap_or("");
        let token = admin_auth_rs::port::api::bearer_token(authorization).unwrap_or_default();
        let Some(client) = self.authenticate(&token)? else {
            self.limiter
                .check(key("invalid", &ip_key), 30, 60)
                .map_err(|e| http(limiter::too_many(e)))?;
            let challenge = vec![("WWW-Authenticate".into(), "Bearer".into())];
            return Err(http(HttpError::new(401, TOKEN_REQUIRED, challenge)));
        };
        let id = match field(&client, "id")? {
            PyValue::Str(id) => id.clone(),
            other => other.repr(),
        };
        let limit = INTEGRATION_REQUESTS_PER_MINUTE;
        self.limiter
            .check(key("client", &id), limit, 60)
            .map_err(|e| http(limiter::too_many(e)))?;
        if !contains(field(&client, "scopes")?, scope)? {
            return Err(http(HttpError::new(403, SCOPE_MISSING, Vec::new())));
        }
        Ok(client)
    }
}

/// `except sqlite3.IntegrityError: raise ValueError("Інтеграція з такою назвою вже існує")`.
fn name_taken<R>(result: Result<R, PyError>) -> Result<R, PyError> {
    result.map_err(|e| match e.class {
        "IntegrityError" => value_error(NAME_TAKEN),
        _ => e,
    })
}

impl subscription_import_rs::port::api::Authorize for ServiceAuth {
    fn authorize_mutation(
        &self,
        conn: &Connection,
        client_id: &str,
        token: &str,
        scope: &str,
    ) -> Result<(), PyError> {
        authorize_mutation(conn, client_id, token, scope)
    }
}
