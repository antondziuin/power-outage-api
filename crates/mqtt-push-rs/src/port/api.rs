//! The Rust API of `mqtt_push.py`: private MQTT push of saved address states with durable,
//! coalescing delivery, and enrollment of subscribers in Mosquitto's Dynamic Security plugin.
//!
//! [`MqttService`] is `MQTTService`: it reads SQLite only (the cache-only address view of
//! address-state-view-rs), keeps one retained payload per topic in `mqtt_deliveries`, and talks to
//! the broker through a [`Transport`] (`PahoTransport` in the original; [`super::transport`] is the
//! rumqttc one). Errors are the original's Python exceptions ([`PyError`]); `MQTTUnavailable` is
//! the class [`UNAVAILABLE`]. Clocks and secrets come from [`Env`].

use std::collections::HashSet;
use std::fmt::{self, Display};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use address_state_view_rs::port::api::{ReferenceSettings, Row, SavedState, saved_address_state};
use client_db_rs::port::api::ClientStore;
use db_rs::port::api::Database;
use indexmap::IndexMap;
use rusqlite::types::Value as Cell;
use rusqlite::{Connection, ToSql};
use sha2::{Digest, Sha256};

pub use notifications_rs::port::api::Record;
pub use py_value::{PyError, PyInt, PyValue};

static NULL: PyValue = PyValue::Null;

pub const CONTROL_TOPIC: &str = "$CONTROL/dynamic-security/v1";
pub const RESPONSE_TOPIC: &str = "$CONTROL/dynamic-security/v1/response";
/// The class of `MQTTUnavailable` (a `RuntimeError`: a safe, generic transport failure).
pub const UNAVAILABLE: &str = "MQTTUnavailable";
pub const PREFIX_ERROR: &str =
    "POWER_MQTT_TOPIC_PREFIX must be a topic namespace without wildcards";
/// `info()["last_error"]` while anything failed.
pub const GENERIC_ERROR: &str = "MQTT temporarily unavailable; delivery will retry";
pub const LOOP_WARNING: &str = "MQTT is unavailable; queued delivery will retry";

pub const SCHEMA: [&str; 3] = [
    "CREATE TABLE IF NOT EXISTS mqtt_accounts (
        user_id INTEGER PRIMARY KEY REFERENCES client_users(id),
        username TEXT NOT NULL UNIQUE,
        password_hash TEXT,
        broker_enabled INTEGER CHECK (broker_enabled IN (0,1)),
        next_attempt REAL NOT NULL DEFAULT 0,
        attempts INTEGER NOT NULL DEFAULT 0,
        updated_at TEXT NOT NULL,
        last_error TEXT
    )",
    "CREATE TABLE IF NOT EXISTS mqtt_deliveries (
        topic TEXT PRIMARY KEY,
        user_id INTEGER NOT NULL REFERENCES client_users(id),
        subscription_id INTEGER NOT NULL,
        revision TEXT NOT NULL,
        payload TEXT NOT NULL,
        sent_revision TEXT,
        attempts INTEGER NOT NULL DEFAULT 0,
        next_attempt REAL NOT NULL DEFAULT 0,
        last_error TEXT,
        last_delivered_at TEXT
    )",
    "CREATE INDEX IF NOT EXISTS idx_mqtt_delivery_retry
        ON mqtt_deliveries(next_attempt)",
];

#[rustfmt::skip]
const SCAN_SQL: &str = "SELECT cs.id AS link_id, cs.user_id, cs.label, ads.source_id,
                    ads.id AS address_subscription_id,
                    ads.enabled AS physical_enabled, ads.last_error, ads.last_checked_at,
                    ads.settlement, ads.street, ads.building,
                    COALESCE((SELECT MAX(ev.id) FROM address_events ev
                        WHERE ev.source_id = ads.source_id AND ev.subscription_id = ads.id),0) AS event_revision
                    FROM client_subscriptions cs
                    JOIN client_users cu ON cu.id = cs.user_id AND cu.enabled = 1
                    JOIN mqtt_accounts ma ON ma.user_id = cu.id AND ma.password_hash IS NOT NULL
                    JOIN address_subscriptions ads ON ads.id = cs.address_subscription_id AND ads.archived = 0
                    WHERE cs.enabled = 1";
#[rustfmt::skip]
const ACTIVE_SQL: &str = "SELECT cs.label, ads.source_id, ads.enabled AS physical_enabled,
                            ads.id AS address_subscription_id,ads.settlement,ads.street,ads.building,
                            ads.last_error,ads.last_checked_at,
                            COALESCE((SELECT MAX(ev.id) FROM address_events ev
                                WHERE ev.source_id = ads.source_id AND ev.subscription_id = ads.id),0) AS event_revision
                            FROM client_subscriptions cs
                            JOIN client_users cu ON cu.id = cs.user_id AND cu.enabled = 1
                            JOIN mqtt_accounts ma ON ma.user_id = cu.id AND ma.password_hash IS NOT NULL
                            JOIN address_subscriptions ads ON ads.id = cs.address_subscription_id AND ads.archived = 0
                            WHERE cs.id = ? AND cs.user_id = ? AND cs.enabled = 1";
#[rustfmt::skip]
const UPSERT_SQL: &str = "INSERT INTO mqtt_deliveries(topic,user_id,subscription_id,revision,payload)
                        VALUES (?,?,?,?,?) ON CONFLICT(topic) DO UPDATE SET
                        revision = excluded.revision, payload = excluded.payload, sent_revision = NULL, attempts = 0,
                        next_attempt = 0, last_error = NULL WHERE mqtt_deliveries.revision != excluded.revision";
#[rustfmt::skip]
const TOMBSTONE_SQL: &str = "UPDATE mqtt_deliveries SET revision = 'deleted', payload = '', attempts = 0,
                            next_attempt = 0, last_error = NULL WHERE topic = ?";
#[rustfmt::skip]
const PENDING_SQL: &str = "SELECT * FROM mqtt_deliveries WHERE (sent_revision IS NULL OR sent_revision != revision)
                        AND next_attempt <= ? ORDER BY next_attempt,topic LIMIT 100";

/// A future a [`Transport`] returns.
pub type Pending<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
/// `time.time` (the service's `clock`).
pub type TimeClock = Arc<dyn Fn() -> f64 + Send + Sync>;
/// `datetime.now(timezone.utc)`.
pub type Clock = Arc<dyn Fn() -> jiff::Timestamp + Send + Sync>;
/// `secrets.token_hex(n)` / `secrets.token_urlsafe(n)`.
pub type Tokens = Arc<dyn Fn(usize) -> Result<String, PyError> + Send + Sync>;
/// Makes and starts the transport on first use (`PahoTransport(settings, namespace).start()`).
pub type Factory =
    Arc<dyn Fn(&MqttSettings, &str) -> Result<Arc<dyn Transport>, PyError> + Send + Sync>;

/// `MQTTUnavailable(message)`.
pub fn unavailable(message: &str) -> PyError {
    PyError::new(UNAVAILABLE, message)
}

