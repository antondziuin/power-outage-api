//! The Rust API of `app/notifications.py`: durable owner notices of streets missing from the
//! provider's catalogue, and their independent delivery queues per channel (GLOSSARY: owner
//! notice, delivery queue).
//!
//! [`NotificationStore`] is the original's class over db-rs's [`Database`]: it uses the
//! database's connection, lock and transactions. Methods return the original's dicts:
//! [`Record`] is `dict(row)` in the table's own column order, with the keys the original adds.
//! Errors are the original's Python exceptions ([`PyError`]: class and message; `sqlite3`
//! errors with CPython's classes through py-sqlite). [`py`] holds the checks the original makes
//! on argument types, for a caller that holds Python values (the harness).
//!
//! [`reconcile`] is client_db.py's `ClientStore._reconcile`: notifications.py imports it lazily
//! from client_db.py, which imports notifications.py, so the port keeps it here and client-db-rs
//! calls it (the two units are two crates; client-db-rs depends on this one).

use db_rs::port::api::{self as db, Clock, Database};
use indexmap::IndexMap;
use py_value::{PyError, PyInt, PyValue};
use rusqlite::Connection;
use rusqlite::types::Value;
use std::collections::BTreeSet;
use std::sync::Arc;

pub mod py;
pub mod sql;

pub use sql::{MESSAGE, TITLE};

/// A dict the original returns: `dict(row)` plus the keys it adds, in Python's key order.
pub type Record = IndexMap<String, PyValue>;
/// `time.time`: where a store reads the time (seconds since the epoch).
pub type TimeClock = Arc<dyn Fn() -> f64 + Send + Sync>;
/// `secrets.token_urlsafe(n)`.
pub type Tokens = Arc<dyn Fn(usize) -> Result<String, PyError> + Send + Sync>;
/// An exact (settlement, street) pair of a catalogue.
pub type Street = (String, String);

/// `sorted(CHANNELS)`.
pub const CHANNELS: [&str; 2] = ["mqtt", "telegram"];
/// The `last_error` of a Telegram delivery whose owner blocked the bot.
pub const BLOCKED_ERROR: &str = "Telegram bot was blocked by the user";
const NO_KEY: &str = "No item with that key";

/// The clocks and the token source of a store (`clock=`, `utcnow`, `secrets`).
#[derive(Clone)]
pub struct Env {
    pub clock: TimeClock,
    pub utcnow: Clock,
    pub tokens: Tokens,
}

impl Env {
    /// `time.time`, `datetime.now(timezone.utc)` and `secrets.token_urlsafe`.
    pub fn system() -> Self {
        Env {
            clock: Arc::new(|| {
                let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
                since.map_or(0.0, |d| d.as_secs_f64())
            }),
            utcnow: db::system_clock(),
            tokens: Arc::new(token_urlsafe),
        }
    }
}

