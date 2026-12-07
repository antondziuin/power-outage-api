//! The harness export `script` (`src/port.rs`): the Rust twin of
//! `record-env/group_lookup_twin.py`, which documents the steps, the scripted responses and what
//! each step observes. Test scaffolding, like `tests/`: it lives outside `src/` and is included
//! with `#[path]`.

use super::api::{
    self, DiscoverOptions, Env, KyivGroupLookup, Limits, LookupBody, LookupHttp, LookupRequest,
    LookupResponse, LookupSettings, RequestPacer, ResolveOptions,
};
use db_rs::port::api::{DEFAULT_SOURCE, Database};
use logs_rs::port::api::{ProviderRequest, RequestError};
use manual_group_override_rs::port::api::Key;
use py_httpx::Headers;
use py_value::bridge::{from_bridge, to_bridge, truthy};
use py_value::{PyError, PyInt, PyValue};
use rusqlite::types::Value;
use serde_json::{Map, Value as Json, json};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, PoisonError};
use tokio::sync::Notify;

struct Malformed;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What an async step observes (the twin's `obs`).
#[derive(Default)]
struct Obs {
    requests: Vec<Json>,
    sleeps: Vec<Json>,
    events: Vec<Json>,
    eligible_calls: i64,
    provider: Vec<Json>,
    logs: Vec<Json>,
    during: Vec<Json>,
}

type Shared = Arc<Mutex<Obs>>;

struct Frame {
    obs: Shared,
    cancel: Arc<Notify>,
}

enum Chunk {
    Bytes(Vec<u8>),
    Hang,
    Raise(String, String),
}

enum Spec {
    Hang,
    Cancel,
    Raise(String, String, Option<Vec<Json>>),
    Answer {
        status: i64,
        reason: Option<Vec<u8>>,
        headers: Headers,
        chunks: Vec<Chunk>,
        during: Option<Vec<Json>>,
    },
}

#[derive(Default)]
struct Harness {
    folder: PathBuf,
    clock: Mutex<i64>,
    counter: AtomicU64,
    queue: Mutex<VecDeque<Spec>>,
    dbs: Mutex<HashMap<String, Arc<Database>>>,
    lookups: Mutex<HashMap<String, Arc<KyivGroupLookup<Mock>>>>,
    stack: Mutex<Vec<Frame>>,
    limits: Mutex<Limits>,
    /// A nested step was malformed (the twin's `Malformed` crosses the transport).
    malformed: AtomicBool,
}

impl Harness {
    /// The observation of the innermost running step (a throwaway one outside any).
    fn top(&self) -> Shared {
        lock(&self.stack)
            .last()
            .map_or_else(Shared::default, |f| Arc::clone(&f.obs))
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Harness>>> = const { RefCell::new(None) };
}

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.target() == "dtek.group_lookup" && metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let level = match record.level() {
            log::Level::Error => "ERROR",
            log::Level::Warn => "WARNING",
            _ => "INFO",
        };
        let entry = json!([level, record.args().to_string()]);
        CURRENT.with(|h| {
            if let Some(h) = h.borrow().as_ref() {
                lock(&h.top()).logs.push(entry);
            }
        });
    }

    fn flush(&self) {}
}

fn install_logger() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if log::set_logger(&Capture).is_ok() {
            log::set_max_level(log::LevelFilter::Info);
        }
    });
}

// ---------- the scripted transport ----------

#[derive(Clone)]
struct Mock(Arc<Harness>);

struct Body(VecDeque<Chunk>);

impl LookupBody for Body {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, (String, String)> {
        match self.0.pop_front() {
            None => Ok(None),
            Some(Chunk::Bytes(b)) => Ok(Some(b)),
            Some(Chunk::Hang) => std::future::pending().await,
            Some(Chunk::Raise(c, m)) => Err((c, m)),
        }
    }
}