fn is_unavailable(error: &PyError) -> bool {
    error.class == UNAVAILABLE
}

/// `_json`: `json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))`.
pub fn json(value: &PyValue) -> String {
    db_rs::port::api::dumps(value)
}

/// `_digest`: SHA-256 of the UTF-8 text, in hex.
pub fn digest(value: &str) -> String {
    Sha256::digest(value.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `_now()`: `datetime.now(timezone.utc).isoformat()`.
pub fn iso_now(now: jiff::Timestamp) -> String {
    let local = py_datetime::Naive::from_unix_us(now.as_microsecond());
    let local = local.unwrap_or(py_datetime::Naive(0));
    py_datetime::Aware { local, offset: 0 }.iso()
}

/// `secrets.token_hex(nbytes)`.
pub fn token_hex(nbytes: usize) -> Result<String, PyError> {
    let mut bytes = vec![0u8; nbytes];
    getrandom::fill(&mut bytes).map_err(|e| PyError::new("OSError", e.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Callback spawning tracked blocking store work onto the runtime pool.
pub type SpawnBlockingFn =
    Arc<dyn Fn(Box<dyn FnOnce() + Send>) -> tokio::task::JoinHandle<()> + Send + Sync>;

/// The clocks, secrets and log sink of a service.
#[derive(Clone)]
pub struct Env {
    /// `clock` (default `time.time`): retry schedules.
    pub clock: TimeClock,
    /// `datetime.now(timezone.utc)`: timestamps written and the address view's freshness.
    pub now: Clock,
    pub token_hex: Tokens,
    pub token_urlsafe: Tokens,
    /// `log.warning` of logger `power.mqtt`.
    pub warn: Arc<dyn Fn(&str) + Send + Sync>,
    pub spawn_blocking: SpawnBlockingFn,
}

impl Env {
    pub fn system() -> Self {
        Env {
            clock: Arc::new(|| {
                let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
                since.map_or(0.0, |d| d.as_secs_f64())
            }),
            now: Arc::new(jiff::Timestamp::now),
            token_hex: Arc::new(token_hex),
            token_urlsafe: Arc::new(notifications_rs::port::api::token_urlsafe),
            warn: Arc::new(|message| log::warn!(target: "power.mqtt", "{message}")),
            spawn_blocking: Arc::new(|job| tokio::task::spawn_blocking(job)),
        }
    }
}

/// The `mqtt_*` settings (`POWER_MQTT_*`).
#[derive(Clone, PartialEq)]
pub struct MqttSettings {
    pub host: String,
    pub port: i64,
    pub username: String,
    pub password: String,
    pub ca_file: String,
    pub topic_prefix: String,
    pub scan_interval: f64,
}

impl fmt::Debug for MqttSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let password = if self.password.is_empty() {
            ""
        } else {
            "[redacted]"
        };
        f.debug_struct("MqttSettings")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &password)
            .field("ca_file", &self.ca_file)
            .field("topic_prefix", &self.topic_prefix)
            .field("scan_interval", &self.scan_interval)
            .finish()
    }
}

/// What the service reads of the address service (`addresses`): the address view's settings
/// and whether a source is enabled. `MQTTService(..., addresses=None)` passes no such object.
pub trait Addresses: Send + Sync {
    /// `addresses.parent.source(source_id).enabled`; `None` where `source` raises `KeyError`.
    fn source_enabled(&self, source_id: &str) -> Option<bool>;
    /// `getattr(addresses, "settings", None)` as the address view reads it.
    fn settings(&self) -> AddressSettings;
}

/// `integration_state_max_age_seconds` (default 600) and the reference-schedule settings.
#[derive(Clone, Debug, PartialEq)]
pub struct AddressSettings {
    pub maximum_age: PyValue,
    pub reference: ReferenceSettings,
}

impl Default for AddressSettings {
    fn default() -> Self {
        AddressSettings {
            maximum_age: PyValue::Int(PyInt::Small(600)),
            reference: ReferenceSettings::default(),
        }
    }
}

/// The broker connection (`PahoTransport`). An error of class [`UNAVAILABLE`] is
/// `MQTTUnavailable`; any other class is another exception, which the service hides.
pub trait Transport: Send + Sync {
    /// Ready: connected and the control response subscription acknowledged.
    fn connected(&self) -> bool;
    /// One QoS 1 publish, successful only once acknowledged.
    fn publish<'a>(
        &'a self,
        topic: &'a str,
        payload: &'a str,
        retain: bool,
    ) -> Pending<'a, Result<(), PyError>>;
    /// One Dynamic Security command and its response.
    fn control<'a>(
        &'a self,
        command: &'a PyValue,
        allow_error: Option<&'a str>,
    ) -> Pending<'a, Result<PyValue, PyError>>;
    fn stop(&self) -> Pending<'_, ()>;
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn sql_error(e: rusqlite::Error) -> PyError {
    py_sqlite::error(&e)
}

fn rows(conn: &Connection, sql: &str, params: &[&dyn ToSql]) -> Result<Vec<Row>, PyError> {
    let mut statement = conn.prepare(sql).map_err(sql_error)?;
    let names: Vec<String> = statement
        .column_names()
        .iter()
        .map(|n| n.to_string())
        .collect();
    let mut cursor = statement.query(params).map_err(sql_error)?;
    let mut out = Vec::new();
    while let Some(row) = cursor.next().map_err(sql_error)? {
        let mut cells = Vec::with_capacity(names.len());
        for (i, name) in names.iter().enumerate() {
            cells.push((name.clone(), row.get::<_, Cell>(i).map_err(sql_error)?));
        }
        out.push(Row(cells));
    }
    Ok(out)
}

fn row(conn: &Connection, sql: &str, params: &[&dyn ToSql]) -> Result<Option<Row>, PyError> {
    Ok(rows(conn, sql, params)?.into_iter().next())
}

fn exec(conn: &Connection, sql: &str, params: &[&dyn ToSql]) -> Result<(), PyError> {
    conn.execute(sql, params).map(drop).map_err(sql_error)
}

/// `bool(value)` of a cell.
pub fn truthy(value: &Cell) -> bool {
    address_state_view_rs::port::api::truthy(value)
}

/// `a == b` of two cells, as Python compares the values `sqlite3` returns.
fn cell_eq(a: &Cell, b: &Cell) -> bool {
    match (a, b) {
        (Cell::Integer(x), Cell::Real(y)) | (Cell::Real(y), Cell::Integer(x)) => {
            *x as f64 == *y && y.fract() == 0.0
        }
        _ => a == b,
    }
}

fn is_text(value: &Cell, text: &str) -> bool {
    matches!(value, Cell::Text(t) if t == text)
}

/// A cell as the Python value `sqlite3` returns; `bytes` cannot reach JSON.
fn py(value: &Cell) -> Result<PyValue, PyError> {
    Ok(match value {
        Cell::Null => PyValue::Null,
        Cell::Integer(i) => PyValue::Int(PyInt::Small(*i)),
        Cell::Real(x) => PyValue::Float(*x),
        Cell::Text(t) => PyValue::Str(t.clone()),
        Cell::Blob(_) => {
            return Err(PyError::new(
                "TypeError",
                "Object of type bytes is not JSON serializable",
            ));
        }
    })
}

/// `str(value)` of a cell (an f-string field).
fn py_str(value: &Cell) -> String {
    match value {
        Cell::Null => "None".to_string(),
        Cell::Integer(i) => i.to_string(),
        Cell::Real(x) => py_value::float_str(*x),
        Cell::Text(t) => t.clone(),
        Cell::Blob(b) => format!(
            "b{}",
            PyValue::Str(String::from_utf8_lossy(b).into_owned()).repr()
        ),
    }
}

/// `int(value)` of a cell.
fn py_int(value: &Cell) -> Result<i64, PyError> {
    match value {
        Cell::Integer(i) => Ok(*i),
        Cell::Real(x) if x.is_finite() => Ok(x.trunc() as i64),
        Cell::Text(t) => py_text::parse_int(t)
            .ok()
            .and_then(|n| match n {
                PyInt::Small(i) => Some(i),
                PyInt::Big(_) => None,
            })
            .ok_or_else(|| {
                PyError::new(
                    "ValueError",
                    format!(
                        "invalid literal for int() with base 10: {}",
                        py_text::repr(t)
                    ),
                )
            }),
        other => Err(PyError::new(
            "TypeError",
            format!(
                "int() argument must be a string, a bytes-like object or a real number, not '{}'",
                if matches!(other, Cell::Null) {
                    "NoneType"
                } else {
                    "float"
                }
            ),
        )),
    }
}

fn dict<const N: usize>(items: [(&str, PyValue); N]) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn text(value: &str) -> PyValue {
    PyValue::Str(value.to_string())
}

/// `json.loads(value)` of a stored payload.
fn loads(value: &Cell) -> Result<PyValue, PyError> {
    match value {
        Cell::Text(t) => py_value::loads(t).map_err(|e| match e {
            py_value::DecodeError::Json(message) => PyError::new("JSONDecodeError", message),
            py_value::DecodeError::Other(e) => e,
        }),
        Cell::Blob(b) => py_codecs::json::loads_bytes(b),
        other => {
            let name = if matches!(other, Cell::Integer(_)) {
                "int"
            } else {
                "float"
            };
            let name = if matches!(other, Cell::Null) {
                "NoneType"
            } else {
                name
            };
            Err(PyError::new(
                "TypeError",
                format!("the JSON object must be str, bytes or bytearray, not {name}"),
            ))
        }
    }
}

/// `clock() + min(300, 2 ** min(attempts, 8))` (2 ** 8 is under the cap; a negative count
/// gives a float power).
fn retry_at(clock: f64, attempts: &Cell) -> f64 {
    let exponent = match attempts {
        Cell::Integer(i) => (*i as f64).min(8.0),
        Cell::Real(x) => x.min(8.0),
        _ => 0.0,
    };
    clock + 2f64.powf(exponent).min(300.0)
}

/// `attempts + 1` of a stored count.
fn next_attempts(value: &Cell) -> Result<Cell, PyError> {
    match value {
        Cell::Integer(i) => i.checked_add(1).map(Cell::Integer).ok_or_else(|| {
            PyError::new(
                "OverflowError",
                "Python int too large to convert to SQLite INTEGER",
            )
        }),
        Cell::Real(x) => Ok(Cell::Real(x + 1.0)),
        Cell::Text(_) => Err(PyError::new(
            "TypeError",
            "can only concatenate str (not \"int\") to str",
        )),
        Cell::Null => Err(PyError::new(
            "TypeError",
            "unsupported operand type(s) for +: 'NoneType' and 'int'",
        )),
        Cell::Blob(_) => Err(PyError::new("TypeError", "can't concat int to bytes")),
    }
}

/// The dict of a [`SavedState`] (`saved_address_state`'s first result), in its key order.
pub fn saved_dict(saved: &SavedState) -> Result<IndexMap<String, PyValue>, PyError> {
    let status = saved.freshness.data_status;
    let mut out = IndexMap::new();
    out.insert("address_id".into(), py(&saved.address_id)?);
    out.insert("state".into(), saved.state.clone().unwrap_or(PyValue::Null));
    out.insert("observed_at".into(), py(&saved.observed_at)?);
    out.insert("last_checked_at".into(), py(&saved.last_checked_at)?);
    out.insert("is_stale".into(), PyValue::Bool(saved.freshness.is_stale));
    out.insert("availability".into(), py(&saved.availability)?);
    let data_status = dict([
        ("status", text(status.as_str())),
        ("message", text(status.message())),
    ]);
    out.insert("data_status".into(), data_status);
    if let Some(reference) = &saved.schedule_fallback {
        out.insert("schedule_fallback".into(), reference.clone());
    }
    Ok(out)
}

/// One of `info()["topics"]`.
#[derive(Clone, Debug, PartialEq)]
pub struct TopicInfo {
    pub subscription_id: Cell,
    pub topic: String,
    pub notification_topic: String,
}

/// `info(user_id)`: what a user's client needs to connect, without secrets.
#[derive(Clone, Debug, PartialEq)]
pub struct Info {
    pub enabled: bool,
    pub connected: bool,
    pub enrolled: bool,
    pub broker_host: String,
    pub broker_port: i64,
    pub username: String,
    pub topic: String,
    pub notification_topic: String,
    pub topics: Vec<TopicInfo>,
    pub pending: i64,
    pub last_error: Option<&'static str>,
}

impl Info {
    /// The original's dict.
    pub fn to_py(&self) -> Result<PyValue, PyError> {
        let topics = self.topics.iter().map(|t| {
            Ok(dict([
                ("subscription_id", py(&t.subscription_id)?),
                ("topic", text(&t.topic)),
                ("notification_topic", text(&t.notification_topic)),
            ]))
        });
        Ok(dict([
            ("enabled", PyValue::Bool(self.enabled)),
            ("connected", PyValue::Bool(self.connected)),
            ("enrolled", PyValue::Bool(self.enrolled)),
            ("broker_host", text(&self.broker_host)),
            ("broker_port", PyValue::Int(PyInt::Small(self.broker_port))),
            ("tls", PyValue::Bool(true)),
            ("username", text(&self.username)),
            ("topic", text(&self.topic)),
            ("notification_topic", text(&self.notification_topic)),
            (
                "topics",
                PyValue::List(topics.collect::<Result<_, PyError>>()?),
            ),
            ("qos", PyValue::Int(PyInt::Small(1))),
            ("retain", PyValue::Bool(true)),
            ("pending", PyValue::Int(PyInt::Small(self.pending))),
            ("last_error", self.last_error.map_or(PyValue::Null, text)),
        ]))
    }
}

/// `credentials(user_id)`: the info and the new password, given once.
#[derive(Clone, PartialEq)]
pub struct Credentials {
    pub info: Info,
    pub password: String,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("info", &self.info)
            .field("password", &"[redacted]")
            .finish()
    }
}