/// `secrets.token_urlsafe(nbytes)`: `nbytes` bytes of the OS CSPRNG, URL-safe base64 without
/// padding.
pub fn token_urlsafe(nbytes: usize) -> Result<String, PyError> {
    use base64::Engine;
    let mut bytes = vec![0u8; nbytes];
    getrandom::fill(&mut bytes).map_err(|e| PyError::new("OSError", e.to_string()))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

fn error(class: &'static str, message: impl Into<String>) -> PyError {
    PyError::new(class, message)
}

fn value_error(message: &str) -> PyError {
    error("ValueError", message)
}

/// A Python str.
pub fn s(text: &str) -> PyValue {
    PyValue::Str(text.to_string())
}

/// A Python int.
pub fn int(i: i64) -> PyValue {
    PyValue::Int(PyInt::Small(i))
}

/// `iso(datetime.fromtimestamp(now, timezone.utc))`: UTC, whole seconds, `+00:00`.
pub fn iso_time(now: f64) -> Result<String, PyError> {
    let (seconds, us) = py_datetime::timestamp_parts(now).ok_or_else(|| {
        error(
            if now.is_nan() {
                "ValueError"
            } else {
                "OverflowError"
            },
            "timestamp out of range for platform time_t",
        )
    })?;
    // The Windows CRT gmtime refuses times after 3001-01-19T21:59:59Z (py-datetime).
    if cfg!(windows) && !(-43_200..=32_536_850_399).contains(&seconds) {
        return Err(error("OSError", "[Errno 22] Invalid argument"));
    }
    let at = jiff::Timestamp::new(seconds, (us * 1000) as i32)
        .map_err(|_| error("ValueError", "year is out of range"))?;
    Ok(db::iso(at))
}

/// A cell as the Python value `sqlite3` hands back (BLOBs are not carried: README).
fn cell(value: Value) -> Result<PyValue, PyError> {
    Ok(match value {
        Value::Null => PyValue::Null,
        Value::Integer(i) => int(i),
        Value::Real(x) => PyValue::Float(x),
        Value::Text(t) => PyValue::Str(t),
        Value::Blob(_) => return Err(error("TypeError", "a BLOB cell is not carried")),
    })
}

/// `for row in conn.execute(sql, params)`, each row handed to `f` as `dict(row)` until it
/// returns `false` (a repeated column name keeps its first value, as `dict(row)` does).
pub fn each(
    conn: &Connection,
    sql: &str,
    params: Vec<PyValue>,
    mut f: impl FnMut(Record) -> Result<bool, PyError>,
) -> Result<(), PyError> {
    let mut prepared = py_sqlite::prepare(conn, sql)?;
    let mut cursor = prepared.execute(&PyValue::List(params))?;
    let names = cursor.names().to_vec();
    while let Some(values) = cursor.next_row()? {
        let mut row = Record::new();
        for (name, value) in names.iter().zip(values) {
            let value = cell(value)?;
            row.entry(name.clone()).or_insert(value);
        }
        if !f(row)? {
            break;
        }
    }
    Ok(())
}

/// `.fetchall()`.
pub fn all(conn: &Connection, sql: &str, params: Vec<PyValue>) -> Result<Vec<Record>, PyError> {
    let mut rows = Vec::new();
    each(conn, sql, params, |row| {
        rows.push(row);
        Ok(true)
    })?;
    Ok(rows)
}

/// `.fetchone()`.
pub fn one(conn: &Connection, sql: &str, params: Vec<PyValue>) -> Result<Option<Record>, PyError> {
    let mut first = None;
    each(conn, sql, params, |row| {
        first = Some(row);
        Ok(false)
    })?;
    Ok(first)
}

/// `.fetchone()[0]` of a query that always has a row (`count(*)`, `EXISTS`).
pub fn scalar(conn: &Connection, sql: &str, params: Vec<PyValue>) -> Result<PyValue, PyError> {
    let row = one(conn, sql, params)?;
    let first = row.and_then(|r| r.into_iter().next().map(|(_, v)| v));
    first.ok_or_else(|| error("TypeError", "'NoneType' object is not subscriptable"))
}

/// `conn.execute(sql, params).rowcount` of a statement without rows.
pub fn run(conn: &Connection, sql: &str, params: Vec<PyValue>) -> Result<u64, PyError> {
    each(conn, sql, params, |_| Ok(false))?;
    Ok(conn.changes())
}

/// `row[name]` of a `sqlite3.Row`.
pub fn field<'r>(row: &'r Record, name: &str) -> Result<&'r PyValue, PyError> {
    row.get(name).ok_or_else(|| error("IndexError", NO_KEY))
}

/// `row[name]` of a column that holds an int (ids, counts).
pub fn int_field(row: &Record, name: &str) -> Result<i64, PyError> {
    match field(row, name)? {
        PyValue::Int(PyInt::Small(i)) => Ok(*i),
        other => Err(error(
            "TypeError",
            format!("a {} id is not carried", other.type_name()),
        )),
    }
}

fn text_field(row: &Record, name: &str) -> Result<String, PyError> {
    match field(row, name)? {
        PyValue::Str(text) => Ok(text.clone()),
        other => Err(error(
            "TypeError",
            format!("a {} text is not carried", other.type_name()),
        )),
    }
}

/// `int(value)` of a count.
fn count(value: &PyValue) -> i64 {
    match value {
        PyValue::Int(PyInt::Small(i)) => *i,
        PyValue::Bool(b) => i64::from(*b),
        _ => 0,
    }
}

/// `_channel(value)`.
pub fn check_channel(value: &str) -> Result<&'static str, PyError> {
    CHANNELS
        .into_iter()
        .find(|c| *c == value)
        .ok_or_else(|| value_error("Unknown notification channel"))
}

/// The checks `_streets` makes on one pair: at most 512 characters, no control character below
/// U+0020, and not both blank.
pub fn check_street(settlement: &str, street: &str) -> Result<(), PyError> {
    for part in [settlement, street] {
        if part.chars().count() > 512 || part.chars().any(|c| u32::from(c) < 32) {
            return Err(value_error("Invalid settlement/street pair"));
        }
    }
    if py_text::strip(settlement).is_empty() && py_text::strip(street).is_empty() {
        return Err(value_error("Empty settlement/street pair"));
    }
    Ok(())
}

/// The source check of `sync_catalog`: a non-empty str of at most 64 characters.
pub fn check_source_id(source_id: &str) -> Result<(), PyError> {
    if source_id.is_empty() || source_id.chars().count() > 64 {
        return Err(value_error("Invalid source_id"));
    }
    Ok(())
}

