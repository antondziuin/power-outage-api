//! The Rust API of `app/poller.py`: [`Poller`], the per-source poll loop, as an async state
//! machine over the [`PollDb`] (storage), [`PollEnv`] (clocks, randomness, sleeping, the provider
//! request log and the `dtek.poller` log), fetchers-rs's [`Fetcher`] and adapters-rs's
//! [`ProviderAdapter`] traits. Blocking storage calls run on tokio's blocking pool, as the
//! original runs them with `asyncio.to_thread` (a dropped call still finishes there).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use adapters_rs::port::api::{DtekAdapter, ProviderAdapter};
use config_rs::port::api::Settings;
use db_rs::port::api::{Database, PollEnd, SaveResult, SnapshotData, SnapshotRow};
use fetchers_rs::port::api::{
    BoxFuture, BrowserEnv, Browsers, CLOSE_TIMEOUT, FetchEnv, FetchResult, Fetcher, ProxyError,
    deadline, fetch_error, format_0f,
};
use indexmap::IndexMap;
use logs_rs::port::api::ProviderRequest;
use py_value::{PyError, PyValue};
use rusqlite::OptionalExtension;
use rusqlite::types::Value as SqlValue;
use scraper_rs::port::api::Snapshot;
use tokio::sync::watch;

/// The first retry delay after a failed poll (doubled on each failure in a row).
pub const RETRY_BACKOFF_START: f64 = 15.0;
/// A metric below this share of the accepted snapshot's is a suspicious drop.
pub const SUSPICIOUS_RATIO: f64 = 0.5;
/// How many polls in a row must show the same drop before it is saved.
pub const SUSPICIOUS_CONFIRMATIONS: i64 = 3;
/// The `ValueError` of a phase outside `[0, 1)`.
pub const PHASE_ERROR: &str = "phase має бути в межах [0, 1)";
/// `_stored_metrics`: the last snapshot a direct (not fallback) poll accepted.
pub const LAST_DIRECT_SNAPSHOT: &str =
    "SELECT s.* FROM poll_runs r JOIN snapshots s ON s.id=r.snapshot_id
                        WHERE r.source_id=? AND s.source_id=? AND r.ok=1 AND r.error IS NULL
                        ORDER BY r.id DESC LIMIT 1";

type Dict = IndexMap<String, PyValue>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An exception of the original as the poller carries it (class, `str(exc)`, `error_code`).
fn from_py(e: PyError) -> ProxyError {
    ProxyError::new(e.class, e.message)
}

/// `min(a, b)` of floats: `a` unless `b < a`.
fn pymin(a: f64, b: f64) -> f64 {
    if b < a { b } else { a }
}

/// `x % m` of Python floats (the sign of `m`).
pub fn py_mod(x: f64, m: f64) -> f64 {
    let r = x % m;
    let flip = r != 0.0 && (m < 0.0) != (r < 0.0);
    let r = if flip { r + m } else { r };
    if r == 0.0 { 0.0_f64.copysign(m) } else { r }
}

/// `f"{value:g}"`.
pub fn format_g(value: f64) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf" } else { "-inf" }.into();
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0" } else { "0" }.into();
    }
    let scientific = format!("{value:.5e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let trim = |t: &str| t.trim_end_matches('0').trim_end_matches('.').to_string();
    if (-4..6).contains(&exponent) {
        let decimals = usize::try_from(5 - exponent).unwrap_or(0);
        trim(&format!("{value:.decimals$}"))
    } else {
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trim(mantissa), exponent.abs())
    }
}

/// `at + timedelta(seconds=seconds)`: the microseconds as CPython's `delta_new` rounds them
/// (`seconds * 1e6` split by `modf`, the fraction rounded half to even on the whole total);
/// `OverflowError` past the datetime range.
pub fn add_seconds(at: jiff::Timestamp, seconds: f64) -> Result<jiff::Timestamp, PyError> {
    let product = seconds * 1e6;
    let (int_part, leftover) = (product.trunc(), product - product.trunc());
    let mut whole_us = leftover.round();
    if (whole_us - leftover).abs() == 0.5 {
        let x_is_odd = if int_part % 2.0 != 0.0 { 1.0 } else { 0.0 };
        whole_us = 2.0 * ((leftover + x_is_odd) * 0.5).round() - x_is_odd;
    }
    let micros = int_part + whole_us;
    let overflow = || PyError::new("OverflowError", "date value out of range");
    if !micros.is_finite() || micros.abs() >= 1e18 {
        return Err(overflow());
    }
    let span = jiff::SignedDuration::from_micros(micros as i64);
    let out = at.checked_add(span).map_err(|_| overflow())?;
    let year = out.to_zoned(jiff::tz::TimeZone::UTC).year();
    if !(1..=9999).contains(&year) {
        return Err(overflow());
    }
    Ok(out)
}

/// The volume of a snapshot: schedule groups, groups of the fact schedule, streets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Metrics {
    pub groups: i64,
    pub fact_groups: i64,
    pub streets: i64,
}

