//! `UkrainianProxyPool` (`proxy_pool.py:303`): the background search, health checks and ranking
//! of Ukrainian proxies, kept in memory and in the `ua_proxy_pool` table.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

use db_rs::port::api::{Clock, Database, iso, sqlite_error};
use indexmap::IndexMap;
use logs_rs::port::api::ProviderRequest;
use proxy_rs::port::api::{
    BoxFuture, DirectTransport, HealthOptions, HealthResult, Hooks, LogFn, ProxyClient,
    ProxyConfig, ProxyError, ProxyFields, RecordFn, TimeoutArg, Timeouts, check_proxy_health,
    normalize_proxy_type,
};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::types::{Value as Sql, ValueRef};

use super::candidates::{
    DISCOVERY_SOURCES, Entry, Num, POOL_CHECK_CONCURRENCY, POOL_CONNECT_TIMEOUT, POOL_MAX_MANUAL,
    POOL_MAX_STORED, POOL_READ_TIMEOUT, POOL_SCAN_INTERVAL, ScoreArgs, UA_PROXY_POOL_SCHEMA,
    compute_proxy_score, int, parse_discovery_payload, parse_proxy_candidate, proxy_address,
    public_entry, round1, safe_proxy_error, str_or, text, truthy,
};

/// What a health checker returns (`check_proxy_health`'s dict, as the pool reads it).
#[derive(Clone, Debug, PartialEq)]
pub struct HealthCheck {
    pub ok: bool,
    pub protocol: Option<String>,
    pub latency_ms: PyValue,
    pub external_ip: PyValue,
    pub error: Option<String>,
}

impl From<&HealthResult> for HealthCheck {
    fn from(r: &HealthResult) -> Self {
        HealthCheck {
            ok: r.ok,
            protocol: Some(r.protocol.clone()),
            latency_ms: PyValue::Float(r.latency_ms),
            external_ip: r.external_ip.clone().map_or(PyValue::Null, PyValue::Str),
            error: r.error.clone(),
        }
    }
}

/// `health_checker(config, retries=0)`.
pub type HealthChecker =
    Arc<dyn Fn(ProxyConfig) -> BoxFuture<'static, Result<HealthCheck, ProxyError>> + Send + Sync>;
/// `http_fetcher(url)`: the text of a discovery source.
pub type HttpFetcher =
    Arc<dyn Fn(String) -> BoxFuture<'static, Result<String, ProxyError>> + Send + Sync>;
/// Work for `asyncio.to_thread`.
pub type Job = Box<dyn FnOnce() + Send>;
/// `asyncio.to_thread(<name>, ...)`: runs the job off the event loop and resolves when it ran.
pub type ToThread = Arc<dyn Fn(&'static str, Job) -> BoxFuture<'static, ()> + Send + Sync>;
/// `asyncio.sleep(seconds)`.
pub type SleepFn = Arc<dyn Fn(f64) -> BoxFuture<'static, ()> + Send + Sync>;

/// Where the pool runs blocking work, sleeps, reads the clocks, records provider requests and
/// logs (`dtek.proxy_pool`, levels `"DEBUG"`, `"INFO"`, `"WARNING"`).
#[derive(Clone)]
pub struct PoolEnv {
    pub to_thread: ToThread,
    /// Where `prepare_ssl_context` of the scan's downloads reads certificate files (rust/app:
    /// its tracked pool, routes plan 3.8).
    pub blocking: blocking_pool::BlockingPool,
    pub sleep: SleepFn,
    pub utcnow: Clock,
    pub perf_counter: Arc<dyn Fn() -> f64 + Send + Sync>,
    pub record: RecordFn,
    pub log: LogFn,
}

impl Default for PoolEnv {
    fn default() -> Self {
        let start = std::time::Instant::now();
        PoolEnv {
            to_thread: Arc::new(|_, job: Job| {
                Box::pin(async move {
                    let _ = tokio::task::spawn_blocking(job).await;
                })
            }),
            sleep: Arc::new(|secs: f64| {
                Box::pin(async move {
                    if let Ok(d) = std::time::Duration::try_from_secs_f64(secs) {
                        tokio::time::sleep(d).await;
                    }
                })
            }),
            utcnow: db_rs::port::api::system_clock(),
            perf_counter: Arc::new(move || start.elapsed().as_secs_f64()),
            record: Arc::new(|request: ProviderRequest| {
                logs_rs::port::api::record_provider_request(request, None);
            }),
            log: Arc::new(|level: &str, message: String| match level {
                "WARNING" => log::warn!(target: "dtek.proxy_pool", "{message}"),
                "INFO" => log::info!(target: "dtek.proxy_pool", "{message}"),
                _ => log::debug!(target: "dtek.proxy_pool", "{message}"),
            }),
            blocking: Default::default(),
        }
    }
}

/// The arguments of `UkrainianProxyPool(db, scan_interval=, health_checker=, http_fetcher=)`,
/// and the module's limits.
#[derive(Clone)]
pub struct PoolOptions {
    pub scan_interval: f64,
    /// `None`: `check_proxy_health`.
    pub health_checker: Option<HealthChecker>,
    /// `None`: a direct httpx client (`_fetch_source_text`).
    pub http_fetcher: Option<HttpFetcher>,
    pub max_stored: usize,
    pub max_manual: usize,
    pub env: PoolEnv,
}

impl Default for PoolOptions {
    fn default() -> Self {
        PoolOptions {
            scan_interval: POOL_SCAN_INTERVAL,
            health_checker: None,
            http_fetcher: None,
            max_stored: POOL_MAX_STORED,
            max_manual: POOL_MAX_MANUAL,
            env: PoolEnv::default(),
        }
    }
}

/// A candidate of `_store_import` (proxy_import's parsed line).
#[derive(Clone, Debug, PartialEq)]
pub struct ImportCandidate {
    pub host: String,
    pub port: PyValue,
    pub protocol: String,
    pub username: Option<String>,
    pub password: Option<String>,
    /// `_line`.
    pub line: i64,
}

/// What `_store_import` counts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImportResult {
    pub added: i64,
    pub updated: i64,
    pub duplicates: i64,
    pub invalid: i64,
    /// (line, error).
    pub errors: Vec<(i64, String)>,
}

impl ImportResult {
    /// The original's dict.
    pub fn to_py(&self) -> Entry {
        let errors = self.errors.iter().map(|(line, e)| {
            PyValue::Dict(IndexMap::from([
                ("line".into(), int(*line)),
                ("error".into(), text(e)),
            ]))
        });
        IndexMap::from([
            ("added".into(), int(self.added)),
            ("updated".into(), int(self.updated)),
            ("duplicates".into(), int(self.duplicates)),
            ("invalid".into(), int(self.invalid)),
            ("errors".into(), PyValue::List(errors.collect())),
        ])
    }
}

/// `status_dict(limit=...)`.
#[derive(Clone, Debug, PartialEq)]
pub struct PoolStatus {
    pub running: bool,
    pub scanning: bool,
    pub scan_interval_seconds: f64,
    pub last_scan_at: Option<String>,
    pub last_scan_error: Option<String>,
    pub last_discovered_count: i64,
    pub total_count: i64,
    pub alive_count: i64,
    pub top_score: f64,
    pub proxies: Vec<Entry>,
}

impl PoolStatus {
    /// The original's dict.
    pub fn to_py(&self) -> Entry {
        let opt = |v: &Option<String>| v.clone().map_or(PyValue::Null, PyValue::Str);
        IndexMap::from([
            ("running".into(), PyValue::Bool(self.running)),
            ("scanning".into(), PyValue::Bool(self.scanning)),
            (
                "scan_interval_seconds".into(),
                PyValue::Float(self.scan_interval_seconds),
            ),
            ("last_scan_at".into(), opt(&self.last_scan_at)),
            ("last_scan_error".into(), opt(&self.last_scan_error)),
            (
                "last_discovered_count".into(),
                int(self.last_discovered_count),
            ),
            ("total_count".into(), int(self.total_count)),
            ("alive_count".into(), int(self.alive_count)),
            ("top_score".into(), PyValue::Float(self.top_score)),
            (
                "proxies".into(),
                PyValue::List(self.proxies.iter().cloned().map(PyValue::Dict).collect()),
            ),
        ])
    }
}