/// The delivery diagnostic of `delivery_failed`: Telegram bot tokens and Bearer credentials
/// replaced by `[redacted]`, at most 500 characters.
pub fn redact(error: &str) -> String {
    let text: Vec<char> = error.chars().collect();
    let once = substitute(&text, telegram_url);
    let twice = substitute(&once, bearer);
    twice.into_iter().take(500).collect()
}

/// `re.sub(pattern, r"\1[redacted]", text)` for a pattern given as a matcher: at `i` it
/// returns the end of group 1 and of the whole match.
/// A pattern at a position: the end of group 1 and of the match.
type Matcher = fn(&[char], usize) -> Option<(usize, usize)>;

fn substitute(text: &[char], matcher: Matcher) -> Vec<char> {
    let (mut out, mut i) = (Vec::with_capacity(text.len()), 0);
    while i < text.len() {
        if let Some((group, end)) = matcher(text, i) {
            out.extend_from_slice(&text[i..group]);
            out.extend("[redacted]".chars());
            i = end;
        } else {
            out.push(text[i]);
            i += 1;
        }
    }
    out
}

/// A pattern character under `(?i)`: CPython also folds U+0130 and U+0131 to `i`, U+017F to
/// `s`.
fn folds(pattern: char, c: char) -> bool {
    c == pattern
        || c == pattern.to_ascii_uppercase()
        || (pattern == 'i' && matches!(c, '\u{130}' | '\u{131}'))
        || (pattern == 's' && c == '\u{17f}')
}

/// `literal` at `i` under `(?i)`; where it ends.
fn literal(text: &[char], i: usize, literal: &str) -> Option<usize> {
    let mut at = i;
    for pattern in literal.chars() {
        let c = *text.get(at)?;
        if !folds(pattern, c) {
            return None;
        }
        at += 1;
    }
    Some(at)
}

/// How many characters from `i` on satisfy `test` (`+` needs at least one).
fn run_of(text: &[char], i: usize, test: impl Fn(char) -> bool) -> Option<usize> {
    let n = text[i.min(text.len())..]
        .iter()
        .take_while(|c| test(**c))
        .count();
    (n > 0).then_some(i + n)
}

/// `(?i)(https?://api\.telegram\.org/bot)[^/\s]+`.
fn telegram_url(text: &[char], i: usize) -> Option<(usize, usize)> {
    let http = literal(text, i, "http")?;
    let scheme = literal(text, http, "s").unwrap_or(http);
    let group = literal(text, scheme, "://api.telegram.org/bot")?;
    let end = run_of(text, group, |c| c != '/' && !py_text::is_space(c))?;
    Some((group, end))
}

/// `(?i)(Bearer\s+)\S+`.
fn bearer(text: &[char], i: usize) -> Option<(usize, usize)> {
    let word = literal(text, i, "bearer")?;
    let group = run_of(text, word, py_text::is_space)?;
    let end = run_of(text, group, |c| !py_text::is_space(c))?;
    Some((group, end))
}

/// `ClientStore._reconcile(conn, physical_id)` (client_db.py): a physical address that the
/// client owns is enabled while an enabled link of an enabled user exists, else archived;
/// admin-owned addresses are left as they are.
pub fn reconcile(conn: &Connection, physical_id: &PyValue, utcnow: &Clock) -> Result<(), PyError> {
    let sql = "SELECT EXISTS(SELECT 1 FROM client_subscriptions s
            JOIN client_users u ON u.id=s.user_id
            WHERE s.address_subscription_id=? AND s.enabled=1 AND u.enabled=1)";
    let active = scalar(conn, sql, vec![physical_id.clone()])?.truthy();
    let sql = "UPDATE address_subscriptions SET enabled=?,archived=?,updated_at=?
            WHERE id=? AND admin_managed=0";
    let at = s(&db::iso(utcnow()));
    let params = vec![
        int(active.into()),
        int((!active).into()),
        at,
        physical_id.clone(),
    ];
    run(conn, sql, params).map(drop)
}

/// `NotificationStore.establish_import_baseline(conn, subscription_id, present=...)`: seed a
/// new imported link silently inside its creation transaction (`None`: no authoritative
/// catalogue yet).
pub fn establish_import_baseline(
    conn: &Connection,
    subscription_id: i64,
    present: Option<bool>,
) -> Result<(), PyError> {
    if subscription_id <= 0 {
        return Err(value_error("Invalid imported notification baseline"));
    }
    if present != Some(true) {
        let sql = "INSERT INTO client_notification_import_baselines(subscription_id,state)
                VALUES (?,?) ON CONFLICT(subscription_id) DO NOTHING";
        let state = if present.is_none() {
            "pending"
        } else {
            "missing"
        };
        run(conn, sql, vec![int(subscription_id), s(state)])?;
    }
    Ok(())
}

/// One page of `list`: `{"notifications": [...], "total": n, "unread_count": n}`.
#[derive(Debug)]
pub struct NoticePage {
    pub notifications: Vec<Record>,
    pub total: PyValue,
    pub unread_count: PyValue,
}