impl Credentials {
    /// `{**info, "password": password}`.
    pub fn to_py(&self) -> Result<PyValue, PyError> {
        let mut out = self.info.to_py()?;
        if let PyValue::Dict(map) = &mut out {
            map.insert("password".into(), text(&self.password));
        }
        Ok(out)
    }
}

async fn blocking<T, F>(env: &Env, work: F) -> Result<T, PyError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, PyError> + Send + 'static,
{
    let (send, mut receive) = tokio::sync::oneshot::channel();
    (env.spawn_blocking)(Box::new(move || {
        let _ = send.send(work());
    }))
    .await
    .map_err(|e| PyError::new("RuntimeError", format!("blocking task failed: {e}")))?;
    receive
        .try_recv()
        .map_err(|e| PyError::new("RuntimeError", format!("blocking task failed: {e}")))?
}

/// Cloneable subset of [`MqttService`] needed to run synchronous SQLite operations inside
/// `tokio::task::spawn_blocking` without stalling Tokio worker threads.
#[derive(Clone)]
struct DbView {
    store: Arc<ClientStore>,
    db: Arc<Database>,
    addresses: Option<Arc<dyn Addresses>>,
    prefix: String,
    namespace: String,
    env: Env,
}

struct InfoRows {
    account: Option<Row>,
    links: Vec<Row>,
    pending: i64,
    failure: Option<Row>,
}