impl Metrics {
    /// The dict `snapshot_metrics` returns, in its key order.
    pub fn items(&self) -> [(&'static str, i64); 3] {
        [
            ("groups", self.groups),
            ("fact_groups", self.fact_groups),
            ("streets", self.streets),
        ]
    }
}

/// `len(value)`.
fn py_len(value: &PyValue) -> Result<i64, PyError> {
    let n = match value {
        PyValue::Str(s) => s.chars().count(),
        PyValue::List(items) => items.len(),
        PyValue::Dict(map) => map.len(),
        other => {
            let message = format!("object of type '{}' has no len()", other.type_name());
            return Err(PyError::new("TypeError", message));
        }
    };
    Ok(i64::try_from(n).unwrap_or(i64::MAX))
}

/// `snapshot_metrics` once `fact.get("data")` and `preset.get("data")` are read.
fn metrics(
    fact_data: Option<&PyValue>,
    preset_data: Option<&PyValue>,
    streets: impl FnOnce() -> Result<i64, PyError>,
) -> Result<Metrics, PyError> {
    let days = py_ops::or_dict(fact_data, "values")?;
    let groups = match preset_data {
        Some(data) if data.truthy() => py_len(data)?,
        _ => 0,
    };
    let fact_groups = (days.values())
        .filter_map(|groups| match groups {
            PyValue::Dict(map) => Some(i64::try_from(map.len()).unwrap_or(i64::MAX)),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    Ok(Metrics {
        groups,
        fact_groups,
        streets: streets()?,
    })
}

/// `snapshot_metrics(preset, fact, streets)` of any values, with the original's errors.
pub fn snapshot_metrics(
    preset: &PyValue,
    fact: &PyValue,
    streets: &PyValue,
) -> Result<Metrics, PyError> {
    let fact_data = py_ops::get(fact, "data")?;
    // `(fact.get("data") or {}).values()` runs before `preset.get`.
    py_ops::or_dict(fact_data, "values")?;
    metrics(fact_data, py_ops::get(preset, "data")?, || py_len(streets))
}

/// `snapshot_metrics(snapshot.preset, snapshot.fact, snapshot.streets)`.
pub fn metrics_of(snapshot: &Snapshot) -> Result<Metrics, PyError> {
    let streets = i64::try_from(snapshot.streets.len()).unwrap_or(i64::MAX);
    metrics(
        snapshot.fact.get("data"),
        snapshot.preset.get("data"),
        || Ok(streets),
    )
}

/// A stored column value as Python's `sqlite3` returns it.
fn py_of_sql(value: &SqlValue) -> PyValue {
    match value {
        SqlValue::Null => PyValue::Null,
        SqlValue::Integer(i) => PyValue::Int(py_value::PyInt::Small(*i)),
        SqlValue::Real(x) => PyValue::Float(*x),
        SqlValue::Text(t) => PyValue::Str(t.clone()),
        // Not written by the original (a `bytes` value); read as text.
        SqlValue::Blob(b) => PyValue::Str(String::from_utf8_lossy(b).into_owned()),
    }
}

/// `snapshot_data(row)` as the dict the original builds.
pub fn data_dict(data: SnapshotData) -> Dict {
    let streets = data.streets.into_iter().map(PyValue::Str).collect();
    IndexMap::from([
        ("streets".to_string(), PyValue::List(streets)),
        ("preset".to_string(), PyValue::Dict(data.preset)),
        ("fact".to_string(), data.fact),
        ("messages".to_string(), data.messages),
        ("flags".to_string(), data.flags),
    ])
}

/// The storage a poller uses: db.py's `Database` of its source ([`Database`] implements it).
pub trait PollDb: Send + Sync + 'static {
    fn source_id(&self) -> &str;
    fn record_poll_start(&self) -> Result<i64, PyError>;
    fn record_poll_end(&self, run_id: i64, end: &PollEnd<'_>) -> Result<(), PyError>;
    fn latest_snapshot(&self) -> Result<Option<SnapshotRow>, PyError>;
    /// `snapshot_data(row, current_catalog=True)`.
    fn snapshot_data(&self, row: &SnapshotRow) -> Result<SnapshotData, PyError>;
    /// `save_snapshot(snapshot, raw_html=..., update_catalog=...)`; `None` is what a fallback
    /// that returned `None` hands over.
    fn save_snapshot(
        &self,
        snapshot: Option<&Snapshot>,
        raw_html: Option<&str>,
        update_catalog: bool,
    ) -> Result<SaveResult, PyError>;
    /// The [`LAST_DIRECT_SNAPSHOT`] row (`with db.read() as conn: conn.execute(...)`).
    fn last_direct_snapshot(&self) -> Result<Option<SnapshotRow>, PyError>;
}

/// A `SnapshotRow` read by column name.
macro_rules! snapshot_row {
    ($row:ident: $($field:ident)*) => {
        Ok(SnapshotRow { $($field: $row.get(stringify!($field))?),* })
    };
}

fn snapshot_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SnapshotRow> {
    snapshot_row!(row: id source_id fetched_at content_hash changed source_update today_ts
        today_date streets_json preset_json fact_json messages_json flags_json week_day_index
        raw_html catalog_version_id)
}

impl PollDb for Database {
    fn source_id(&self) -> &str {
        &self.source_id
    }
    fn record_poll_start(&self) -> Result<i64, PyError> {
        Database::record_poll_start(self)
    }
    fn record_poll_end(&self, run_id: i64, end: &PollEnd<'_>) -> Result<(), PyError> {
        Database::record_poll_end(self, run_id, end)
    }
    fn latest_snapshot(&self) -> Result<Option<SnapshotRow>, PyError> {
        Database::latest_snapshot(self)
    }
    fn snapshot_data(&self, row: &SnapshotRow) -> Result<SnapshotData, PyError> {
        Database::snapshot_data(self, row, true)
    }
    fn save_snapshot(
        &self,
        snapshot: Option<&Snapshot>,
        raw_html: Option<&str>,
        update_catalog: bool,
    ) -> Result<SaveResult, PyError> {
        match snapshot {
            Some(snapshot) => Database::save_snapshot(self, snapshot, raw_html, update_catalog),
            None => {
                let name = if update_catalog { "streets" } else { "content" };
                Err(py_ops::no_attribute(&PyValue::Null, name))
            }
        }
    }
    fn last_direct_snapshot(&self) -> Result<Option<SnapshotRow>, PyError> {
        let ids = [&self.source_id, &self.source_id];
        self.read(|conn| {
            let row = conn.query_row(LAST_DIRECT_SNAPSHOT, ids, snapshot_row);
            row.optional().map_err(db_rs::port::api::sqlite_error)
        })
    }
}

/// The poller's clocks, randomness, sleeping and logs. [`SystemEnv`] is the process's.
pub trait PollEnv: Send + Sync + 'static {
    /// `time.perf_counter()`.
    fn perf_counter(&self) -> f64;
    /// `time.time()`.
    fn time(&self) -> f64;
    /// `utcnow()` (also the parsers' `datetime.now(timezone.utc)`).
    fn utcnow(&self) -> jiff::Timestamp;
    /// `random.random()`.
    fn random(&self) -> f64;
    /// `asyncio.sleep(seconds)`.
    fn sleep(&self, seconds: f64) -> BoxFuture<'static, ()>;
    /// Where `asyncio.to_thread` runs the database work: `spawn_blocking` by default; rust/app's
    /// core mode gives its tracked pool (routes plan 3.8).
    fn blocking(&self) -> blocking_pool::BlockingPool {
        blocking_pool::BlockingPool::default()
    }
    /// `record_provider_request(**request)`.
    fn record(&self, request: ProviderRequest);
    /// A line of the `dtek.poller` logger (`"DEBUG"`, `"INFO"`, `"WARNING"`, `"ERROR"`).
    fn log(&self, level: &'static str, message: String);
    /// `CLOSE_TIMEOUT`: how long a hung fetcher's session may take to close.
    fn close_timeout(&self) -> f64 {
        CLOSE_TIMEOUT
    }
}

/// The process's clocks, `rand`-free randomness from the OS, tokio's sleep, logs-rs's provider
/// log and the `log` crate (target `dtek.poller`).
pub struct SystemEnv {
    start: Instant,
}

impl Default for SystemEnv {
    fn default() -> Self {
        SystemEnv {
            start: Instant::now(),
        }
    }
}

impl PollEnv for SystemEnv {
    fn perf_counter(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }
    fn time(&self) -> f64 {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        now.map_or(0.0, |d| d.as_secs_f64())
    }
    fn utcnow(&self) -> jiff::Timestamp {
        jiff::Timestamp::now()
    }
    fn random(&self) -> f64 {
        let mut bytes = [0u8; 8];
        // The OS source; a failure leaves the middle of the range.
        if getrandom::fill(&mut bytes).is_err() {
            return 0.5;
        }
        (u64::from_le_bytes(bytes) >> 11) as f64 / (1u64 << 53) as f64
    }
    fn sleep(&self, seconds: f64) -> BoxFuture<'static, ()> {
        let duration = std::time::Duration::try_from_secs_f64(seconds.max(0.0));
        Box::pin(async move {
            match duration {
                Ok(d) => tokio::time::sleep(d).await,
                Err(_) => std::future::pending().await,
            }
        })
    }
    fn record(&self, request: ProviderRequest) {
        logs_rs::port::api::record_provider_request(request, None);
    }
    fn log(&self, level: &'static str, message: String) {
        let level = match level {
            "DEBUG" => log::Level::Debug,
            "INFO" => log::Level::Info,
            "WARNING" => log::Level::Warn,
            _ => log::Level::Error,
        };
        log::log!(target: "dtek.poller", level, "{message}");
    }
}

type Fallen = BoxFuture<'static, Result<Option<Snapshot>, ProxyError>>;
/// `fallback(previous)`: the regional backup schedule (`None` is passed on as it is).
pub type Fallback = Arc<dyn Fn(Option<PyValue>) -> Fallen + Send + Sync>;
/// `poller.after_save`: runs on the blocking pool after a direct poll was saved.
pub type AfterSave = Arc<dyn Fn() -> Result<(), ProxyError> + Send + Sync>;

/// What the original's `/status` reads from a poller.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub using_fallback: bool,
    pub last_error: Option<String>,
    pub last_ok_at: Option<String>,
    /// When the loop's current wait ends (UTC ISO).
    pub next_poll_at: Option<String>,
}

#[derive(Default)]
struct State {
    status: Status,
    /// `_accepted`: the volume of the last saved direct snapshot.
    accepted: Option<Metrics>,
    /// `_pending`: a suspicious volume waiting for confirmation, and how often it was seen.
    pending: Option<(Metrics, i64)>,
}

/// `poll_once`'s result: `save_snapshot`'s, with `using_fallback` when a fallback is set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PollResult {
    pub saved: SaveResult,
    pub using_fallback: Option<bool>,
}