impl NoticePage {
    /// The original's dict.
    pub fn to_py(&self) -> PyValue {
        let notices = self.notifications.iter().cloned().map(PyValue::Dict);
        PyValue::Dict(IndexMap::from([
            (
                "notifications".to_string(),
                PyValue::List(notices.collect()),
            ),
            ("total".to_string(), self.total.clone()),
            ("unread_count".to_string(), self.unread_count.clone()),
        ]))
    }
}

/// The result of a Telegram block report (`_set_telegram_blocked`).
#[derive(Debug)]
pub struct BlockReport {
    pub user_id: PyValue,
    pub telegram_id: PyValue,
    pub blocked: bool,
    pub paused_subscriptions: PyValue,
    pub blocked_at: Option<String>,
}

impl BlockReport {
    /// The original's dict.
    pub fn to_py(&self) -> PyValue {
        let at = self.blocked_at.as_deref().map_or(PyValue::Null, s);
        PyValue::Dict(IndexMap::from([
            ("user_id".to_string(), self.user_id.clone()),
            ("telegram_id".to_string(), self.telegram_id.clone()),
            ("blocked".to_string(), PyValue::Bool(self.blocked)),
            (
                "paused_subscriptions".to_string(),
                self.paused_subscriptions.clone(),
            ),
            ("blocked_at".to_string(), at),
        ]))
    }
}

/// `authorize(conn)` of `set_telegram_blocked`: runs inside its write transaction.
pub type Authorize<'a> = &'a dyn Fn(&Connection) -> Result<(), PyError>;

const PUBLIC: [&str; 13] = [
    "id",
    "subscription_id",
    "kind",
    "title",
    "message",
    "source_id",
    "settlement",
    "street",
    "building",
    "label",
    "created_at",
    "acknowledged_at",
    "resolved_at",
];

/// `_public(row)`: the fields an owner sees.
fn public(row: &Record) -> Result<Record, PyError> {
    PUBLIC
        .iter()
        .map(|k| Ok((k.to_string(), field(row, k)?.clone())))
        .collect()
}

/// `_accounts_exist(conn)`: both account tables exist.
fn accounts_exist(conn: &Connection) -> Result<bool, PyError> {
    let sql = "SELECT count(*) FROM sqlite_master
            WHERE type='table' AND name IN ('client_users','client_subscriptions')";
    Ok(count(&scalar(conn, sql, vec![])?) == 2)
}

/// `_links(conn, source_id)`: every owner link of the source's addresses.
fn links(conn: &Connection, source_id: &str) -> Result<Vec<Record>, PyError> {
    let sql = "SELECT s.id AS subscription_id,s.user_id,s.label,
            a.source_id,a.settlement,a.street,a.building
            FROM client_subscriptions s JOIN address_subscriptions a ON a.id=s.address_subscription_id
            WHERE a.source_id=? ORDER BY s.id";
    all(conn, sql, vec![s(source_id)])
}

fn street_of(link: &Record) -> Result<Street, PyError> {
    Ok((text_field(link, "settlement")?, text_field(link, "street")?))
}

/// `NotificationStore` (`notifications.py:76`).
pub struct NotificationStore {
    pub db: Arc<Database>,
    pub env: Env,
}

impl NotificationStore {
    /// `NotificationStore(db)`: the schema in one transaction; the wall clock.
    pub fn new(db: Arc<Database>) -> Result<Self, PyError> {
        Self::with_env(db, Env::system())
    }

    /// `NotificationStore(db, clock=...)` with the clocks and tokens of `env`.
    pub fn with_env(db: Arc<Database>, env: Env) -> Result<Self, PyError> {
        db.transaction(|conn| {
            for statement in sql::SCHEMA {
                run(conn, statement, vec![])?;
            }
            Ok(())
        })?;
        Ok(NotificationStore { db, env })
    }

    /// `_now()`.
    fn now(&self) -> Result<String, PyError> {
        iso_time((self.env.clock)())
    }

    /// `subscription_streets(source_id)`: the (settlement, street) pairs of the source's owner
    /// links; empty without account tables.
    pub fn subscription_streets(&self, source_id: &str) -> Result<BTreeSet<Street>, PyError> {
        self.db.read(|conn| {
            if !accounts_exist(conn)? {
                return Ok(BTreeSet::new());
            }
            links(conn, source_id)?.iter().map(street_of).collect()
        })
    }