type Boxed<T> = Pin<Box<dyn Future<Output = T> + Send>>;

impl LookupHttp for Mock {
    type Body = Body;

    async fn get(&self, request: LookupRequest) -> Result<LookupResponse<Body>, (String, String)> {
        let h = &self.0;
        let obs = h.top();
        let mut headers: Vec<Json> = request
            .headers
            .iter()
            .map(|(k, v)| json!([k.to_ascii_lowercase(), v]))
            .collect();
        headers.sort_by_key(Json::to_string);
        lock(&obs).requests.push(json!([request.url, headers]));
        let spec = lock(&h.queue).pop_front();
        let Some(spec) = spec else {
            return Err(("ConnectError".into(), "no scripted response".into()));
        };
        let during = match &spec {
            Spec::Raise(_, _, d) | Spec::Answer { during: d, .. } => d.clone(),
            _ => None,
        };
        for item in during.unwrap_or_default() {
            let result = run(Arc::clone(h), item).await;
            match result {
                Ok(result) => lock(&obs).during.push(result),
                Err(Malformed) => {
                    h.malformed.store(true, Ordering::SeqCst);
                    return Err(("Malformed".into(), String::new()));
                }
            }
        }
        match spec {
            Spec::Hang => std::future::pending().await,
            Spec::Cancel => {
                if let Some(frame) = lock(&h.stack).last() {
                    frame.cancel.notify_one();
                }
                std::future::pending().await
            }
            Spec::Raise(class, message, _) => Err((class, message)),
            Spec::Answer {
                status,
                reason,
                headers,
                chunks,
                ..
            } => {
                let body = Body(chunks.into());
                Ok(LookupResponse {
                    status,
                    reason,
                    headers,
                    body,
                })
            }
        }
    }
}

const TRANSPORT_ERRORS: [&str; 4] = [
    "ConnectError",
    "ReadTimeout",
    "ReadError",
    "RemoteProtocolError",
];

fn unhex(value: &Json) -> Result<Vec<u8>, Malformed> {
    let text = value.as_str().ok_or(Malformed)?;
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return Err(Malformed);
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).map_err(|_| Malformed))
        .collect()
}

fn raised(spec: &Map<String, Json>) -> Result<(String, String), Malformed> {
    let class = spec.get("raise").and_then(Json::as_str).ok_or(Malformed)?;
    let message = spec
        .get("message")
        .and_then(Json::as_str)
        .ok_or(Malformed)?;
    if !TRANSPORT_ERRORS.contains(&class) {
        return Err(Malformed);
    }
    Ok((class.into(), message.into()))
}

fn chunk_of(spec: &Json) -> Result<Chunk, Malformed> {
    match spec {
        Json::String(_) => Ok(Chunk::Bytes(unhex(spec)?)),
        Json::Object(m) if m.len() == 1 && m.get("hang") == Some(&Json::Bool(true)) => {
            Ok(Chunk::Hang)
        }
        Json::Object(m) if m.len() == 1 && m.contains_key("fill") => {
            let fill = m.get("fill").and_then(Json::as_array).ok_or(Malformed)?;
            let byte = fill.first().and_then(Json::as_u64).filter(|b| *b < 256);
            let count = fill.get(1).and_then(Json::as_u64).filter(|c| *c <= 4 << 20);
            match (byte, count, fill.len()) {
                (Some(b), Some(c), 2) => Ok(Chunk::Bytes(vec![b as u8; c as usize])),
                _ => Err(Malformed),
            }
        }
        Json::Object(m) if m.len() == 2 => {
            let (c, msg) = raised(m)?;
            Ok(Chunk::Raise(c, msg))
        }
        _ => Err(Malformed),
    }
}