/// The `error` of `report_usage`: an exception is truthy even when its text is empty.
#[derive(Clone, Debug, PartialEq)]
pub enum UsageError {
    Text(String),
    Exception(String),
}

/// The connect, read and write timeouts of `best_configs` / `config_for` (10, 30, 30 by default).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ConfigTimeouts(pub f64, pub f64, pub f64);

impl Default for ConfigTimeouts {
    fn default() -> Self {
        ConfigTimeouts(10.0, 30.0, 30.0)
    }
}

/// The exclusion of `best_configs`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Exclude {
    pub host: Option<String>,
    pub port: Option<i64>,
    pub username: Option<String>,
    pub password: Option<String>,
}

#[derive(Default)]
struct State {
    entries: IndexMap<String, Entry>,
    versions: HashMap<String, i64>,
    pending: BTreeSet<String>,
    scanning: bool,
    last_scan_at: Option<String>,
    last_scan_error: Option<String>,
    last_discovered_count: i64,
}

#[derive(Default)]
struct Tasks {
    import: Vec<tokio::task::JoinHandle<()>>,
    main: Option<tokio::task::JoinHandle<()>>,
}

struct Inner {
    db: Option<Arc<Database>>,
    scan_interval: f64,
    health: Option<HealthChecker>,
    fetcher: Option<HttpFetcher>,
    max_stored: usize,
    max_manual: usize,
    env: PoolEnv,
    state: Mutex<State>,
    tasks: Mutex<Tasks>,
    scan_lock: tokio::sync::Mutex<()>,
    stopping: tokio::sync::watch::Sender<bool>,
}

/// `UkrainianProxyPool`: a cheap handle, clones share the pool. Methods that start background
/// work (`import_candidates`, `resume_import_checks`, `start`) need a tokio runtime.
#[derive(Clone)]
pub struct UkrainianProxyPool(Arc<Inner>);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn err(e: PyError) -> ProxyError {
    ProxyError::new(e.class, e.message)
}

fn key_error(key: &str) -> ProxyError {
    ProxyError::new("KeyError", py_text::repr(key))
}

/// `item[key]`.
fn item<'a>(entry: &'a Entry, key: &str) -> Result<&'a PyValue, ProxyError> {
    entry.get(key).ok_or_else(|| key_error(key))
}

/// `int(value)` as an `i64` (a bigger int saturates: such counts never fit a row anyway).
fn int_of(value: &PyValue) -> Result<i64, ProxyError> {
    Ok(match value.py_int().map_err(err)? {
        PyInt::Small(i) => i,
        PyInt::Big(b) => {
            if b.starts_with('-') {
                i64::MIN
            } else {
                i64::MAX
            }
        }
    })
}

/// `int(item.get(key) or 0)`.
fn count(entry: &Entry, key: &str) -> Result<i64, ProxyError> {
    match entry.get(key) {
        Some(v) if v.truthy() => int_of(v),
        _ => Ok(0),
    }
}

/// `float(value)`.
fn float_of(value: &PyValue) -> Result<f64, ProxyError> {
    match value {
        PyValue::Float(f) => Ok(*f),
        PyValue::Int(PyInt::Small(i)) => Ok(*i as f64),
        PyValue::Bool(b) => Ok(f64::from(u8::from(*b))),
        PyValue::Str(s) => py_text::parse_float(s)
            .map_err(|_| ProxyError::value(py_text::NumberError::float_message(s))),
        PyValue::Int(PyInt::Big(b)) => b.parse().map_err(|_| ProxyError::value(b.clone())),
        other => Err(ProxyError::new(
            "TypeError",
            format!(
                "float() argument must be a string or a real number, not '{}'",
                other.type_name()
            ),
        )),
    }
}

/// `float(item.get(key) or 0.0)`.
fn score_of(entry: &Entry) -> Result<f64, ProxyError> {
    match entry.get("score") {
        Some(v) if v.truthy() => float_of(v),
        _ => Ok(0.0),
    }
}

/// A count as `compute_proxy_score` adds it.
fn num(value: &PyValue) -> Result<Num, ProxyError> {
    match value {
        PyValue::Bool(b) => Ok(Num::Int(i128::from(*b))),
        PyValue::Int(PyInt::Small(i)) => Ok(Num::Int(i128::from(*i))),
        PyValue::Float(f) => Ok(Num::Float(*f)),
        other => Err(ProxyError::new(
            "TypeError",
            format!(
                "unsupported operand type(s) for +: 'int' and '{}'",
                other.type_name()
            ),
        )),
    }
}

/// `latency_ms` as `compute_proxy_score` compares it (`latency_ms <= 0`).
fn latency(value: Option<&PyValue>) -> Result<Option<f64>, ProxyError> {
    match value {
        None | Some(PyValue::Null) => Ok(None),
        Some(v @ (PyValue::Int(_) | PyValue::Float(_) | PyValue::Bool(_))) => float_of(v).map(Some),
        Some(other) => Err(ProxyError::new(
            "TypeError",
            format!(
                "'<=' not supported between instances of '{}' and 'int'",
                other.type_name()
            ),
        )),
    }
}

/// `{"address": address}`.
fn bare(address: &str) -> Entry {
    IndexMap::from([("address".into(), text(address))])
}

/// The value sqlite3 binds for a Python value.
fn bind(value: Option<&PyValue>) -> Result<Sql, ProxyError> {
    Ok(match value {
        None | Some(PyValue::Null) => Sql::Null,
        Some(PyValue::Bool(b)) => Sql::Integer(i64::from(*b)),
        Some(PyValue::Int(PyInt::Small(i))) => Sql::Integer(*i),
        Some(PyValue::Int(PyInt::Big(_))) => {
            return Err(ProxyError::new(
                "OverflowError",
                "Python int too large to convert to SQLite INTEGER",
            ));
        }
        Some(PyValue::Float(f)) => Sql::Real(*f),
        Some(PyValue::Str(s)) => Sql::Text(s.clone()),
        Some(other) => {
            return Err(ProxyError::new(
                "ProgrammingError",
                format!(
                    "Error binding parameter: type '{}' is not supported",
                    other.type_name()
                ),
            ));
        }
    })
}

/// A row of `SELECT *` as `dict(row)`.
fn row_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<Entry> {
    let mut entry = Entry::new();
    for (i, name) in row.as_ref().column_names().iter().enumerate() {
        let value = match row.get_ref(i)? {
            ValueRef::Null => PyValue::Null,
            ValueRef::Integer(n) => int(n),
            ValueRef::Real(f) => PyValue::Float(f),
            ValueRef::Text(t) | ValueRef::Blob(t) => text(String::from_utf8_lossy(t)),
        };
        entry.insert((*name).to_string(), value);
    }
    Ok(entry)
}

const INSERT: &str = "INSERT INTO ua_proxy_pool (
                            address, host, port, protocol, source, country, username, password, external_ip,
                            alive, latency_ms, ok_count, fail_count, dtek_ok_count, dtek_fail_count,
                            consecutive_failures, score, last_checked_at, last_ok_at, last_error
                        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                        ON CONFLICT(address) DO UPDATE SET
                            protocol = excluded.protocol,
                            source = excluded.source,
                            country = excluded.country,
                            username = excluded.username,
                            password = excluded.password,
                            external_ip = COALESCE(excluded.external_ip, ua_proxy_pool.external_ip),
                            alive = excluded.alive,
                            latency_ms = excluded.latency_ms,
                            ok_count = excluded.ok_count,
                            fail_count = excluded.fail_count,
                            dtek_ok_count = excluded.dtek_ok_count,
                            dtek_fail_count = excluded.dtek_fail_count,
                            consecutive_failures = excluded.consecutive_failures,
                            score = excluded.score,
                            last_checked_at = excluded.last_checked_at,
                            last_ok_at = COALESCE(excluded.last_ok_at, ua_proxy_pool.last_ok_at),
                            last_error = excluded.last_error";