    /// `sync_catalog(source_id, missing_streets, present_streets=..., expected_revision=...)`:
    /// one notice per owner link and missing episode; the number of notices created.
    pub fn sync_catalog(
        &self,
        source_id: &str,
        missing: &[Street],
        present: &[Street],
        expected_revision: Option<i64>,
    ) -> Result<i64, PyError> {
        check_source_id(source_id)?;
        for (settlement, street) in missing.iter().chain(present) {
            check_street(settlement, street)?;
        }
        let missing: BTreeSet<&Street> = missing.iter().collect();
        let present: BTreeSet<&Street> = present.iter().collect();
        if missing.intersection(&present).next().is_some() {
            return Err(value_error("A street cannot be both present and missing"));
        }
        let at = s(&self.now()?);
        self.db.transaction(|conn| {
            if let Some(expected) = expected_revision {
                let sql = "SELECT revision FROM source_catalogs WHERE source_id=?";
                let current = one(conn, sql, vec![s(source_id)])?;
                let same = |row: &Record| match row.first().map(|(_, v)| v) {
                    Some(PyValue::Int(PyInt::Small(i))) => *i == expected,
                    // CPython compares float and int exactly; `as i64` saturates at 2**63.
                    Some(PyValue::Float(x)) => {
                        x.fract() == 0.0 && (i64::MIN as f64..-(i64::MIN as f64)).contains(x)
                            && *x as i64 == expected
                    }
                    _ => false,
                };
                if !current.as_ref().is_some_and(same) {
                    return Ok(0);
                }
            }
            if !accounts_exist(conn)? {
                return Ok(0);
            }
            let mut created = 0;
            for link in links(conn, source_id)? {
                let key = street_of(&link)?;
                let id = field(&link, "subscription_id")?.clone();
                let sql = "SELECT state FROM client_notification_import_baselines
                    WHERE subscription_id=?";
                if let Some(baseline) = one(conn, sql, vec![id.clone()])? {
                    if present.contains(&key) {
                        let sql =
                            "DELETE FROM client_notification_import_baselines WHERE subscription_id=?";
                        run(conn, sql, vec![id])?;
                    } else if missing.contains(&key)
                        && matches!(field(&baseline, "state")?, PyValue::Str(t) if t == "pending")
                    {
                        let sql = "UPDATE client_notification_import_baselines SET state='missing' WHERE subscription_id=?";
                        run(conn, sql, vec![id])?;
                    }
                    continue;
                }
                let sql = "SELECT notification_id FROM client_notification_absences
                    WHERE subscription_id=?";
                let episode = one(conn, sql, vec![id.clone()])?;
                if let (true, Some(episode)) = (present.contains(&key), &episode) {
                    let notice = episode.first().map_or(PyValue::Null, |(_, v)| v.clone());
                    let sql = "UPDATE client_notifications SET resolved_at=? WHERE id=?";
                    run(conn, sql, vec![at.clone(), notice])?;
                    let sql = "DELETE FROM client_notification_absences WHERE subscription_id=?";
                    run(conn, sql, vec![id])?;
                } else if missing.contains(&key) && episode.is_none() {
                    let sql = "INSERT INTO client_notifications
                        (user_id,subscription_id,kind,title,message,source_id,settlement,street,building,label,created_at)
                        VALUES (?,?,'street_missing',?,?,?,?,?,?,?,?)";
                    let mut params = vec![field(&link, "user_id")?.clone(), id.clone()];
                    params.extend([s(TITLE), s(MESSAGE)]);
                    for name in ["source_id", "settlement", "street", "building", "label"] {
                        params.push(field(&link, name)?.clone());
                    }
                    params.push(at.clone());
                    run(conn, sql, params)?;
                    let notice = int(conn.last_insert_rowid());
                    let sql = "INSERT INTO client_notification_absences VALUES (?,?)";
                    run(conn, sql, vec![id, notice.clone()])?;
                    let sql = "INSERT INTO client_notification_deliveries(notification_id,channel)
                        VALUES (?,?)";
                    for channel in CHANNELS {
                        run(conn, sql, vec![notice.clone(), s(channel)])?;
                    }
                    created += 1;
                }
            }
            Ok(created)
        })
    }

    /// `list(user_id, unread_only=..., limit=..., offset=...)`: the owner's notices, newest
    /// first.
    pub fn list(
        &self,
        user_id: i64,
        unread_only: bool,
        limit: i64,
        offset: i64,
    ) -> Result<NoticePage, PyError> {
        if !(1..=100).contains(&limit) || offset < 0 {
            return Err(value_error("Invalid notification page"));
        }
        self.db.snapshot_read(|conn| {
            let unread = if unread_only {
                " AND acknowledged_at IS NULL"
            } else {
                ""
            };
            let filter = format!("user_id=?{unread}");
            let sql = format!("SELECT count(*) FROM client_notifications WHERE {filter}");
            let total = scalar(conn, &sql, vec![int(user_id)])?;
            let sql = "SELECT count(*) FROM client_notifications
                WHERE user_id=? AND acknowledged_at IS NULL";
            let unread_count = scalar(conn, sql, vec![int(user_id)])?;
            let sql = format!(
                "SELECT * FROM client_notifications WHERE {filter} ORDER BY id DESC LIMIT ? OFFSET ?"
            );
            let rows = all(conn, &sql, vec![int(user_id), int(limit), int(offset)])?;
            let notifications = rows.iter().map(public).collect::<Result<_, _>>()?;
            Ok(NoticePage {
                notifications,
                total,
                unread_count,
            })
        })
    }

