//! The Rust twin of `record-env/schedule_fallback_twin.py` (`script(steps)`), which documents the
//! steps. Outside `src/`, so gate's size check does not count it.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use config_rs::port::api::Settings;
use db_rs::port::api::{DEFAULT_SOURCE, Database, sqlite_error};
use proxy_rs::port::api::{BoxFuture, ProxyError, Request, Response, Transport};
use py_datetime::Naive;
use py_value::PyValue;
use py_value::bridge::{from_bridge, to_bridge};
use rusqlite::types::Value as Cell;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::api::{
    self, CacheEnv, DefaultCache, FallbackSnapshot, FetchEnv, Row, ScheduleFallbackCache, Tz, When,
};
use super::bindings::{NowArg, parse, snapshot_attrs};

const START: f64 = 1_792_157_400.0;
const TRANSPORT_ERRORS: [&str; 4] = [
    "ConnectError",
    "ReadTimeout",
    "ReadError",
    "RemoteProtocolError",
];

struct Malformed;

type Step = Result<Value, StepError>;

enum StepError {
    Malformed,
    Raised(String),
}

impl From<Malformed> for StepError {
    fn from(_: Malformed) -> Self {
        StepError::Malformed
    }
}

impl From<py_value::PyError> for StepError {
    fn from(e: py_value::PyError) -> Self {
        StepError::Raised(e.to_string())
    }
}

#[derive(Clone)]
enum Spec {
    Hang,
    Hold(String, Box<Spec>),
    Raise(String, String),
    Reply {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        error: Option<(String, String)>,
    },
}

#[derive(Default)]
struct Shared {
    queue: Mutex<VecDeque<Spec>>,
    requests: Mutex<Vec<Value>>,
    holds: Mutex<HashMap<String, watch::Sender<bool>>>,
    parked: AtomicUsize,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn hold(&self, name: &str) -> watch::Receiver<bool> {
        lock(&self.holds)
            .entry(name.to_string())
            .or_insert_with(|| watch::channel(false).0)
            .subscribe()
    }
}

/// Counts a handler waiting for a held or hanging response, until it is dropped.
struct Parked(Arc<Shared>);

impl Parked {
    fn new(shared: &Arc<Shared>) -> Parked {
        shared.parked.fetch_add(1, Ordering::SeqCst);
        Parked(Arc::clone(shared))
    }
}

impl Drop for Parked {
    fn drop(&mut self) {
        self.0.parked.fetch_sub(1, Ordering::SeqCst);
    }
}

/// `httpx.MockTransport(handler)` over the queue of scripted responses.
struct Mock(Arc<Shared>);

impl Transport for Mock {
    fn handle(&self, request: Request) -> BoxFuture<'_, Result<Response, ProxyError>> {
        let shared = Arc::clone(&self.0);
        Box::pin(async move {
            let t = request.timeout;
            let headers: Vec<Value> = request.headers.iter().map(|(k, v)| json!([k, v])).collect();
            lock(&shared.requests).push(json!({
                "method": request.method, "url": request.url.to_string(), "headers": headers,
                "timeout": [t.connect, t.read, t.write, t.pool],
            }));
            let next = lock(&shared.queue).pop_front();
            let mut spec =
                next.ok_or_else(|| ProxyError::new("ConnectError", "no scripted response"))?;
            if let Spec::Hold(name, inner) = spec {
                let mut released = shared.hold(&name);
                let _parked = Parked::new(&shared);
                let _ = released.wait_for(|r| *r).await;
                spec = *inner;
            }
            match spec {
                Spec::Raise(class, message) => Err(ProxyError::new(&class, message)),
                Spec::Reply {
                    status,
                    headers,
                    body,
                    error,
                } => {
                    let mut response = Response::new(status, headers, body);
                    response.body_error = error.map(|(c, m)| ProxyError::new(&c, m));
                    Ok(response)
                }
                Spec::Hang | Spec::Hold(..) => {
                    let _parked = Parked::new(&shared);
                    std::future::pending::<()>().await;
                    Err(ProxyError::new("ConnectError", "no scripted response"))
                }
            }
        })
    }
}

fn text(v: &Value) -> Result<&str, Malformed> {
    v.as_str().ok_or(Malformed)
}

fn number(v: &Value) -> Result<f64, Malformed> {
    match v {
        Value::Number(n) if n.as_i64().is_some() || n.is_f64() => n.as_f64().ok_or(Malformed),
        Value::Object(_) => match from_bridge(v) {
            Ok(PyValue::Float(x)) if x.is_finite() => Ok(x),
            _ => Err(Malformed),
        },
        _ => Err(Malformed),
    }
}