impl PollResult {
    /// The dict `poll_once` returns (the body of `/poll`): `save_snapshot`'s keys in their
    /// order, then `using_fallback` when the poller has a fallback.
    pub fn to_py(&self) -> PyValue {
        let s = &self.saved;
        let changes: Vec<_> = (s.changes.iter())
            .map(|c| {
                serde_json::json!({"section": c.section, "change_type": c.change_type,
                    "entity": c.entity, "old_value": c.old_value, "new_value": c.new_value})
            })
            .collect();
        let mut out = serde_json::json!({"source_id": s.source_id, "snapshot_id": s.snapshot_id,
            "content_hash": s.content_hash, "changed": s.changed, "changes_count": changes.len(),
            "changes": changes, "previous_snapshot_id": s.previous_snapshot_id,
            "catalog_changed": s.catalog_changed});
        if let Some(using) = self.using_fallback {
            out["using_fallback"] = using.into();
        }
        // Strings, bools and ints within i64 only: the conversion cannot fail.
        py_value::bridge::from_bridge(&out).unwrap_or(PyValue::Null)
    }
}

/// The 409 detail of `/poll` for a source without a poller (app/main.py:634).
pub const POLL_DISABLED: &str = "Опитування цього джерела вимкнено в конфігурації";

/// The 502 detail of `/poll` when `poll_once` raised (app/main.py:638): `str(exc)` after the
/// prefix. `poll_runs.error` and `last_error` hold `ProxyError::to_text` (`"Class: message"`).
pub fn poll_failed(error: &ProxyError) -> String {
    format!("Не вдалося виконати опитування: {error}")
}

