//! The driver of the harness export `script`: a `Poller` over a database in a fresh temporary
//! folder, a scripted fake fetcher, adapter and fallback, step by step, as `_script` of
//! record-env/poller_twin.py runs the original.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use adapters_rs::port::api::{Built, ProviderAdapter};
use config_rs::port::api::Settings;
use db_rs::port::api::{Catalog, Database, PollEnd, SaveResult, SnapshotData, SnapshotRow};
use fetchers_rs::port::api::{BoxFuture, FetchResult, Fetcher, ProxyError};
use logs_rs::port::api::{ProviderRequest, RequestError};
use py_value::bridge::{from_bridge, to_bridge, truthy};
use py_value::{PyError, PyValue};
use rusqlite::types::Value as SqlValue;
use scraper_rs::port::api::Snapshot;
use serde_json::{Map, Value, json};
use tokio::sync::watch;

use crate::port::api::{
    AfterSave, Fallback, PollDb, PollEnv, PollResult, Poller, PollerOptions, add_seconds, data_dict,
};

const CLASSES: [&str; 9] = [
    "FetchError",
    "BrowserTimeout",
    "ParseError",
    "RuntimeError",
    "OSError",
    "ValueError",
    "TimeoutError",
    "OperationalError",
    "DatabaseError",
];
const FAULTS: [&str; 5] = [
    "record_poll_start",
    "record_poll_end",
    "latest_snapshot",
    "snapshot_data",
    "save_snapshot",
];
const RECORD_KEYS: [&str; 13] = [
    "source_id",
    "operation",
    "transport",
    "channel",
    "status",
    "target",
    "attempt",
    "duration_ms",
    "proxy_protocol",
    "proxy_server",
    "reason",
    "error",
    "error_code",
];
/// 2026-11-20T08:00:00+00:00.
const START: i64 = 1_795_161_600;