/// The parameters of the upsert, converted as the original converts them.
fn row_params(entry: &Entry) -> Result<Vec<Sql>, ProxyError> {
    let or_empty = |key: &str| match entry.get(key) {
        Some(v) if v.truthy() => bind(Some(v)),
        _ => Ok(Sql::Text(String::new())),
    };
    Ok(vec![
        bind(Some(item(entry, "address")?))?,
        bind(Some(item(entry, "host")?))?,
        Sql::Integer(int_of(item(entry, "port")?)?),
        bind(Some(item(entry, "protocol")?))?,
        bind(Some(item(entry, "source")?))?,
        or_empty("country")?,
        or_empty("username")?,
        or_empty("password")?,
        bind(entry.get("external_ip"))?,
        Sql::Integer(i64::from(truthy(entry, "alive"))),
        bind(entry.get("latency_ms"))?,
        Sql::Integer(count(entry, "ok_count")?),
        Sql::Integer(count(entry, "fail_count")?),
        Sql::Integer(count(entry, "dtek_ok_count")?),
        Sql::Integer(count(entry, "dtek_fail_count")?),
        Sql::Integer(count(entry, "consecutive_failures")?),
        Sql::Real(score_of(entry)?),
        bind(entry.get("last_checked_at"))?,
        bind(entry.get("last_ok_at"))?,
        bind(entry.get("last_error"))?,
    ])
}

/// `_ensure_pool_schema(conn)`: the table, and the credential columns of an old one.
pub fn ensure_pool_schema(conn: &rusqlite::Connection) -> Result<(), PyError> {
    conn.execute(UA_PROXY_POOL_SCHEMA, [])
        .map_err(sqlite_error)?;
    let mut stmt = conn
        .prepare("PRAGMA table_info(ua_proxy_pool)")
        .map_err(sqlite_error)?;
    let columns: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .and_then(|rows| rows.collect())
        .map_err(sqlite_error)?;
    for name in ["username", "password"] {
        if !columns.iter().any(|c| c == name) {
            let sql =
                format!("ALTER TABLE ua_proxy_pool ADD COLUMN {name} TEXT NOT NULL DEFAULT ''");
            conn.execute(&sql, []).map_err(sqlite_error)?;
        }
    }
    Ok(())
}

/// The protocol a check or a request reports, as the pool stores it.
fn pool_protocol(protocol: &str) -> &'static str {
    match protocol {
        "socks4" | "socks4a" => "socks4",
        "http" => "http",
        _ => "socks5h",
    }
}

/// `sort(key=lambda x: (1 if alive else 0, float(score or 0.0)), reverse=True)`.
fn rank_alive_score(items: &mut [Entry]) -> Result<(), ProxyError> {
    let mut keyed = Vec::with_capacity(items.len());
    for entry in items.iter() {
        keyed.push((truthy(entry, "alive"), score_of(entry)?));
    }
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by(|&a, &b| {
        let (ka, kb) = (keyed[a], keyed[b]);
        kb.0.cmp(&ka.0).then((kb.1 + 0.0).total_cmp(&(ka.1 + 0.0)))
    });
    let sorted: Vec<Entry> = order.iter().map(|&i| items[i].clone()).collect();
    items.clone_from_slice(&sorted);
    Ok(())
}

impl UkrainianProxyPool {
    /// `UkrainianProxyPool(db, ...)`: the manual entries and the best discovered ones loaded
    /// from the database; manual entries never checked are queued for a check.
    pub fn new(db: Option<Arc<Database>>, options: PoolOptions) -> Result<Self, ProxyError> {
        let pool = Self::build(db, options);
        pool.load_from_db()?;
        Ok(pool)
    }