/// The constructor's keyword arguments.
#[derive(Default)]
pub struct PollerOptions {
    /// `None`: `DtekAdapter()`.
    pub adapter: Option<Box<dyn ProviderAdapter>>,
    pub phase: f64,
    pub fallback: Option<Fallback>,
    /// `None`: [`SystemEnv`].
    pub env: Option<Arc<dyn PollEnv>>,
}

struct Task {
    abort: tokio::task::AbortHandle,
    done: watch::Receiver<bool>,
}

/// Sends `true` when the loop task's future is dropped (finished or aborted).
struct Done(watch::Sender<bool>);

impl Drop for Done {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

/// Why the primary chain failed: the deadline, a suspicious volume, or anything else.
enum Kind {
    Expired,
    Suspicious,
    Other,
}

/// `Poller(db, settings, fetcher, adapter=..., phase=..., fallback=...)`: downloads the source
/// periodically and saves changes.
pub struct Poller {
    db: Arc<dyn PollDb>,
    settings: Mutex<Arc<Settings>>,
    phase: f64,
    adapter: Arc<dyn ProviderAdapter>,
    fetcher: Arc<dyn Fetcher>,
    fallback: Option<Fallback>,
    env: Arc<dyn PollEnv>,
    lock: tokio::sync::Mutex<()>,
    stopping: AtomicBool,
    task: Mutex<Option<Task>>,
    state: Mutex<State>,
    after_save: Mutex<Option<AfterSave>>,
}

/// The poll run a `poll_once` is in: dropped while armed (the call was cancelled), it records
/// the run as failed with `CancelledError: `, as the original's `except BaseException` does.
struct Run<'a> {
    poller: &'a Poller,
    run_id: i64,
    started: f64,
    armed: bool,
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        if self.armed {
            let error = "CancelledError: ".to_string();
            let p = self.poller;
            let end = p.failed_end(self.started, &error);
            if p.db.record_poll_end(self.run_id, &end.as_end()).is_err() {
                p.log_failed_finish();
            }
        }
    }
}

/// An owned [`PollEnd`].
struct End {
    ok: bool,
    duration_ms: i64,
    error: Option<String>,
    snapshot_id: Option<i64>,
}

impl End {
    fn as_end(&self) -> PollEnd<'_> {
        PollEnd {
            ok: self.ok,
            duration_ms: Some(self.duration_ms),
            http_status: None,
            error: self.error.as_deref(),
            snapshot_id: self.snapshot_id,
        }
    }
}

/// What the `try` of `poll_once` produced.
struct Saved {
    result: SaveResult,
    snapshot: Option<Snapshot>,
    primary_error: Option<String>,
    using_fallback: bool,
    metrics: Option<Metrics>,
    duration_ms: i64,
}