fn malformed(what: &str) -> String {
    format!("TypeError: malformed {what}")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An `ERROR` of the spec: one of the twin's classes and a message.
fn error_spec(spec: &Value) -> Result<(&'static str, String), String> {
    let class = spec.get("class").and_then(Value::as_str);
    let class = CLASSES.iter().find(|c| Some(**c) == class);
    match (class, spec.get("message").and_then(Value::as_str)) {
        (Some(class), Some(message)) => Ok((class, message.to_string())),
        _ => Err(malformed("error")),
    }
}

fn py(value: &Value) -> Result<PyValue, String> {
    from_bridge(value).map_err(|_| malformed("value"))
}

fn pick<T>(items: &[T], index: usize) -> &T {
    &items[index.min(items.len() - 1)]
}

fn fnv(text: &str) -> String {
    let mut value: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        value = (value ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{value:016x}")
}

/// The twin's `_summary(previous)`.
fn summary(value: Option<&PyValue>) -> Value {
    let Some(value) = value else {
        return Value::Null;
    };
    let keys: Vec<&String> = match value {
        PyValue::Dict(map) => map.keys().collect(),
        _ => Vec::new(),
    };
    let field = |k: &str| value.get(k).map_or(Value::Null, to_bridge);
    let source =
        (value.get("preset").and_then(|p| p.get("schedule_source"))).map_or(Value::Null, to_bridge);
    let text = py_json::canonical(&value.to_py_json());
    json!({"keys": keys, "streets": field("streets"), "source_update": field("source_update"),
        "current_week_day_index": field("current_week_day_index"), "schedule_source": source,
        "hash": fnv(&text)})
}

fn record_json(r: &ProviderRequest) -> Value {
    let error = match &r.error {
        None => Value::Null,
        Some(RequestError::Text(text)) => json!(text),
        Some(RequestError::Exception {
            name,
            message,
            error_code,
        }) => json!({"name": name, "message": message, "error_code": error_code}),
    };
    let values = [
        json!(r.source_id),
        json!(r.operation),
        json!(r.transport),
        json!(r.channel),
        json!(r.status),
        json!(r.target),
        json!(r.attempt),
        json!(r.duration_ms),
        json!(r.proxy_protocol),
        json!(r.proxy_server),
        json!(r.reason),
        error,
        json!(r.error_code),
    ];
    let map: Map<String, Value> = RECORD_KEYS
        .iter()
        .map(|k| k.to_string())
        .zip(values)
        .collect();
    Value::Object(map)
}

/// The twin's fake clocks, randomness, sleep and captures.
struct Shared {
    now: Mutex<jiff::Timestamp>,
    perf: Mutex<f64>,
    randoms: Vec<f64>,
    random_calls: Mutex<usize>,
    close_timeout: Option<f64>,
    records: Mutex<Vec<Value>>,
    lines: Mutex<Vec<Value>>,
    waits: Mutex<Vec<Value>>,
    budget: Mutex<usize>,
    reached: watch::Sender<bool>,
    poller: Mutex<Weak<Poller>>,
}

struct ScriptEnv(Arc<Shared>);

impl PollEnv for ScriptEnv {
    fn perf_counter(&self) -> f64 {
        let mut perf = lock(&self.0.perf);
        let value = *perf;
        *perf += 0.125;
        value
    }
    fn time(&self) -> f64 {
        lock(&self.0.now).as_microsecond() as f64 / 1e6
    }
    fn utcnow(&self) -> jiff::Timestamp {
        *lock(&self.0.now)
    }
    fn random(&self) -> f64 {
        let mut calls = lock(&self.0.random_calls);
        let value = self.0.randoms[*calls % self.0.randoms.len()];
        *calls += 1;
        value
    }
    fn sleep(&self, seconds: f64) -> BoxFuture<'static, ()> {
        let shared = self.0.clone();
        Box::pin(async move {
            let poller = lock(&shared.poller).upgrade();
            let next = poller.and_then(|p| p.status().next_poll_at);
            let count = {
                let mut waits = lock(&shared.waits);
                waits.push(json!([seconds, next]));
                waits.len()
            };
            if count >= *lock(&shared.budget) {
                shared.reached.send_replace(true);
                std::future::pending::<()>().await;
            }
            let now = *lock(&shared.now);
            if let Ok(next) = add_seconds(now, seconds) {
                *lock(&shared.now) = next;
            }
            tokio::task::yield_now().await;
        })
    }
    fn record(&self, request: ProviderRequest) {
        lock(&self.0.records).push(record_json(&request));
    }
    fn log(&self, level: &'static str, message: String) {
        lock(&self.0.lines).push(json!([level, message]));
    }
    fn close_timeout(&self) -> f64 {
        self.0
            .close_timeout
            .unwrap_or(fetchers_rs::port::api::CLOSE_TIMEOUT)
    }
}

/// The database with the methods the twin can make raise (`fail`).
struct ScriptDb {
    inner: Database,
    faults: Mutex<HashMap<&'static str, PyError>>,
}

impl ScriptDb {
    fn fault(&self, name: &str) -> Result<(), PyError> {
        lock(&self.faults).get(name).cloned().map_or(Ok(()), Err)
    }
}

impl PollDb for ScriptDb {
    fn source_id(&self) -> &str {
        &self.inner.source_id
    }
    fn record_poll_start(&self) -> Result<i64, PyError> {
        self.fault("record_poll_start")?;
        PollDb::record_poll_start(&self.inner)
    }
    fn record_poll_end(&self, run_id: i64, end: &PollEnd<'_>) -> Result<(), PyError> {
        self.fault("record_poll_end")?;
        PollDb::record_poll_end(&self.inner, run_id, end)
    }
    fn latest_snapshot(&self) -> Result<Option<SnapshotRow>, PyError> {
        self.fault("latest_snapshot")?;
        PollDb::latest_snapshot(&self.inner)
    }
    fn snapshot_data(&self, row: &SnapshotRow) -> Result<SnapshotData, PyError> {
        self.fault("snapshot_data")?;
        PollDb::snapshot_data(&self.inner, row)
    }
    fn save_snapshot(
        &self,
        snapshot: Option<&Snapshot>,
        raw_html: Option<&str>,
        update_catalog: bool,
    ) -> Result<SaveResult, PyError> {
        self.fault("save_snapshot")?;
        PollDb::save_snapshot(&self.inner, snapshot, raw_html, update_catalog)
    }
    fn last_direct_snapshot(&self) -> Result<Option<SnapshotRow>, PyError> {
        PollDb::last_direct_snapshot(&self.inner)
    }
}

/// What the fakes of one poller saw.
#[derive(Default)]
struct Observed {
    validate: Vec<Value>,
    fallback: Vec<Value>,
    after_save: i64,
}

type Pages = Arc<HashMap<String, String>>;

#[derive(Clone)]
struct Item {
    delay: f64,
    error: Option<(&'static str, String)>,
    hang: bool,
    page: Option<String>,
    messages: PyValue,
}

#[derive(Default)]
struct Counts {
    calls: usize,
    urls: Vec<String>,
    closed: bool,
    close_calls: i64,
}

struct FakeFetcher {
    name: String,
    items: Vec<Item>,
    close_hang: bool,
    pages: Pages,
    counts: Mutex<Counts>,
    entered: watch::Sender<bool>,
}

impl Fetcher for FakeFetcher {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn fetch<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<FetchResult, ProxyError>> {
        Box::pin(async move {
            let item = {
                let mut counts = lock(&self.counts);
                counts.calls += 1;
                counts.urls.push(url.to_string());
                pick(&self.items, counts.calls - 1).clone()
            };
            self.entered.send_replace(true);
            if item.delay != 0.0 {
                let delay = Duration::try_from_secs_f64(item.delay.max(0.0)).unwrap_or_default();
                tokio::time::sleep(delay).await;
            }
            if let Some((class, message)) = item.error {
                return Err(ProxyError::new(class, message));
            }
            if item.hang {
                std::future::pending::<()>().await;
            }
            let page = item.page.as_deref().unwrap_or_default();
            Ok(FetchResult {
                html: self.pages.get(page).cloned().unwrap_or_default(),
                messages: item.messages,
            })
        })
    }

    fn aclose(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            lock(&self.counts).close_calls += 1;
            if self.close_hang {
                std::future::pending::<()>().await;
            }
            lock(&self.counts).closed = true;
        })
    }
}