impl DbView {
    fn username(&self, user_id: i64) -> String {
        format!("dtek-{}-{user_id}", self.namespace)
    }

    fn topic(&self, user_id: i64, subscription_id: impl Display) -> String {
        format!(
            "{}/users/{user_id}/addresses/{subscription_id}/state",
            self.prefix
        )
    }

    fn info_rows(&self, user_id: i64) -> Result<InfoRows, PyError> {
        self.db.read(|conn| {
            let account = row(conn, "SELECT * FROM mqtt_accounts WHERE user_id = ?", &[&user_id])?;
            let sql = "SELECT id FROM client_subscriptions WHERE user_id = ? AND enabled = 1 ORDER BY id";
            let links = rows(conn, sql, &[&user_id])?;
            let sql = "SELECT COUNT(*) FROM mqtt_deliveries WHERE user_id = ? AND (sent_revision IS NULL OR sent_revision != revision)";
            let pending = row(conn, sql, &[&user_id])?.map_or(Ok(0), |r| py_int(&r.0[0].1))?;
            let sql = "SELECT 1 FROM mqtt_deliveries WHERE user_id = ? AND last_error IS NOT NULL LIMIT 1";
            let failure = row(conn, sql, &[&user_id])?;
            Ok(InfoRows {
                account,
                links,
                pending,
                failure,
            })
        })
    }

    fn active_user(&self, user_id: i64) -> Result<bool, PyError> {
        let found = self.db.read(|conn| {
            row(
                conn,
                "SELECT enabled FROM client_users WHERE id = ?",
                &[&user_id],
            )
        })?;
        Ok(match found {
            Some(r) => truthy(r.get("enabled")?),
            None => false,
        })
    }

    fn monitoring_active(&self, row: &Row) -> Result<bool, PyError> {
        let mut source_enabled = true;
        if let Some(addresses) = &self.addresses {
            source_enabled = match row.get("source_id")? {
                Cell::Text(id) => addresses.source_enabled(id).unwrap_or(false),
                _ => false,
            };
        }
        Ok(truthy(row.get("physical_enabled")?) && source_enabled)
    }

    fn semantic_revision(
        &self,
        row: &Row,
        projection: Option<&Row>,
        reference: Option<&PyValue>,
        state: Option<&PyValue>,
    ) -> Result<String, PyError> {
        let mut revision = match projection {
            Some(p) if *p.get("state_json")? != Cell::Null => {
                PyValue::List(vec![text("street"), py(p.get("revision")?)?])
            }
            _ => py(row.get("event_revision")?)?,
        };
        if let Some(reference) = reference {
            let fingerprint =
                address_schedule_fallback_rs::port::api::reference_fingerprint(Some(reference))?;
            revision = PyValue::List(vec![
                revision,
                text("reference"),
                fingerprint.map_or(PyValue::Null, PyValue::Str),
            ]);
        }
        let state = py_ops::or_dict(state, "get")?;
        let mut days = Vec::new();
        for line in py_ops::iterate_or(state.get("lines"))? {
            let schedule = py_ops::or_dict(py_ops::get(&line, "schedule")?, "get")?;
            for day in py_ops::or_dict(schedule.get("days"), "values")?.values() {
                let id = py_ops::get(&line, "id")?.cloned().unwrap_or(PyValue::Null);
                let date = py_ops::get(day, "date")?.cloned().unwrap_or(PyValue::Null);
                let label = py_ops::get(day, "label")?.cloned().unwrap_or(PyValue::Null);
                let item = PyValue::List(vec![id, date, label]);
                days.push((json(&item), item));
            }
        }
        days.sort_by(|a, b| a.0.cmp(&b.0));
        let status = state
            .get("schedule_status")
            .cloned()
            .unwrap_or(PyValue::Null);
        if status != PyValue::Null || !days.is_empty() {
            let days = PyValue::List(days.into_iter().map(|(_, item)| item).collect());
            revision = PyValue::List(vec![revision, text("calendar"), status, days]);
        }
        let monitoring = PyValue::Bool(self.monitoring_active(row)?);
        let label = py(row.get("label")?)?;
        let source = py(row.get("source_id")?)?;
        let value = PyValue::List(vec![
            source,
            revision,
            label,
            PyValue::Bool(false),
            monitoring,
        ]);
        Ok(digest(&json(&value)))
    }

    fn saved_state(
        &self,
        conn: &Connection,
        row: &Row,
    ) -> Result<(SavedState, Option<Row>), PyError> {
        let settings = self
            .addresses
            .as_ref()
            .map(|a| a.settings())
            .unwrap_or_default();
        let now = (self.env.now)();
        let (saved, projection, _) =
            saved_address_state(conn, row, &settings.maximum_age, &settings.reference, now)?;
        Ok((saved, projection))
    }