    /// `acknowledge(user_id, notification_id)`: idempotent; `KeyError` for a foreign or missing
    /// notice.
    pub fn acknowledge(&self, user_id: i64, notification_id: i64) -> Result<Record, PyError> {
        self.db.transaction(|conn| {
            let sql = "SELECT * FROM client_notifications WHERE id=? AND user_id=?";
            let params = || vec![int(notification_id), int(user_id)];
            if one(conn, sql, params())?.is_none() {
                return Err(error("KeyError", notification_id.to_string()));
            }
            let update =
                "UPDATE client_notifications SET acknowledged_at=COALESCE(acknowledged_at,?)
                WHERE id=? AND user_id=?";
            let mut values = vec![s(&self.now()?)];
            values.extend(params());
            run(conn, update, values)?;
            let row = one(conn, sql, params())?;
            let row =
                row.ok_or_else(|| error("TypeError", "'NoneType' object is not subscriptable"))?;
            public(&row)
        })
    }

    /// `_delivery_row(conn, channel, notification_id=..., now=..., available_lease=...,
    /// limit=...)`.
    fn delivery_rows(
        conn: &Connection,
        channel: &str,
        notification_id: Option<i64>,
        now: f64,
        available_lease: bool,
        limit: i64,
    ) -> Result<Vec<Record>, PyError> {
        let mut filter = "d.channel=? AND d.delivered_at IS NULL AND d.next_attempt_at<=?
            AND n.resolved_at IS NULL AND u.enabled=1"
            .to_string();
        let mut values = vec![s(channel), PyValue::Float(now)];
        if channel == "telegram" {
            filter +=
                " AND NOT EXISTS(SELECT 1 FROM client_telegram_blocks b WHERE b.user_id=n.user_id)";
        } else if channel == "mqtt" {
            let sql = "SELECT 1 FROM sqlite_master WHERE type='table' AND name='mqtt_accounts'";
            if one(conn, sql, vec![])?.is_none() {
                return Ok(Vec::new());
            }
            filter += " AND EXISTS(SELECT 1 FROM mqtt_accounts m WHERE m.user_id=n.user_id AND m.password_hash IS NOT NULL)";
        }
        if let Some(id) = notification_id {
            filter += " AND n.id=?";
            values.push(int(id));
        }
        if available_lease {
            filter += " AND d.lease_until<=?";
            values.push(PyValue::Float(now));
        }
        values.push(int(limit));
        let sql = format!(
            "SELECT n.*,u.telegram_id,d.attempts AS delivery_attempts,
            d.lease_token AS delivery_token FROM client_notifications n
            JOIN client_notification_deliveries d ON d.notification_id=n.id
            JOIN client_users u ON u.id=n.user_id
            JOIN client_subscriptions s ON s.id=n.subscription_id AND s.user_id=n.user_id
            WHERE {filter} ORDER BY n.id LIMIT ?"
        );
        let presence = PyValue::Dict(IndexMap::from([("status".to_string(), s("missing"))]));
        all(conn, &sql, values)?
            .into_iter()
            .map(|mut row| {
                let id = field(&row, "id")?.clone();
                row.insert("notification_id".to_string(), id);
                row.insert("catalog_presence".to_string(), presence.clone());
                Ok(row)
            })
            .collect()
    }

    /// `pending_delivery(channel, limit=20)`: the deliveries due now whose lease is free.
    pub fn pending_delivery(&self, channel: &str, limit: i64) -> Result<Vec<Record>, PyError> {
        check_channel(channel)?;
        if !(1..=100).contains(&limit) {
            return Err(value_error("Invalid delivery batch"));
        }
        self.db.read(|conn| {
            if !accounts_exist(conn)? {
                return Ok(Vec::new());
            }
            Self::delivery_rows(conn, channel, None, (self.env.clock)(), true, limit)
        })
    }

    /// `delivery_current(notification_id, channel)`: the delivery while it is still due (any
    /// lease).
    pub fn delivery_current(
        &self,
        notification_id: i64,
        channel: &str,
    ) -> Result<Option<Record>, PyError> {
        check_channel(channel)?;
        self.db.read(|conn| {
            if !accounts_exist(conn)? {
                return Ok(None);
            }
            let now = (self.env.clock)();
            let rows = Self::delivery_rows(conn, channel, Some(notification_id), now, false, 1)?;
            Ok(rows.into_iter().next())
        })
    }

