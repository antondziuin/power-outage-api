//! The Rust API of `app/client_db.py`: Telegram accounts, their hashed credentials (client
//! tokens `dtek_session_` and `dtek_api_`) and their private links to shared physical addresses
//! (GLOSSARY: client token, personal subscription).
//!
//! [`ClientStore`] is the original's class over db-rs's [`Database`]: it uses the database's
//! connection, lock and transactions, makes the address tables through address-db-rs and owns
//! a notifications-rs [`NotificationStore`]. Methods return the original's dicts: [`Record`] is
//! `dict(row)` in the table's own column order, with the keys the original adds. Errors are the
//! original's Python exceptions ([`PyError`]): `ClientDisabled` and `AddressLimitReached` (both
//! `ValueError` subclasses), `KeyError` of a foreign or missing id, the Ukrainian `ValueError`s,
//! and `sqlite3` errors with CPython's classes through py-sqlite. [`py`] holds the checks the
//! original makes on argument types, for a caller that holds Python values.

use db_rs::port::api::{self as db, Database};
use indexmap::IndexMap;
use notifications_rs::port::api::{
    self as notices, Env, NotificationStore, all, field, int, one, run, s, scalar,
};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::Connection;
use rusqlite::functions::FunctionFlags;
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub mod py;
pub mod sql;

pub use notifications_rs::port::api::{Record, reconcile};

/// `DEFAULT_ADDRESS_LIMIT`: personal addresses of a new account.
pub const DEFAULT_ADDRESS_LIMIT: i64 = 3;
/// `SESSION_TTL`: seconds a Mini App session lives.
pub const SESSION_TTL: i64 = 3600;
/// The class and message of `ClientDisabled`.
pub const CLIENT_DISABLED: (&str, &str) = (
    "ClientDisabled",
    "Обліковий запис заблоковано адміністратором",
);
/// The class of `AddressLimitReached`.
pub const ADDRESS_LIMIT_REACHED: &str = "AddressLimitReached";
const SESSION: &str = "dtek_session_";
const API: &str = "dtek_api_";
const LINK_CHANGES: &str = "Вкажіть назву або стан відстеження";
const LABEL: &str = "Назва має містити до 100 символів";
const ENABLED: &str = "enabled має бути true або false";
const USER_CHANGES: &str = "Вкажіть ліміт або стан користувача";
const LIMIT: &str = "Ліміт адрес має бути цілим числом від 0 до 1000";
/// The `ValueError` of `users` for parameters outside their sets.
pub const USERS_INVALID: &str = "Некоректні параметри списку користувачів";
/// `users(status=...)`, `subscriptions=`/`token=`, `direction=` values.
pub const STATUSES: [&str; 4] = ["all", "active", "blocked", "telegram_blocked"];
pub const PRESENCE: [&str; 3] = ["all", "with", "without"];
pub const DIRECTIONS: [&str; 2] = ["asc", "desc"];
/// `users(sort=...)` and the SQL each orders by.
#[rustfmt::skip]
pub const ORDERING: [(&str, &str); 6] = [
    ("created_at", "u.created_at"),
    ("last_login_at", "u.last_login_at"),
    ("name", "client_casefold(coalesce(nullif(trim(u.first_name || ' ' || u.last_name), ''), u.username))"),
    ("telegram_id", "u.telegram_id"),
    ("address_count", "address_count"),
    ("address_limit", "u.address_limit"),
];

fn error(class: &'static str, message: impl Into<String>) -> PyError {
    PyError::new(class, message)
}

fn value_error(message: &str) -> PyError {
    error("ValueError", message)
}

fn key_error(key: &PyValue) -> PyError {
    error("KeyError", key.repr())
}

/// `_digest(token)`: SHA-256 of the UTF-8 text, lowercase hex.
pub fn digest(token: &str) -> String {
    let hash = Sha256::digest(token.as_bytes());
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

/// `str.casefold` as the SQL function `client_casefold`: a non-text argument raises in the
/// original, which SQLite reports as "user-defined function raised exception".
fn register_casefold(conn: &Connection) -> Result<(), PyError> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    conn.create_scalar_function("client_casefold", 1, flags, |ctx| match ctx.get_raw(0) {
        rusqlite::types::ValueRef::Text(bytes) => {
            Ok(py_case::casefold(&String::from_utf8_lossy(bytes)))
        }
        _ => {
            let raised = std::io::Error::other("user-defined function raised exception");
            Err(rusqlite::Error::UserFunctionError(Box::new(raised)))
        }
    })
    .map_err(|e| py_sqlite::error(&e))
}