impl Poller {
    /// The constructor: `ValueError` for a phase outside `[0, 1)`; without a fetcher, the
    /// adapter builds one (`browsers=None`).
    pub fn new(
        db: Arc<dyn PollDb>,
        settings: Arc<Settings>,
        fetcher: Option<Arc<dyn Fetcher>>,
        options: PollerOptions,
    ) -> Result<Self, PyError> {
        let phase = options.phase;
        if !(0.0..1.0).contains(&phase) {
            return Err(PyError::new("ValueError", PHASE_ERROR));
        }
        let mut adapter = options
            .adapter
            .unwrap_or_else(|| Box::new(DtekAdapter::default()));
        let fetcher = match fetcher {
            Some(fetcher) => fetcher,
            None => {
                let browsers = Browsers {
                    pool: None,
                    env: FetchEnv::default(),
                    browser_env: BrowserEnv::default(),
                };
                adapter.build_fetcher(settings.clone(), &browsers)?
            }
        };
        Ok(Poller {
            db,
            settings: Mutex::new(settings),
            phase,
            adapter: Arc::from(adapter),
            fetcher,
            fallback: options.fallback,
            env: options
                .env
                .unwrap_or_else(|| Arc::new(SystemEnv::default())),
            lock: tokio::sync::Mutex::new(()),
            stopping: AtomicBool::new(false),
            task: Mutex::new(None),
            state: Mutex::new(State::default()),
            after_save: Mutex::new(None),
        })
    }

    pub fn settings(&self) -> Arc<Settings> {
        lock(&self.settings).clone()
    }
    /// `poller.settings = settings` (the service does this when the proxy changes).
    pub fn set_settings(&self, settings: Arc<Settings>) {
        *lock(&self.settings) = settings;
    }
    /// `poller.after_save = callback`.
    pub fn set_after_save(&self, callback: Option<AfterSave>) {
        *lock(&self.after_save) = callback;
    }
    pub fn fetcher(&self) -> &Arc<dyn Fetcher> {
        &self.fetcher
    }
    pub fn db(&self) -> &Arc<dyn PollDb> {
        &self.db
    }
    pub fn phase(&self) -> f64 {
        self.phase
    }
    /// `poller.fallback is not None`.
    pub fn has_fallback(&self) -> bool {
        self.fallback.is_some()
    }
    pub fn status(&self) -> Status {
        lock(&self.state).status.clone()
    }
    /// `_accepted`.
    pub fn accepted(&self) -> Option<Metrics> {
        lock(&self.state).accepted
    }
    /// `_pending`.
    pub fn pending(&self) -> Option<(Metrics, i64)> {
        lock(&self.state).pending
    }
    /// `running`: the loop task exists and has not ended.
    pub fn running(&self) -> bool {
        lock(&self.task).as_ref().is_some_and(|t| !*t.done.borrow())
    }

    fn source_id(&self) -> &str {
        self.db.source_id()
    }

    fn log(&self, level: &'static str, message: String) {
        self.env.log(level, message);
    }

    fn log_failed_finish(&self) {
        let id = self.source_id();
        let message = format!("[{id}] Не вдалося записати помилку опитування в poll_runs");
        self.log("ERROR", message);
    }