    /// `delivery_allowed(notification_id, channel)`.
    pub fn delivery_allowed(&self, notification_id: i64, channel: &str) -> Result<bool, PyError> {
        Ok(self.delivery_current(notification_id, channel)?.is_some())
    }

    /// `claim_delivery(notification_id, channel, lease_seconds=60)`: a lease with a fresh
    /// token, or `None` when the delivery is not due or leased.
    pub fn claim_delivery(
        &self,
        notification_id: i64,
        channel: &str,
        lease_seconds: i64,
    ) -> Result<Option<Record>, PyError> {
        check_channel(channel)?;
        if !(1..=600).contains(&lease_seconds) {
            return Err(value_error("Invalid delivery lease"));
        }
        self.db.transaction(|conn| {
            if !accounts_exist(conn)? {
                return Ok(None);
            }
            let now = (self.env.clock)();
            let rows = Self::delivery_rows(conn, channel, Some(notification_id), now, true, 1)?;
            let Some(mut row) = rows.into_iter().next() else {
                return Ok(None);
            };
            let token = (self.env.tokens)(18)?;
            let sql = "UPDATE client_notification_deliveries SET lease_until=?,lease_token=?,attempts=attempts+1
                WHERE notification_id=? AND channel=?";
            let until = PyValue::Float(now + lease_seconds as f64);
            let params = vec![until, s(&token), int(notification_id), s(channel)];
            run(conn, sql, params)?;
            row.insert("delivery_token".to_string(), s(&token));
            Ok(Some(row))
        })
    }

    /// `release_delivery(notification_id, channel, claim_token)`: give a lease back.
    pub fn release_delivery(
        &self,
        notification_id: i64,
        channel: &str,
        claim_token: Option<&str>,
    ) -> Result<bool, PyError> {
        check_channel(channel)?;
        self.db.transaction(|conn| {
            let sql = "UPDATE client_notification_deliveries SET lease_until=0,lease_token=NULL
                WHERE notification_id=? AND channel=? AND lease_token=? AND delivered_at IS NULL";
            let token = claim_token.map_or(PyValue::Null, s);
            let params = vec![int(notification_id), s(channel), token];
            Ok(run(conn, sql, params)? > 0)
        })
    }

    /// `telegram_blocked_at(user_id)`.
    pub fn telegram_blocked_at(&self, user_id: i64) -> Result<Option<PyValue>, PyError> {
        self.db.read(|conn| {
            let sql = "SELECT blocked_at FROM client_telegram_blocks WHERE user_id=?";
            let row = one(conn, sql, vec![int(user_id)])?;
            Ok(row.and_then(|r| r.into_iter().next().map(|(_, v)| v)))
        })
    }

    /// `_set_telegram_blocked(conn, user_id, blocked)`: block (pausing every link of the owner
    /// and reconciling their addresses) or unblock; `None` for an unknown user.
    fn set_blocked(
        &self,
        conn: &Connection,
        user_id: &PyValue,
        blocked: bool,
    ) -> Result<Option<BlockReport>, PyError> {
        let sql = "SELECT id,telegram_id FROM client_users WHERE id=?";
        let Some(user) = one(conn, sql, vec![user_id.clone()])? else {
            return Ok(None);
        };
        let mut paused = int(0);
        let id = || vec![user_id.clone()];
        if blocked {
            let at = s(&self.now()?);
            let sql =
                "INSERT OR IGNORE INTO client_telegram_blocks(user_id,blocked_at) VALUES (?,?)";
            run(conn, sql, vec![user_id.clone(), at.clone()])?;
            let sql =
                "SELECT DISTINCT address_subscription_id FROM client_subscriptions WHERE user_id=?";
            let addresses = all(conn, sql, id())?;
            let sql = "SELECT count(*) FROM client_subscriptions WHERE user_id=? AND enabled=1";
            paused = scalar(conn, sql, id())?;
            let sql = "UPDATE client_subscriptions SET enabled=0,updated_at=? WHERE user_id=?";
            run(conn, sql, vec![at, user_id.clone()])?;
            for address in addresses {
                let physical = address.first().map_or(PyValue::Null, |(_, v)| v.clone());
                reconcile(conn, &physical, &self.env.utcnow)?;
            }
        } else {
            let sql = "DELETE FROM client_telegram_blocks WHERE user_id=?";
            run(conn, sql, id())?;
        }
        let sql = "SELECT blocked_at FROM client_telegram_blocks WHERE user_id=?";
        let row = one(conn, sql, id())?;
        let blocked_at = match row.as_ref().and_then(|r| r.first()) {
            Some((_, PyValue::Str(at))) => Some(at.clone()),
            Some((_, other)) => {
                let kind = other.type_name();
                return Err(error("TypeError", format!("a {kind} text is not carried")));
            }
            None => None,
        };
        Ok(Some(BlockReport {
            user_id: user_id.clone(),
            telegram_id: field(&user, "telegram_id")?.clone(),
            blocked,
            paused_subscriptions: paused,
            blocked_at,
        }))
    }