    fn scan(&self) -> Result<(), PyError> {
        self.db.transaction(|conn| {
            let current = rows(conn, SCAN_SQL, &[])?;
            let mut active_topics = HashSet::new();
            for row in &current {
                let topic = self.topic(py_int(row.get("user_id")?)?, py_str(row.get("link_id")?));
                active_topics.insert(topic.clone());
                let (saved, projection) = self.saved_state(conn, row)?;
                let reference = saved.schedule_fallback.as_ref();
                if saved.state.is_none() && reference.is_none() {
                    // Pending collection is not a deleted subscription: keep a retained payload.
                    let sql = "SELECT payload FROM mqtt_deliveries WHERE topic=?";
                    let quiet = match row_of(conn, sql, &topic)? {
                        None => true,
                        Some(payload) if !truthy(&payload) => true,
                        Some(payload) => {
                            !py_ops::truthy(py_ops::get(&loads(&payload)?, "schedule_fallback")?)
                        }
                    };
                    if quiet {
                        continue;
                    }
                }
                let revision = self.semantic_revision(
                    row,
                    projection.as_ref(),
                    reference,
                    saved.state.as_ref(),
                )?;
                let mut payload = IndexMap::new();
                payload.insert("version".to_string(), PyValue::Int(PyInt::Small(1)));
                payload.insert(
                    "event_id".to_string(),
                    PyValue::Str((self.env.token_hex)(16)?),
                );
                payload.insert("subscription_id".to_string(), py(row.get("link_id")?)?);
                payload.insert("label".to_string(), py(row.get("label")?)?);
                payload.extend(saved_dict(&saved)?);
                payload.insert(
                    "monitoring_active".to_string(),
                    PyValue::Bool(self.monitoring_active(row)?),
                );
                let mut address = IndexMap::new();
                for key in ["source_id", "settlement", "street", "building"] {
                    address.insert(key.to_string(), py(row.get(key)?)?);
                }
                payload.insert("address".to_string(), PyValue::Dict(address));
                let payload = json(&PyValue::Dict(payload));
                let (user, link) = (row.get("user_id")?, row.get("link_id")?);
                exec(conn, UPSERT_SQL, &[&topic, user, link, &revision, &payload])?;
            }
            for row in rows(conn, "SELECT topic,revision FROM mqtt_deliveries", &[])? {
                let topic = row.get("topic")?;
                let listed = matches!(topic, Cell::Text(t) if active_topics.contains(t));
                if !listed && !is_text(row.get("revision")?, "deleted") {
                    exec(conn, TOMBSTONE_SQL, &[topic])?;
                }
            }
            Ok(())
        })
    }

    fn notification_current(&self, notice: &Record) -> Result<Option<Record>, PyError> {
        let id = match notice.get("id") {
            Some(PyValue::Int(PyInt::Small(id))) => *id,
            Some(other) => {
                return Err(PyError::new(
                    "TypeError",
                    format!("notification id {}", other.repr()),
                ));
            }
            None => return Err(PyError::new("KeyError", "'id'")),
        };
        let Some(current) = self.store.notifications.delivery_current(id, "mqtt")? else {
            return Ok(None);
        };
        let field = |name: &str| {
            notice
                .get(name)
                .ok_or_else(|| PyError::new("KeyError", py_text::repr(name)))
        };
        let differs = |name: &str| -> Result<bool, PyError> {
            Ok(!py_ops::py_eq(
                py_ops::item(&PyValue::Dict(current.clone()), name)?,
                field(name)?,
            ))
        };
        if differs("user_id")?
            || differs("subscription_id")?
            || !py_ops::truthy(notice.get("delivery_token"))
        {
            return Ok(None);
        }
        let token = current.get("delivery_token").unwrap_or(&NULL);
        if !py_ops::py_eq(token, field("delivery_token")?) {
            return Ok(None);
        }
        let user = match current.get("user_id") {
            Some(PyValue::Int(PyInt::Small(u))) => *u,
            _ => return Ok(None),
        };
        #[rustfmt::skip]
        let sql = "SELECT username,password_hash,broker_enabled
                FROM mqtt_accounts WHERE user_id=?";
        let account = self.db.read(|conn| row(conn, sql, &[&user]))?;
        let Some(account) = account else {
            return Ok(None);
        };
        if !truthy(account.get("password_hash")?)
            || !truthy(account.get("broker_enabled")?)
            || !is_text(account.get("username")?, &self.username(user))
        {
            return Ok(None);
        }
        Ok(Some(current))
    }
}

/// `MQTTService` (`mqtt_push.py:201`).
pub struct MqttService {
    pub store: Arc<ClientStore>,
    pub db: Arc<Database>,
    pub addresses: Option<Arc<dyn Addresses>>,
    pub settings: MqttSettings,
    pub prefix: String,
    pub namespace: String,
    pub env: Env,
    /// Makes the transport on first use (default: [`super::transport::BrokerTransport::start`]).
    pub factory: Factory,
    transport: Mutex<Option<Arc<dyn Transport>>>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    lock: tokio::sync::Mutex<()>,
    last_error: Mutex<Option<&'static str>>,
}

/// `prefix` is a topic namespace: `/`-separated non-empty runs of `[A-Za-z0-9_-]`.
fn namespace_ok(prefix: &str) -> bool {
    let word = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    prefix.split('/').all(word) && prefix.len() <= 128
}

impl MqttService {
    /// `MQTTService(client_store, addresses, settings, transport=..., clock=...)`: checks the
    /// topic prefix and creates the two tables.
    pub fn new(
        store: Arc<ClientStore>,
        addresses: Option<Arc<dyn Addresses>>,
        settings: MqttSettings,
        transport: Option<Arc<dyn Transport>>,
        env: Env,
    ) -> Result<Self, PyError> {
        let prefix = settings.topic_prefix.trim_matches('/').to_string();
        if !namespace_ok(&prefix) {
            return Err(PyError::new("ValueError", PREFIX_ERROR));
        }
        let namespace = digest(&prefix)[..12].to_string();
        let db = Arc::clone(&store.db);
        let token_hex = Arc::clone(&env.token_hex);
        let factory: Factory = Arc::new(move |settings: &MqttSettings, namespace: &str| {
            let transport =
                super::transport::BrokerTransport::start(settings, namespace, &token_hex)?;
            Ok(transport as Arc<dyn Transport>)
        });
        let service = MqttService {
            store,
            db,
            addresses,
            settings,
            prefix,
            namespace,
            env,
            factory,
            transport: Mutex::new(transport),
            task: Mutex::new(None),
            lock: tokio::sync::Mutex::new(()),
            last_error: Mutex::new(None),
        };
        service.db.transaction(|conn| {
            for statement in SCHEMA {
                exec(conn, statement, &[])?;
            }
            Ok(())
        })?;
        Ok(service)
    }

    /// `enabled`: a host, a username and a password are set.
    pub fn enabled(&self) -> bool {
        let s = &self.settings;
        !s.host.is_empty() && !s.username.is_empty() && !s.password.is_empty()
    }

    fn transport(&self) -> Option<Arc<dyn Transport>> {
        lock(&self.transport).clone()
    }

    /// `connected`.
    pub fn connected(&self) -> bool {
        self.transport().is_some_and(|t| t.connected())
    }

    pub fn username(&self, user_id: i64) -> String {
        format!("dtek-{}-{user_id}", self.namespace)
    }

    /// `topic(user_id, subscription_id="+")`.
    pub fn topic(&self, user_id: i64, subscription_id: impl Display) -> String {
        format!(
            "{}/users/{user_id}/addresses/{subscription_id}/state",
            self.prefix
        )
    }