fn raise_of(v: &Value) -> Result<(String, String), Malformed> {
    let map = v.as_object().ok_or(Malformed)?;
    let class = map.get("raise").and_then(Value::as_str).ok_or(Malformed)?;
    let message = map
        .get("message")
        .and_then(Value::as_str)
        .ok_or(Malformed)?;
    if map.len() != 2 || !TRANSPORT_ERRORS.contains(&class) {
        return Err(Malformed);
    }
    Ok((class.into(), message.into()))
}

fn body_of(parts: &Value) -> Result<Vec<u8>, Malformed> {
    let mut out = Vec::new();
    for part in parts.as_array().ok_or(Malformed)? {
        match part {
            Value::String(s) => out.extend(s.as_bytes()),
            Value::Object(m) if m.len() == 1 && m.contains_key("hex") => {
                let hex = text(&m["hex"])?;
                if hex.len() % 2 != 0 {
                    return Err(Malformed);
                }
                for i in (0..hex.len()).step_by(2) {
                    out.push(
                        u8::from_str_radix(hex.get(i..i + 2).ok_or(Malformed)?, 16)
                            .map_err(|_| Malformed)?,
                    );
                }
            }
            Value::Object(m) if m.len() == 1 && m.contains_key("fill") => {
                let fill = m["fill"].as_array().ok_or(Malformed)?;
                let (Some(byte), Some(count)) = (
                    fill.first()
                        .and_then(Value::as_u64)
                        .and_then(|b| u8::try_from(b).ok()),
                    fill.get(1).and_then(Value::as_u64),
                ) else {
                    return Err(Malformed);
                };
                if fill.len() != 2 || count > 8 * 1024 * 1024 {
                    return Err(Malformed);
                }
                out.extend(std::iter::repeat_n(byte, count as usize));
            }
            _ => return Err(Malformed),
        }
    }
    Ok(out)
}

fn spec_of(v: &Value) -> Result<Spec, Malformed> {
    let map = v.as_object().ok_or(Malformed)?;
    if map.len() == 1 && map.get("hang") == Some(&Value::Bool(true)) {
        return Ok(Spec::Hang);
    }
    if map.contains_key("hold") {
        if map.len() != 2 {
            return Err(Malformed);
        }
        let name = text(&map["hold"])?.to_string();
        let inner = spec_of(map.get("response").ok_or(Malformed)?)?;
        return Ok(Spec::Hold(name, Box::new(inner)));
    }
    if map.contains_key("raise") {
        let (class, message) = raise_of(v)?;
        return Ok(Spec::Raise(class, message));
    }
    let allowed = ["status", "headers", "body", "error"];
    let status = map.get("status").and_then(Value::as_u64).ok_or(Malformed)?;
    if !map.keys().all(|k| allowed.contains(&k.as_str())) || !(100..=999).contains(&status) {
        return Err(Malformed);
    }
    let mut headers = Vec::new();
    for pair in map
        .get("headers")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
    {
        let pair = pair.as_array().ok_or(Malformed)?;
        let (Some(k), Some(v)) = (
            pair.first().and_then(Value::as_str),
            pair.get(1).and_then(Value::as_str),
        ) else {
            return Err(Malformed);
        };
        let latin1 = |s: &str| s.chars().all(|c| (c as u32) < 256);
        if pair.len() != 2 || !latin1(k) || !latin1(v) {
            return Err(Malformed);
        }
        headers.push((k.to_string(), v.to_string()));
    }
    let body = match map.get("body") {
        Some(parts) => body_of(parts)?,
        None => Vec::new(),
    };
    let error = match map.get("error") {
        None | Some(Value::Null) => None,
        Some(e) => Some(raise_of(e)?),
    };
    Ok(Spec::Reply {
        status: status as u16,
        headers,
        body,
        error,
    })
}

fn snapshot(snap: &FallbackSnapshot) -> Result<Value, String> {
    snapshot_attrs(snap, json!(snap.fetched_at.iso()))
}

fn outcome(result: Result<FallbackSnapshot, py_value::PyError>) -> Value {
    match result.map_err(|e| e.to_string()).and_then(|s| snapshot(&s)) {
        Ok(value) => json!({"result": value}),
        Err(text) => json!({"error": text}),
    }
}