/// `datetime.fromisoformat(previous).timestamp()` of `last_api_at`. A naive text is read as UTC
/// (the original reads it in local time; the original itself writes only aware texts: README).
fn timestamp(previous: &PyValue) -> Result<f64, PyError> {
    let PyValue::Str(text) = previous else {
        return Err(error("TypeError", "fromisoformat: argument must be str"));
    };
    let (local, offset) =
        py_datetime::fromisoformat_checked(text).map_err(|e| error("ValueError", e))?;
    Ok((local.unix_us() - offset.unwrap_or(0)) as f64 / 1e6)
}

/// `bool(row[name])` of a dict.
fn flag(row: &Record, name: &str) -> Result<bool, PyError> {
    let value = row.get(name).ok_or_else(|| key_error(&s(name)))?;
    Ok(value.truthy())
}

/// `result[name] = bool(result[name])`.
fn to_bool(row: &mut Record, name: &str) -> Result<(), PyError> {
    let value = flag(row, name)?;
    row.insert(name.to_string(), PyValue::Bool(value));
    Ok(())
}

/// The first column of a row (`row[0]`).
fn first(row: &Record) -> PyValue {
    row.first().map_or(PyValue::Null, |(_, v)| v.clone())
}

/// `users(...)` as the typed API takes it: the original's keyword arguments.
#[derive(Clone, Debug)]
pub struct UserQuery<'a> {
    pub limit: i64,
    pub offset: i64,
    pub q: &'a str,
    pub status: &'a str,
    pub subscriptions: &'a str,
    pub token: &'a str,
    pub sort: &'a str,
    pub direction: &'a str,
}

impl Default for UserQuery<'_> {
    fn default() -> Self {
        UserQuery {
            limit: 100,
            offset: 0,
            q: "",
            status: "all",
            subscriptions: "all",
            token: "all",
            sort: "created_at",
            direction: "desc",
        }
    }
}

/// One page of `users`: `{"users": [...], "total": n}`.
#[derive(Debug)]
pub struct UserPage {
    pub users: Vec<Record>,
    pub total: PyValue,
}

impl UserPage {
    /// The original's dict.
    pub fn to_py(&self) -> PyValue {
        let users = self.users.iter().cloned().map(PyValue::Dict);
        PyValue::Dict(IndexMap::from([
            ("users".to_string(), PyValue::List(users.collect())),
            ("total".to_string(), self.total.clone()),
        ]))
    }
}

/// `ClientStore` (`client_db.py:61`).
pub struct ClientStore {
    pub db: Arc<Database>,
    pub env: Env,
    pub notifications: Arc<NotificationStore>,
}

impl ClientStore {
    /// `ClientStore(db)`: the address tables (address-db-rs), the `client_casefold` function and
    /// the account schema in one transaction, then the notification store; the wall clock.
    pub fn new(db: Arc<Database>) -> Result<Self, PyError> {
        Self::with_env(db, Env::system())
    }

    /// `ClientStore(db, clock=...)` with the clocks and tokens of `env`.
    pub fn with_env(db: Arc<Database>, env: Env) -> Result<Self, PyError> {
        address_db_rs::port::api::AddressStore::with_clock(Arc::clone(&db), env.utcnow.clone())?;
        db.transaction(|conn| {
            register_casefold(conn)?;
            for statement in sql::SCHEMA {
                run(conn, statement, vec![])?;
            }
            Ok(())
        })?;
        db.register_reader_init(Arc::new(register_casefold))?;
        let notifications = NotificationStore::with_env(Arc::clone(&db), env.clone())?;
        Ok(ClientStore {
            db,
            env,
            notifications: Arc::new(notifications),
        })
    }

    fn utcnow(&self) -> String {
        db::iso((self.env.utcnow)())
    }