fn fetcher_of(spec: &Value, pages: &Pages) -> Result<FakeFetcher, String> {
    let bad = || malformed("fetcher");
    let items = spec
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(bad)?;
    let items = (items.iter())
        .map(|item| {
            let error = match item.get("error") {
                Some(e) => Some(error_spec(e)?),
                None => None,
            };
            let page = item.get("page").and_then(Value::as_str).map(str::to_string);
            let hang = item.get("hang").is_some_and(truthy);
            if error.is_none() && !hang && !page.as_ref().is_some_and(|p| pages.contains_key(p)) {
                return Err(bad());
            }
            Ok(Item {
                delay: item.get("delay").and_then(Value::as_f64).unwrap_or(0.0),
                error,
                hang,
                page,
                messages: py(item.get("messages").unwrap_or(&Value::Null))?,
            })
        })
        .collect::<Result<Vec<_>, String>>()?;
    if items.is_empty() {
        return Err(bad());
    }
    let name = spec.get("name").map_or(Some("fake"), Value::as_str);
    Ok(FakeFetcher {
        name: name.ok_or_else(bad)?.to_string(),
        items,
        close_hang: spec.get("close").is_some_and(|c| c == "hang"),
        pages: pages.clone(),
        counts: Mutex::default(),
        entered: watch::channel(false).0,
    })
}