fn response_of(spec: &Json) -> Result<Spec, Malformed> {
    let m = spec.as_object().ok_or(Malformed)?;
    if m.len() == 1 && m.get("hang") == Some(&Json::Bool(true)) {
        return Ok(Spec::Hang);
    }
    if m.len() == 1 && m.get("cancel") == Some(&Json::Bool(true)) {
        return Ok(Spec::Cancel);
    }
    let during = match m.get("during") {
        None | Some(Json::Null) => None,
        Some(Json::Array(steps)) => Some(steps.clone()),
        Some(_) => return Err(Malformed),
    };
    if m.contains_key("raise") {
        if m.keys()
            .any(|k| !["raise", "message", "during"].contains(&k.as_str()))
        {
            return Err(Malformed);
        }
        let (class, message) = raised(m)?;
        return Ok(Spec::Raise(class, message, during));
    }
    let allowed = ["status", "reason", "headers", "chunks", "during"];
    if m.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(Malformed);
    }
    let status = m
        .get("status")
        .filter(|s| s.is_i64())
        .and_then(Json::as_i64)
        .ok_or(Malformed)?;
    let reason = m.get("reason").map(unhex).transpose()?;
    let empty = Vec::new();
    let mut raw = Vec::new();
    for pair in m
        .get("headers")
        .map_or(Ok(&empty), |h| h.as_array().ok_or(Malformed))?
    {
        match pair.as_array().map(Vec::as_slice) {
            Some([k, v]) => raw.push((unhex(k)?, unhex(v)?)),
            _ => return Err(Malformed),
        }
    }
    let chunks = m
        .get("chunks")
        .map_or(Ok(&empty), |c| c.as_array().ok_or(Malformed))?;
    let chunks = chunks.iter().map(chunk_of).collect::<Result<_, _>>()?;
    Ok(Spec::Answer {
        status,
        reason,
        headers: Headers { raw },
        chunks,
        during,
    })
}

// ---------- arguments ----------

fn key_of(value: &Json, size: usize) -> Result<Vec<String>, Malformed> {
    let items = value
        .as_array()
        .filter(|a| a.len() == size)
        .ok_or(Malformed)?;
    items
        .iter()
        .map(|v| v.as_str().map(String::from).ok_or(Malformed))
        .collect()
}

fn key4(value: &Json) -> Result<Key, Malformed> {
    let k = key_of(value, 4)?;
    Ok([k[0].clone(), k[1].clone(), k[2].clone(), k[3].clone()])
}

/// A finite float, or an int that fits in 64 bits (the twin's `is_number`).
fn number(value: &Json) -> Option<f64> {
    match value {
        Json::Number(n) if n.is_i64() => n.as_i64().map(|i| i as f64),
        Json::Number(n) if n.is_f64() => n.as_f64(),
        Json::Object(_) => match from_bridge(value) {
            Ok(PyValue::Float(x)) if x.is_finite() => Some(x),
            _ => None,
        },
        _ => None,
    }
}

fn value_error(text: &str) -> PyError {
    PyError::new("ValueError", text)
}

/// A Python number argument as `math.isfinite` and the comparisons see it: `Err` for a bool or
/// a non-number (`ValueError` with `message`) or an int too large for a float (`OverflowError`).
fn numeric(value: &PyValue, message: &str) -> Result<f64, PyError> {
    match value {
        PyValue::Int(PyInt::Small(i)) => Ok(*i as f64),
        PyValue::Int(PyInt::Big(t)) => match t.parse::<f64>() {
            Ok(x) if x.is_finite() => Ok(x),
            _ => Err(PyError::new(
                "OverflowError",
                "int too large to convert to float",
            )),
        },
        PyValue::Float(x) => Ok(*x),
        _ => Err(value_error(message)),
    }
}

/// `request_delay_seconds` as `_validate_delay` checks it.
fn delay_of(kw: &Map<String, Json>) -> Result<f64, PyError> {
    let Some(value) = kw.get("request_delay_seconds") else {
        return Ok(0.0);
    };
    let value = from_bridge(value).map_err(|_| value_error(api::DELAY_ERROR))?;
    let x = numeric(&value, api::DELAY_ERROR)?;
    api::validate_delay(x).map(|()| x)
}