fn cell(value: &Cell) -> Value {
    match value {
        Cell::Null => Value::Null,
        Cell::Integer(i) => json!(i),
        Cell::Real(x) => to_bridge(&PyValue::Float(*x)),
        Cell::Text(t) => json!(t),
        Cell::Blob(b) => json!({ "$bytes": b }),
    }
}

fn row_json(row: &Row) -> Value {
    Value::Object(
        row.0
            .iter()
            .map(|(k, v)| (k.clone(), cell(v)))
            .collect::<Map<_, _>>(),
    )
}

/// A cache, a source id, settings and `previous` of a fetch step.
type FetchArgs = (
    Arc<ScheduleFallbackCache>,
    String,
    Arc<Settings>,
    Option<PyValue>,
);

enum TaskSlot {
    Running(JoinHandle<Value>),
    Done(Value),
}

struct State {
    folder: PathBuf,
    clock: Arc<Mutex<f64>>,
    counter: Arc<AtomicU64>,
    shared: Arc<Shared>,
    dbs: HashMap<String, Arc<Database>>,
    caches: HashMap<String, Arc<ScheduleFallbackCache>>,
    own: Vec<Arc<ScheduleFallbackCache>>,
    tasks: HashMap<String, TaskSlot>,
    default: DefaultCache,
    now_secs: f64,
}

impl State {
    fn env(&self, clock: api::Clock) -> CacheEnv {
        let counter = Arc::clone(&self.counter);
        CacheEnv {
            clock,
            token: Arc::new(move || format!("{:032x}", counter.fetch_add(1, Ordering::SeqCst) + 1)),
            fetch: FetchEnv {
                transport: Some(Arc::new(Mock(Arc::clone(&self.shared)))),
                ssl_env: Arc::new(|_: &str| None),
                blocking: Default::default(),
            },
        }
    }

    fn script_env(&self) -> CacheEnv {
        let clock = Arc::clone(&self.clock);
        self.env(Arc::new(move || *lock(&clock)))
    }

    fn settings_of(&self, v: &Value) -> Result<Arc<Settings>, Malformed> {
        let map = v.as_object().ok_or(Malformed)?;
        let vars: std::collections::BTreeMap<String, String> = Default::default();
        let mut settings =
            Settings::from_vars(&vars, std::path::Path::new(".")).map_err(|_| Malformed)?;
        for (name, item) in map {
            match name.as_str() {
                "schedule_fallback_enabled" => {
                    settings.schedule_fallback_enabled = item.as_bool().ok_or(Malformed)?;
                }
                "request_timeout" => {
                    let x = number(item)?;
                    if x <= 0.0 {
                        return Err(Malformed);
                    }
                    settings.request_timeout = x;
                }
                "schedule_fallback_max_age_seconds" => {
                    let x = number(item)?;
                    if !(60.0..=86400.0).contains(&x) {
                        return Err(Malformed);
                    }
                    settings.schedule_fallback_max_age_seconds = x;
                }
                _ => return Err(Malformed),
            }
        }
        Ok(Arc::new(settings))
    }

