//! The Rust driver of the harness export `pool_script(steps)` (record-env/proxy_pool_twin.py is
//! its Python twin and documents the steps). The pools run on a current-thread tokio runtime
//! driven step by step: a step spawns its call and lets the runtime run `DRAIN` rounds. Sleeps
//! use a virtual clock that moves only on "advance"; `to_thread` runs its job on the runtime
//! after one yield; the health checker and the fetcher answer from the script.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use db_rs::port::api::{Database, sqlite_error};
use logs_rs::port::api::{ProviderRequest, RequestError};
use proxy_rs::port::api::{ProxyConfig, ProxyError};
use py_value::{PyError, PyValue};
use rusqlite::types::{Value as Sql, ValueRef};
use serde_json::{Map, Value, json};

use crate::port::api::{
    ConfigTimeouts, DISCOVERY_SOURCES, Entry, Exclude, HealthCheck, ImportCandidate, PoolEnv,
    PoolOptions, UkrainianProxyPool, UsageError,
};

const DRAIN: usize = 200;
const BASE: i64 = 1_767_323_045; // 2026-01-02T03:04:05Z
const ENTRY_KEYS: [&str; 13] = [
    "source_id",
    "operation",
    "transport",
    "channel",
    "proxy_protocol",
    "proxy_server",
    "attempt",
    "status",
    "duration_ms",
    "target",
    "reason",
    "error",
    "error_code",
];
static FOLDERS: AtomicUsize = AtomicUsize::new(0);

/// A refused step: the whole script fails with `TypeError: malformed step <n>`.
struct Malformed;

type Step<T> = Result<T, Malformed>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn ensure(ok: bool) -> Step<()> {
    if ok { Ok(()) } else { Err(Malformed) }
}

/// A float the recorder may write as `{"$float": "nan"}`.
fn float(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) if n.is_f64() => n.as_f64(),
        Value::Object(m) if m.len() == 1 => match m.get("$float")?.as_str()? {
            "nan" | "NaN" => Some(f64::NAN),
            "inf" | "Infinity" => Some(f64::INFINITY),
            "-inf" | "-Infinity" => Some(f64::NEG_INFINITY),
            t => t.parse().ok(),
        },
        _ => None,
    }
}

fn int_in(v: &Value, low: i64, high: i64) -> bool {
    v.as_i64().is_some_and(|i| (low..=high).contains(&i)) && !v.is_f64()
}

fn is_int(v: &Value) -> bool {
    int_in(v, i64::MIN, i64::MAX)
}

fn is_num(v: &Value) -> bool {
    is_int(v) || float(v).is_some()
}

fn is_str(v: &Value) -> bool {
    v.is_string()
}

fn opt(v: &Value, kind: fn(&Value) -> bool) -> bool {
    v.is_null() || kind(v)
}

fn scalar(v: &Value) -> bool {
    v.is_null() || v.is_boolean() || v.is_string() || is_num(v)
}

/// A JSON scalar of the script as a Python value.
fn py(v: &Value) -> PyValue {
    match v {
        Value::Bool(b) => PyValue::Bool(*b),
        Value::String(s) => PyValue::Str(s.clone()),
        _ if is_int(v) => PyValue::Int(py_value::PyInt::Small(v.as_i64().unwrap_or(0))),
        _ => float(v).map_or(PyValue::Null, PyValue::Float),
    }
}

fn to_json(v: &PyValue) -> Value {
    py_value::bridge::to_bridge(v)
}

fn entry_json(e: &Entry) -> Value {
    to_json(&PyValue::Dict(e.clone()))
}

fn entry_of(v: &Value) -> Step<Entry> {
    let map = v.as_object().ok_or(Malformed)?;
    ensure(map.values().all(scalar))?;
    Ok(map.iter().map(|(k, v)| (k.clone(), py(v))).collect())
}

fn config_json(c: &ProxyConfig) -> Value {
    json!({
        "enabled": c.enabled, "host": c.host, "port": c.port, "proxy_type": c.proxy_type,
        "connect_timeout": c.connect_timeout, "read_timeout": c.read_timeout,
        "write_timeout": c.write_timeout, "healthcheck_url": c.healthcheck_url,
        "username": c.username, "password": c.password,
    })
}

fn candidates_of(v: &Value) -> Step<Vec<ImportCandidate>> {
    let items = v.as_array().ok_or(Malformed)?;
    let mut out = Vec::new();
    for c in items {
        let m = c.as_object().ok_or(Malformed)?;
        let allowed = ["host", "port", "protocol", "username", "password", "_line"];
        ensure(
            ["host", "port", "protocol"]
                .iter()
                .all(|k| m.contains_key(*k)),
        )?;
        ensure(m.keys().all(|k| allowed.contains(&k.as_str())))?;
        let get = |k: &str| m.get(k).unwrap_or(&Value::Null);
        ensure(is_str(get("host")) && is_str(get("protocol")))?;
        ensure(is_int(get("port")) || is_str(get("port")))?;
        ensure(opt(get("username"), is_str) && opt(get("password"), is_str))?;
        let line = m.get("_line").unwrap_or(&json!(0)).clone();
        ensure(is_int(&line))?;
        let text = |k: &str| get(k).as_str().map(str::to_string);
        out.push(ImportCandidate {
            host: text("host").unwrap_or_default(),
            port: py(get("port")),
            protocol: text("protocol").unwrap_or_default(),
            username: text("username"),
            password: text("password"),
            line: line.as_i64().unwrap_or(0),
        });
    }
    Ok(out)
}