    /// `_user(conn, user_id)`: the account with its address count, API token flag and Telegram
    /// block time; `KeyError` when it does not exist.
    pub fn user_in(conn: &Connection, user_id: &PyValue) -> Result<Record, PyError> {
        let sql = "SELECT u.*,
            (SELECT count(*) FROM client_subscriptions s WHERE s.user_id=u.id) AS address_count,
            EXISTS(SELECT 1 FROM client_credentials c WHERE c.user_id=u.id AND c.kind='api') AS has_api_token,
            (SELECT b.blocked_at FROM client_telegram_blocks b WHERE b.user_id=u.id) AS telegram_blocked_at
            FROM client_users u WHERE u.id=?";
        let mut row = one(conn, sql, vec![user_id.clone()])?.ok_or_else(|| key_error(user_id))?;
        to_bool(&mut row, "enabled")?;
        to_bool(&mut row, "has_api_token")?;
        Ok(row)
    }

    /// `_active(conn, user_id)`: [`ClientStore::user_in`], `ClientDisabled` for a blocked
    /// account.
    pub fn active_in(conn: &Connection, user_id: &PyValue) -> Result<Record, PyError> {
        let user = Self::user_in(conn, user_id)?;
        if !flag(&user, "enabled")? {
            return Err(error(CLIENT_DISABLED.0, CLIENT_DISABLED.1));
        }
        Ok(user)
    }

    /// `user(user_id)`.
    pub fn user(&self, user_id: i64) -> Result<Record, PyError> {
        self.db.read(|conn| Self::user_in(conn, &int(user_id)))
    }

    /// `login(telegram_user)`: create or refresh the account of a verified Telegram user and
    /// open a session (at most 10 per account); the session token and the account.
    pub fn login(&self, telegram_user: &Record) -> Result<(String, Record), PyError> {
        let now = (self.env.clock)();
        let at = s(&self.utcnow());
        let token = format!("{SESSION}{}", (self.env.tokens)(32)?);
        self.db.transaction(|conn| {
            let id = telegram_user
                .get("id")
                .ok_or_else(|| key_error(&s("id")))?;
            let sql = "SELECT id,enabled FROM client_users WHERE telegram_id=?";
            let row = one(conn, sql, vec![id.clone()])?;
            let names = ["first_name", "last_name", "username", "language_code"];
            let fields = names.map(|n| telegram_user.get(n).cloned().unwrap_or_else(|| s("")));
            let user_id = match row {
                None => {
                    let sql = "INSERT INTO client_users
                    (telegram_id,first_name,last_name,username,language_code,created_at,updated_at,last_login_at)
                    VALUES (?,?,?,?,?,?,?,?)";
                    let mut values = vec![id.clone()];
                    values.extend(fields);
                    values.extend([at.clone(), at.clone(), at.clone()]);
                    run(conn, sql, values)?;
                    int(conn.last_insert_rowid())
                }
                Some(row) => {
                    let user_id = field(&row, "id")?.clone();
                    if !field(&row, "enabled")?.truthy() {
                        return Err(error(CLIENT_DISABLED.0, CLIENT_DISABLED.1));
                    }
                    let sql = "UPDATE client_users SET first_name=?,last_name=?,username=?,language_code=?,
                    updated_at=?,last_login_at=? WHERE id=?";
                    let mut values = fields.to_vec();
                    values.extend([at.clone(), at.clone(), user_id.clone()]);
                    run(conn, sql, values)?;
                    user_id
                }
            };
            let sql = "DELETE FROM client_credentials WHERE kind='session' AND expires_at<=?";
            run(conn, sql, vec![PyValue::Float(now)])?;
            let sql = "DELETE FROM client_credentials WHERE token_hash IN
                (SELECT token_hash FROM client_credentials WHERE user_id=? AND kind='session'
                 ORDER BY created_at DESC LIMIT -1 OFFSET 9)";
            run(conn, sql, vec![user_id.clone()])?;
            let sql = "INSERT INTO client_credentials VALUES (?,?,?,?,?)";
            let expires = PyValue::Float(now + SESSION_TTL as f64);
            let values = vec![s(&digest(&token)), user_id.clone(), s("session"), PyValue::Float(now), expires];
            run(conn, sql, values)?;
            Ok((token.clone(), Self::user_in(conn, &user_id)?))
        })
    }