    /// The pool before `_load_from_db`.
    fn build(db: Option<Arc<Database>>, options: PoolOptions) -> Self {
        let s = options.scan_interval;
        UkrainianProxyPool(Arc::new(Inner {
            db,
            scan_interval: if s > 60.0 { s } else { 60.0 },
            health: options.health_checker,
            fetcher: options.http_fetcher,
            max_stored: options.max_stored,
            max_manual: options.max_manual,
            env: options.env,
            state: Mutex::default(),
            tasks: Mutex::default(),
            scan_lock: tokio::sync::Mutex::new(()),
            stopping: tokio::sync::watch::channel(false).0,
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.0.state)
    }

    fn log(&self, level: &str, message: String) {
        (self.0.env.log)(level, message);
    }

    fn load_from_db(&self) -> Result<(), ProxyError> {
        let Some(db) = &self.0.db else {
            return Ok(());
        };
        let rows = db.read(|conn| {
            let query = |sql: &str, limit: usize| -> Result<Vec<Entry>, PyError> {
                let mut stmt = conn.prepare(sql).map_err(sqlite_error)?;
                let limit = i64::try_from(limit).unwrap_or(i64::MAX);
                let rows = stmt.query_map([limit], row_entry).map_err(sqlite_error)?;
                rows.collect::<rusqlite::Result<Vec<_>>>().map_err(sqlite_error)
            };
            let mut rows = query(
                "SELECT * FROM ua_proxy_pool WHERE source='manual' ORDER BY address LIMIT ?",
                POOL_MAX_MANUAL,
            )?;
            rows.extend(query(
                "SELECT * FROM ua_proxy_pool WHERE source<>'manual' ORDER BY alive DESC, score DESC, latency_ms ASC LIMIT ?",
                POOL_MAX_STORED,
            )?);
            Ok(rows)
        });
        let rows = match rows {
            Ok(rows) => rows,
            Err(e) if e.class == "OperationalError" && e.message.contains("no such table") => {
                return Ok(());
            }
            Err(e) => return Err(err(e)),
        };
        let mut state = self.state();
        for mut row in rows {
            row.entry("username".into()).or_insert_with(|| text(""));
            row.entry("password".into()).or_insert_with(|| text(""));
            row.insert("alive".into(), PyValue::Bool(truthy(&row, "alive")));
            let address = item(&row, "address")?.py_str();
            let manual = row.get("source") == Some(&text("manual"));
            if manual && !truthy(&row, "last_checked_at") {
                state.pending.insert(address.clone());
            }
            state.entries.insert(address, row);
        }
        Ok(())
    }

    /// `_persist_entries(entries, strict=...)` with the state already locked. Without `strict` an
    /// entry is written as the pool holds it now, and skipped once it was removed.
    fn persist_locked(
        &self,
        state: &State,
        entries: &[Entry],
        strict: bool,
    ) -> Result<(), ProxyError> {
        let Some(db) = self.0.db.as_ref().filter(|_| !entries.is_empty()) else {
            return Ok(());
        };
        let result = db.transaction(|conn| {
            ensure_pool_schema(conn)?;
            for given in entries {
                let current = if strict {
                    Some(given)
                } else {
                    let address = given
                        .get("address")
                        .ok_or_else(|| PyError::new("KeyError", py_text::repr("address")))?;
                    state.entries.get(&address.py_str())
                };
                let Some(entry) = current else {
                    continue;
                };
                let params = row_params(entry)
                    .map_err(|e| PyError::new(class_static(&e.class), e.message))?;
                conn.execute(INSERT, rusqlite::params_from_iter(params))
                    .map_err(sqlite_error)?;
            }
            Ok(())
        });
        if let Err(e) = result {
            self.log(
                "WARNING",
                format!("Не вдалося зберегти пул проксі в БД: {}", e.class),
            );
            if strict {
                return Err(ProxyError::new(
                    "RuntimeError",
                    "Не вдалося зберегти список проксі",
                ));
            }
        }
        Ok(())
    }

    /// `_persist_entries(entries, strict=...)`.
    pub fn persist_entries(&self, entries: &[Entry], strict: bool) -> Result<(), ProxyError> {
        let state = self.state();
        self.persist_locked(&state, entries, strict)
    }

    /// `_delete_from_db(address)`: unless the address was added again meanwhile.
    pub fn delete_from_db(&self, address: &str) {
        let Some(db) = &self.0.db else {
            return;
        };
        let state = self.state();
        let result = db.transaction(|conn| {
            if state.entries.contains_key(address) {
                return Ok(());
            }
            conn.execute(UA_PROXY_POOL_SCHEMA, [])
                .map_err(sqlite_error)?;
            conn.execute("DELETE FROM ua_proxy_pool WHERE address = ?", [address])
                .map_err(sqlite_error)?;
            Ok(())
        });
        if let Err(e) = result {
            self.log(
                "WARNING",
                format!("Не вдалося видалити проксі {address} із БД: {}", e.message),
            );
        }
    }

    /// `ranked_list(limit=..., only_alive=...)`: alive first, then by score and latency, with
    /// `rank` and `url`.
    pub fn ranked_list(&self, limit: i64, only_alive: bool) -> Result<Vec<Entry>, ProxyError> {
        let mut items: Vec<Entry> = self.state().entries.values().cloned().collect();
        if only_alive {
            items.retain(|e| truthy(e, "alive"));
        }
        let mut keyed = Vec::with_capacity(items.len());
        for entry in &items {
            let latency = match entry.get("latency_ms") {
                None | Some(PyValue::Null) => 999999.0,
                Some(v) => float_of(v)?,
            };
            keyed.push((truthy(entry, "alive"), score_of(entry)?, -latency));
        }
        let mut order: Vec<usize> = (0..items.len()).collect();
        order.sort_by(|&a, &b| {
            let (x, y) = (keyed[a], keyed[b]);
            y.0.cmp(&x.0)
                .then((y.1 + 0.0).total_cmp(&(x.1 + 0.0)))
                .then((y.2 + 0.0).total_cmp(&(x.2 + 0.0)))
        });
        let take = usize::try_from(limit.max(1)).unwrap_or(usize::MAX);
        let mut result = Vec::new();
        for (idx, &i) in order.iter().take(take).enumerate() {
            let entry = &items[i];
            let scheme = match str_or(entry, "protocol", "socks5h").as_str() {
                "http" => "http",
                "socks4" => "socks4",
                _ => "socks5h",
            };
            let address = item(entry, "address")?.py_str();
            let mut public = public_entry(entry);
            public.insert("rank".into(), int(idx as i64 + 1));
            public.insert("url".into(), text(format!("{scheme}://{address}")));
            result.push(public);
        }
        Ok(result)
    }

    /// `best_configs(limit=..., exclude_*=..., *_timeout=...)`: the best alive proxies with their
    /// `ProxyConfig`, the excluded one (the primary proxy) left out.
    pub fn best_configs(
        &self,
        limit: i64,
        exclude: &Exclude,
        timeouts: ConfigTimeouts,
    ) -> Result<Vec<(Entry, ProxyConfig)>, ProxyError> {
        let excl = match (&exclude.host, exclude.port) {
            (Some(h), Some(p)) if !h.is_empty() && p != 0 => proxy_address(py_text::strip(h), p),
            _ => String::new(),
        };
        let mut configs = Vec::new();
        for entry in self.ranked_list(limit.saturating_add(5), true)? {
            let address = item(&entry, "address")?.py_str();
            let cfg = match self.config_for(&address, timeouts) {
                Ok(cfg) => cfg,
                Err(e) if e.class == "ValueError" || e.class == "KeyError" => continue,
                Err(e) => return Err(e),
            };
            let same_auth = (exclude.username.is_none() && exclude.password.is_none())
                || (cfg.username.as_str(), cfg.password.as_str())
                    == (
                        exclude.username.as_deref().unwrap_or(""),
                        exclude.password.as_deref().unwrap_or(""),
                    );
            if address == excl && same_auth {
                continue;
            }
            configs.push((entry, cfg));
            if i64::try_from(configs.len()).unwrap_or(i64::MAX) >= limit {
                break;
            }
        }
        Ok(configs)
    }

    /// `config_for(address, ...)`: the entry as an enabled `ProxyConfig` (`KeyError` for an
    /// unknown address).
    pub fn config_for(
        &self,
        address: &str,
        timeouts: ConfigTimeouts,
    ) -> Result<ProxyConfig, ProxyError> {
        let entry = self
            .state()
            .entries
            .get(address)
            .cloned()
            .ok_or_else(|| key_error(address))?;
        let host = match item(&entry, "host")? {
            PyValue::Str(s) => Ok(s.clone()),
            other if !other.truthy() => Ok(String::new()),
            other => Err(other.type_name().to_string()),
        };
        let port = int_of(item(&entry, "port")?)?;
        let credential = |key: &str| match entry.get(key) {
            Some(PyValue::Str(s)) => Some(s.clone()),
            Some(v) if v.truthy() => None,
            _ => Some(String::new()),
        };
        ProxyConfig::new(ProxyFields {
            enabled: Some(true),
            host,
            port: Some(port),
            proxy_type: Ok(str_or(&entry, "protocol", "auto")),
            connect_timeout: TimeoutArg::Number(timeouts.0),
            read_timeout: TimeoutArg::Number(timeouts.1),
            write_timeout: TimeoutArg::Number(timeouts.2),
            username: credential("username"),
            password: credential("password"),
            ..ProxyFields::default()
        })
    }

    /// `status_dict(limit=...)`.
    pub fn status_dict(&self, limit: i64) -> Result<PoolStatus, ProxyError> {
        let (all, last_scan_at, last_scan_error, discovered, scanning) = {
            let s = self.state();
            let all: Vec<Entry> = s.entries.values().cloned().collect();
            (
                all,
                s.last_scan_at.clone(),
                s.last_scan_error.clone(),
                s.last_discovered_count,
                s.scanning,
            )
        };
        let mut top = 0.0;
        for (i, entry) in all.iter().enumerate() {
            let score = score_of(entry)?;
            if i == 0 || score > top {
                top = score;
            }
        }
        let alive = all.iter().filter(|e| truthy(e, "alive")).count();
        let proxies = self.ranked_list(limit, false)?;
        Ok(PoolStatus {
            running: self.running(),
            scanning: scanning || self.import_tasks_live(),
            scan_interval_seconds: self.0.scan_interval,
            last_scan_at,
            last_scan_error,
            last_discovered_count: discovered,
            total_count: all.len() as i64,
            alive_count: alive as i64,
            top_score: top,
            proxies,
        })
    }

    fn import_tasks_live(&self) -> bool {
        lock(&self.0.tasks).import.iter().any(|t| !t.is_finished())
    }

    /// `report_usage(host, port, ok=..., latency_ms=..., protocol=..., error=...)`: the rating
    /// after a real provider request through the proxy; `None` for a proxy not in the pool.
    pub fn report_usage(
        &self,
        host: &str,
        port: i64,
        ok: bool,
        latency_ms: Option<f64>,
        protocol: Option<&str>,
        error: Option<&UsageError>,
    ) -> Result<Option<Entry>, ProxyError> {
        let clean = py_text::strip(host).trim_matches(|c| c == '[' || c == ']');
        let address = proxy_address(clean, port);
        let now = iso((self.0.env.utcnow)());
        let updated = {
            let mut state = self.state();
            let Some(existing) = state.entries.get(&address) else {
                return Ok(None);
            };
            let mut entry = existing.clone();
            if let Some(p) =
                protocol.filter(|p| ["socks5h", "socks5", "socks4", "socks4a", "http"].contains(p))
            {
                entry.insert("protocol".into(), text(pool_protocol(p)));
            }
            if ok {
                entry.insert("alive".into(), PyValue::Bool(true));
                for key in ["ok_count", "dtek_ok_count"] {
                    let n = count(&entry, key)?.saturating_add(1);
                    entry.insert(key.into(), int(n));
                }
                entry.insert("consecutive_failures".into(), int(0));
                entry.insert("last_ok_at".into(), text(&now));
                entry.insert("last_checked_at".into(), text(&now));
                entry.insert("last_error".into(), PyValue::Null);
                if let Some(l) = latency_ms.filter(|l| *l > 0.0) {
                    let value = match entry.get("latency_ms") {
                        Some(prev) if prev.truthy() => round1(0.6 * l + 0.4 * float_of(prev)?),
                        _ => round1(l),
                    };
                    entry.insert("latency_ms".into(), PyValue::Float(value));
                }
            } else {
                for key in ["fail_count", "dtek_fail_count", "consecutive_failures"] {
                    let n = count(&entry, key)?.saturating_add(1);
                    entry.insert(key.into(), int(n));
                }
                if count(&entry, "consecutive_failures")? >= 2 {
                    entry.insert("alive".into(), PyValue::Bool(false));
                }
                entry.insert("last_checked_at".into(), text(&now));
                let message = match error {
                    Some(UsageError::Exception(t)) => safe_proxy_error(t, &entry),
                    Some(UsageError::Text(t)) if !t.is_empty() => safe_proxy_error(t, &entry),
                    _ => "Помилка запиту до постачальника".to_string(),
                };
                entry.insert("last_error".into(), text(message));
            }
            let score = compute_proxy_score(&ScoreArgs {
                alive: truthy(&entry, "alive"),
                latency_ms: latency(entry.get("latency_ms"))?,
                ok_count: num(item(&entry, "ok_count")?)?,
                fail_count: num(item(&entry, "fail_count")?)?,
                dtek_ok_count: num(item(&entry, "dtek_ok_count")?)?,
                dtek_fail_count: num(item(&entry, "dtek_fail_count")?)?,
                consecutive_failures: num(item(&entry, "consecutive_failures")?)?,
                protocol: item(&entry, "protocol")?.py_str(),
                country: Some(str_or(&entry, "country", "")),
            });
            entry.insert("score".into(), PyValue::Float(score));
            state.entries.insert(address, entry.clone());
            entry
        };
        self.persist_entries(std::slice::from_ref(&updated), false)?;
        Ok(Some(public_entry(&updated)))
    }

    /// `asyncio.to_thread(work)` through the environment.
    async fn to_thread<R: Send + 'static>(
        &self,
        name: &'static str,
        work: impl FnOnce() -> R + Send + 'static,
    ) -> Result<R, ProxyError> {
        let slot: Arc<Mutex<Option<R>>> = Arc::default();
        let out = slot.clone();
        (self.0.env.to_thread)(name, Box::new(move || *lock(&out) = Some(work()))).await;
        let result = lock(&slot).take();
        result.ok_or_else(|| ProxyError::new("RuntimeError", "the worker thread did not finish"))
    }

    /// `add_and_check(host, port, protocol, source=..., username=..., password=...)`: a proxy
    /// added by hand, checked at once and rated (`ValueError` for an invalid address).
    pub async fn add_and_check(
        &self,
        host: &str,
        port: &PyValue,
        protocol: Option<&str>,
        source: &str,
        username: Option<&str>,
        password: Option<&str>,
    ) -> Result<Entry, ProxyError> {
        let parsed =
            parse_proxy_candidate(host, port, protocol, source, Some(""), true).map_err(err)?;
        let Some(mut parsed) = parsed else {
            return Err(ProxyError::value("Некоректна адреса або порт проксі"));
        };
        for (key, value) in [("username", username), ("password", password)] {
            if let Some(value) = value {
                parsed.insert(key.into(), text(value));
            }
        }
        let checked = self.verify_candidate(parsed, true).await?;
        let (pool, entries) = (self.clone(), vec![checked.clone()]);
        self.to_thread("_persist_entries", move || {
            pool.persist_entries(&entries, false)
        })
        .await??;
        Ok(public_entry(&checked))
    }

    /// `_store_import(candidates)`: the counts and the addresses to check; the new and changed
    /// entries are written (strictly) before they enter the pool.
    pub fn store_import(
        &self,
        candidates: &[ImportCandidate],
    ) -> Result<(ImportResult, Vec<String>), ProxyError> {
        let mut state = self.state();
        let mut entries: Vec<Entry> = Vec::new();
        let mut recheck = Vec::new();
        let mut seen: HashMap<String, (String, String, String)> = HashMap::new();
        let mut result = ImportResult::default();
        let invalid = |result: &mut ImportResult, line: i64, error: &str| {
            result.invalid += 1;
            result.errors.push((line, error.to_string()));
        };
        for c in candidates {
            let parsed = parse_proxy_candidate(
                &c.host,
                &c.port,
                Some(&c.protocol),
                "manual",
                Some(""),
                true,
            )
            .map_err(err)?;
            let config = parsed.as_ref().map(|p| {
                ProxyConfig::new(ProxyFields {
                    enabled: Some(true),
                    host: Ok(p.get("host").map(PyValue::py_str).unwrap_or_default()),
                    port: p.get("port").and_then(|v| int_of(v).ok()),
                    proxy_type: Ok(p.get("protocol").map(PyValue::py_str).unwrap_or_default()),
                    username: Some(c.username.clone().unwrap_or_default()),
                    password: Some(c.password.clone().unwrap_or_default()),
                    ..ProxyFields::default()
                })
            });
            let (Some(parsed), Some(Ok(cfg))) = (parsed, config) else {
                invalid(
                    &mut result,
                    c.line,
                    "Некоректні параметри проксі або авторизації",
                );
                continue;
            };
            let address = parsed
                .get("address")
                .map(PyValue::py_str)
                .unwrap_or_default();
            let identity = (
                cfg.proxy_type.clone(),
                cfg.username.clone(),
                cfg.password.clone(),
            );
            if let Some(known) = seen.get(&address) {
                if *known == identity {
                    result.duplicates += 1;
                } else {
                    invalid(&mut result, c.line, "Повторна адреса з іншими параметрами");
                }
                continue;
            }
            seen.insert(address.clone(), identity.clone());
            if let Some(previous) = state.entries.get(&address) {
                let same = previous.get("source") == Some(&text("manual"))
                    && (
                        previous
                            .get("protocol")
                            .map(PyValue::py_str)
                            .unwrap_or_default(),
                        str_or(previous, "username", ""),
                        str_or(previous, "password", ""),
                    ) == identity;
                if same {
                    result.duplicates += 1;
                    if !truthy(previous, "last_checked_at") {
                        recheck.push(address);
                    }
                    continue;
                }
                result.updated += 1;
            } else {
                result.added += 1;
            }
            let mut entry = parsed;
            entry.insert("username".into(), text(cfg.username));
            entry.insert("password".into(), text(cfg.password));
            entry.insert("alive".into(), PyValue::Bool(false));
            for key in ["external_ip", "latency_ms"] {
                entry.insert(key.into(), PyValue::Null);
            }
            for key in [
                "ok_count",
                "fail_count",
                "dtek_ok_count",
                "dtek_fail_count",
                "consecutive_failures",
            ] {
                entry.insert(key.into(), int(0));
            }
            entry.insert("score".into(), PyValue::Float(0.0));
            for key in ["last_checked_at", "last_ok_at", "last_error"] {
                entry.insert(key.into(), PyValue::Null);
            }
            entries.push(entry);
        }
        let manual =
            |e: Option<&Entry>| e.is_some_and(|e| e.get("source") == Some(&text("manual")));
        let manual_count = state.entries.values().filter(|e| manual(Some(e))).count();
        let new_manual = entries
            .iter()
            .filter(|e| {
                !manual(
                    state
                        .entries
                        .get(&e.get("address").map(PyValue::py_str).unwrap_or_default()),
                )
            })
            .count();
        if manual_count + new_manual > self.0.max_manual {
            return Err(ProxyError::value(format!(
                "У пулі може бути не більше {} доданих вручну проксі",
                self.0.max_manual
            )));
        }
        self.persist_locked(&state, &entries, true)?;
        let mut addresses = recheck;
        for entry in entries {
            let address = entry
                .get("address")
                .map(PyValue::py_str)
                .unwrap_or_default();
            *state.versions.entry(address.clone()).or_insert(0) += 1;
            state.entries.insert(address.clone(), entry);
            addresses.push(address);
        }
        Ok((result, addresses))
    }

    /// `import_candidates(candidates)`: stored at once, checked in the background; the counts
    /// with `checking`.
    pub async fn import_candidates(
        &self,
        candidates: Vec<ImportCandidate>,
    ) -> Result<Entry, ProxyError> {
        let pool = self.clone();
        let (result, addresses) = self
            .to_thread("_store_import", move || pool.store_import(&candidates))
            .await??;
        self.state().pending.extend(addresses);
        self.resume_import_checks()?;
        let checking = !self.state().pending.is_empty() || !lock(&self.0.tasks).import.is_empty();
        let mut out = result.to_py();
        out.insert("checking".into(), PyValue::Bool(checking));
        Ok(out)
    }

    /// `resume_import_checks()`: the background check of queued manual entries, unless one runs.
    pub fn resume_import_checks(&self) -> Result<(), ProxyError> {
        let mut tasks = lock(&self.0.tasks);
        tasks.import.retain(|t| !t.is_finished());
        if self.state().pending.is_empty() || !tasks.import.is_empty() {
            return Ok(());
        }
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|_| ProxyError::new("RuntimeError", "no running event loop"))?;
        let pool = self.clone();
        tasks
            .import
            .push(handle.spawn(async move { pool.check_imported().await }));
        Ok(())
    }