/// One rule of the scripted health checker.
#[derive(Clone)]
struct Rule {
    host: Option<String>,
    port: Option<i64>,
    password: Option<String>,
    result: Option<Map<String, Value>>,
    raise: Option<String>,
    hold: Option<String>,
    times: Option<i64>,
}

fn rules_of(v: &Value) -> Step<Vec<Rule>> {
    let items = v.as_array().ok_or(Malformed)?;
    let result_ok = |k: &str, x: &Value| match k {
        "ok" => x.is_boolean(),
        "protocol" | "external_ip" | "error" => opt(x, is_str),
        "latency_ms" => opt(x, is_num),
        _ => false,
    };
    let mut rules = Vec::new();
    for item in items {
        let m = item.as_object().ok_or(Malformed)?;
        for (k, x) in m {
            ensure(match k.as_str() {
                "host" | "password" | "raise" | "hold" => is_str(x),
                "port" => is_int(x),
                "times" => int_in(x, 0, 1000),
                "result" => x
                    .as_object()
                    .is_some_and(|r| r.iter().all(|(k, x)| result_ok(k, x))),
                _ => false,
            })?;
        }
        ensure(!(m.contains_key("raise") && m.contains_key("result")))?;
        let text = |k: &str| m.get(k).and_then(Value::as_str).map(str::to_string);
        rules.push(Rule {
            host: text("host"),
            port: m.get("port").and_then(Value::as_i64),
            password: text("password"),
            result: m.get("result").and_then(Value::as_object).cloned(),
            raise: text("raise"),
            hold: text("hold"),
            times: m.get("times").and_then(Value::as_i64),
        });
    }
    Ok(rules)
}

#[derive(Default)]
struct Clock {
    now: f64,
    waiting: Vec<Waker>,
}

/// The script's world: the virtual clock, the gates, the scripted answers and what was seen.
#[derive(Default)]
struct World {
    clock: Mutex<Clock>,
    /// Gate name -> (open, the tasks waiting, in the order they began to wait).
    gates: Mutex<HashMap<String, (bool, Vec<Waker>)>>,
    rules: Mutex<Vec<Rule>>,
    sources: Mutex<Map<String, Value>>,
    thread_holds: Mutex<HashMap<String, String>>,
    calls: Mutex<Vec<Value>>,
    fetched: Mutex<Vec<Value>>,
    logs: Mutex<Vec<Value>>,
    entries: Mutex<Vec<Value>>,
}

struct Sleep {
    world: Arc<World>,
    deadline: f64,
}

impl Future for Sleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut clock = lock(&self.world.clock);
        if clock.now >= self.deadline {
            return Poll::Ready(());
        }
        clock.waiting.push(cx.waker().clone());
        Poll::Pending
    }
}

/// Waits until a gate opens; waiters wake in the order they began to wait (asyncio.Event).
struct GateWait {
    world: Arc<World>,
    name: String,
}

impl Future for GateWait {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut gates = lock(&self.world.gates);
        let gate = gates.entry(self.name.clone()).or_default();
        if gate.0 {
            return Poll::Ready(());
        }
        if !gate.1.iter().any(|w| w.will_wake(cx.waker())) {
            gate.1.push(cx.waker().clone());
        }
        Poll::Pending
    }
}

impl World {
    fn now(&self) -> f64 {
        lock(&self.clock).now
    }

    fn advance(&self, secs: f64) {
        let waiting = {
            let mut clock = lock(&self.clock);
            clock.now += secs;
            std::mem::take(&mut clock.waiting)
        };
        waiting.into_iter().for_each(Waker::wake);
    }

    fn release(&self, name: &str) {
        let waiters = {
            let mut gates = lock(&self.gates);
            let gate = gates.entry(name.to_string()).or_default();
            gate.0 = true;
            std::mem::take(&mut gate.1)
        };
        waiters.into_iter().for_each(Waker::wake);
    }

    fn wait(self: &Arc<Self>, name: &str) -> GateWait {
        GateWait {
            world: self.clone(),
            name: name.to_string(),
        }
    }

    fn take(&self) -> Value {
        json!({
            "calls": std::mem::take(&mut *lock(&self.calls)),
            "fetched": std::mem::take(&mut *lock(&self.fetched)),
            "logs": std::mem::take(&mut *lock(&self.logs)),
            "entries": std::mem::take(&mut *lock(&self.entries)),
        })
    }