/// The twin's `ScriptAdapter`: `scraper.parse`, with the optional attributes the poller reads.
struct ScriptAdapter {
    provides_catalog: bool,
    validate: Option<Vec<Option<(&'static str, String)>>>,
    calls: Mutex<usize>,
    observed: Arc<Mutex<Observed>>,
}

impl ProviderAdapter for ScriptAdapter {
    fn class(&self) -> &'static str {
        "ScriptAdapter"
    }
    fn build_fetcher(
        &mut self,
        _: Arc<Settings>,
        _: &dyn fetchers_rs::port::api::BrowserSide,
    ) -> Built {
        Err(PyError::new("TypeError", "the script passes its fetcher"))
    }
    fn parse_at(&self, fetched: &FetchResult, now: jiff::Timestamp) -> Result<Snapshot, PyError> {
        scraper_rs::port::api::parse(&fetched.html, Some(now), Some(&fetched.messages))
    }
    fn provides_catalog(&self) -> bool {
        self.provides_catalog
    }
    fn validates_snapshots(&self) -> bool {
        self.validate.is_some()
    }
    fn validate_snapshot(&self, _: &Snapshot, previous: Option<&PyValue>) -> Result<(), PyError> {
        lock(&self.observed).validate.push(summary(previous));
        let Some(outcomes) = &self.validate else {
            return Ok(());
        };
        let mut calls = lock(&self.calls);
        let outcome = pick(outcomes, *calls).clone();
        *calls += 1;
        match outcome {
            Some((class, message)) => Err(PyError::new(class, message)),
            None => Ok(()),
        }
    }
}

fn adapter_of(
    spec: Option<&Value>,
    observed: &Arc<Mutex<Observed>>,
) -> Result<Option<Box<dyn ProviderAdapter>>, String> {
    let Some(spec) = spec.filter(|s| !s.is_null()) else {
        return Ok(None);
    };
    let validate = match spec.get("validate") {
        None => None,
        Some(Value::Array(items)) if !items.is_empty() => Some(
            (items.iter())
                .map(|o| (!o.is_null()).then(|| error_spec(o)).transpose())
                .collect::<Result<Vec<_>, String>>()?,
        ),
        Some(_) => return Err(malformed("adapter")),
    };
    Ok(Some(Box::new(ScriptAdapter {
        provides_catalog: spec.get("provides_catalog") != Some(&Value::Bool(false)),
        validate,
        calls: Mutex::new(0),
        observed: observed.clone(),
    })))
}

#[derive(Clone)]
enum Outcome {
    Page {
        page: String,
        streets: Option<Vec<String>>,
        drop_catalog: bool,
        preset: Vec<(String, PyValue)>,
    },
    Error(&'static str, String),
    None,
    Hang,
}

fn outcome_of(spec: &Value, pages: &Pages) -> Result<Outcome, String> {
    let bad = || malformed("fallback");
    if let Some(e) = spec.get("error") {
        let (class, message) = error_spec(e)?;
        return Ok(Outcome::Error(class, message));
    }
    if spec.get("none").is_some_and(truthy) {
        return Ok(Outcome::None);
    }
    if spec.get("hang").is_some_and(truthy) {
        return Ok(Outcome::Hang);
    }
    let page = spec.get("page").and_then(Value::as_str).ok_or_else(bad)?;
    if !pages.contains_key(page) {
        return Err(bad());
    }
    let streets = match spec.get("streets") {
        None => None,
        Some(Value::Array(items)) => Some(
            (items.iter())
                .map(|s| s.as_str().map(str::to_string).ok_or_else(bad))
                .collect::<Result<_, _>>()?,
        ),
        Some(_) => return Err(bad()),
    };
    let preset = match spec.get("preset") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Object(map)) => (map.iter())
            .map(|(k, v)| Ok((k.clone(), py(v)?)))
            .collect::<Result<_, String>>()?,
        Some(_) => return Err(bad()),
    };
    Ok(Outcome::Page {
        page: page.to_string(),
        streets,
        drop_catalog: spec.get("drop_catalog").is_some_and(truthy),
        preset,
    })
}