    /// `identified(conn)` of `authenticate`: the enabled account of a live credential.
    fn identified(
        conn: &Connection,
        token_hash: &str,
        session_only: bool,
        now: f64,
    ) -> Result<Option<Record>, PyError> {
        let sql = "SELECT c.user_id,c.kind,c.expires_at,u.enabled
                FROM client_credentials c JOIN client_users u ON u.id=c.user_id WHERE token_hash=?";
        let Some(row) = one(conn, sql, vec![s(token_hash)])? else {
            return Ok(None);
        };
        let enabled = field(&row, "enabled")?.truthy();
        if !enabled
            || (session_only && !matches!(field(&row, "kind")?, PyValue::Str(k) if k == "session"))
        {
            return Ok(None);
        }
        let expired = match field(&row, "expires_at")? {
            PyValue::Null => false,
            PyValue::Int(PyInt::Small(i)) => *i as f64 <= now,
            PyValue::Float(x) => *x <= now,
            other => {
                let kind = other.type_name();
                let message =
                    format!("'<=' not supported between instances of '{kind}' and 'float'");
                return Err(error("TypeError", message));
            }
        };
        if expired {
            return Ok(None);
        }
        let user = Self::user_in(conn, field(&row, "user_id")?)?;
        Ok(flag(&user, "enabled")?.then_some(user))
    }