/// `refresh_after_seconds`, `verified_ids` and `request_delay_seconds` after their checks.
type Checked = (Option<f64>, Option<(PyInt, PyInt)>, f64);

/// The checks of `resolve` on `refresh_after_seconds` and `verified_ids`, in its order.
fn resolve_args(kw: &Map<String, Json>) -> Result<Checked, PyError> {
    let refresh = match kw.get("refresh_after_seconds") {
        None | Some(Json::Null) => None,
        Some(v) => {
            let v = from_bridge(v).map_err(|_| value_error(api::REFRESH_ERROR))?;
            let x = numeric(&v, api::REFRESH_ERROR)?;
            if !x.is_finite() || x < 0.0 {
                return Err(value_error(api::REFRESH_ERROR));
            }
            Some(x)
        }
    };
    let ids = match kw.get("verified_ids") {
        None | Some(Json::Null) => None,
        Some(v) => {
            let items = v
                .get("$tuple")
                .and_then(Json::as_array)
                .filter(|_| v.as_object().is_some_and(|m| m.len() == 1));
            let int = |j: &Json| match from_bridge(j) {
                Ok(PyValue::Int(ref i)) if i.saturating_i64() > 0 => Some(i.clone()),
                _ => None,
            };
            match items.map(Vec::as_slice) {
                Some([a, b]) => match (int(a), int(b)) {
                    (Some(a), Some(b)) => Some((a, b)),
                    _ => return Err(value_error(api::IDS_ERROR)),
                },
                _ => return Err(value_error(api::IDS_ERROR)),
            }
        }
    };
    Ok((refresh, ids, delay_of(kw)?))
}

fn eligible_of(
    value: Option<&Json>,
    obs: &Shared,
) -> Result<Option<Box<api::Eligible>>, Malformed> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let answers: Vec<bool> = value
        .as_array()
        .ok_or(Malformed)?
        .iter()
        .map(|v| v.as_bool().ok_or(Malformed))
        .collect::<Result<_, _>>()?;
    if answers.is_empty() {
        return Err(Malformed);
    }
    let answers = Mutex::new(VecDeque::from(answers));
    let obs = Arc::clone(obs);
    Ok(Some(Box::new(move || {
        lock(&obs).eligible_calls += 1;
        let mut answers = lock(&answers);
        if answers.len() > 1 {
            answers.pop_front().unwrap_or(true)
        } else {
            answers.front().copied().unwrap_or(true)
        }
    })))
}

struct Pacer {
    obs: Shared,
    abort_on: Option<i64>,
    entered: AtomicI64,
    /// The exit (counted from 1) that raises, and the class it raises.
    exit_raise: Option<(i64, &'static str)>,
    exited: AtomicI64,
}

impl RequestPacer for Pacer {
    fn enter(&self) -> Pin<Box<dyn Future<Output = Result<(), api::LookupError>> + Send + '_>> {
        Box::pin(async move {
            lock(&self.obs).events.push(json!("enter"));
            let n = self.entered.fetch_add(1, Ordering::SeqCst) + 1;
            if self.abort_on == Some(n) {
                return Err(api::LookupError::Lookup("_LookupAborted", "pacer aborted"));
            }
            Ok(())
        })
    }

    fn exit(&self) {
        let _ = self.exit_checked();
    }

    fn exit_checked(&self) -> Result<(), api::LookupError> {
        lock(&self.obs).events.push(json!("exit"));
        let n = self.exited.fetch_add(1, Ordering::SeqCst) + 1;
        match self.exit_raise {
            Some((at, class)) if at == n => Err(api::LookupError::Py(PyError::new(
                class,
                "pacer exit failed",
            ))),
            _ => Ok(()),
        }
    }
}