    fn named<'a, T>(table: &'a HashMap<String, T>, name: &Value) -> Result<&'a T, Malformed> {
        table.get(text(name)?).ok_or(Malformed)
    }

    fn fetch_args(&self, args: &[Value]) -> Result<FetchArgs, Malformed> {
        if args.len() != 4 {
            return Err(Malformed);
        }
        let cache = Arc::clone(Self::named(&self.caches, &args[0])?);
        let source = text(&args[1])?.to_string();
        let previous = match &args[3] {
            Value::Null => None,
            v => Some(from_bridge(v).map_err(|_| Malformed)?),
        };
        Ok((cache, source, self.settings_of(&args[2])?, previous))
    }

    fn background(&self) -> usize {
        let started = self
            .tasks
            .values()
            .filter(|t| matches!(t, TaskSlot::Running(h) if !h.is_finished()))
            .count();
        let mut caches: Vec<Arc<ScheduleFallbackCache>> = Vec::new();
        for cache in self
            .caches
            .values()
            .chain(&self.own)
            .cloned()
            .chain(self.default.get())
        {
            if !caches.iter().any(|c| Arc::ptr_eq(c, &cache)) {
                caches.push(cache);
            }
        }
        started + caches.iter().map(|c| c.tasks()).sum::<usize>()
    }

    async fn idle(&self) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
            if self.background() <= self.shared.parked.load(Ordering::SeqCst) {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err("RuntimeError: the script did not become idle".into());
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    async fn wait(&mut self, name: &Value, cancel: bool) -> Step {
        let name = text(name)?.to_string();
        let slot = self.tasks.remove(&name).ok_or(Malformed)?;
        let value = match slot {
            TaskSlot::Done(v) => v,
            TaskSlot::Running(handle) => {
                if cancel {
                    handle.abort();
                }
                handle
                    .await
                    .unwrap_or_else(|_| json!({"error": "CancelledError: "}))
            }
        };
        self.tasks.insert(name, TaskSlot::Done(value.clone()));
        Ok(value)
    }

    async fn step(&mut self, op: &str, args: &[Value]) -> Step {
        match (op, args.len()) {
            ("clock", 1) => {
                *lock(&self.clock) = number(&args[0])?;
                Ok(Value::Null)
            }
            ("advance", 1) => {
                *lock(&self.clock) += number(&args[0])?;
                Ok(Value::Null)
            }
            ("open", 2) => {
                let (name, file) = (text(&args[0])?, text(&args[1])?);
                let path = if file == ":memory:" {
                    PathBuf::from(":memory:")
                } else if file.is_empty() || file.contains(['/', '\\', ':']) || file.contains("..")
                {
                    return Err(Malformed.into());
                } else {
                    self.folder.join(file)
                };
                let db = Database::open(&path, DEFAULT_SOURCE)?;
                self.dbs.insert(name.to_string(), Arc::new(db));
                Ok(Value::Null)
            }
            ("close", 1) => {
                Self::named(&self.dbs, &args[0])?.close();
                Ok(Value::Null)
            }
            ("cache", 2) => {
                let name = text(&args[0])?.to_string();
                let db = Arc::clone(Self::named(&self.dbs, &args[1])?);
                let cache = ScheduleFallbackCache::with_env(db, self.script_env())?;
                self.caches.insert(name, cache);
                Ok(Value::Null)
            }
            ("respond", _) => {
                let specs = args.iter().map(spec_of).collect::<Result<Vec<_>, _>>()?;
                lock(&self.shared.queue).extend(specs);
                Ok(Value::Null)
            }
            ("release", 1) => {
                let name = text(&args[0])?;
                let mut holds = lock(&self.shared.holds);
                let sender = holds
                    .entry(name.to_string())
                    .or_insert_with(|| watch::channel(false).0);
                sender.send_replace(true);
                Ok(Value::Null)
            }
            ("fetch", 4) => {
                let (cache, source, settings, previous) = self.fetch_args(args)?;
                Ok(outcome(cache.fetch(&source, settings, previous).await))
            }
            ("fetch_many", 5) => {
                let n = args[0]
                    .as_u64()
                    .filter(|n| (1..=200).contains(n))
                    .ok_or(Malformed)?;
                let (cache, source, settings, previous) = self.fetch_args(&args[1..])?;
                let mut counted: Vec<(Value, u64)> = Vec::new();
                for _ in 0..n {
                    let item = outcome(
                        cache
                            .fetch(&source, Arc::clone(&settings), previous.clone())
                            .await,
                    );
                    match counted.iter_mut().find(|(v, _)| *v == item) {
                        Some(entry) => entry.1 += 1,
                        None => counted.push((item, 1)),
                    }
                }
                Ok(Value::Array(
                    counted.into_iter().map(|(v, n)| json!([v, n])).collect(),
                ))
            }
            ("start", 5) => {
                let name = text(&args[0])?.to_string();
                if self.tasks.contains_key(&name) {
                    return Err(Malformed.into());
                }
                let (cache, source, settings, previous) = self.fetch_args(&args[1..])?;
                let handle =
                    tokio::spawn(
                        async move { outcome(cache.fetch(&source, settings, previous).await) },
                    );
                self.tasks.insert(name, TaskSlot::Running(handle));
                Ok(Value::Null)
            }
            ("wait", 1) => self.wait(&args[0], false).await,
            ("cancel", 1) => self.wait(&args[0], true).await,
            ("tasks", 1) => Ok(json!(Self::named(&self.caches, &args[0])?.tasks())),
            ("aclose", 1) => {
                Arc::clone(Self::named(&self.caches, &args[0])?)
                    .aclose()
                    .await;
                Ok(Value::Null)
            }
            ("default", 1) => {
                let cache = match &args[0] {
                    Value::Null => None,
                    name => Some(Arc::clone(Self::named(&self.caches, name)?)),
                };
                self.default.set(cache);
                Ok(Value::Null)
            }
            ("fetch_schedule", 3) => {
                let source = text(&args[0])?.to_string();
                let settings = self.settings_of(&args[1])?;
                let previous = match &args[2] {
                    Value::Null => None,
                    v => Some(from_bridge(v).map_err(|_| Malformed)?),
                };
                let before = self.default.get();
                let now = self.now_secs;
                let env = self.env(Arc::new(move || now));
                let result =
                    api::fetch_schedule_in(&self.default, env, &source, settings, previous).await;
                if let Some(after) = self.default.get()
                    && !before.is_some_and(|b| Arc::ptr_eq(&b, &after))
                {
                    self.own.push(after);
                }
                Ok(outcome(result))
            }
            ("fetch_payload", 2) => {
                let source = text(&args[0])?.to_string();
                let settings = self.settings_of(&args[1])?;
                let env = self.script_env().fetch;
                Ok(to_bridge(
                    &api::fetch_payload(&source, &settings, &env).await?,
                ))
            }
            ("reserve", 2) => {
                let cache = Self::named(&self.caches, &args[0])?;
                let (row, token) = cache.reserve(text(&args[1])?)?;
                Ok(json!([row_json(&row), token]))
            }
            ("row", 2) => {
                let db = Self::named(&self.dbs, &args[0])?;
                let source = text(&args[1])?;
                let row = db.read(|conn| api::select_row(conn, source))?;
                Ok(row.as_ref().map_or(Value::Null, row_json))
            }
            ("schema", 1) => {
                let db = Self::named(&self.dbs, &args[0])?;
                let sql = "SELECT sql FROM sqlite_master WHERE name='schedule_fallback_cache'";
                let texts = db.read(|conn| {
                    let mut statement = conn.prepare(sql).map_err(sqlite_error)?;
                    let rows = statement.query_map([], |row| row.get::<_, String>(0));
                    rows.and_then(Iterator::collect::<Result<Vec<_>, _>>)
                        .map_err(sqlite_error)
                })?;
                Ok(json!(texts))
            }
            ("sql", 2) => {
                let db = Self::named(&self.dbs, &args[0])?;
                if db.path.as_os_str() == ":memory:" {
                    return Err(Malformed.into());
                }
                let conn = rusqlite::Connection::open(&db.path).map_err(sqlite_error)?;
                conn.execute_batch(text(&args[1])?).map_err(sqlite_error)?;
                Ok(Value::Null)
            }
            ("parse", 1) => self.parse_step(&args[0]),
            ("timestamp", 1) => {
                let value = from_bridge(&args[0]).ok();
                Ok(match api::timestamp(value.as_ref()) {
                    None => Value::Null,
                    Some(when) => {
                        let kind = match when.tz {
                            Tz::Kyiv => "kyiv",
                            Tz::Utc => "utc",
                            Tz::Fixed => "fixed",
                        };
                        json!([when.iso(), kind])
                    }
                })
            }
            ("constants", 0) => {
                let sources: Map<String, Value> = api::FALLBACK_SOURCES
                    .iter()
                    .map(|(id, region, url)| (id.to_string(), json!([region, url])))
                    .collect();
                Ok(json!({
                    "FALLBACK_SOURCES": sources,
                    "MAX_RESPONSE_BYTES": api::MAX_RESPONSE_BYTES,
                    "MIN_REQUEST_INTERVAL": api::MIN_REQUEST_INTERVAL,
                    "FUTURE_TOLERANCE": api::FUTURE_TOLERANCE_US as f64 / 1e6,
                }))
            }
            _ => Err(Malformed.into()),
        }
    }

    fn parse_step(&self, spec: &Value) -> Step {
        let map = spec.as_object().ok_or(Malformed)?;
        let keys = ["payload", "source_id", "previous", "now", "maximum_age"];
        if !map.keys().all(|k| keys.contains(&k.as_str()))
            || !["payload", "source_id", "now"]
                .iter()
                .all(|k| map.contains_key(*k))
        {
            return Err(Malformed.into());
        }
        let now = now_of(&map["now"])?;
        let previous = map.get("previous").filter(|p| !p.is_null());
        let snap = parse(
            &map["payload"],
            &map["source_id"],
            previous,
            now,
            map.get("maximum_age"),
        )
        .map_err(StepError::Raised)?;
        snapshot(&snap).map_err(StepError::Raised)
    }
}