    fn record(&self, r: &ProviderRequest) {
        let mut m = Map::new();
        let some = |v: &Option<String>| v.clone().map(Value::String);
        let fields: [(&str, Option<Value>); 13] = [
            ("source_id", Some(json!(r.source_id))),
            ("operation", Some(json!(r.operation))),
            ("transport", Some(json!(r.transport))),
            ("channel", Some(json!(r.channel))),
            ("proxy_protocol", some(&r.proxy_protocol)),
            ("proxy_server", some(&r.proxy_server)),
            ("attempt", some(&r.attempt)),
            ("status", Some(json!(r.status))),
            ("duration_ms", r.duration_ms.map(|d| json!(d))),
            ("target", Some(json!(r.target))),
            ("reason", some(&r.reason)),
            (
                "error",
                r.error.as_ref().map(|e| match e {
                    RequestError::Text(t) => json!(t),
                    RequestError::Exception { name, message, .. } => {
                        json!({"class": name, "message": message})
                    }
                }),
            ),
            ("error_code", some(&r.error_code)),
        ];
        for (key, value) in fields {
            debug_assert!(ENTRY_KEYS.contains(&key));
            if let Some(value) = value {
                m.insert(key.into(), value);
            }
        }
        lock(&self.entries).push(Value::Object(m));
    }

    async fn health(self: Arc<Self>, cfg: ProxyConfig) -> Result<HealthCheck, ProxyError> {
        lock(&self.calls).push(json!({
            "host": cfg.host, "port": cfg.port, "proxy_type": cfg.proxy_type,
            "connect_timeout": cfg.connect_timeout, "read_timeout": cfg.read_timeout,
            "write_timeout": cfg.write_timeout, "username": cfg.username,
            "password": cfg.password, "kwargs": {"retries": 0},
        }));
        let chosen = {
            let mut rules = lock(&self.rules);
            let found = rules.iter_mut().find(|r| {
                r.times.is_none_or(|t| t > 0)
                    && r.host.as_ref().is_none_or(|h| *h == cfg.host)
                    && r.port.is_none_or(|p| p == cfg.port)
                    && r.password.as_ref().is_none_or(|p| *p == cfg.password)
            });
            found.map(|r| {
                if let Some(t) = r.times.as_mut() {
                    *t -= 1;
                }
                r.clone()
            })
        };
        let Some(rule) = chosen else {
            return Ok(healthy(&cfg));
        };
        if let Some(gate) = &rule.hold {
            self.wait(gate).await;
        }
        if let Some(message) = rule.raise {
            return Err(ProxyError::new("RuntimeError", message));
        }
        let Some(result) = rule.result else {
            return Ok(healthy(&cfg));
        };
        let text = |k: &str| result.get(k).and_then(Value::as_str).map(str::to_string);
        Ok(HealthCheck {
            ok: result.get("ok") == Some(&Value::Bool(true)),
            protocol: text("protocol"),
            latency_ms: result.get("latency_ms").map_or(PyValue::Null, py),
            external_ip: result.get("external_ip").map_or(PyValue::Null, py),
            error: text("error"),
        })
    }