    fn stopping(&self) -> bool {
        *self.0.stopping.borrow()
    }

    async fn check_imported(&self) {
        loop {
            let candidates = {
                let mut state = self.state();
                if state.pending.is_empty() || self.stopping() {
                    return;
                }
                let addresses: Vec<String> = state
                    .pending
                    .iter()
                    .take(POOL_CHECK_CONCURRENCY)
                    .cloned()
                    .collect();
                for a in &addresses {
                    state.pending.remove(a);
                }
                addresses
                    .iter()
                    .filter_map(|a| state.entries.get(a).cloned())
                    .collect::<Vec<_>>()
            };
            let checks = candidates
                .into_iter()
                .map(|c| self.verify_candidate(c, false));
            let checked: Vec<Entry> = futures_util::future::join_all(checks)
                .await
                .into_iter()
                .filter_map(Result::ok)
                .collect();
            let pool = self.clone();
            let saved = self
                .to_thread("_persist_entries", move || {
                    pool.persist_entries(&checked, false)
                })
                .await;
            if !matches!(saved, Ok(Ok(()))) {
                self.log(
                    "WARNING",
                    "Фонову перевірку доданих проксі не завершено".into(),
                );
                return;
            }
        }
    }

    /// `remove(address)`: whether the proxy was in the pool; its row is deleted unless it was
    /// added again meanwhile.
    pub async fn remove(&self, address: &str) -> Result<bool, ProxyError> {
        let clean = py_text::strip(address).to_string();
        let existed = {
            let mut state = self.state();
            let existed = state.entries.shift_remove(&clean).is_some();
            *state.versions.entry(clean.clone()).or_insert(0) += 1;
            state.pending.remove(&clean);
            existed
        };
        if existed {
            let pool = self.clone();
            self.to_thread("_delete_from_db", move || pool.delete_from_db(&clean))
                .await?;
        }
        Ok(existed)
    }