fn pacer_of(value: Option<&Json>, obs: &Shared) -> Result<Option<Pacer>, Malformed> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let m = value.as_object().ok_or(Malformed)?;
    if m.keys().any(|k| k != "abort_on" && k != "exit_raise") {
        return Err(Malformed);
    }
    let abort_on = match m.get("abort_on").ok_or(Malformed)? {
        Json::Null => None,
        n if n.is_i64() => n.as_i64(),
        _ => return Err(Malformed),
    };
    let exit_raise = match m.get("exit_raise").map(|v| v.as_array().map(Vec::as_slice)) {
        None => None,
        Some(Some([n, class])) => {
            let class = match class.as_str() {
                Some("RuntimeError") => "RuntimeError",
                Some("ValueError") => "ValueError",
                _ => return Err(Malformed),
            };
            Some((n.as_i64().ok_or(Malformed)?, class))
        }
        Some(_) => return Err(Malformed),
    };
    Ok(Some(Pacer {
        obs: Arc::clone(obs),
        abort_on,
        entered: AtomicI64::new(0),
        exit_raise,
        exited: AtomicI64::new(0),
    }))
}

fn kwargs<'a>(value: &'a Json, names: &[&str]) -> Result<&'a Map<String, Json>, Malformed> {
    let m = value.as_object().ok_or(Malformed)?;
    if m.keys().any(|k| !names.contains(&k.as_str())) {
        return Err(Malformed);
    }
    Ok(m)
}

fn named<T: Clone>(table: &Mutex<HashMap<String, T>>, name: &Json) -> Result<T, Malformed> {
    let name = name.as_str().ok_or(Malformed)?;
    lock(table).get(name).cloned().ok_or(Malformed)
}

fn file_name(value: &Json) -> Result<&str, Malformed> {
    let name = value.as_str().ok_or(Malformed)?;
    if name.is_empty() || name.contains(['/', '\\', ':']) || name.contains("..") {
        return Err(Malformed);
    }
    Ok(name)
}

fn provider(request: &ProviderRequest) -> Json {
    let error = request.error.as_ref().map(|e| match e {
        RequestError::Exception { name, message, .. } => json!([name, message]),
        RequestError::Text(t) => json!(t),
    });
    json!({
        "source_id": request.source_id, "operation": request.operation, "transport": request.transport,
        "channel": request.channel, "attempt": request.attempt, "status": request.status,
        "duration_ms": request.duration_ms, "target": request.target, "reason": request.reason,
        "error": error, "error_code": request.error_code,
    })
}

fn env(h: &Arc<Harness>) -> Env {
    let (clock, token, sleep, record) =
        (Arc::clone(h), Arc::clone(h), Arc::clone(h), Arc::clone(h));
    Env {
        clock: Arc::new(move || {
            py_datetime::Naive::from_unix_us(*lock(&clock.clock)).unwrap_or(py_datetime::Naive(0))
        }),
        token: Arc::new(move || {
            format!("{:032x}", token.counter.fetch_add(1, Ordering::SeqCst) + 1)
        }),
        sleep: Arc::new(move |seconds| {
            lock(&sleep.top()).sleeps.push(json!(seconds));
            Box::pin(tokio::task::yield_now())
        }),
        record: Arc::new(move |request| lock(&record.top()).provider.push(provider(&request))),
        limits: *lock(&h.limits),
    }
}

fn cell(value: Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Integer(i) => json!(i),
        // The bindings' float markers: NaN, infinities and -0.0 as the recorder writes them.
        Value::Real(x) => to_bridge(&PyValue::Float(x)),
        Value::Text(t) => json!(t),
        Value::Blob(b) => json!({ "$bytes": b }),
    }
}