/// The `now` of a parse step: `datetime.fromisoformat(iso)`, given a Kyiv tzinfo for "kyiv"
/// and "kyiv_fold1".
fn now_of(spec: &Value) -> Result<NowArg, Malformed> {
    let map = spec.as_object().ok_or(Malformed)?;
    let (Some(iso), Some(zone)) = (
        map.get("iso").and_then(Value::as_str),
        map.get("zone").and_then(Value::as_str),
    ) else {
        return Err(Malformed);
    };
    let (local, offset) = py_datetime::fromisoformat(iso).ok_or(Malformed)?;
    Ok(match (zone, offset) {
        ("as_is", None) => NowArg::Naive,
        ("as_is", Some(0)) => NowArg::Given(When {
            local,
            offset: 0,
            tz: Tz::Utc,
        }),
        ("as_is", Some(offset)) => NowArg::Given(When {
            local,
            offset,
            tz: Tz::Fixed,
        }),
        ("kyiv", None) => NowArg::Given(When::kyiv(local)),
        ("kyiv_fold1", None) => NowArg::Given(When {
            local,
            offset: later_offset(local),
            tz: Tz::Kyiv,
        }),
        _ => return Err(Malformed),
    })
}

/// `utcoffset()` of a Kyiv local time with fold 1: in a gap or a fold, the offset after the
/// transition.
fn later_offset(local: Naive) -> i64 {
    let ((y, mo, d), (h, mi, s, _)) = (local.ymd(), local.time());
    let narrow = |v: i64| i8::try_from(v).unwrap_or(0);
    let civil = jiff::civil::DateTime::new(
        y as i16,
        narrow(mo),
        narrow(d),
        narrow(h),
        narrow(mi),
        narrow(s),
        0,
    );
    let offset = civil.map(|dt| {
        match scraper_rs::port::api::source_tz()
            .to_ambiguous_timestamp(dt)
            .offset()
        {
            jiff::tz::AmbiguousOffset::Unambiguous { offset } => offset,
            jiff::tz::AmbiguousOffset::Gap { after, .. }
            | jiff::tz::AmbiguousOffset::Fold { after, .. } => after,
        }
    });
    offset.map_or(0, |o| i64::from(o.seconds()) * 1_000_000)
}