fn fallback_of(
    spec: Option<&Value>,
    pages: &Pages,
    shared: &Arc<Shared>,
    observed: &Arc<Mutex<Observed>>,
) -> Result<Option<Fallback>, String> {
    let Some(spec) = spec.filter(|s| !s.is_null()) else {
        return Ok(None);
    };
    let items = spec.as_array().filter(|i| !i.is_empty());
    let outcomes: Vec<Outcome> = (items.ok_or_else(|| malformed("fallback"))?.iter())
        .map(|o| outcome_of(o, pages))
        .collect::<Result<_, _>>()?;
    let calls = Arc::new(Mutex::new(0usize));
    let (pages, shared, observed) = (pages.clone(), shared.clone(), observed.clone());
    let fallback: Fallback = Arc::new(move |previous: Option<PyValue>| {
        lock(&observed).fallback.push(summary(previous.as_ref()));
        let outcome = {
            let mut calls = lock(&calls);
            *calls += 1;
            pick(&outcomes, *calls - 1).clone()
        };
        let (pages, now) = (pages.clone(), *lock(&shared.now));
        Box::pin(async move {
            let (page, streets, drop_catalog, preset) = match outcome {
                Outcome::Error(class, message) => return Err(ProxyError::new(class, message)),
                Outcome::None => return Ok(None),
                Outcome::Hang => std::future::pending().await,
                Outcome::Page {
                    page,
                    streets,
                    drop_catalog,
                    preset,
                } => (page, streets, drop_catalog, preset),
            };
            let html = pages.get(&page).cloned().unwrap_or_default();
            let mut snapshot = scraper_rs::port::api::parse(&html, Some(now), None)
                .map_err(|e| ProxyError::new(e.class, e.message))?;
            if let Some(streets) = streets {
                snapshot.streets = streets;
            }
            if drop_catalog {
                snapshot.address_catalog = PyValue::Null;
            }
            for (key, value) in preset {
                snapshot.preset.insert(key, value);
            }
            Ok(Some(snapshot))
        })
    });
    Ok(Some(fallback))
}

/// The twin's `BASE` settings with the spec's overrides (`dataclasses.replace`).
fn settings(overrides: &Value) -> Result<Settings, String> {
    let vars: BTreeMap<String, String> = BTreeMap::new();
    let defaults =
        Settings::from_vars(&vars, std::path::Path::new(".")).map_err(|_| malformed("settings"))?;
    let mut value = serde_json::to_value(&defaults).map_err(|_| malformed("settings"))?;
    let base = json!({"source_url": "https://www.dtek-kem.com.ua/ua/shutdowns",
        "poll_interval": 60.0, "poll_on_startup": false, "poll_timeout": 600.0,
        "schedule_primary_timeout_seconds": 60.0, "store_raw_html": false,
        "retry_backoff_max": 300.0});
    let overrides = overrides.as_object().ok_or_else(|| malformed("settings"))?;
    for (k, v) in base.as_object().into_iter().flatten().chain(overrides) {
        if value.get(k).is_none() {
            return Err(malformed("settings"));
        }
        value[k] = v.clone();
    }
    let settings: Settings = serde_json::from_value(value).map_err(|_| malformed("settings"))?;
    settings
        .validated(std::path::Path::new("."))
        .map_err(|e| format!("ValueError: {}", e.0))
}

struct Built2 {
    poller: Arc<Poller>,
    fetcher: Arc<FakeFetcher>,
    observed: Arc<Mutex<Observed>>,
}

struct Context {
    db: Arc<ScriptDb>,
    settings: Arc<Settings>,
    pages: Pages,
    shared: Arc<Shared>,
}

/// `build(poller_spec)`: `Err(Ok(..))` is the constructor's `ValueError`.
fn build(cx: &Context, spec: &Value) -> Result<Result<Built2, Value>, String> {
    let observed = Arc::new(Mutex::new(Observed::default()));
    let fetcher = Arc::new(fetcher_of(
        spec.get("fetcher").ok_or_else(|| malformed("poller"))?,
        &cx.pages,
    )?);
    let options = PollerOptions {
        adapter: adapter_of(spec.get("adapter"), &observed)?,
        phase: match spec.get("phase") {
            None => 0.0,
            Some(phase) => match &py(phase)? {
                PyValue::Float(x) => *x,
                PyValue::Int(i) => i.saturating_i64() as f64,
                _ => return Err(malformed("phase")),
            },
        },
        fallback: fallback_of(spec.get("fallback"), &cx.pages, &cx.shared, &observed)?,
        env: Some(Arc::new(ScriptEnv(cx.shared.clone()))),
    };
    let after = match spec.get("after_save") {
        None | Some(Value::Null) => None,
        Some(Value::String(ok)) if ok == "ok" => Some(None),
        Some(e) => Some(Some(error_spec(e)?)),
    };
    let db: Arc<dyn PollDb> = cx.db.clone();
    let dyn_fetcher: Arc<dyn Fetcher> = fetcher.clone();
    let poller = match Poller::new(db, cx.settings.clone(), Some(dyn_fetcher), options) {
        Ok(poller) => Arc::new(poller),
        Err(e) => return Ok(Err(json!({"error": e.class, "message": e.message}))),
    };
    if let Some(after) = after {
        let observed = observed.clone();
        let callback: AfterSave = Arc::new(move || {
            lock(&observed).after_save += 1;
            match &after {
                None => Ok(()),
                Some((class, message)) => Err(ProxyError::new(class, message.clone())),
            }
        });
        poller.set_after_save(Some(callback));
    }
    *lock(&cx.shared.poller) = Arc::downgrade(&poller);
    Ok(Ok(Built2 {
        poller,
        fetcher,
        observed,
    }))
}