    /// `notification_topic(user_id, subscription_id="+")`: under the same read-only ACL.
    pub fn notification_topic(&self, user_id: i64, subscription_id: impl Display) -> String {
        format!(
            "{}/users/{user_id}/addresses/{subscription_id}/notifications",
            self.prefix
        )
    }

    fn db_view(&self) -> DbView {
        DbView {
            store: Arc::clone(&self.store),
            db: Arc::clone(&self.db),
            addresses: self.addresses.clone(),
            prefix: self.prefix.clone(),
            namespace: self.namespace.clone(),
            env: self.env.clone(),
        }
    }

    fn build_info(&self, user_id: i64, rows: InfoRows) -> Result<Info, PyError> {
        let InfoRows {
            account,
            links,
            pending,
            failure,
        } = rows;
        let username = self.username(user_id);
        let enrolled = match &account {
            Some(a) => truthy(a.get("password_hash")?) && is_text(a.get("username")?, &username),
            None => false,
        };
        let mut topics = Vec::new();
        for link in &links {
            let id = link.get("id")?;
            let shown = py_str(id);
            topics.push(TopicInfo {
                subscription_id: id.clone(),
                topic: self.topic(user_id, &shown),
                notification_topic: self.notification_topic(user_id, &shown),
            });
        }
        let account_error = match &account {
            Some(a) => truthy(a.get("last_error")?),
            None => false,
        };
        let failed = failure.is_some() || lock(&self.last_error).is_some() || account_error;
        Ok(Info {
            enabled: self.enabled(),
            connected: self.connected(),
            enrolled,
            broker_host: self.settings.host.clone(),
            broker_port: self.settings.port,
            topic: self.topic(user_id, "+"),
            notification_topic: self.notification_topic(user_id, "+"),
            username,
            topics,
            pending,
            last_error: failed.then_some(GENERIC_ERROR),
        })
    }

    /// `info(user_id)`.
    pub fn info(&self, user_id: i64) -> Result<Info, PyError> {
        let rows = self.db_view().info_rows(user_id)?;
        self.build_info(user_id, rows)
    }

    async fn info_async(&self, user_id: i64) -> Result<Info, PyError> {
        let view = self.db_view();
        let rows = blocking(&self.env, move || view.info_rows(user_id)).await?;
        self.build_info(user_id, rows)
    }

    async fn active_user_async(&self, user_id: i64) -> Result<bool, PyError> {
        let view = self.db_view();
        blocking(&self.env, move || view.active_user(user_id)).await
    }

    async fn scan_async(&self) -> Result<(), PyError> {
        let view = self.db_view();
        blocking(&self.env, move || view.scan()).await
    }

    async fn notification_current_async(&self, notice: &Record) -> Result<Option<Record>, PyError> {
        let view = self.db_view();
        let notice = notice.clone();
        blocking(&self.env, move || view.notification_current(&notice)).await
    }

    /// `start()`: the delivery loop, once, when enabled.
    pub fn start(self: &Arc<Self>) {
        let mut task = lock(&self.task);
        if self.enabled() && task.is_none() {
            let service = Arc::clone(self);
            *task = Some(tokio::spawn(async move { service.run().await }));
        }
    }

    /// Whether the delivery loop runs.
    pub fn started(&self) -> bool {
        lock(&self.task).is_some()
    }

    /// `stop()`: cancels the loop, then stops the transport.
    pub async fn stop(&self) {
        let task = lock(&self.task).take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
        if let Some(transport) = self.transport() {
            transport.stop().await;
        }
    }

    async fn ensure_transport(&self) -> Result<(), PyError> {
        if self.transport().is_none() {
            let made = (self.factory)(&self.settings, &self.namespace);
            let transport = made.map_err(|_| unavailable("MQTT connection setup failed"))?;
            *lock(&self.transport) = Some(transport);
        }
        Ok(())
    }

    async fn control(
        &self,
        command: PyValue,
        allow_error: Option<&str>,
    ) -> Result<PyValue, PyError> {
        let transport = match self.transport() {
            Some(t) if t.connected() => t,
            _ => return Err(unavailable("MQTT broker is unavailable")),
        };
        match transport.control(&command, allow_error).await {
            Err(e) if !is_unavailable(&e) => Err(unavailable("MQTT configuration failed")),
            outcome => outcome,
        }
    }

    /// `_subscriber_acls(user_id)`: explicit denies of every topic, then read access to the
    /// user's own addresses.
    pub fn subscriber_acls(&self, user_id: impl Display) -> Vec<PyValue> {
        let own = format!("{}/users/{user_id}/addresses/#", self.prefix);
        let mut entries = Vec::new();
        for acltype in [
            "publishClientSend",
            "publishClientReceive",
            "subscribePattern",
            "unsubscribePattern",
        ] {
            for forbidden in ["#", "$CONTROL/#", "$SYS/#"] {
                entries.push(acl(acltype, forbidden, false, 1));
            }
            if acltype != "publishClientSend" {
                entries.push(acl(acltype, &own, true, 100));
            }
        }
        entries
    }