    async fn fetch(self: Arc<Self>, url: String) -> Result<String, ProxyError> {
        let name = DISCOVERY_SOURCES
            .iter()
            .find(|(_, _, u)| *u == url)
            .map_or(url.clone(), |(n, _, _)| n.to_string());
        lock(&self.fetched).push(json!(name));
        let answer = lock(&self.sources).get(&name).cloned();
        let Some(answer) = answer else {
            return Err(ProxyError::new("RuntimeError", "no scripted source"));
        };
        if let Some(gate) = answer.get("hold").and_then(Value::as_str) {
            self.wait(gate).await;
        }
        if let Some(message) = answer.get("raise").and_then(Value::as_str) {
            return Err(ProxyError::new("RuntimeError", message));
        }
        Ok(answer
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }
}

fn healthy(cfg: &ProxyConfig) -> HealthCheck {
    HealthCheck {
        ok: true,
        protocol: Some(cfg.proxy_type.clone()),
        latency_ms: PyValue::Float(20.0),
        external_ip: PyValue::Str("1.1.1.1".into()),
        error: None,
    }
}

fn env(world: &Arc<World>) -> PoolEnv {
    let (w1, w2, w3, w4, w5, w6) = (
        world.clone(),
        world.clone(),
        world.clone(),
        world.clone(),
        world.clone(),
        world.clone(),
    );
    PoolEnv {
        blocking: Default::default(),
        to_thread: Arc::new(move |name, job| {
            let w = w1.clone();
            Box::pin(async move {
                tokio::task::yield_now().await;
                let gate = lock(&w.thread_holds).remove(name);
                if let Some(gate) = gate {
                    w.wait(&gate).await;
                }
                job();
            })
        }),
        sleep: Arc::new(move |secs| {
            let deadline = w2.now() + secs;
            Box::pin(Sleep {
                world: w2.clone(),
                deadline,
            })
        }),
        utcnow: Arc::new(move || {
            let micros = (w3.now() * 1e6) as i64;
            jiff::Timestamp::from_microsecond(BASE * 1_000_000 + micros)
                .unwrap_or(jiff::Timestamp::UNIX_EPOCH)
        }),
        perf_counter: Arc::new(move || w4.now()),
        record: Arc::new(move |r: ProviderRequest| w5.record(&r)),
        log: Arc::new(move |level: &str, message: String| {
            lock(&w6.logs).push(json!([level, message]));
        }),
    }
}

type Outcome = Result<Value, String>;

struct Run {
    rt: tokio::runtime::Runtime,
    world: Arc<World>,
    folder: PathBuf,
    db: Option<Arc<Database>>,
    pools: Vec<UkrainianProxyPool>,
    current: Option<usize>,
    tasks: Vec<tokio::task::JoinHandle<Outcome>>,
    results: Vec<Option<Outcome>>,
    joined: HashSet<usize>,
    limits: (usize, usize),
}

fn error_text(e: &ProxyError) -> String {
    e.to_text()
}

fn timeouts(k: &Map<String, Value>) -> ConfigTimeouts {
    let get = |n: &str, d: f64| k.get(n).map_or(d, |v| float(v).or(v.as_f64()).unwrap_or(d));
    ConfigTimeouts(
        get("connect_timeout", 10.0),
        get("read_timeout", 30.0),
        get("write_timeout", 30.0),
    )
}

/// A check of one keyword argument.
type Check = fn(&Value) -> bool;
/// The checks of a method's keyword arguments and its required names.
type Spec = (Vec<(&'static str, Check)>, &'static [&'static str]);

/// The checks of a method's keyword arguments: (name, check), and the required names.
fn method_spec(name: &str) -> Option<Spec> {
    let bool_: fn(&Value) -> bool = Value::is_boolean;
    let t: [(&'static str, Check); 3] = [
        ("connect_timeout", is_num),
        ("read_timeout", is_num),
        ("write_timeout", is_num),
    ];
    Some(match name {
        "ranked_list" => (vec![("limit", is_int), ("only_alive", bool_)], &[]),
        "best_configs" => {
            let mut v: Vec<(&'static str, Check)> = vec![
                ("limit", is_int),
                ("exclude_host", |v| opt(v, is_str)),
                ("exclude_port", |v| opt(v, is_int)),
                ("exclude_username", |v| opt(v, is_str)),
                ("exclude_password", |v| opt(v, is_str)),
            ];
            v.extend(t);
            (v, &[])
        }
        "config_for" => {
            let mut v: Vec<(&'static str, Check)> = vec![("address", is_str)];
            v.extend(t);
            (v, &["address"])
        }
        "status_dict" => (vec![("limit", is_int)], &[]),
        "report_usage" => (
            vec![
                ("host", is_str),
                ("port", |v| int_in(v, -(1 << 31), 1 << 31)),
                ("ok", bool_),
                ("latency_ms", |v| opt(v, is_num)),
                ("protocol", |v| opt(v, is_str)),
                ("error", |v| {
                    v.is_null()
                        || v.as_object().is_some_and(|m| {
                            m.len() == 1
                                && (m.get("text").is_some_and(is_str)
                                    || m.get("exception").is_some_and(is_str))
                        })
                }),
            ],
            &["host", "port", "ok"],
        ),
        "store_import" | "import_candidates" => (
            vec![("candidates", |v| candidates_of(v).is_ok())],
            &["candidates"],
        ),
        "persist" => (
            vec![
                ("task", is_int),
                ("entries", |v| {
                    v.as_array()
                        .is_some_and(|a| a.iter().all(|e| entry_of(e).is_ok()))
                }),
                ("strict", bool_),
            ],
            &[],
        ),
        "resume_import_checks" | "running" | "discover_candidates" | "start" | "stop" => {
            (vec![], &[])
        }
        "add_and_check" => (
            vec![
                ("host", is_str),
                ("port", |v| is_int(v) || is_str(v)),
                ("protocol", is_str),
                ("source", is_str),
                ("username", |v| opt(v, is_str)),
                ("password", |v| opt(v, is_str)),
            ],
            &["host", "port"],
        ),
        "remove" => (vec![("address", is_str)], &["address"]),
        "verify" => (
            vec![
                ("candidate", |v| {
                    v.as_object().is_some_and(|m| {
                        (m.len() == 1 && m.get("$entry").is_some_and(is_str)) || entry_of(v).is_ok()
                    })
                }),
                ("allow_update", bool_),
            ],
            &["candidate"],
        ),
        "scan_once" => (vec![("max_candidates", |v| int_in(v, -1000, 1000))], &[]),
        "fetch_source_text" => (vec![("url", is_str)], &["url"]),
        _ => return None,
    })
}

impl Run {
    fn drain(&self) {
        self.rt.block_on(async {
            for _ in 0..DRAIN {
                tokio::task::yield_now().await;
            }
        });
    }

    fn database(&mut self) -> Result<Arc<Database>, String> {
        if let Some(db) = &self.db {
            return Ok(db.clone());
        }
        let db =
            Database::open(self.folder.join("pool.db"), "dtek-kyiv").map_err(|e| e.to_string())?;
        let db = Arc::new(db);
        self.db = Some(db.clone());
        Ok(db)
    }

    fn pool(&self) -> Step<UkrainianProxyPool> {
        self.current.map(|i| self.pools[i].clone()).ok_or(Malformed)
    }

    fn table(&mut self, sql: &str, pragma: bool) -> Result<Value, String> {
        let db = self.database()?;
        let rows = db.read(|conn| {
            let mut stmt = conn.prepare(sql).map_err(sqlite_error)?;
            let names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
            let rows = stmt
                .query_map([], |row| {
                    let mut out = Vec::new();
                    for i in 0..names.len() {
                        out.push(match row.get_ref(i)? {
                            ValueRef::Null => Value::Null,
                            ValueRef::Integer(n) => json!(n),
                            ValueRef::Real(f) => json!(f),
                            ValueRef::Text(t) | ValueRef::Blob(t) => {
                                json!(String::from_utf8_lossy(t))
                            }
                        });
                    }
                    Ok(out)
                })
                .map_err(sqlite_error)?;
            let rows: Vec<Vec<Value>> = rows
                .collect::<rusqlite::Result<_>>()
                .map_err(sqlite_error)?;
            Ok((names, rows))
        });
        Ok(match rows {
            Err(e) if e.class == "OperationalError" => Value::Null,
            Err(e) => return Err(e.to_string()),
            Ok((_, rows)) if pragma => {
                if rows.is_empty() {
                    Value::Null
                } else {
                    Value::Array(rows.into_iter().map(|r| r[1].clone()).collect())
                }
            }
            Ok((names, rows)) => Value::Array(
                rows.into_iter()
                    .map(|r| Value::Object(names.iter().cloned().zip(r).collect()))
                    .collect(),
            ),
        })
    }

    fn start(&mut self, name: &str, kwargs: &Value) -> Step<tokio::task::JoinHandle<Outcome>> {
        let (spec, required) = method_spec(name).ok_or(Malformed)?;
        let k = kwargs.as_object().ok_or(Malformed)?.clone();
        ensure(
            k.iter()
                .all(|(key, v)| spec.iter().any(|(n, check)| n == key && check(v))),
        )?;
        ensure(required.iter().all(|r| k.contains_key(*r)))?;
        let pool = self.pool()?;
        let get = |n: &str| k.get(n).cloned().unwrap_or(Value::Null);
        let fut: Pin<Box<dyn Future<Output = Outcome> + Send>> = match name {
            "verify" => {
                let candidate = get("candidate");
                let candidate = match candidate.get("$entry").and_then(Value::as_str) {
                    Some(address) => pool.entry(address).unwrap_or_else(|| {
                        Entry::from([("address".to_string(), PyValue::Str(address.into()))])
                    }),
                    None => entry_of(&candidate)?,
                };
                let allow = get("allow_update") == Value::Bool(true);
                Box::pin(async move {
                    pool.verify_candidate(candidate, allow)
                        .await
                        .map(|e| entry_json(&e))
                        .map_err(|e| error_text(&e))
                })
            }
            "persist" => {
                ensure(k.contains_key("task") != k.contains_key("entries"))?;
                let entries = match k.get("task").and_then(Value::as_i64) {
                    Some(index) => {
                        let index = usize::try_from(index).map_err(|_| Malformed)?;
                        let done = self.tasks.get(index).ok_or(Malformed)?.is_finished();
                        ensure(done)?;
                        self.settle(index);
                        match &self.results[index] {
                            Some(Ok(v)) if v.is_object() => {
                                let value =
                                    py_value::bridge::from_bridge(v).map_err(|_| Malformed)?;
                                match value {
                                    PyValue::Dict(ref map) => vec![map.clone()],
                                    _ => return Err(Malformed),
                                }
                            }
                            _ => return Err(Malformed),
                        }
                    }
                    None => get("entries")
                        .as_array()
                        .ok_or(Malformed)?
                        .iter()
                        .map(entry_of)
                        .collect::<Step<Vec<_>>>()?,
                };
                let strict = get("strict") == Value::Bool(true);
                Box::pin(async move {
                    pool.persist_entries(&entries, strict)
                        .map(|()| Value::Null)
                        .map_err(|e| error_text(&e))
                })
            }
            _ => self.method(pool, name, k.clone())?,
        };
        let handle = self.rt.spawn(fut);
        Ok(handle)
    }

    fn method(
        &self,
        pool: UkrainianProxyPool,
        name: &str,
        k: Map<String, Value>,
    ) -> Step<Pin<Box<dyn Future<Output = Outcome> + Send>>> {
        let e = |e: ProxyError| error_text(&e);
        let get = move |n: &str| k.get(n).cloned().unwrap_or(Value::Null);
        let text = |v: Value| v.as_str().map(str::to_string);
        let entries = |v: Vec<Entry>| Value::Array(v.iter().map(entry_json).collect());
        Ok(match name {
            "ranked_list" => {
                let limit = get("limit").as_i64().unwrap_or(50);
                let alive = get("only_alive") == Value::Bool(true);
                Box::pin(async move { pool.ranked_list(limit, alive).map(entries).map_err(e) })
            }
            "best_configs" => {
                let limit = get("limit").as_i64().unwrap_or(2);
                let exclude = Exclude {
                    host: text(get("exclude_host")),
                    port: get("exclude_port").as_i64(),
                    username: text(get("exclude_username")),
                    password: text(get("exclude_password")),
                };
                let t = timeouts(&k_map(&get));
                Box::pin(async move {
                    pool.best_configs(limit, &exclude, t)
                        .map(|v| {
                            Value::Array(
                                v.iter()
                                    .map(|(e, c)| json!([entry_json(e), config_json(c)]))
                                    .collect(),
                            )
                        })
                        .map_err(e)
                })
            }
            "config_for" => {
                let address = text(get("address")).unwrap_or_default();
                let t = timeouts(&k_map(&get));
                Box::pin(async move {
                    pool.config_for(&address, t)
                        .map(|c| config_json(&c))
                        .map_err(e)
                })
            }
            "status_dict" => {
                let limit = get("limit").as_i64().unwrap_or(50);
                Box::pin(async move {
                    pool.status_dict(limit)
                        .map(|s| entry_json(&s.to_py()))
                        .map_err(e)
                })
            }
            "report_usage" => {
                let host = text(get("host")).unwrap_or_default();
                let port = get("port").as_i64().unwrap_or(0);
                let ok = get("ok") == Value::Bool(true);
                let latency = float(&get("latency_ms")).or(get("latency_ms").as_f64());
                let protocol = text(get("protocol"));
                let error = get("error");
                let error = match (error.get("text"), error.get("exception")) {
                    (Some(t), _) => Some(UsageError::Text(t.as_str().unwrap_or_default().into())),
                    (_, Some(t)) => {
                        Some(UsageError::Exception(t.as_str().unwrap_or_default().into()))
                    }
                    _ => None,
                };
                Box::pin(async move {
                    pool.report_usage(
                        &host,
                        port,
                        ok,
                        latency,
                        protocol.as_deref(),
                        error.as_ref(),
                    )
                    .map(|r| r.map_or(Value::Null, |e| entry_json(&e)))
                    .map_err(e)
                })
            }
            "store_import" => {
                let candidates = candidates_of(&get("candidates"))?;
                Box::pin(async move {
                    pool.store_import(&candidates)
                        .map(|(r, a)| json!([entry_json(&r.to_py()), a]))
                        .map_err(e)
                })
            }
            "import_candidates" => {
                let candidates = candidates_of(&get("candidates"))?;
                Box::pin(async move {
                    pool.import_candidates(candidates)
                        .await
                        .map(|r| entry_json(&r))
                        .map_err(e)
                })
            }
            "resume_import_checks" => {
                Box::pin(
                    async move { pool.resume_import_checks().map(|()| Value::Null).map_err(e) },
                )
            }
            "running" => Box::pin(async move { Ok(Value::Bool(pool.running())) }),
            "add_and_check" => {
                let host = text(get("host")).unwrap_or_default();
                let port = py(&get("port"));
                let protocol = text(get("protocol")).unwrap_or_else(|| "auto".into());
                let source = text(get("source")).unwrap_or_else(|| "manual".into());
                let (username, password) = (text(get("username")), text(get("password")));
                Box::pin(async move {
                    pool.add_and_check(
                        &host,
                        &port,
                        Some(&protocol),
                        &source,
                        username.as_deref(),
                        password.as_deref(),
                    )
                    .await
                    .map(|r| entry_json(&r))
                    .map_err(e)
                })
            }
            "remove" => {
                let address = text(get("address")).unwrap_or_default();
                Box::pin(async move { pool.remove(&address).await.map(Value::Bool).map_err(e) })
            }
            "scan_once" => {
                let max = get("max_candidates").as_i64().unwrap_or(24);
                Box::pin(async move {
                    pool.scan_once(max)
                        .await
                        .map(|s| entry_json(&s.to_py()))
                        .map_err(e)
                })
            }
            "discover_candidates" => {
                Box::pin(async move { Ok(entries(pool.discover_candidates().await)) })
            }
            "start" => Box::pin(async move { pool.start().map(|()| Value::Null).map_err(e) }),
            "stop" => Box::pin(async move {
                pool.stop().await;
                Ok(Value::Null)
            }),
            "fetch_source_text" => {
                let url = text(get("url")).unwrap_or_default();
                Box::pin(async move {
                    pool.fetch_source_text(&url)
                        .await
                        .map(Value::String)
                        .map_err(e)
                })
            }
            _ => return Err(Malformed),
        })
    }

    /// Takes the result of a finished task into `results`.
    fn settle(&mut self, index: usize) {
        if self.results[index].is_some() {
            return;
        }
        let handle = &mut self.tasks[index];
        let outcome = self.rt.block_on(handle);
        self.results[index] = Some(outcome.unwrap_or_else(|e| Err(format!("CancelledError: {e}"))));
    }

    fn observe(&mut self, outcome: Outcome) -> Value {
        let (result, error) = match outcome {
            Ok(v) => (v, Value::Null),
            Err(e) => (Value::Null, Value::String(e)),
        };
        let mut seen = self.world.take();
        let map = seen.as_object_mut().map(std::mem::take).unwrap_or_default();
        let mut out = Map::new();
        out.insert("result".into(), result);
        out.insert("error".into(), error);
        out.extend(map);
        Value::Object(out)
    }

    fn step(&mut self, op: &str, args: &[Value]) -> Result<Value, StepError> {
        match (op, args) {
            ("limits", [Value::Object(m)]) if self.pools.is_empty() => {
                for (key, slot) in [("max_manual", 0), ("max_stored", 1)] {
                    if let Some(v) = m.get(key) {
                        ensure(int_in(v, 1, 100000))?;
                        let n = v.as_u64().unwrap_or(1) as usize;
                        if slot == 0 {
                            self.limits.0 = n
                        } else {
                            self.limits.1 = n
                        }
                    }
                }
                ensure(m.keys().all(|k| k == "max_manual" || k == "max_stored"))?;
                Ok(Value::Null)
            }
            ("pool", [Value::Object(m)]) if m.keys().all(|k| k == "db" || k == "scan_interval") => {
                let db = m.get("db").cloned().unwrap_or(Value::Bool(true));
                let interval = m.get("scan_interval").cloned().unwrap_or(json!(600.0));
                ensure(db.is_boolean() && is_num(&interval))?;
                let interval = float(&interval).or(interval.as_f64()).unwrap_or(600.0);
                ensure((0.0..=1e6).contains(&interval))?;
                let db = if db == Value::Bool(true) {
                    Some(self.database()?)
                } else {
                    None
                };
                let (w1, w2) = (self.world.clone(), self.world.clone());
                let options = PoolOptions {
                    scan_interval: interval,
                    health_checker: Some(Arc::new(move |cfg| Box::pin(w1.clone().health(cfg)))),
                    http_fetcher: Some(Arc::new(move |url| Box::pin(w2.clone().fetch(url)))),
                    max_manual: self.limits.0,
                    max_stored: self.limits.1,
                    env: env(&self.world),
                };
                match UkrainianProxyPool::new(db, options) {
                    Ok(pool) => {
                        self.pools.push(pool);
                        self.current = Some(self.pools.len() - 1);
                        Ok(json!(self.pools.len() - 1))
                    }
                    Err(e) => Ok(json!({"error": e.to_text()})),
                }
            }
            ("use", [n]) if !self.pools.is_empty() && int_in(n, 0, self.pools.len() as i64 - 1) => {
                self.current = n.as_u64().map(|n| n as usize);
                Ok(Value::Null)
            }
            ("health", [rules]) => {
                *lock(&self.world.rules) = rules_of(rules)?;
                Ok(Value::Null)
            }
            ("fetch", [Value::Object(sources)]) => {
                for answer in sources.values() {
                    let a = answer.as_object().ok_or(Malformed)?;
                    ensure(
                        a.keys()
                            .all(|k| matches!(k.as_str(), "text" | "raise" | "hold")),
                    )?;
                    ensure(a.contains_key("text") != a.contains_key("raise"))?;
                    ensure(a.values().all(is_str))?;
                }
                *lock(&self.world.sources) = sources.clone();
                Ok(Value::Null)
            }
            ("thread_hold", [Value::String(name), Value::String(gate)]) => {
                lock(&self.world.thread_holds).insert(name.clone(), gate.clone());
                Ok(Value::Null)
            }
            ("sql", [Value::String(sql), Value::Array(params)]) if params.iter().all(scalar) => {
                let db = self.database()?;
                let params: Vec<Sql> = params
                    .iter()
                    .map(|v| match py(v) {
                        PyValue::Bool(b) => Sql::Integer(i64::from(b)),
                        PyValue::Int(ref i) => Sql::Integer(i.to_string().parse().unwrap_or(0)),
                        PyValue::Float(f) => Sql::Real(f),
                        PyValue::Str(ref s) => Sql::Text(s.clone()),
                        _ => Sql::Null,
                    })
                    .collect();
                let done = db.transaction(|conn| {
                    conn.execute(sql, rusqlite::params_from_iter(params))
                        .map_err(sqlite_error)?;
                    Ok(())
                });
                Ok(match done {
                    Ok(()) => Value::Null,
                    Err(e) => json!({"error": e.to_string()}),
                })
            }
            ("call" | "spawn", [Value::String(name), kwargs]) => {
                let handle = self.start(name, kwargs)?;
                self.drain();
                if op == "spawn" {
                    self.tasks.push(handle);
                    self.results.push(None);
                    return Ok(json!(self.tasks.len() - 1));
                }
                ensure(handle.is_finished())?;
                let outcome = self.rt.block_on(handle);
                let outcome = outcome.unwrap_or_else(|e| Err(format!("CancelledError: {e}")));
                Ok(self.observe(outcome))
            }
            ("join", [n]) if int_in(n, 0, self.spawned() - 1) => {
                let index = n.as_u64().unwrap_or(0) as usize;
                ensure(!self.joined.contains(&index))?;
                self.drain();
                ensure(self.tasks[index].is_finished())?;
                self.joined.insert(index);
                self.settle(index);
                let outcome = self.results[index].clone().unwrap_or(Ok(Value::Null));
                Ok(self.observe(outcome))
            }
            ("release", [Value::String(gate)]) => {
                self.world.release(gate);
                self.drain();
                Ok(self.world.take())
            }
            ("advance", [secs]) if is_num(secs) => {
                let secs = float(secs).or(secs.as_f64()).unwrap_or(-1.0);
                ensure((0.0..=100000.0).contains(&secs))?;
                self.world.advance(secs);
                self.drain();
                Ok(self.world.take())
            }
            ("state", []) => {
                let pool = self.pool()?;
                let status = pool
                    .status_dict(1000)
                    .map_err(|e| StepError::Raised(e.to_text()))?;
                Ok(json!({
                    "status": entry_json(&status.to_py()),
                    "pending": pool.pending_checks(),
                    "scanning": pool.scanning(),
                    "running": pool.running(),
                }))
            }
            ("rows", []) => Ok(self.table("SELECT * FROM ua_proxy_pool ORDER BY address", false)?),
            ("columns", []) => Ok(self.table("PRAGMA table_info(ua_proxy_pool)", true)?),
            _ => Err(StepError::Malformed),
        }
    }

    /// How many tasks the script spawned.
    fn spawned(&self) -> i64 {
        self.tasks.len() as i64
    }
}

fn k_map(get: &dyn Fn(&str) -> Value) -> Map<String, Value> {
    ["connect_timeout", "read_timeout", "write_timeout"]
        .iter()
        .filter_map(|n| {
            let v = get(n);
            (!v.is_null()).then(|| (n.to_string(), v))
        })
        .collect()
}

enum StepError {
    Malformed,
    Raised(String),
}

impl From<Malformed> for StepError {
    fn from(_: Malformed) -> Self {
        StepError::Malformed
    }
}

impl From<String> for StepError {
    fn from(e: String) -> Self {
        StepError::Raised(e)
    }
}

impl From<PyError> for StepError {
    fn from(e: PyError) -> Self {
        StepError::Raised(e.to_string())
    }
}

/// `pool_script(steps)`.
pub fn pool_script(steps: &Value) -> Result<Value, String> {
    let Value::Array(steps) = steps else {
        return Err("TypeError: steps must be a list".into());
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .map_err(|e| format!("RuntimeError: {e}"))?;
    let n = FOLDERS.fetch_add(1, Ordering::SeqCst) + 1;
    let folder = std::env::temp_dir().join(format!("proxy-pool-rs-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).map_err(|e| format!("OSError: {e}"))?;
    let mut run = Run {
        rt,
        world: Arc::default(),
        folder: folder.clone(),
        db: None,
        pools: Vec::new(),
        current: None,
        tasks: Vec::new(),
        results: Vec::new(),
        joined: HashSet::new(),
        limits: (
            crate::port::api::POOL_MAX_MANUAL,
            crate::port::api::POOL_MAX_STORED,
        ),
    };
    let mut results = Vec::new();
    let mut failure = None;
    for (index, item) in steps.iter().enumerate() {
        let Some((Value::String(op), args)) = item.as_array().and_then(|a| a.split_first()) else {
            failure = Some(format!("TypeError: malformed step {index}"));
            break;
        };
        match run.step(op, args) {
            Ok(v) => results.push(v),
            Err(StepError::Malformed) => {
                failure = Some(format!("TypeError: malformed step {index}"));
                break;
            }
            Err(StepError::Raised(e)) => {
                failure = Some(e);
                break;
            }
        }
    }
    let pools = std::mem::take(&mut run.pools);
    run.rt.block_on(async {
        for pool in &pools {
            pool.stop().await;
        }
    });
    for task in &run.tasks {
        task.abort();
    }
    run.drain();
    drop(pools);
    if let Some(db) = run.db.take() {
        db.close();
    }
    drop(run);
    let _ = std::fs::remove_dir_all(&folder);
    match failure {
        Some(e) => Err(e),
        None => Ok(Value::Array(results)),
    }
}