/// The result as the original returns it ([`PollResult::to_py`]).
fn result_json(r: &PollResult) -> Value {
    py_value::bridge::to_bridge(&r.to_py())
}

fn state(b: &Built2) -> Value {
    let p = &b.poller;
    let status = p.status();
    let accepted = p.accepted().map_or(Value::Null, |m| {
        Value::Object(
            m.items()
                .iter()
                .map(|(k, v)| (k.to_string(), json!(v)))
                .collect(),
        )
    });
    let pending = p.pending().map_or(Value::Null, |(m, count)| {
        let mut items: Vec<_> = m.items().to_vec();
        items.sort();
        json!([
            items.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
            count
        ])
    });
    let counts = lock(&b.fetcher.counts);
    let observed = lock(&b.observed);
    json!({"running": p.running(), "using_fallback": status.using_fallback,
        "last_error": status.last_error, "last_ok_at": status.last_ok_at,
        "next_poll_at": status.next_poll_at, "accepted": accepted, "pending": pending,
        "fetcher": {"name": b.fetcher.name, "calls": counts.calls, "urls": counts.urls,
            "closed": counts.closed, "close_calls": counts.close_calls},
        "validate": observed.validate, "fallback": observed.fallback,
        "after_save": observed.after_save})
}

fn sql_json(value: SqlValue) -> Value {
    match value {
        SqlValue::Null => Value::Null,
        SqlValue::Integer(i) => json!(i),
        SqlValue::Real(x) => json!(x),
        SqlValue::Text(t) => json!(t),
        SqlValue::Blob(b) => json!({"$bytes": b}),
    }
}

fn rows(conn: &rusqlite::Connection, sql: &str) -> Result<Vec<Value>, PyError> {
    let mut statement = conn.prepare(sql).map_err(db_rs::port::api::sqlite_error)?;
    let width = statement.column_count();
    let mut rows = statement
        .query([])
        .map_err(db_rs::port::api::sqlite_error)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(db_rs::port::api::sqlite_error)? {
        let values = (0..width)
            .map(|i| row.get::<_, SqlValue>(i).map(sql_json))
            .collect::<Result<Vec<_>, _>>()
            .map_err(db_rs::port::api::sqlite_error)?;
        out.push(Value::Array(values));
    }
    Ok(out)
}