    /// `set_telegram_blocked(telegram_id, blocked, authorize=...)`: apply a trusted bot report;
    /// unknown Telegram users are not created (`None`).
    pub fn set_telegram_blocked(
        &self,
        telegram_id: i64,
        blocked: bool,
        authorize: Option<Authorize<'_>>,
    ) -> Result<Option<BlockReport>, PyError> {
        if !(1..1 << 52).contains(&telegram_id) {
            return Err(value_error("Invalid Telegram block report"));
        }
        self.db.transaction(|conn| {
            if let Some(authorize) = authorize {
                authorize(conn)?;
            }
            if !accounts_exist(conn)? {
                return Ok(None);
            }
            let sql = "SELECT id FROM client_users WHERE telegram_id=?";
            match one(conn, sql, vec![int(telegram_id)])? {
                Some(row) => {
                    let id = row.first().map_or(PyValue::Null, |(_, v)| v.clone());
                    self.set_blocked(conn, &id, blocked)
                }
                None => Ok(None),
            }
        })
    }

    /// `telegram_blocked(notification_id, claim_token=...)`: persist a confirmed bot block for
    /// the owner of a live Telegram claim; `false` for a wrong, expired or replaced claim.
    pub fn telegram_blocked(
        &self,
        notification_id: i64,
        claim_token: Option<&str>,
    ) -> Result<bool, PyError> {
        self.db.transaction(|conn| {
            if !accounts_exist(conn)? {
                return Ok(false);
            }
            let sql = "SELECT n.user_id FROM client_notification_deliveries d
                JOIN client_notifications n ON n.id=d.notification_id
                WHERE d.notification_id=? AND d.channel='telegram'
                  AND d.delivered_at IS NULL AND d.lease_token=? AND d.lease_until>?";
            let token = claim_token.map_or(PyValue::Null, s);
            let now = PyValue::Float((self.env.clock)());
            let Some(row) = one(conn, sql, vec![int(notification_id), token, now])? else {
                return Ok(false);
            };
            if self
                .set_blocked(conn, field(&row, "user_id")?, true)?
                .is_none()
            {
                return Ok(false);
            }
            let sql = "UPDATE client_notification_deliveries
                SET last_error='Telegram bot was blocked by the user',lease_until=0,lease_token=NULL
                WHERE notification_id=? AND channel='telegram'";
            run(conn, sql, vec![int(notification_id)])?;
            Ok(true)
        })
    }

    /// The `UPDATE` of `delivery_success` and `delivery_failed`, fenced by the claim token when
    /// one is given.
    fn finish(
        &self,
        set: &str,
        mut values: Vec<PyValue>,
        notification_id: i64,
        channel: &str,
        claim_token: Option<&str>,
    ) -> Result<bool, PyError> {
        let clause = if claim_token.is_some() {
            " AND lease_token=?"
        } else {
            ""
        };
        let sql = format!(
            "UPDATE client_notification_deliveries
                SET {set}
                WHERE notification_id=? AND channel=? AND delivered_at IS NULL{clause}"
        );
        values.extend([int(notification_id), s(channel)]);
        values.extend(claim_token.map(s));
        self.db.transaction(|conn| Ok(run(conn, &sql, values)? > 0))
    }

    /// `delivery_success(notification_id, channel, claim_token=...)`.
    pub fn delivery_success(
        &self,
        notification_id: i64,
        channel: &str,
        claim_token: Option<&str>,
    ) -> Result<bool, PyError> {
        check_channel(channel)?;
        let set = "delivered_at=?,last_error=NULL,lease_until=0,lease_token=NULL";
        // `_now()` is read inside the original's transaction; nothing in between reads it.
        let values = vec![s(&self.now()?)];
        self.finish(set, values, notification_id, channel, claim_token)
    }

    /// `delivery_failed(notification_id, channel, error, retry_after, claim_token=...)`: the
    /// redacted diagnostic and the next attempt time.
    pub fn delivery_failed(
        &self,
        notification_id: i64,
        channel: &str,
        error: &str,
        retry_after: f64,
        claim_token: Option<&str>,
    ) -> Result<bool, PyError> {
        check_channel(channel)?;
        if !retry_after.is_finite() || retry_after < 0.0 {
            return Err(value_error("Invalid notification retry delay"));
        }
        let diagnostic = redact(error);
        let set = "next_attempt_at=?,last_error=?,lease_until=0,lease_token=NULL";
        let next = PyValue::Float((self.env.clock)() + retry_after);
        let values = vec![next, s(&diagnostic)];
        self.finish(set, values, notification_id, channel, claim_token)
    }
}