    /// `asyncio.to_thread(f, db)`.
    async fn blocking<R: Send + 'static>(
        &self,
        f: impl FnOnce(&dyn PollDb) -> R + Send + 'static,
    ) -> R {
        let db = self.db.clone();
        match self.env.blocking().run(move || f(&*db)).await {
            Ok(out) => out,
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            // The runtime is shutting down: nothing awaits this call any more.
            Err(_) => std::future::pending().await,
        }
    }

    /// `start()`: the poll loop as a task of its own (nothing when it already runs).
    pub fn start(self: &Arc<Self>) {
        let mut task = lock(&self.task);
        if task.as_ref().is_some_and(|t| !*t.done.borrow()) {
            return;
        }
        self.stopping.store(false, Ordering::SeqCst);
        // The original logs before its task first runs; on a multi-threaded runtime the task
        // may run at once, so the line goes first.
        let interval = format_0f(self.settings().poll_interval);
        let message = format!(
            "Опитування {} запущено, інтервал {interval} с",
            self.source_id()
        );
        self.log("INFO", message);
        let (sender, done) = watch::channel(false);
        let this = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let _done = Done(sender);
            this.run_loop().await;
        });
        *task = Some(Task {
            abort: handle.abort_handle(),
            done,
        });
    }

    /// `stop()`: cancels the loop, waits for it, then closes the fetcher.
    pub async fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let task = lock(&self.task)
            .as_ref()
            .map(|t| (t.abort.clone(), t.done.clone()));
        if let Some((abort, mut done)) = task {
            abort.abort();
            // An error means the sender is gone, so the task has ended too.
            let _ = done.wait_for(|d| *d).await;
            *lock(&self.task) = None;
        }
        self.fetcher.aclose().await;
        let message = format!("Опитування {} зупинено", self.source_id());
        self.log("INFO", message);
    }

    fn failed_end(&self, started: f64, error: &str) -> End {
        End {
            ok: false,
            duration_ms: ((self.env.perf_counter() - started) * 1000.0) as i64,
            error: Some(error.to_string()),
            snapshot_id: None,
        }
    }

    fn entry(&self, operation: &str, transport: &str, channel: &str) -> ProviderRequest {
        let mut entry = ProviderRequest::new(self.source_id(), operation, transport);
        entry.channel = channel.to_string();
        entry
    }

    /// `poll_once()`: one poll; the error of a failed one.
    pub async fn poll_once(&self) -> Result<PollResult, ProxyError> {
        let _serial = self.lock.lock().await;
        let run_id = self
            .blocking(|db| db.record_poll_start())
            .await
            .map_err(from_py)?;
        let started = self.env.perf_counter();
        let mut run = Run {
            poller: self,
            run_id,
            started,
            armed: true,
        };
        let outcome = self.attempt(started).await;
        run.armed = false;
        let saved = match outcome {
            Ok(saved) => saved,
            Err(exc) => {
                let err = exc.to_text();
                lock(&self.state).status.last_error = Some(err.clone());
                let end = self.failed_end(started, &err);
                let finish = move |db: &dyn PollDb| db.record_poll_end(run_id, &end.as_end());
                if self.blocking(finish).await.is_err() {
                    self.log_failed_finish();
                }
                return Err(exc);
            }
        };
        let end = End {
            ok: true,
            duration_ms: saved.duration_ms,
            error: saved.primary_error.clone(),
            snapshot_id: Some(saved.result.snapshot_id),
        };
        let finish = move |db: &dyn PollDb| db.record_poll_end(run_id, &end.as_end());
        self.blocking(finish).await.map_err(from_py)?;
        let last_ok_at = db_rs::port::api::iso(self.env.utcnow());
        {
            let mut state = lock(&self.state);
            if !saved.using_fallback {
                state.accepted = saved.metrics;
            }
            state.status.using_fallback = saved.using_fallback;
            state.status.last_error = saved.primary_error;
            state.status.last_ok_at = Some(last_ok_at);
        }
        let using_fallback = self.fallback.is_some().then_some(saved.using_fallback);
        let after_save = lock(&self.after_save).clone();
        if let Some(callback) = after_save.filter(|_| !saved.using_fallback)
            && self.blocking(move |_| callback()).await.is_err()
        {
            let id = self.source_id();
            let message = format!("[{id}] Не вдалося підготувати повідомлення власникам адрес");
            self.log("ERROR", message);
        }
        let (id, result) = (self.source_id(), &saved.result);
        if result.changed {
            let update = saved
                .snapshot
                .as_ref()
                .map_or_else(|| "None".to_string(), |s| s.source_update.py_str());
            let (snapshot_id, count) = (result.snapshot_id, result.changes.len());
            let message = format!("[{id}] Знімок {snapshot_id}: змін {count} ({update})");
            self.log("INFO", message);
        } else {
            let message = format!("[{id}] Знімок {}: без змін", result.snapshot_id);
            self.log("DEBUG", message);
        }
        Ok(PollResult {
            saved: saved.result,
            using_fallback,
        })
    }

    /// The `try` block of `poll_once`, up to the saved snapshot.
    async fn attempt(&self, started: f64) -> Result<Saved, ProxyError> {
        let settings = self.settings();
        let mut previous = if self.adapter.validates_snapshots() {
            self.blocking(stored_snapshot).await.map_err(from_py)?
        } else {
            None
        };
        let mut primary_error = None;
        let mut using_fallback = false;
        let (fetched, snapshot, metrics) = match self.primary(&settings, previous.as_ref()).await {
            Ok((fetched, snapshot, metrics)) => (Some(fetched), Some(snapshot), Some(metrics)),
            Err((exc, kind)) => {
                let expired = matches!(kind, Kind::Expired);
                let fallback = self.fallback.clone();
                if !matches!(kind, Kind::Other) || exc.class == "ParseError" {
                    self.record_rejected(&settings, &exc, started, expired);
                }
                let Some(fallback) = fallback else {
                    return Err(exc);
                };
                let primary = exc.to_text();
                primary_error = Some(primary.clone());
                previous = self.blocking(stored_snapshot).await.map_err(from_py)?;
                let snapshot = self
                    .fallback(&settings, &fallback, previous, &primary)
                    .await?;
                using_fallback = true;
                (None, snapshot, None)
            }
        };
        let duration_ms = ((self.env.perf_counter() - started) * 1000.0) as i64;
        let raw_html = fetched
            .filter(|_| settings.store_raw_html)
            .map(|fetched| fetched.html);
        let update_catalog = !(using_fallback || !self.adapter.provides_catalog());
        let (result, snapshot) = self
            .blocking(move |db| {
                let result =
                    db.save_snapshot(snapshot.as_ref(), raw_html.as_deref(), update_catalog);
                (result, snapshot)
            })
            .await;
        Ok(Saved {
            result: result.map_err(from_py)?,
            snapshot,
            primary_error,
            using_fallback,
            metrics,
            duration_ms,
        })
    }

    /// The primary chain: fetch within the budget, parse, validate, check the volume.
    async fn primary(
        &self,
        settings: &Settings,
        previous: Option<&PyValue>,
    ) -> Result<(FetchResult, Snapshot, Metrics), (ProxyError, Kind)> {
        let other = |e: PyError| (from_py(e), Kind::Other);
        let mut timeout = settings.poll_timeout;
        if self.fallback.is_some() {
            timeout = pymin(timeout, settings.schedule_primary_timeout_seconds);
        }
        let expired = format!(
            "Опитування основного джерела не завершилося за {} с",
            format_g(timeout)
        );
        let fetch = async { self.fetcher.fetch(&settings.source_url).await.map_err(Some) };
        let fetched = match deadline(fetch, timeout, None).await {
            Ok(fetched) => fetched,
            Err(Some(e)) => return Err((e, Kind::Other)),
            Err(None) => {
                // A hung session is not reused; a broken close must not hold up the backup.
                let close = async {
                    self.fetcher.aclose().await;
                    Ok::<(), ()>(())
                };
                if deadline(close, self.env.close_timeout(), ()).await.is_err() {
                    let id = self.source_id();
                    let message =
                        format!("[{id}] Закриття сесії основного джерела не завершилось вчасно");
                    self.log("WARNING", message);
                }
                return Err((fetch_error(expired), Kind::Expired));
            }
        };
        let snapshot = self
            .adapter
            .parse_at(&fetched, self.env.utcnow())
            .map_err(other)?;
        if self.adapter.validates_snapshots() {
            self.adapter
                .validate_snapshot(&snapshot, previous)
                .map_err(other)?;
        }
        let metrics = self.check_plausibility(&snapshot).await?;
        Ok((fetched, snapshot, metrics))
    }

    /// The provider-log entry of a primary result the checks rejected.
    fn record_rejected(&self, settings: &Settings, exc: &ProxyError, started: f64, expired: bool) {
        let transport = if self.fetcher.name() == "http" {
            "http"
        } else {
            "browser"
        };
        let has_fallback = self.fallback.is_some();
        let mut entry = self.entry("schedule", transport, "direct");
        entry.attempt = Some("перевірка даних".into());
        entry.status = if has_fallback { "retry" } else { "error" }.into();
        entry.duration_ms = Some((self.env.perf_counter() - started) * 1000.0);
        entry.target = settings.source_url.clone();
        entry.reason = Some(
            match (expired, has_fallback) {
                (true, true) => {
                    "Вичерпано бюджет основного джерела — перехід до резервного графіка"
                }
                (_, true) => "Отримані дані відхилено перевіркою — спроба використати резерв",
                (_, false) => "Отримані дані відхилено перевіркою",
            }
            .into(),
        );
        entry.error = Some(exc.to_request_error());
        self.env.record(entry);
    }

    /// The fallback branch: the backup schedule within `min(poll_timeout, 30)`.
    async fn fallback(
        &self,
        settings: &Settings,
        fallback: &Fallback,
        previous: Option<PyValue>,
        primary: &str,
    ) -> Result<Option<Snapshot>, ProxyError> {
        let fallback_started = self.env.perf_counter();
        let timeout = pymin(settings.poll_timeout, 30.0);
        let late = fetch_error("Резервне джерело не відповіло вчасно");
        let outcome = deadline(fallback(previous), timeout, late).await;
        let mut entry = self.entry("fallback_schedule", "http", "fallback");
        entry.attempt = Some("1/1".into());
        entry.duration_ms = Some((self.env.perf_counter() - fallback_started) * 1000.0);
        entry.target = "outage-data-ua".into();
        match outcome {
            Ok(snapshot) => {
                entry.reason = Some(format!(
                    "Використано резервний графік через помилку постачальника ({primary})"
                ));
                self.env.record(entry);
                Ok(snapshot)
            }
            Err(e) => {
                entry.status = "error".into();
                entry.reason = Some(format!(
                    "Резервний графік недоступний (помилка ДТЕК: {primary})"
                ));
                entry.error = Some(e.to_request_error());
                self.env.record(entry);
                Err(fetch_error(format!(
                    "ДТЕК: {primary}; резерв: {}",
                    e.to_text()
                )))
            }
        }
    }

    /// `_check_plausibility`: `SuspiciousData` while a sharp drop is not yet confirmed.
    async fn check_plausibility(&self, snapshot: &Snapshot) -> Result<Metrics, (ProxyError, Kind)> {
        let metrics = metrics_of(snapshot).map_err(|e| (from_py(e), Kind::Other))?;
        if lock(&self.state).accepted.is_none() {
            let provides_catalog = self.adapter.provides_catalog();
            let env = self.env.clone();
            let stored = self
                .blocking(move |db| stored_metrics(db, provides_catalog, &*env))
                .await;
            lock(&self.state).accepted = stored;
        }
        let mut state = lock(&self.state);
        let previous = state.accepted.map(|m| m.items());
        let drops: Vec<String> = (metrics.items().into_iter())
            .filter_map(|(name, value)| {
                let before = previous?.into_iter().find(|(n, _)| *n == name)?.1;
                let drop = before >= 2 && (value as f64) < before as f64 * SUSPICIOUS_RATIO;
                drop.then(|| format!("{name} {value} замість {before}"))
            })
            .collect();
        if drops.is_empty() {
            state.pending = None;
            return Ok(metrics);
        }
        let count = match state.pending {
            Some((key, count)) if key == metrics => count + 1,
            _ => 1,
        };
        state.pending = Some((metrics, count));
        let drops = drops.join(", ");
        if count < SUSPICIOUS_CONFIRMATIONS {
            let left = SUSPICIOUS_CONFIRMATIONS - count;
            let message = format!(
                "Підозріло мало даних ({drops}); знімок збережеться, якщо так буде ще {left} опитування поспіль"
            );
            return Err((ProxyError::new("SuspiciousData", message), Kind::Suspicious));
        }
        state.pending = None;
        drop(state);
        let id = self.source_id();
        let message =
            format!("[{id}] Різке зменшення даних підтверджено {count} опитуваннями: {drops}");
        self.log("WARNING", message);
        Ok(metrics)
    }

    /// `_loop`: waits (backoff, the first full interval, or a jitter), polls, then waits for
    /// its phase inside the interval. Ends when stopped or when a wait's end is out of range.
    async fn run_loop(self: Arc<Self>) {
        let interval = self.settings().poll_interval;
        let interval = if 5.0 > interval { 5.0 } else { interval };
        let mut backoff = 0.0;
        let mut first = true;
        while !self.stopping.load(Ordering::SeqCst) {
            let delay = if backoff != 0.0 {
                backoff
            } else if first && !self.settings().poll_on_startup {
                interval
            } else {
                // `random.uniform(0.0, 3.0)`.
                0.0 + 3.0 * self.env.random()
            };
            if self.wait(delay).await.is_err() {
                return;
            }
            first = false;
            match self.poll_once().await {
                Ok(_) => backoff = 0.0,
                Err(exc) => {
                    let base = if backoff != 0.0 {
                        backoff * 2.0
                    } else {
                        RETRY_BACKOFF_START
                    };
                    let jitter = 0.8 + self.env.random() * 0.4;
                    backoff = pymin(self.settings().retry_backoff_max, base * jitter);
                    let (id, wait) = (self.source_id(), format_0f(backoff));
                    let message =
                        format!("[{id}] Опитування не вдалося ({exc}), повтор через {wait} с");
                    self.log("WARNING", message);
                    continue;
                }
            }
            let offset = self.phase * interval;
            let delay = interval - py_mod(self.env.time() - offset, interval);
            if self.wait(delay).await.is_err() {
                return;
            }
        }
    }

    /// `_wait(delay)`: the pause until the next poll; its end is `next_poll_at` meanwhile.
    async fn wait(&self, delay: f64) -> Result<(), PyError> {
        let at = add_seconds(self.env.utcnow(), delay)?;
        lock(&self.state).status.next_poll_at = Some(db_rs::port::api::iso(at));
        let _reset = ResetNext(self);
        self.env.sleep(delay).await;
        Ok(())
    }
}