/// Runs `steps` as the Python twin does; `now_secs` is `time.time` of a process-wide cache.
pub fn script(steps: &Value, now_secs: f64) -> Result<Value, String> {
    let Value::Array(steps) = steps else {
        return Err("TypeError: steps must be a list".into());
    };
    static FOLDERS: AtomicU64 = AtomicU64::new(0);
    let folder = std::env::temp_dir().join(format!(
        "schedule-fallback-twin-{}-{}",
        std::process::id(),
        FOLDERS.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&folder).map_err(|e| format!("OSError: {e}"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("RuntimeError: {e}"))?;
    let mut state = State {
        folder: folder.clone(),
        clock: Arc::new(Mutex::new(START)),
        counter: Arc::default(),
        shared: Arc::default(),
        dbs: HashMap::new(),
        caches: HashMap::new(),
        own: Vec::new(),
        tasks: HashMap::new(),
        default: DefaultCache::default(),
        now_secs,
    };
    let result = runtime.block_on(async {
        let mut results = Vec::new();
        for (index, item) in steps.iter().enumerate() {
            let malformed = || format!("TypeError: malformed step {index}");
            let Some((Value::String(op), args)) = item.as_array().and_then(|a| a.split_first())
            else {
                return Err(malformed());
            };
            let mut out = Map::new();
            match state.step(op, args).await {
                Ok(value) => out.insert("ok".into(), value),
                Err(StepError::Raised(text)) => out.insert("error".into(), json!(text)),
                Err(StepError::Malformed) => return Err(malformed()),
            };
            state.idle().await?;
            let requests = std::mem::take(&mut *lock(&state.shared.requests));
            if !requests.is_empty() {
                out.insert("requests".into(), Value::Array(requests));
            }
            results.push(Value::Object(out));
        }
        Ok(Value::Array(results))
    });
    runtime.block_on(async {
        for cache in state.caches.values().chain(&state.own) {
            cache.aclose().await;
        }
        for task in state.tasks.values() {
            if let TaskSlot::Running(handle) = task {
                handle.abort();
            }
        }
        for sender in lock(&state.shared.holds).values() {
            sender.send_replace(true);
        }
    });
    drop(state);
    drop(runtime);
    let _ = std::fs::remove_dir_all(&folder);
    result
}