fn db_state(db: &Database) -> Result<Value, PyError> {
    let (runs, snapshots, changes, catalogs, streets) = db.read(|conn| {
        Ok((
            rows(conn, "SELECT id, ok, duration_ms, error, snapshot_id, started_at, finished_at FROM poll_runs ORDER BY id")?,
            rows(conn, "SELECT id, content_hash, changed, source_update, week_day_index, length(raw_html), fetched_at, today_ts, today_date FROM snapshots ORDER BY id")?,
            rows(conn, "SELECT snapshot_id, prev_snapshot_id, section, change_type, entity, old_value, new_value, detected_at FROM changes ORDER BY id")?,
            rows(conn, "SELECT count(*) FROM source_catalogs")?,
            rows(conn, "SELECT name, active FROM streets ORDER BY name")?,
        ))
    })?;
    let latest = match db.latest_snapshot()? {
        None => Value::Null,
        Some(row) => {
            let mut data = data_dict(db.snapshot_data(&row, true)?);
            let sql = |v: &SqlValue| from_bridge(&sql_json(v.clone())).unwrap_or(PyValue::Null);
            data.insert("source_update".into(), sql(&row.source_update));
            data.insert("current_week_day_index".into(), sql(&row.week_day_index));
            summary(Some(&PyValue::Dict(data)))
        }
    };
    let catalogs = catalogs.first().and_then(|r| r.get(0)).cloned();
    Ok(
        json!({"runs": runs, "snapshots": snapshots, "changes": changes,
        "catalogs": catalogs, "streets": streets, "latest": latest,
        "catalog_id": db.latest_catalog_id()?}),
    )
}

fn faults(db: &ScriptDb, step: &Map<String, Value>) -> Result<(), String> {
    let mut faults = lock(&db.faults);
    for name in FAULTS {
        match step.get(name) {
            None => {}
            Some(Value::Null) => {
                faults.remove(name);
            }
            Some(e) => {
                let (class, message) = error_spec(e)?;
                faults.insert(name, PyError::new(class, message));
            }
        }
    }
    Ok(())
}

static FOLDERS: AtomicU64 = AtomicU64::new(0);