    /// `_fetch_source_text(url)`: the scripted fetcher, or a direct streamed GET (12 s,
    /// redirects followed, `User-Agent: dtek-data-api/2.0`, certifi roots without the
    /// environment's): the status checked first, then the decoded body read in 64 KiB pieces
    /// until 2 MiB (the connection dropped there), decoded as UTF-8 with replacement.
    pub async fn fetch_source_text(&self, url: &str) -> Result<String, ProxyError> {
        if let Some(fetcher) = &self.0.fetcher {
            return fetcher(url.to_string()).await;
        }
        const MAX_BYTES: usize = 2 * 1024 * 1024;
        let context = http_client_rs::port::api::prepare_ssl_context_on(
            &self.0.env.blocking,
            http_client_rs::port::api::VerifyArg::Bool(true),
            None,
            false,
            Arc::new(|name: &str| std::env::var(name).ok()),
        )
        .await
        .map_err(err)?;
        let transport = Arc::new(DirectTransport::new(http_client_rs::port::api::verify_of(
            &context,
        )));
        let headers = [("User-Agent".to_string(), "dtek-data-api/2.0".to_string())];
        let timeout = Some(12.0);
        let timeouts = Timeouts {
            connect: timeout,
            read: timeout,
            write: timeout,
            pool: timeout,
        };
        let client = ProxyClient::new(transport.clone(), Some(&headers), timeouts, true);
        let outcome = async {
            let mut response = client.stream("GET", url, None, None).await?;
            response.raise_for_status()?;
            let mut chunks = Vec::new();
            while let Some(chunk) = response.next_bytes(Some(65536)).await? {
                chunks.extend(chunk);
                if chunks.len() >= MAX_BYTES {
                    break;
                }
            }
            chunks.truncate(MAX_BYTES);
            Ok(String::from_utf8_lossy(&chunks).into_owned())
        }
        .await;
        proxy_rs::port::api::Transport::close(&*transport);
        outcome
    }

    /// `discover_candidates()`: every public list at once, each address once.
    pub async fn discover_candidates(&self) -> Vec<Entry> {
        let fetches = DISCOVERY_SOURCES
            .iter()
            .map(|&(name, fmt, url)| async move {
                let outcome = match self.fetch_source_text(url).await {
                    Ok(text) => parse_discovery_payload(name, fmt, &text).map_err(err),
                    Err(e) => Err(e),
                };
                outcome.unwrap_or_else(|e| {
                    self.log(
                        "DEBUG",
                        format!("Джерело списку проксі {name} недоступне: {}", e.message),
                    );
                    Vec::new()
                })
            });
        let mut discovered: IndexMap<String, Entry> = IndexMap::new();
        for batch in futures_util::future::join_all(fetches).await {
            for item in batch {
                let address = item.get("address").map(PyValue::py_str).unwrap_or_default();
                discovered.entry(address).or_insert(item);
            }
        }
        self.state().last_discovered_count = discovered.len() as i64;
        discovered.into_values().collect()
    }