    /// `credentials(user_id)`: enrolls the user in the broker (or rotates the password) and
    /// returns the new password once, after every command was acknowledged.
    pub async fn credentials(&self, user_id: i64) -> Result<Credentials, PyError> {
        if !self.enabled() {
            return Err(unavailable("MQTT is not configured"));
        }
        let _guard = self.lock.lock().await;
        if !self.active_user_async(user_id).await? {
            return Err(unavailable("Account is unavailable"));
        }
        self.ensure_transport().await?;
        if !self.connected() {
            return Err(unavailable("MQTT broker is connecting; retry shortly"));
        }
        let username = self.username(user_id);
        let role = format!("{username}-read");
        let password = (self.env.token_urlsafe)(32)?;
        let previous = {
            let db = Arc::clone(&self.db);
            blocking(&self.env, move || {
                let sql = "SELECT username FROM mqtt_accounts WHERE user_id = ?";
                db.read(|conn| row(conn, sql, &[&user_id]))
            })
            .await?
        };
        if let Some(previous) = previous {
            let old = previous.get("username")?;
            if !is_text(old, &username) {
                // Namespace changes create another broker identity: disable the old one first.
                let command = dict([("command", text("disableClient")), ("username", py(old)?)]);
                self.control(command, Some("Client not found")).await?;
                let at = iso_now((self.env.now)());
                let db = Arc::clone(&self.db);
                let username_update = username.clone();
                blocking(&self.env, move || {
                    db.transaction(|conn| {
                        #[rustfmt::skip]
                        let sql = "UPDATE mqtt_accounts SET username = ?, password_hash = NULL,
                                broker_enabled = NULL, attempts = 0, next_attempt = 0,
                                last_error = NULL, updated_at = ? WHERE user_id = ?";
                        exec(conn, sql, &[&username_update, &at, &user_id])
                    })
                })
                .await?;
            }
        }
        let at = iso_now((self.env.now)());
        {
            let db = Arc::clone(&self.db);
            let username_insert = username.clone();
            blocking(&self.env, move || {
                db.transaction(|conn| {
                    #[rustfmt::skip]
                    let sql = "INSERT INTO mqtt_accounts(user_id,username,updated_at) VALUES (?,?,?)
                                ON CONFLICT(user_id) DO NOTHING";
                    exec(conn, sql, &[&user_id, &username_insert, &at])
                })
            })
            .await?;
        }
        let role_value = text(&role);
        let command = dict([
            ("command", text("createRole")),
            ("rolename", role_value.clone()),
        ]);
        self.control(command, Some("Role already exists")).await?;
        let acls = PyValue::List(self.subscriber_acls(user_id));
        let command = dict([
            ("command", text("modifyRole")),
            ("rolename", role_value.clone()),
            ("acls", acls),
        ]);
        self.control(command, None).await?;
        let roles = PyValue::List(vec![dict([
            ("rolename", role_value),
            ("priority", PyValue::Int(PyInt::Small(100))),
        ])]);
        let client = |name: &str| {
            dict([
                ("command", text(name)),
                ("username", text(&username)),
                ("password", text(&password)),
                ("roles", roles.clone()),
                ("groups", PyValue::List(Vec::new())),
            ])
        };
        self.control(client("createClient"), Some("Client already exists"))
            .await?;
        self.control(client("modifyClient"), None).await?;
        let named = |name: &str| dict([("command", text(name)), ("username", text(&username))]);
        if !self.active_user_async(user_id).await? {
            self.control(named("disableClient"), None).await?;
            return Err(unavailable("Account is unavailable"));
        }
        self.control(named("enableClient"), None).await?;
        if !self.active_user_async(user_id).await? {
            self.control(named("disableClient"), None).await?;
            return Err(unavailable("Account is unavailable"));
        }
        let (hash, at) = (digest(&password), iso_now((self.env.now)()));
        {
            let db = Arc::clone(&self.db);
            blocking(&self.env, move || {
                db.transaction(|conn| {
                    #[rustfmt::skip]
                    let sql = "UPDATE mqtt_accounts SET password_hash = ?, broker_enabled = 1,
                                attempts = 0, next_attempt = 0, last_error = NULL, updated_at = ? WHERE user_id = ?";
                    exec(conn, sql, &[&hash, &at, &user_id])?;
                    // Replay the current state on enrollment and rotation, also after a broker change.
                    let sql = "UPDATE mqtt_deliveries SET sent_revision = NULL, next_attempt = 0 WHERE user_id = ?";
                    exec(conn, sql, &[&user_id])
                })
            })
            .await?;
        }
        self.scan_async().await?;
        let info = self.info_async(user_id).await?;
        Ok(Credentials { info, password })
    }

    /// `revoke(user_id)`: disables the broker client and forgets the password hash.
    pub async fn revoke(&self, user_id: i64) -> Result<(), PyError> {
        let _guard = self.lock.lock().await;
        let account = {
            let db = Arc::clone(&self.db);
            blocking(&self.env, move || {
                let sql = "SELECT username FROM mqtt_accounts WHERE user_id = ?";
                db.read(|conn| row(conn, sql, &[&user_id]))
            })
            .await?
        };
        let username = match &account {
            Some(a) => py(a.get("username")?)?,
            None => text(&self.username(user_id)),
        };
        let command = dict([("command", text("disableClient")), ("username", username)]);
        self.control(command, Some("Client not found")).await?;
        let at = iso_now((self.env.now)());
        {
            let db = Arc::clone(&self.db);
            blocking(&self.env, move || {
                db.transaction(|conn| {
                    let sql = "UPDATE mqtt_accounts SET password_hash = NULL, broker_enabled = 0, updated_at = ? WHERE user_id = ?";
                    exec(conn, sql, &[&at, &user_id])
                })
            })
            .await?;
        }
        self.scan_async().await
    }

    /// `_scan()`: queues the newest state of every active topic and a tombstone for every
    /// topic no longer active. Reads SQLite only; never the provider or the network.
    pub fn scan(&self) -> Result<(), PyError> {
        self.db_view().scan()
    }

    /// `_sync_accounts()`: brings each due broker client to the state its user and password
    /// call for, retrying failures later.
    pub async fn sync_accounts(&self) -> Result<(), PyError> {
        let clock = (self.env.clock)();
        let accounts = {
            let db = Arc::clone(&self.db);
            blocking(&self.env, move || {
                #[rustfmt::skip]
                let sql = "SELECT ma.*, cu.enabled AS user_enabled FROM mqtt_accounts ma
                            JOIN client_users cu ON cu.id = ma.user_id WHERE ma.next_attempt <= ?";
                db.read(|conn| rows(conn, sql, &[&clock]))
            })
            .await?
        };
        for account in &accounts {
            let desired = i64::from(
                truthy(account.get("user_enabled")?) && truthy(account.get("password_hash")?),
            );
            if cell_eq(account.get("broker_enabled")?, &Cell::Integer(desired)) {
                continue;
            }
            let name = if desired == 1 {
                "enableClient"
            } else {
                "disableClient"
            };
            let command = dict([
                ("command", text(name)),
                ("username", py(account.get("username")?)?),
            ]);
            let allow = (desired == 0).then_some("Client not found");
            let user = account.get("user_id")?.clone();
            match self.control(command, allow).await {
                Err(_) => {
                    let attempts = next_attempts(account.get("attempts")?)?;
                    let at = retry_at((self.env.clock)(), &attempts);
                    let db = Arc::clone(&self.db);
                    blocking(&self.env, move || {
                        db.transaction(|conn| {
                            let sql = "UPDATE mqtt_accounts SET attempts = ?, next_attempt = ?, last_error = ? WHERE user_id = ?";
                            exec(conn, sql, &[&attempts, &at, &"MQTT account update failed", &user])
                        })
                    })
                    .await?;
                }
                Ok(_) => {
                    let db = Arc::clone(&self.db);
                    blocking(&self.env, move || {
                        db.transaction(|conn| {
                            #[rustfmt::skip]
                            let sql = "UPDATE mqtt_accounts SET broker_enabled = ?, attempts = 0,
                                next_attempt = 0, last_error = NULL WHERE user_id = ?";
                            exec(conn, sql, &[&desired, &user])
                        })
                    })
                    .await?;
                }
            }
        }
        Ok(())
    }