    /// `authenticate(token, session_only=...)`: the account of a live credential, or `None`.
    /// The last use is written at most once a minute.
    pub fn authenticate(&self, token: &str, session_only: bool) -> Result<Option<Record>, PyError> {
        let suffix = token
            .strip_prefix(SESSION)
            .or_else(|| (!session_only).then(|| token.strip_prefix(API)).flatten());
        let Some(suffix) = suffix else {
            return Ok(None);
        };
        if token.len() > 128
            || suffix.is_empty()
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return Ok(None);
        }
        let now = (self.env.clock)();
        let token_hash = digest(token);
        let fresh = |user: &Record| -> Result<bool, PyError> {
            match user
                .get("last_api_at")
                .ok_or_else(|| key_error(&s("last_api_at")))?
            {
                PyValue::Null => Ok(false),
                previous => Ok(now - timestamp(previous)? < 60.0),
            }
        };
        let read = self
            .db
            .read(|conn| Self::identified(conn, &token_hash, session_only, now))?;
        let Some(user) = read else {
            return Ok(None);
        };
        if fresh(&user)? {
            return Ok(Some(user));
        }
        self.db.transaction(|conn| {
            let Some(mut user) = Self::identified(conn, &token_hash, session_only, now)? else {
                return Ok(None);
            };
            if !fresh(&user)? {
                let at = s(&notices::iso_time(now)?);
                user.insert("last_api_at".to_string(), at.clone());
                let sql = "UPDATE client_users SET last_api_at=? WHERE id=?";
                run(conn, sql, vec![at, field(&user, "id")?.clone()])?;
            }
            Ok(Some(user))
        })
    }

    /// `issue_token(user_id)`: replace the account's API token; the new token.
    pub fn issue_token(&self, user_id: i64) -> Result<String, PyError> {
        let token = format!("{API}{}", (self.env.tokens)(32)?);
        self.db.transaction(|conn| {
            Self::active_in(conn, &int(user_id))?;
            let sql = "DELETE FROM client_credentials WHERE user_id=? AND kind='api'";
            run(conn, sql, vec![int(user_id)])?;
            let sql = "INSERT INTO client_credentials VALUES (?,?,?,?,NULL)";
            let now = PyValue::Float((self.env.clock)());
            run(
                conn,
                sql,
                vec![s(&digest(&token)), int(user_id), s("api"), now],
            )?;
            Ok(())
        })?;
        Ok(token)
    }

    /// `revoke_token(user_id)`.
    pub fn revoke_token(&self, user_id: i64) -> Result<(), PyError> {
        self.db.transaction(|conn| {
            Self::user_in(conn, &int(user_id))?;
            let sql = "DELETE FROM client_credentials WHERE user_id=? AND kind='api'";
            run(conn, sql, vec![int(user_id)]).map(drop)
        })
    }

    /// `_link_dict(row)`.
    fn link(mut row: Record) -> Result<Record, PyError> {
        to_bool(&mut row, "enabled")?;
        Ok(row)
    }

    /// `_links(conn, user_id)`: the account's links with their physical address.
    pub fn links_in(conn: &Connection, user_id: &PyValue) -> Result<Vec<Record>, PyError> {
        let sql = "SELECT s.*,
            a.source_id,a.settlement,a.street,a.building,a.last_checked_at,a.last_error
            FROM client_subscriptions s JOIN address_subscriptions a ON a.id=s.address_subscription_id
            WHERE s.user_id=? ORDER BY s.id";
        all(conn, sql, vec![user_id.clone()])?
            .into_iter()
            .map(Self::link)
            .collect()
    }

    /// `subscriptions(user_id)`.
    pub fn subscriptions(&self, user_id: i64) -> Result<Vec<Record>, PyError> {
        self.db.read(|conn| Self::links_in(conn, &int(user_id)))
    }

    /// `subscription(user_id, link_id)`: `KeyError` for a foreign or missing link.
    pub fn subscription(&self, user_id: i64, link_id: i64) -> Result<Record, PyError> {
        self.db.read(|conn| {
            let sql = "SELECT s.*,a.source_id,a.settlement,a.street,a.building,
                a.last_checked_at,a.last_error FROM client_subscriptions s
                JOIN address_subscriptions a ON a.id=s.address_subscription_id
                WHERE s.user_id=? AND s.id=?";
            let row = one(conn, sql, vec![int(user_id), int(link_id)])?;
            Self::link(row.ok_or_else(|| key_error(&int(link_id)))?)
        })
    }

    /// `check_quota(user_id, source, settlement, street, building)`.
    pub fn check_quota(
        &self,
        user_id: i64,
        source: &str,
        settlement: &str,
        street: &str,
        building: &str,
    ) -> Result<(), PyError> {
        let place = [source, settlement, street, building];
        self.db
            .read(|conn| Self::check_quota_in(conn, user_id, place))
    }

    /// `_check_quota(conn, ...)`: an address the account has not linked yet needs a free slot.
    pub fn check_quota_in(
        conn: &Connection,
        user_id: i64,
        place: [&str; 4],
    ) -> Result<(), PyError> {
        let user = Self::active_in(conn, &int(user_id))?;
        let sql = "SELECT s.id FROM client_subscriptions s
            JOIN address_subscriptions a ON a.id=s.address_subscription_id
            WHERE s.user_id=? AND a.source_id=? AND a.settlement=? AND a.street=? AND a.building=?";
        let mut values = vec![int(user_id)];
        values.extend(place.map(s));
        if one(conn, sql, values)?.is_some() {
            return Ok(());
        }
        let count = user
            .get("address_count")
            .ok_or_else(|| key_error(&s("address_count")))?;
        let limit = user
            .get("address_limit")
            .ok_or_else(|| key_error(&s("address_limit")))?;
        let full = match (count, limit) {
            (PyValue::Int(PyInt::Small(c)), PyValue::Int(PyInt::Small(l))) => c >= l,
            _ => return Err(error("TypeError", "a non-int address count is not carried")),
        };
        if full {
            let message = format!("Досягнуто ліміт адрес: {}", limit.py_str());
            return Err(error(ADDRESS_LIMIT_REACHED, message));
        }
        Ok(())
    }

    /// `link_address(user_id, source, settlement, street, building, label="")`: link the
    /// account to the physical address (created client-owned when new); the link.
    pub fn link_address(
        &self,
        user_id: i64,
        source: &str,
        settlement: &str,
        street: &str,
        building: &str,
        label: &str,
    ) -> Result<Record, PyError> {
        let at = s(&self.utcnow());
        let link_id = self.db.transaction(|conn| {
            Self::check_quota_in(conn, user_id, [source, settlement, street, building])?;
            let place = || vec![s(source), s(settlement), s(street), s(building)];
            let sql = "SELECT id FROM address_subscriptions WHERE
                source_id=? AND settlement=? AND street=? AND building=?";
            let physical = match one(conn, sql, place())? {
                None => {
                    let sql = "INSERT INTO address_subscriptions
                    (source_id,settlement,street,building,admin_managed,created_at,updated_at)
                    VALUES (?,?,?,?,0,?,?)";
                    let mut values = place();
                    values.extend([at.clone(), at.clone()]);
                    run(conn, sql, values)?;
                    int(conn.last_insert_rowid())
                }
                Some(row) => field(&row, "id")?.clone(),
            };
            let sql = "INSERT INTO client_subscriptions
                (user_id,address_subscription_id,label,created_at,updated_at) VALUES (?,?,?,?,?)
                ON CONFLICT(user_id,address_subscription_id) DO NOTHING";
            let values = vec![
                int(user_id),
                physical.clone(),
                s(label),
                at.clone(),
                at.clone(),
            ];
            run(conn, sql, values)?;
            let sql =
                "SELECT id FROM client_subscriptions WHERE user_id=? AND address_subscription_id=?";
            let link_id = scalar(conn, sql, vec![int(user_id), physical.clone()])?;
            reconcile(conn, &physical, &self.env.utcnow)?;
            Ok(link_id)
        })?;
        match link_id {
            PyValue::Int(PyInt::Small(id)) => self.subscription(user_id, id),
            other => Err(error(
                "TypeError",
                format!("a {} id is not carried", other.type_name()),
            )),
        }
    }

    /// The `UPDATE ... SET k=?,...,updated_at=?` of `**changes`, in their order.
    fn assignments(changes: &IndexMap<String, PyValue>, at: PyValue) -> (String, Vec<PyValue>) {
        let mut keys: Vec<&str> = changes.keys().map(String::as_str).collect();
        keys.push("updated_at");
        let text = keys
            .iter()
            .map(|k| format!("{k}=?"))
            .collect::<Vec<_>>()
            .join(",");
        let mut values: Vec<PyValue> = changes.values().cloned().collect();
        values.push(at);
        (text, values)
    }

    /// `update_subscription(user_id, link_id, **changes)`: `label` (at most 100 characters)
    /// and `enabled` of one link; the link.
    pub fn update_subscription(
        &self,
        user_id: i64,
        link_id: i64,
        changes: &IndexMap<String, PyValue>,
    ) -> Result<Record, PyError> {
        if changes.is_empty() || changes.keys().any(|k| k != "label" && k != "enabled") {
            return Err(value_error(LINK_CHANGES));
        }
        if let Some(label) = changes.get("label")
            && !matches!(label, PyValue::Str(t) if t.chars().count() <= 100)
        {
            return Err(value_error(LABEL));
        }
        if changes
            .get("enabled")
            .is_some_and(|e| !matches!(e, PyValue::Bool(_)))
        {
            return Err(value_error(ENABLED));
        }
        self.db.transaction(|conn| {
            Self::active_in(conn, &int(user_id))?;
            let sql =
                "SELECT address_subscription_id FROM client_subscriptions WHERE user_id=? AND id=?";
            let row = one(conn, sql, vec![int(user_id), int(link_id)])?;
            let row = row.ok_or_else(|| key_error(&int(link_id)))?;
            let (set, mut values) = Self::assignments(changes, s(&self.utcnow()));
            values.extend([int(user_id), int(link_id)]);
            let sql = format!("UPDATE client_subscriptions SET {set} WHERE user_id=? AND id=?");
            run(conn, &sql, values)?;
            reconcile(conn, &first(&row), &self.env.utcnow)
        })?;
        self.subscription(user_id, link_id)
    }

    /// `delete_subscription(user_id, link_id)`.
    pub fn delete_subscription(&self, user_id: i64, link_id: i64) -> Result<(), PyError> {
        self.db.transaction(|conn| {
            Self::active_in(conn, &int(user_id))?;
            let ids = || vec![int(user_id), int(link_id)];
            let sql =
                "SELECT address_subscription_id FROM client_subscriptions WHERE user_id=? AND id=?";
            let row = one(conn, sql, ids())?.ok_or_else(|| key_error(&int(link_id)))?;
            let sql = "DELETE FROM client_subscriptions WHERE user_id=? AND id=?";
            run(conn, sql, ids())?;
            reconcile(conn, &first(&row), &self.env.utcnow)
        })
    }

    /// `users(limit=..., offset=..., q=..., status=..., subscriptions=..., token=..., sort=...,
    /// direction=...)`: one page of accounts with their links, on one snapshot.
    pub fn users(&self, query: &UserQuery<'_>) -> Result<UserPage, PyError> {
        let ordering = ORDERING.iter().find(|(k, _)| *k == query.sort);
        let (Some((_, ordering)), true) = (
            ordering,
            STATUSES.contains(&query.status)
                && PRESENCE.contains(&query.subscriptions)
                && PRESENCE.contains(&query.token)
                && DIRECTIONS.contains(&query.direction)
                && query.q.chars().count() <= 200,
        ) else {
            return Err(value_error(USERS_INVALID));
        };
        let (mut conditions, mut params) = (Vec::new(), Vec::new());
        match query.status {
            "active" | "blocked" => {
                conditions.push("u.enabled=?".to_string());
                params.push(int((query.status == "active").into()));
            }
            "telegram_blocked" => conditions.push(
                "EXISTS(SELECT 1 FROM client_telegram_blocks b WHERE b.user_id=u.id)".to_string(),
            ),
            _ => {}
        }
        let not = |value: &str| if value == "without" { "NOT " } else { "" };
        if query.subscriptions != "all" {
            let exists = "EXISTS(SELECT 1 FROM client_subscriptions s WHERE s.user_id=u.id)";
            conditions.push(format!("{}{exists}", not(query.subscriptions)));
        }
        if query.token != "all" {
            let exists =
                "EXISTS(SELECT 1 FROM client_credentials c WHERE c.user_id=u.id AND c.kind='api')";
            conditions.push(format!("{}{exists}", not(query.token)));
        }
        let q = py_case::casefold(py_text::strip(query.q));
        if !q.is_empty() {
            conditions.push(
                "(instr(client_casefold(trim(u.first_name || ' ' || u.last_name)), ?) > 0
                OR instr(client_casefold(u.username), ?) > 0 OR instr(CAST(u.telegram_id AS TEXT), ?) > 0
                OR EXISTS(SELECT 1 FROM client_subscriptions s
                    JOIN address_subscriptions a ON a.id=s.address_subscription_id
                    WHERE s.user_id=u.id AND instr(client_casefold(s.label || ' ' || a.source_id || ' ' ||
                        a.settlement || ' ' || a.street || ' ' || a.building), ?) > 0))"
                    .to_string(),
            );
            let handle = q.strip_prefix('@').filter(|h| !h.is_empty()).unwrap_or(&q);
            params.extend([s(&q), s(handle), s(&q), s(&q)]);
        }
        let filter = if conditions.is_empty() {
            "1=1".to_string()
        } else {
            conditions.join(" AND ")
        };
        let direction = query.direction.to_uppercase();
        let order = format!("{ordering} {direction}, u.id {direction}");
        self.db.snapshot_read(|conn| {
            let sql = format!("SELECT count(*) FROM client_users u WHERE {filter}");
            let total = scalar(conn, &sql, params.clone())?;
            let sql = format!(
                "SELECT u.id,
                (SELECT count(*) FROM client_subscriptions s WHERE s.user_id=u.id) AS address_count
                FROM client_users u WHERE {filter} ORDER BY {order} LIMIT ? OFFSET ?"
            );
            let mut values = params.clone();
            values.extend([int(query.limit), int(query.offset)]);
            let mut users = Vec::new();
            for row in all(conn, &sql, values)? {
                let id = first(&row);
                let mut user = Self::user_in(conn, &id)?;
                let links = Self::links_in(conn, &id)?.into_iter().map(PyValue::Dict);
                user.insert("subscriptions".to_string(), PyValue::List(links.collect()));
                users.push(user);
            }
            Ok(UserPage { users, total })
        })
    }

    /// `update_user(user_id, **changes)`: `address_limit` (0..=1000) and `enabled`; blocking
    /// revokes every credential; the account.
    pub fn update_user(
        &self,
        user_id: i64,
        changes: &IndexMap<String, PyValue>,
    ) -> Result<Record, PyError> {
        if changes.is_empty()
            || changes
                .keys()
                .any(|k| k != "address_limit" && k != "enabled")
        {
            return Err(value_error(USER_CHANGES));
        }
        if let Some(limit) = changes.get("address_limit")
            && !matches!(limit, PyValue::Int(PyInt::Small(l)) if (0..=1000).contains(l))
        {
            return Err(value_error(LIMIT));
        }
        if changes
            .get("enabled")
            .is_some_and(|e| !matches!(e, PyValue::Bool(_)))
        {
            return Err(value_error(ENABLED));
        }
        self.db.transaction(|conn| {
            let id = int(user_id);
            Self::user_in(conn, &id)?;
            let (set, mut values) = Self::assignments(changes, s(&self.utcnow()));
            values.push(id.clone());
            run(
                conn,
                &format!("UPDATE client_users SET {set} WHERE id=?"),
                values,
            )?;
            if matches!(changes.get("enabled"), Some(PyValue::Bool(false))) {
                let sql = "DELETE FROM client_credentials WHERE user_id=?";
                run(conn, sql, vec![id.clone()])?;
            }
            let sql = "SELECT address_subscription_id FROM client_subscriptions WHERE user_id=?";
            for row in all(conn, sql, vec![id.clone()])? {
                reconcile(conn, &first(&row), &self.env.utcnow)?;
            }
            Self::user_in(conn, &id)
        })
    }
}