    fn health_check(
        &self,
        cfg: ProxyConfig,
    ) -> BoxFuture<'static, Result<HealthCheck, ProxyError>> {
        match &self.0.health {
            Some(checker) => checker(cfg),
            None => Box::pin(async move {
                let options = HealthOptions {
                    retries: 0,
                    ..HealthOptions::default()
                };
                let result = check_proxy_health(&cfg, options, &Hooks::default()).await?;
                Ok(HealthCheck::from(&result))
            }),
        }
    }

    /// `_verify_candidate(candidate, allow_update=...)`: a health check merged into the entry's
    /// current counters; a result is dropped when the entry was changed or removed meanwhile.
    pub async fn verify_candidate(
        &self,
        candidate: Entry,
        allow_update: bool,
    ) -> Result<Entry, ProxyError> {
        let address = item(&candidate, "address")?.py_str();
        let (candidate, prev, version) = {
            let state = self.state();
            let prev = state.entries.get(&address).cloned().unwrap_or_default();
            let version = state.versions.get(&address).copied().unwrap_or(0);
            match () {
                _ if allow_update => (candidate, prev, version),
                _ if !prev.is_empty() => (prev.clone(), prev, version),
                _ if version != 0 => return Ok(bare(&address)),
                _ => (candidate, prev, version),
            }
        };
        let proto = match candidate.get("protocol") {
            Some(p) if p.truthy() => p.py_str(),
            _ => str_or(&prev, "protocol", "auto"),
        };
        let credential = |key: &str| {
            let value = candidate.get(key).or(prev.get(key));
            match value {
                Some(PyValue::Str(s)) => Some(s.clone()),
                Some(v) if v.truthy() => None,
                _ => Some(String::new()),
            }
        };
        let host = match item(&candidate, "host")? {
            PyValue::Str(s) => Ok(s.clone()),
            other if !other.truthy() => Ok(String::new()),
            other => Err(other.type_name().to_string()),
        };
        let cfg = ProxyConfig::new(ProxyFields {
            enabled: Some(true),
            host,
            port: Some(int_of(item(&candidate, "port")?)?),
            proxy_type: Ok(normalize_proxy_type(&proto)?),
            connect_timeout: TimeoutArg::Number(POOL_CONNECT_TIMEOUT),
            read_timeout: TimeoutArg::Number(POOL_READ_TIMEOUT),
            write_timeout: TimeoutArg::Number(POOL_READ_TIMEOUT),
            username: credential("username"),
            password: credential("password"),
            ..ProxyFields::default()
        })?;
        let is_manual = candidate.get("source") == Some(&text("manual"))
            || prev.get("source") == Some(&text("manual"));
        let mut check_cfg = cfg.clone();
        let check = if self.0.fetcher.is_none() && !is_manual {
            let port_u16 = u16::try_from(cfg.port).unwrap_or(80);
            match proxy_rs::port::api::resolve_public_proxy_host(&cfg.host, port_u16).await {
                Ok(pinned_ip) => {
                    check_cfg.host = pinned_ip;
                    self.health_check(check_cfg)
                        .await
                        .unwrap_or_else(|_| HealthCheck {
                            ok: false,
                            protocol: Some(cfg.proxy_type.clone()),
                            latency_ms: PyValue::Null,
                            external_ip: PyValue::Null,
                            error: Some("Не вдалося перевірити проксі".into()),
                        })
                }
                Err(_) => HealthCheck {
                    ok: false,
                    protocol: Some(cfg.proxy_type.clone()),
                    latency_ms: PyValue::Null,
                    external_ip: PyValue::Null,
                    error: Some("Не вдалося перевірити проксі".into()),
                },
            }
        } else {
            self.health_check(check_cfg)
                .await
                .unwrap_or_else(|_| HealthCheck {
                    ok: false,
                    protocol: Some(cfg.proxy_type.clone()),
                    latency_ms: PyValue::Null,
                    external_ip: PyValue::Null,
                    error: Some("Не вдалося перевірити проксі".into()),
                })
        };
        let mut state = self.state();
        if state.versions.get(&address).copied().unwrap_or(0) != version {
            return Ok(state
                .entries
                .get(&address)
                .cloned()
                .unwrap_or_else(|| bare(&address)));
        }
        let prev = state.entries.get(&address).cloned().unwrap_or_default();
        let now = iso((self.0.env.utcnow)());
        let ok = check.ok;
        let used = check
            .protocol
            .clone()
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| cfg.proxy_type.clone());
        let used = pool_protocol(&used);
        let ok_count = count(&prev, "ok_count")? + i64::from(ok);
        let fail_count = count(&prev, "fail_count")? + i64::from(!ok);
        let dtek_ok = count(&prev, "dtek_ok_count")?;
        let dtek_fail = count(&prev, "dtek_fail_count")?;
        let failures = if ok {
            0
        } else {
            count(&prev, "consecutive_failures")? + 1
        };
        let mut latency_ms = if ok {
            check.latency_ms.clone()
        } else {
            prev.get("latency_ms").cloned().unwrap_or(PyValue::Null)
        };
        if ok && truthy(&prev, "latency_ms") && latency_ms.truthy() {
            let prev_latency = float_of(item(&prev, "latency_ms")?)?;
            latency_ms = PyValue::Float(round1(0.6 * float_of(&latency_ms)? + 0.4 * prev_latency));
        }
        let country = candidate
            .get("country")
            .or(prev.get("country"))
            .cloned()
            .unwrap_or_else(|| text(""));
        let score = compute_proxy_score(&ScoreArgs {
            alive: ok,
            latency_ms: latency(Some(&latency_ms))?,
            ok_count: Num::Int(i128::from(ok_count)),
            fail_count: Num::Int(i128::from(fail_count)),
            dtek_ok_count: Num::Int(i128::from(dtek_ok)),
            dtek_fail_count: Num::Int(i128::from(dtek_fail)),
            consecutive_failures: Num::Int(i128::from(failures)),
            protocol: used.to_string(),
            country: country.truthy().then(|| country.py_str()),
        });
        let prev_manual = prev.get("source") == Some(&text("manual"));
        let source = if prev_manual {
            text("manual")
        } else {
            [candidate.get("source"), prev.get("source")]
                .into_iter()
                .flatten()
                .find(|v| v.truthy())
                .cloned()
                .unwrap_or_else(|| text("discovered"))
        };
        let external_ip = [Some(&check.external_ip), prev.get("external_ip")]
            .into_iter()
            .flatten()
            .find(|v| v.truthy())
            .cloned()
            .unwrap_or_else(|| prev.get("external_ip").cloned().unwrap_or(PyValue::Null));
        let error = check
            .error
            .clone()
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| "Недоступний".into());
        let entry: Entry = IndexMap::from([
            ("address".into(), text(&address)),
            ("host".into(), item(&candidate, "host")?.clone()),
            ("port".into(), int(int_of(item(&candidate, "port")?)?)),
            ("protocol".into(), text(used)),
            ("source".into(), source.clone()),
            ("country".into(), country),
            ("username".into(), text(&cfg.username)),
            ("password".into(), text(&cfg.password)),
            ("external_ip".into(), external_ip),
            ("alive".into(), PyValue::Bool(ok)),
            ("latency_ms".into(), latency_ms),
            ("ok_count".into(), int(ok_count)),
            ("fail_count".into(), int(fail_count)),
            ("dtek_ok_count".into(), int(dtek_ok)),
            ("dtek_fail_count".into(), int(dtek_fail)),
            ("consecutive_failures".into(), int(failures)),
            ("score".into(), PyValue::Float(score)),
            ("last_checked_at".into(), text(&now)),
            (
                "last_ok_at".into(),
                if ok {
                    text(&now)
                } else {
                    prev.get("last_ok_at").cloned().unwrap_or(PyValue::Null)
                },
            ),
            (
                "last_error".into(),
                if ok {
                    PyValue::Null
                } else {
                    text(cfg.redact_text(&error))
                },
            ),
        ]);
        if source == text("manual") && !prev_manual {
            let manual = state
                .entries
                .values()
                .filter(|e| e.get("source") == Some(&text("manual")))
                .count();
            if manual >= self.0.max_manual {
                return Err(ProxyError::value(format!(
                    "У пулі може бути не більше {} доданих вручну проксі",
                    self.0.max_manual
                )));
            }
        }
        let same_auth = (str_or(&prev, "username", ""), str_or(&prev, "password", ""))
            == (cfg.username.clone(), cfg.password.clone());
        if allow_update || !same_auth {
            state.versions.insert(address.clone(), version + 1);
        }
        state.entries.insert(address, entry.clone());
        Ok(entry)
    }

    /// `scan_once(max_candidates=...)`: discovery, checks of the best known and the new
    /// candidates (six at a time), pruning to the best `max_stored` discovered entries, the
    /// provider-log entry; the status, or the error after it was logged.
    pub async fn scan_once(&self, max_candidates: i64) -> Result<PoolStatus, ProxyError> {
        let _scan = self.0.scan_lock.lock().await;
        struct Scanning<'a>(&'a UkrainianProxyPool);
        impl Drop for Scanning<'_> {
            fn drop(&mut self) {
                self.0.state().scanning = false;
            }
        }
        self.state().scanning = true;
        let _guard = Scanning(self);
        let started = (self.0.env.perf_counter)();
        let request = ProviderRequest {
            source_id: "proxy".into(),
            operation: "proxy_pool_scan".into(),
            transport: "http".into(),
            channel: "proxy".into(),
            target: "Публічні списки UA-проксі".into(),
            ..ProviderRequest::default()
        };
        match self.scan(max_candidates, started, &request).await {
            Ok(status) => Ok(status),
            Err(e) => {
                self.state().last_scan_error = Some(e.message.clone());
                (self.0.env.record)(ProviderRequest {
                    status: "error".into(),
                    duration_ms: Some(((self.0.env.perf_counter)() - started) * 1000.0),
                    reason: Some("Помилка оновлення пулу українських проксі".into()),
                    error: Some(e.to_request_error()),
                    ..request
                });
                Err(e)
            }
        }
    }

    async fn scan(
        &self,
        max_candidates: i64,
        started: f64,
        request: &ProviderRequest,
    ) -> Result<PoolStatus, ProxyError> {
        let discovered = self.discover_candidates().await;
        let mut existing: Vec<Entry> = self.state().entries.values().cloned().collect();
        rank_alive_score(&mut existing)?;
        let head = usize::try_from(max_candidates.div_euclid(2).max(4)).unwrap_or(usize::MAX);
        let mut queue: Vec<Entry> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for entry in existing
            .into_iter()
            .take(head)
            .chain(discovered.iter().cloned())
        {
            let address = item(&entry, "address")?.py_str();
            if seen.insert(address) {
                queue.push(entry);
            }
            if i64::try_from(queue.len()).unwrap_or(i64::MAX) >= max_candidates {
                break;
            }
        }
        let permits = tokio::sync::Semaphore::new(POOL_CHECK_CONCURRENCY);
        let checks = queue.iter().map(|c| async {
            let _permit = permits.acquire().await;
            self.verify_candidate(c.clone(), false).await
        });
        let valid: Vec<Entry> = futures_util::future::join_all(checks)
            .await
            .into_iter()
            .filter_map(Result::ok)
            .collect();
        let evicted: Vec<String> = {
            let mut state = self.state();
            if state.entries.len() > self.0.max_stored {
                let manual = |e: &Entry| e.get("source") == Some(&text("manual"));
                let mut kept: Vec<Entry> = state
                    .entries
                    .values()
                    .filter(|e| manual(e))
                    .cloned()
                    .collect();
                let mut ordered: Vec<Entry> = state
                    .entries
                    .values()
                    .filter(|e| !manual(e))
                    .cloned()
                    .collect();
                rank_alive_score(&mut ordered)?;
                kept.extend(ordered.into_iter().take(self.0.max_stored));
                let mut entries = IndexMap::new();
                for e in kept {
                    entries.insert(item(&e, "address")?.py_str(), e);
                }
                let removed: Vec<String> = state
                    .entries
                    .keys()
                    .filter(|k| !entries.contains_key(*k))
                    .cloned()
                    .collect();
                state
                    .versions
                    .retain(|addr, _| entries.contains_key(addr));
                state.entries = entries;
                removed
            } else {
                Vec::new()
            }
        };
        let (pool, checked) = (self.clone(), valid.clone());
        self.to_thread("_persist_entries", move || {
            let res = pool.persist_entries(&checked, false);
            for address in &evicted {
                pool.delete_from_db(address);
            }
            res
        })
        .await??;
        let alive = {
            let mut state = self.state();
            state.last_scan_at = Some(iso((self.0.env.utcnow)()));
            state.last_scan_error = None;
            state
                .entries
                .values()
                .filter(|e| truthy(e, "alive"))
                .count()
        };
        (self.0.env.record)(ProviderRequest {
            attempt: Some(format!("{} перевірено", valid.len())),
            status: if alive > 0 || queue.is_empty() {
                "ok"
            } else {
                "retry"
            }
            .into(),
            duration_ms: Some(((self.0.env.perf_counter)() - started) * 1000.0),
            reason: Some(format!(
                "Знайдено кандидатів: {}, перевірено: {}, активних у пулі: {}",
                discovered.len(),
                valid.len(),
                alive_count_text(alive as i64)
            )),
            ..request.clone()
        });
        self.status_dict(50)
    }

    /// `running`: the background loop is alive.
    pub fn running(&self) -> bool {
        lock(&self.0.tasks)
            .main
            .as_ref()
            .is_some_and(|t| !t.is_finished())
    }

    /// `start()`: the background loop (a first scan after 10 s, then every `scan_interval`).
    pub fn start(&self) -> Result<(), ProxyError> {
        if self.running() {
            return Ok(());
        }
        self.0.stopping.send_replace(false);
        self.resume_import_checks()?;
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|_| ProxyError::new("RuntimeError", "no running event loop"))?;
        let pool = self.clone();
        lock(&self.0.tasks).main = Some(handle.spawn(async move { pool.run_loop().await }));
        self.log(
            "INFO",
            format!(
                "Фоновий сервіс пошуку українських проксі запущено (інтервал {:.0} с)",
                self.0.scan_interval
            ),
        );
        Ok(())
    }

    /// `stop()`: the queued checks dropped, the background work cancelled and awaited.
    pub async fn stop(&self) {
        self.0.stopping.send_replace(true);
        self.state().pending.clear();
        let tasks: Vec<_> = std::mem::take(&mut lock(&self.0.tasks).import);
        for task in &tasks {
            task.abort();
        }
        for task in tasks {
            let _ = task.await;
        }
        let main = lock(&self.0.tasks).main.take();
        if let Some(task) = main {
            task.abort();
            let _ = task.await;
        }
    }

    /// `asyncio.wait_for(self._stopping.wait(), timeout=...)`: whether the pool was stopped.
    async fn stopped_within(&self, timeout: f64) -> bool {
        let mut stopping = self.0.stopping.subscribe();
        let stopped = stopping.wait_for(|stop| *stop);
        tokio::select! {
            biased;
            _ = stopped => true,
            () = (self.0.env.sleep)(timeout) => false,
        }
    }

    async fn run_loop(&self) {
        if self.stopped_within(10.0).await {
            return;
        }
        while !self.stopping() {
            if let Err(e) = self
                .scan_once(super::candidates::POOL_MAX_CANDIDATES_PER_SCAN)
                .await
            {
                self.log(
                    "WARNING",
                    format!(
                        "Фонове оновлення пулу українських проксі не вдалося: {}",
                        e.message
                    ),
                );
            }
            self.stopped_within(self.0.scan_interval).await;
        }
    }

    /// The addresses queued for a background check (sorted).
    pub fn pending_checks(&self) -> Vec<String> {
        self.state().pending.iter().cloned().collect()
    }

    /// `scanning` (the attribute: a scan runs).
    pub fn scanning(&self) -> bool {
        self.state().scanning
    }

    /// A copy of the entry the pool holds for `address`.
    pub fn entry(&self, address: &str) -> Option<Entry> {
        self.state().entries.get(address).cloned()
    }
}