async fn run(spec: &Value, folder: &std::path::Path) -> Result<Value, String> {
    // The twin's first reads: `spec.get("settings", {})`, then `spec["poller"]`.
    let Some(spec) = spec.as_object() else {
        let class = py_args::PyArg::of(spec).type_name();
        return Err(format!(
            "AttributeError: '{class}' object has no attribute 'get'"
        ));
    };
    let settings = settings(spec.get("settings").unwrap_or(&json!({})))?;
    let first = spec.get("poller").ok_or("KeyError: 'poller'")?;
    let pages: HashMap<String, String> = match spec.get("pages") {
        None => HashMap::new(),
        Some(Value::Object(map)) => (map.iter())
            .map(|(k, v)| {
                Ok((
                    k.clone(),
                    v.as_str().ok_or_else(|| malformed("pages"))?.to_string(),
                ))
            })
            .collect::<Result<_, String>>()?,
        Some(_) => return Err(malformed("pages")),
    };
    let randoms: Vec<f64> = match spec.get("random") {
        None => vec![0.5],
        Some(Value::Array(items)) if !items.is_empty() => (items.iter())
            .map(|r| r.as_f64().ok_or_else(|| malformed("random")))
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(malformed("random")),
    };
    let steps = spec
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| malformed("spec"))?;
    let shared = Arc::new(Shared {
        now: Mutex::new(jiff::Timestamp::from_second(START).map_err(|_| malformed("clock"))?),
        perf: Mutex::new(1000.0),
        randoms,
        random_calls: Mutex::new(0),
        close_timeout: spec.get("close_timeout").and_then(Value::as_f64),
        records: Mutex::default(),
        lines: Mutex::default(),
        waits: Mutex::default(),
        budget: Mutex::new(usize::MAX),
        reached: watch::channel(false).0,
        poller: Mutex::new(Weak::new()),
    });
    let source_id = match spec.get("source_id") {
        None => "dtek-kyiv",
        Some(id) => id.as_str().ok_or_else(|| malformed("source_id"))?,
    };
    let clock_shared = shared.clone();
    let clock: db_rs::port::api::Clock = Arc::new(move || *lock(&clock_shared.now));
    let inner = Database::open_with(folder.join("p.db"), source_id, clock)
        .map_err(|e| format!("{}: {}", e.class, e.message))?;
    let cx = Context {
        db: Arc::new(ScriptDb {
            inner,
            faults: Mutex::default(),
        }),
        settings: Arc::new(settings),
        pages: Arc::new(pages),
        shared: shared.clone(),
    };
    let mut current = match build(&cx, first)? {
        Ok(built) => built,
        Err(e) => {
            return Err(format!(
                "ValueError: {}",
                e["message"].as_str().unwrap_or_default()
            ));
        }
    };
    let mut out = Vec::new();
    for step in steps {
        let map = step.as_object().ok_or_else(|| malformed("step"))?;
        let op = map
            .get("op")
            .and_then(Value::as_str)
            .ok_or_else(|| malformed("step"))?;
        let poller = current.poller.clone();
        let result = match op {
            "poll" => match poller.poll_once().await {
                Ok(result) => json!({ "result": result_json(&result) }),
                Err(e) => json!({"error": e.class, "message": e.message}),
            },
            "new" => match build(&cx, step)? {
                Ok(built) => {
                    current = built;
                    json!({})
                }
                Err(e) => e,
            },
            "cancel_poll" => {
                current.fetcher.entered.send_replace(false);
                let mut entered = current.fetcher.entered.subscribe();
                let p = poller.clone();
                let task = tokio::spawn(async move { p.poll_once().await.map(drop) });
                let _ = entered.wait_for(|e| *e).await;
                task.abort();
                match task.await {
                    Err(e) if e.is_cancelled() => json!({"result": "cancelled"}),
                    _ => json!({"result": "finished"}),
                }
            }
            "loop" => {
                lock(&shared.waits).clear();
                shared.reached.send_replace(false);
                let sleeps = map.get("sleeps").and_then(Value::as_u64);
                let sleeps = sleeps.ok_or_else(|| malformed("loop"))?;
                *lock(&shared.budget) = usize::try_from(sleeps).unwrap_or(usize::MAX);
                let starts = map.get("starts").and_then(Value::as_u64).unwrap_or(1);
                let mut reached = shared.reached.subscribe();
                for _ in 0..starts {
                    poller.start();
                }
                let _ = reached.wait_for(|r| *r).await;
                let running = poller.running();
                poller.stop().await;
                *lock(&shared.budget) = usize::MAX;
                let waits = lock(&shared.waits).clone();
                json!({"waits": waits, "running": [running, poller.running()]})
            }
            "stop" => {
                poller.stop().await;
                json!({})
            }
            "fail" => {
                faults(&cx.db, map)?;
                json!({})
            }
            "save_catalog" => {
                let catalog = py(map.get("catalog").ok_or_else(|| malformed("catalog"))?)?;
                let catalog = Catalog::normalize(&catalog).map_err(|_| malformed("catalog"))?;
                cx.db
                    .inner
                    .save_catalog(&catalog, None)
                    .map_err(|_| malformed("catalog"))?;
                json!({})
            }
            "advance" => {
                let seconds = map.get("seconds").and_then(Value::as_f64);
                let seconds = seconds.ok_or_else(|| malformed("advance"))?;
                let now = *lock(&shared.now);
                *lock(&shared.now) = add_seconds(now, seconds).map_err(|_| malformed("advance"))?;
                json!({})
            }
            "state" => json!({ "state": state(&current) }),
            "db" => {
                json!({ "db": db_state(&cx.db.inner).map_err(|e| format!("{}: {}", e.class, e.message))? })
            }
            _ => return Err(malformed("step")),
        };
        let mut entry = json!({ "op": op });
        for (k, v) in result.as_object().into_iter().flatten() {
            entry[k] = v.clone();
        }
        entry["records"] = Value::Array(std::mem::take(&mut *lock(&shared.records)));
        entry["log"] = Value::Array(std::mem::take(&mut *lock(&shared.lines)));
        out.push(entry);
    }
    *lock(&shared.poller) = Weak::new();
    cx.db.inner.close();
    Ok(Value::Array(out))
}

pub fn script(spec: &Value) -> Result<Value, String> {
    let n = FOLDERS.fetch_add(1, Ordering::SeqCst);
    let name = format!("poller-script-{}-{n}", std::process::id());
    let folder = std::env::temp_dir().join(name);
    std::fs::create_dir_all(&folder).map_err(|e| format!("OSError: {e}"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("RuntimeError: {e}"))?;
    let out = runtime.block_on(run(spec, &folder));
    runtime.shutdown_timeout(Duration::from_secs(1));
    let _ = std::fs::remove_dir_all(&folder);
    out
}