    /// `publish_notification(notice)`: delivers one claimed owner notice (not retained); false
    /// leaves it queued for enrollment.
    pub async fn publish_notification(&self, notice: &Record) -> Result<bool, PyError> {
        if !self.enabled() {
            return Ok(false);
        }
        let _guard = self.lock.lock().await;
        if self.notification_current_async(notice).await?.is_none() {
            return Ok(false);
        }
        self.ensure_transport().await?;
        if !self.connected() {
            return Err(unavailable("MQTT broker is unavailable"));
        }
        let Some(current) = self.notification_current_async(notice).await? else {
            return Ok(false);
        };
        let value = PyValue::Dict(current.clone());
        let get = |name: &str| py_ops::item(&value, name).cloned();
        let id = get("id")?;
        let mut address = IndexMap::new();
        for key in ["source_id", "settlement", "street", "building"] {
            address.insert(key.to_string(), get(key)?);
        }
        let payload = dict([
            ("version", PyValue::Int(PyInt::Small(1))),
            (
                "event_id",
                text(&format!("catalog-notification-{}", id.py_str())),
            ),
            ("notification_id", id),
            ("subscription_id", get("subscription_id")?),
            ("kind", get("kind")?),
            ("title", get("title")?),
            ("message", get("message")?),
            ("label", get("label")?),
            ("created_at", get("created_at")?),
            ("address", PyValue::Dict(address)),
            ("catalog_presence", dict([("status", text("missing"))])),
        ]);
        let user = get("user_id")?.py_int()?;
        let user = match user {
            PyInt::Small(u) => u,
            PyInt::Big(_) => return Err(unavailable("MQTT notification delivery failed")),
        };
        let topic = self.notification_topic(user, get("subscription_id")?.py_str());
        let transport = self
            .transport()
            .ok_or_else(|| unavailable("MQTT notification delivery failed"))?;
        let sent = transport.publish(&topic, &json(&payload), false).await;
        sent.map_err(|_| unavailable("MQTT notification delivery failed"))?;
        Ok(true)
    }

    /// `tick()`: one scan and one batch of due deliveries.
    pub async fn tick(&self) -> Result<(), PyError> {
        if !self.enabled() {
            return Ok(());
        }
        let _guard = self.lock.lock().await;
        self.scan_async().await?;
        self.ensure_transport().await?;
        if !self.connected() {
            return Ok(());
        }
        self.sync_accounts().await?;
        let clock = (self.env.clock)();
        let pending = {
            let db = Arc::clone(&self.db);
            blocking(&self.env, move || db.read(|conn| rows(conn, PENDING_SQL, &[&clock]))).await?
        };
        for delivery in &pending {
            let delivery_topic = delivery.get("topic")?.clone();
            let delivery_sub = delivery.get("subscription_id")?.clone();
            let delivery_user = delivery.get("user_id")?.clone();
            let (current, active, active_saved) = {
                let view = self.db_view();
                blocking(&self.env, move || {
                    view.db.read(|conn| {
                        let sql = "SELECT * FROM mqtt_deliveries WHERE topic = ?";
                        let current = row(conn, sql, &[&delivery_topic])?;
                        let params: [&dyn ToSql; 2] = [&delivery_sub, &delivery_user];
                        let active = row(conn, ACTIVE_SQL, &params)?;
                        let saved = match &active {
                            Some(a) => Some(view.saved_state(conn, a)?),
                            None => None,
                        };
                        Ok((current, active, saved))
                    })
                })
                .await?
            };
            let Some(current) = current else { continue };
            let revision = current.get("revision")?;
            if !cell_eq(revision, delivery.get("revision")?) {
                continue;
            }
            // Ownership and the current semantic revision are rechecked after earlier awaits.
            match (&active, &active_saved) {
                (Some(active), Some((saved, projection))) => {
                    let reference = saved.schedule_fallback.as_ref();
                    if is_text(revision, "deleted")
                        || !is_text(
                            revision,
                            &self.db_view().semantic_revision(
                                active,
                                projection.as_ref(),
                                reference,
                                saved.state.as_ref(),
                            )?,
                        )
                    {
                        self.scan_async().await?;
                        continue;
                    }
                }
                _ if !is_text(revision, "deleted") => {
                    self.scan_async().await?;
                    continue;
                }
                _ => {}
            }
            let topic = current.get("topic")?;
            let sent = match (topic, current.get("payload")?, self.transport()) {
                (Cell::Text(topic), Cell::Text(payload), Some(transport)) => {
                    transport.publish(topic, payload, true).await
                }
                _ => Err(PyError::new("AttributeError", "publish")),
            };
            let topic_cell = topic.clone();
            let revision_cell = revision.clone();
            if sent.is_err() {
                let attempts = next_attempts(current.get("attempts")?)?;
                let at = retry_at((self.env.clock)(), &attempts);
                let db = Arc::clone(&self.db);
                blocking(&self.env, move || {
                    db.transaction(|conn| {
                        #[rustfmt::skip]
                        let sql = "UPDATE mqtt_deliveries SET attempts = ?, next_attempt = ?, last_error = ?
                                    WHERE topic = ? AND revision = ?";
                        exec(
                            conn,
                            sql,
                            &[&attempts, &at, &"MQTT delivery failed", &topic_cell, &revision_cell],
                        )
                    })
                })
                .await?;
            } else {
                let at = iso_now((self.env.now)());
                let db = Arc::clone(&self.db);
                blocking(&self.env, move || {
                    db.transaction(|conn| {
                        if is_text(&revision_cell, "deleted") {
                            let sql = "DELETE FROM mqtt_deliveries WHERE topic = ? AND revision = 'deleted'";
                            exec(conn, sql, &[&topic_cell])
                        } else {
                            #[rustfmt::skip]
                            let sql = "UPDATE mqtt_deliveries SET sent_revision = ?, attempts = 0, next_attempt = 0,
                                        last_error = NULL, last_delivered_at = ? WHERE topic = ? AND revision = ?";
                            exec(conn, sql, &[&revision_cell, &at, &topic_cell, &revision_cell])
                        }
                    })
                })
                .await?;
            }
        }
        *lock(&self.last_error) = None;
        Ok(())
    }

    /// One turn of `_run` without its sleep: a failed tick warns once and marks the error.
    pub async fn run_once(&self) {
        if self.tick().await.is_err() {
            let mut last = lock(&self.last_error);
            if last.is_none() {
                (self.env.warn)(LOOP_WARNING);
            }
            *last = Some("MQTT temporarily unavailable");
        }
    }

    /// `_run()`: ticks every `scan_interval` seconds until cancelled.
    pub async fn run(&self) {
        self.run_with(|seconds| async move {
            tokio::time::sleep(std::time::Duration::from_secs_f64(seconds.max(0.0))).await;
            true
        })
        .await;
    }

    /// `_run()` with `sleep(seconds)` for `asyncio.sleep`; it ends once `sleep` returns false,
    /// as a cancellation during the sleep would.
    pub async fn run_with<F, S>(&self, mut sleep: S)
    where
        F: Future<Output = bool>,
        S: FnMut(f64) -> F,
    {
        loop {
            self.run_once().await;
            if !sleep(self.settings.scan_interval).await {
                return;
            }
        }
    }
}

fn row_of(conn: &Connection, sql: &str, topic: &str) -> Result<Option<Cell>, PyError> {
    Ok(row(conn, sql, &[&topic])?.map(|r| r.0.into_iter().next().map_or(Cell::Null, |(_, v)| v)))
}

fn acl(acltype: &str, topic: &str, allow: bool, priority: i64) -> PyValue {
    dict([
        ("acltype", text(acltype)),
        ("topic", text(topic)),
        ("allow", PyValue::Bool(allow)),
        ("priority", PyValue::Int(PyInt::Small(priority))),
    ])
}