/// `alive_count_text(count)`.
pub fn alive_count_text(count: i64) -> String {
    count.to_string()
}

/// A `PyError` class name for a class only known at run time (the classes the pool raises).
fn class_static(class: &str) -> &'static str {
    const CLASSES: [&str; 8] = [
        "ValueError",
        "TypeError",
        "KeyError",
        "OverflowError",
        "ProgrammingError",
        "RuntimeError",
        "OperationalError",
        "IntegrityError",
    ];
    CLASSES
        .iter()
        .copied()
        .find(|c| *c == class)
        .unwrap_or("Exception")
}

static ACTIVE: Mutex<Option<UkrainianProxyPool>> = Mutex::new(None);

/// `get_active_proxy_pool()`: the pool the source service shares with the fetchers (a pool
/// without a database until one is set).
pub fn get_active_proxy_pool() -> UkrainianProxyPool {
    lock(&ACTIVE)
        .get_or_insert_with(|| UkrainianProxyPool::build(None, PoolOptions::default()))
        .clone()
}

/// `set_active_proxy_pool(pool)`.
pub fn set_active_proxy_pool(pool: UkrainianProxyPool) {
    *lock(&ACTIVE) = Some(pool);
}

/// Where the pool the source service shares with the fetchers is kept: the process global of
/// [`get_active_proxy_pool`] and [`set_active_proxy_pool`] (the default, the original's module
/// attribute), or a slot of the application state that rust/app's core mode passes in.
#[derive(Clone, Default)]
pub struct ActivePool(Option<Arc<Mutex<Option<UkrainianProxyPool>>>>);

impl ActivePool {
    /// A slot of the caller's state, apart from the process global (empty until `set`).
    pub fn state() -> Self {
        ActivePool(Some(Arc::default()))
    }

    /// Whether this is the process global.
    pub fn is_global(&self) -> bool {
        self.0.is_none()
    }

    /// `get_active_proxy_pool()`: a pool without a database until one is set.
    pub fn get(&self) -> UkrainianProxyPool {
        let Some(slot) = &self.0 else {
            return get_active_proxy_pool();
        };
        let mut slot = lock(slot);
        slot.get_or_insert_with(|| UkrainianProxyPool::build(None, PoolOptions::default()))
            .clone()
    }

    /// `set_active_proxy_pool(pool)`.
    pub fn set(&self, pool: UkrainianProxyPool) {
        match &self.0 {
            None => set_active_proxy_pool(pool),
            Some(slot) => *lock(slot) = Some(pool),
        }
    }
}