fn dump(db: &Database) -> Result<Json, PyError> {
    let tables = [
        ("address_group_lookup_cache", "1,2,3,4"),
        ("address_group_lookup_budget", "1"),
        ("address_group_overrides", "1,2,3,4"),
    ];
    db.read(|conn| {
        let mut out = Map::new();
        for (table, order) in tables {
            let Ok(mut stmt) = conn.prepare(&format!("SELECT * FROM {table} ORDER BY {order}"))
            else {
                continue;
            };
            let width = stmt.column_count();
            let rows = stmt
                .query_map([], |r| {
                    (0..width)
                        .map(|i| r.get::<_, Value>(i).map(cell))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .and_then(|rows| rows.collect::<rusqlite::Result<Vec<_>>>())
                .map_err(|e| py_sqlite::error(&e))?;
            out.insert(table.into(), json!(rows));
        }
        Ok(Json::Object(out))
    })
}

fn hint(found: Option<api::GroupHint>) -> Json {
    found.map_or(Json::Null, |h| to_bridge(&h.to_py()))
}

fn text(e: &PyError) -> Json {
    json!({ "error": e.to_string() })
}

/// Runs an async step as a cancellable task; its observation.
async fn observe(h: &Arc<Harness>, obs: Shared, run: Boxed<Result<Json, String>>) -> Json {
    let cancel = Arc::new(Notify::new());
    lock(&h.stack).push(Frame {
        obs: Arc::clone(&obs),
        cancel: Arc::clone(&cancel),
    });
    let outcome = tokio::select! {
        r = run => Some(r),
        () = cancel.notified() => None,
    };
    lock(&h.stack).pop();
    let (result, error) = match outcome {
        Some(Ok(v)) => (v, Json::Null),
        Some(Err(e)) => (Json::Null, json!(e)),
        None => (Json::Null, json!("CancelledError: ")),
    };
    let o = std::mem::take(&mut *lock(&obs));
    json!({
        "result": result, "error": error, "requests": o.requests, "sleeps": o.sleeps,
        "events": o.events, "eligible_calls": o.eligible_calls, "provider": o.provider,
        "logs": o.logs, "during": o.during,
    })
}

fn async_step(h: &Arc<Harness>, op: &str, args: &[Json]) -> Result<Option<Boxed<Json>>, Malformed> {
    let h2 = Arc::clone(h);
    let obs = Shared::default();
    let run: Boxed<Result<Json, String>> = match (op, args) {
        ("resolve", [name, key, kw]) => {
            let lookup = named(&h.lookups, name)?;
            let key = key4(key)?;
            let names = [
                "refresh_after_seconds",
                "verified_ids",
                "eligible",
                "request_pacer",
                "request_delay_seconds",
            ];
            let kw = kwargs(kw, &names)?;
            let eligible = eligible_of(kw.get("eligible"), &obs)?;
            let pacer = pacer_of(kw.get("request_pacer"), &obs)?;
            let checked = resolve_args(kw);
            Box::pin(async move {
                let (refresh, ids, delay, refused) = match checked {
                    Ok((r, i, d)) => (r, i, d, None),
                    Err(e) => (None, None, 0.0, Some(e)),
                };
                let options = ResolveOptions {
                    refresh_after_seconds: refresh,
                    verified_ids: ids,
                    eligible: eligible.as_deref(),
                    request_pacer: pacer.as_ref().map(|p| p as &dyn RequestPacer),
                    request_delay_seconds: delay,
                    refused,
                };
                lookup
                    .resolve(&key, options)
                    .await
                    .map(hint)
                    .map_err(|e| e.to_text())
            })
        }
        ("discover", [name, place, kw]) => {
            let lookup = named(&h.lookups, name)?;
            let place = key_of(place, 3)?;
            let kw = kwargs(kw, &["eligible", "request_pacer", "request_delay_seconds"])?;
            let eligible = eligible_of(kw.get("eligible"), &obs)?;
            let pacer = pacer_of(kw.get("request_pacer"), &obs)?;
            let delay = delay_of(kw);
            Box::pin(async move {
                let (delay, refused) = match delay {
                    Ok(d) => (d, None),
                    Err(e) => (0.0, Some(e)),
                };
                let options = DiscoverOptions {
                    eligible: eligible.as_deref(),
                    request_pacer: pacer.as_ref().map(|p| p as &dyn RequestPacer),
                    request_delay_seconds: delay,
                    refused,
                };
                let found = lookup
                    .discover_houses(&place[0], &place[1], &place[2], options)
                    .await;
                let (street_id, houses) = found.map_err(|e| e.to_text())?;
                let houses: Vec<Json> = houses
                    .iter()
                    .map(
                        |h| json!({ "id": to_bridge(&PyValue::Int(h.id.clone())), "name": h.name }),
                    )
                    .collect();
                Ok(json!([to_bridge(&PyValue::Int(street_id)), houses]))
            })
        }
        ("slot", [name]) => {
            let lookup = named(&h.lookups, name)?;
            Box::pin(async move {
                lookup
                    .request_slot()
                    .await
                    .map(|()| Json::Null)
                    .map_err(|e| e.to_text())
            })
        }
        _ => return Ok(None),
    };
    Ok(Some(Box::pin(async move { observe(&h2, obs, run).await })))
}

fn sync_step(h: &Arc<Harness>, op: &str, args: &[Json]) -> Result<Json, Malformed> {
    let ok = |v: Json| json!({ "ok": v });
    match (op, args) {
        ("clock", [Json::String(iso)]) => {
            let (local, offset) = py_datetime::fromisoformat(iso).ok_or(Malformed)?;
            let utc = local
                .checked_add(-offset.ok_or(Malformed)?)
                .ok_or(Malformed)?;
            *lock(&h.clock) = utc.unix_us();
            Ok(ok(Json::Null))
        }
        ("limits", [Json::Object(m)]) if lock(&h.lookups).is_empty() => {
            let mut limits = lock(&h.limits);
            for (name, value) in m {
                let x = number(value).filter(|x| *x >= 0.0).ok_or(Malformed)?;
                match name.as_str() {
                    "lookup_timeout" => limits.lookup_timeout = x,
                    "request_interval" => limits.request_interval = x,
                    "discovery_timeout" => limits.discovery_timeout = x,
                    _ => return Err(Malformed),
                }
            }
            Ok(ok(Json::Null))
        }
        ("open", [Json::String(name), file]) => {
            let path = h.folder.join(file_name(file)?);
            match Database::open(path, DEFAULT_SOURCE) {
                Ok(db) => {
                    lock(&h.dbs).insert(name.clone(), Arc::new(db));
                    Ok(ok(Json::Null))
                }
                Err(e) => Ok(text(&e)),
            }
        }
        ("close", [name]) => {
            named(&h.dbs, name)?.close();
            Ok(ok(Json::Null))
        }
        ("lookup", [Json::String(name), db, Json::Object(settings)]) => {
            let db = named(&h.dbs, db)?;
            let mut s = LookupSettings::default();
            for (key, value) in settings {
                match key.as_str() {
                    "enabled" => s.enabled = truthy(value),
                    "ttl" => s.cache_ttl_seconds = number(value).ok_or(Malformed)?,
                    "retry" => s.retry_seconds = number(value).ok_or(Malformed)?,
                    _ => return Err(Malformed),
                }
            }
            match KyivGroupLookup::new(db, s, Mock(Arc::clone(h)), env(h)) {
                Ok(lookup) => {
                    lock(&h.lookups).insert(name.clone(), Arc::new(lookup));
                    Ok(ok(Json::Null))
                }
                Err(e) => Ok(text(&e)),
            }
        }
        ("respond", specs) => {
            let specs: Vec<Spec> = specs.iter().map(response_of).collect::<Result<_, _>>()?;
            lock(&h.queue).extend(specs);
            Ok(ok(Json::Null))
        }
        ("cached", [name, key]) => {
            let lookup = named(&h.lookups, name)?;
            Ok(lookup
                .cached(&key4(key)?)
                .map_or_else(|e| text(&e), |f| ok(hint(f))))
        }
        ("cached_group", [db, key, now]) => {
            let db = named(&h.dbs, db)?;
            let key = key4(key)?;
            let now = match now {
                Json::Null => None,
                Json::String(t) => Some(t.clone()),
                Json::Object(m) if m.len() == 1 => {
                    let t = m.get("$datetime").and_then(Json::as_str).ok_or(Malformed)?;
                    py_datetime::fromisoformat(t).ok_or(Malformed)?;
                    Some(t.to_string())
                }
                _ => return Err(Malformed),
            };
            let clock = py_datetime::Naive::from_unix_us(*lock(&h.clock)).ok_or(Malformed)?;
            let found = db.snapshot_read(|conn| {
                if !api::supported(&key) {
                    return Ok(None);
                }
                let at = match &now {
                    None => clock,
                    Some(t) => api::parse_time(t)?,
                };
                api::cached_group_at(conn, &key, at)
            });
            Ok(found.map_or_else(|e| text(&e), |f| ok(hint(f))))
        }
        ("sql", [file, Json::String(script)]) => {
            let path = h.folder.join(file_name(file)?);
            let done = rusqlite::Connection::open(path).and_then(|c| c.execute_batch(script));
            Ok(done.map_or_else(|e| text(&py_sqlite::error(&e)), |()| ok(Json::Null)))
        }
        ("dump", [db]) => {
            let db = named(&h.dbs, db)?;
            Ok(dump(&db).map_or_else(|e| text(&e), ok))
        }
        _ => Err(Malformed),
    }
}

/// One step: `{"ok": ...}` or `{"error": "Class: message"}`.
fn run(h: Arc<Harness>, item: Json) -> Boxed<Result<Json, Malformed>> {
    Box::pin(async move {
        let item = item.as_array().ok_or(Malformed)?;
        let Some((Json::String(op), args)) = item.split_first() else {
            return Err(Malformed);
        };
        if let Some(step) = async_step(&h, op, args)? {
            let observed = step.await;
            if h.malformed.load(Ordering::SeqCst) {
                return Err(Malformed);
            }
            return Ok(json!({ "ok": observed }));
        }
        sync_step(&h, op, args)
    })
}

/// `script(steps)`: one result per step.
pub fn script(steps: &Json) -> Result<Json, String> {
    install_logger();
    let steps = steps.as_array().ok_or("TypeError: steps must be a list")?;
    static FOLDERS: AtomicU64 = AtomicU64::new(0);
    let n = FOLDERS.fetch_add(1, Ordering::SeqCst);
    let folder = std::env::temp_dir().join(format!("group-lookup-rs-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&folder).map_err(|e| format!("OSError: {e}"))?;
    let start = py_datetime::Naive::new(2026, 10, 16, 15, 0, 0, 0).map_or(0, |t| t.unix_us());
    let h = Arc::new(Harness {
        folder: folder.clone(),
        clock: Mutex::new(start),
        ..Harness::default()
    });
    CURRENT.with(|c| *c.borrow_mut() = Some(Arc::clone(&h)));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build();
    let outcome = rt.map_err(|e| format!("OSError: {e}")).and_then(|rt| {
        let mut results = Vec::new();
        for (index, item) in steps.iter().enumerate() {
            let result = rt.block_on(run(Arc::clone(&h), item.clone()));
            results.push(result.map_err(|Malformed| format!("TypeError: malformed step {index}"))?);
        }
        Ok(Json::Array(results))
    });
    CURRENT.with(|c| *c.borrow_mut() = None);
    for db in lock(&h.dbs).values() {
        db.close();
    }
    lock(&h.lookups).clear();
    let _ = std::fs::remove_dir_all(&folder);
    outcome
}