/// Clears `next_poll_at` when a wait ends or is cancelled (`finally`).
struct ResetNext<'a>(&'a Poller);

impl Drop for ResetNext<'_> {
    fn drop(&mut self) {
        lock(&self.0.state).status.next_poll_at = None;
    }
}

/// `_stored_snapshot`: the last stored snapshot with the current catalogue, its
/// `source_update` and `current_week_day_index`.
pub fn stored_snapshot(db: &dyn PollDb) -> Result<Option<PyValue>, PyError> {
    let Some(row) = db.latest_snapshot()? else {
        return Ok(None);
    };
    let mut data = data_dict(db.snapshot_data(&row)?);
    data.insert("source_update".into(), py_of_sql(&row.source_update));
    let week_day_index = py_of_sql(&row.week_day_index);
    data.insert("current_week_day_index".into(), week_day_index);
    Ok(Some(PyValue::Dict(data)))
}

/// `_stored_metrics`: the volume of the last stored snapshot (after a restart), skipping a
/// fallback one; `None`, with the error logged, when it cannot be read.
pub fn stored_metrics(
    db: &dyn PollDb,
    provides_catalog: bool,
    env: &dyn PollEnv,
) -> Option<Metrics> {
    let read = || -> Result<Option<Metrics>, PyError> {
        let Some(row) = db.latest_snapshot()? else {
            return Ok(None);
        };
        let mut data = db.snapshot_data(&row)?;
        let source = py_ops::or_dict(data.preset.get("schedule_source"), "get")?;
        if matches!(source.get("kind"), Some(PyValue::Str(kind)) if kind == "fallback") {
            let Some(row) = db.last_direct_snapshot()? else {
                return Ok(None);
            };
            data = db.snapshot_data(&row)?;
        }
        let streets = if provides_catalog {
            data.streets.len()
        } else {
            0
        };
        let streets = i64::try_from(streets).unwrap_or(i64::MAX);
        let fact_data = py_ops::get(&data.fact, "data")?;
        metrics(fact_data, data.preset.get("data"), || Ok(streets)).map(Some)
    };
    read().unwrap_or_else(|_| {
        let id = db.source_id();
        env.log(
            "ERROR",
            format!("[{id}] Не вдалося прочитати останній знімок для перевірки"),
        );
        None
    })
}
