//! The harness export `script` (`src/port.rs`): the Rust twin of
//! `record-env/notification_delivery_twin.py`, which documents the `["delivery", name, db]` step
//! and its methods. Test scaffolding, like `tests/`: it lives outside `src/` and is included with
//! `#[path]`. Every other step is client-db-rs's script ([`Clients`]), which is
//! notifications-rs's.

use super::api::{
    self, ConnectionFailed, Env, NotificationDelivery, Options, Pending, ResponseBody, SendError,
    Sender, TelegramDeliveryError, TelegramHttp, TelegramRequest, TelegramResponse, TelegramSender,
};
use client_db_rs::port::harness::Clients;
use db_rs::port::api::Database;
use indexmap::IndexMap;
use notifications_rs::port::api::{Env as StoreEnv, NotificationStore, Record};
use notifications_rs::port::harness::{Args, Extension, Kind::*, Methods, Store, enc};
use py_value::{PyError, PyInt, PyValue};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};

/// `DELIVERY_METHODS` of the twin.
#[rustfmt::skip]
const DELIVERY_METHODS: Methods = &[
    ("configure", &[("token", Any, false), ("mqtt", Any, false), ("sender", Any, false), ("enable_telegram", Any, false), ("scan_interval", Any, false), ("monotonic", Any, false)], false),
    ("set_token", &[("token", Any, true)], false),
    ("set_mqtt", &[("enabled", Any, true)], false),
    ("queue", &[("sends", Any, false), ("responses", Any, false), ("publishes", Any, false), ("hooks", Any, false)], false),
    ("tick", &[], false),
    ("log", &[], false),
    ("state", &[], false),
    ("send", &[("notice", Any, false), ("pending", Any, false), ("overrides", Any, false)], false),
    ("retry_delay", &[("notice", Dict, true)], false),
    ("run", &[("telegram_rounds", Any, false), ("mqtt_rounds", Any, false), ("tick", Any, false)], false),
];

const BOT: &str = "123456789:test_bot_token_24chars_0";
const CONNECT_ERRORS: [&str; 3] = ["ConnectError", "ReadTimeout", "RemoteProtocolError"];
const OTHER_ERRORS: [&str; 3] = ["RuntimeError", "ValueError", "OSError"];
const RESERVED: [&str; 3] = ["content-length", "content-encoding", "transfer-encoding"];
const HOOKS: [&str; 4] = ["send", "request", "publish", "sleep"];
const CHANNELS: [&str; 3] = ["telegram", "mqtt", "other"];

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn bad() -> PyError {
    PyError::new("TypeError", "malformed harness argument")
}

fn check(condition: bool) -> Result<(), PyError> {
    if condition { Ok(()) } else { Err(bad()) }
}

fn s(text: &str) -> PyValue {
    PyValue::Str(text.to_string())
}

fn list<const N: usize>(items: [PyValue; N]) -> PyValue {
    PyValue::List(items.into())
}

fn dict<const N: usize>(items: [(&str, PyValue); N]) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// `int` or `float`, finite (`_number`).
fn number(value: &PyValue) -> Option<f64> {
    match value {
        PyValue::Int(PyInt::Small(i)) => Some(*i as f64),
        PyValue::Float(x) if x.is_finite() => Some(*x),
        _ => None,
    }
}

fn keys_within(map: &IndexMap<String, PyValue>, allowed: &[&str]) -> bool {
    map.keys().all(|k| allowed.contains(&k.as_str()))
}

fn text_of<'a>(map: &'a IndexMap<String, PyValue>, key: &str) -> Result<&'a str, PyError> {
    match map.get(key) {
        None => Ok(""),
        Some(PyValue::Str(text)) => Ok(text),
        Some(_) => Err(bad()),
    }
}

fn is_park(item: &PyValue) -> bool {
    py_ops::py_eq(item, &dict([("park", PyValue::Bool(true))]))
}

fn send_outcome(item: &PyValue) -> Result<(), PyError> {
    if *item == s("ok") {
        return Ok(());
    }
    let PyValue::Dict(map) = item else {
        return Err(bad());
    };
    if map.contains_key("park") {
        return check(is_park(item));
    }
    let names = [
        "error",
        "message",
        "status",
        "retry_after",
        "blocked_by_user",
    ];
    check(keys_within(map, &names))?;
    text_of(map, "message")?;
    let error = map.get("error");
    if error == Some(&s("TelegramDeliveryError")) {
        let status = match map.get("status") {
            None | Some(PyValue::Null) => true,
            Some(PyValue::Int(PyInt::Small(i))) => i.unsigned_abs() < 1 << 53,
            _ => false,
        };
        let retry = matches!(map.get("retry_after"), None | Some(PyValue::Null))
            || map.get("retry_after").and_then(number).is_some();
        let blocked = matches!(map.get("blocked_by_user"), None | Some(PyValue::Bool(_)));
        return check(status && retry && blocked);
    }
    let known = matches!(error, Some(PyValue::Str(e)) if OTHER_ERRORS.contains(&e.as_str()));
    check(known && keys_within(map, &["error", "message"]))
}

fn response(item: &PyValue) -> Result<(), PyError> {
    let PyValue::Dict(map) = item else {
        return Err(bad());
    };
    if map.contains_key("raise") {
        check(keys_within(map, &["raise", "message"]))?;
        let known = matches!(map.get("raise"), Some(PyValue::Str(e)) if CONNECT_ERRORS.contains(&e.as_str()));
        check(known)?;
        return text_of(map, "message").map(drop);
    }
    check(keys_within(map, &["status", "headers", "latin1", "body"]))?;
    check(matches!(
        map.get("status"),
        Some(PyValue::Int(PyInt::Small(100..=999)))
    ))?;
    let latin1 = match map.get("latin1") {
        None => false,
        Some(PyValue::Bool(b)) => *b,
        Some(_) => return Err(bad()),
    };
    let empty = PyValue::List(Vec::new());
    let PyValue::List(headers) = map.get("headers").unwrap_or(&empty) else {
        return Err(bad());
    };
    for pair in headers {
        let PyValue::List(pair) = pair else {
            return Err(bad());
        };
        let [PyValue::Str(name), PyValue::Str(value)] = pair.as_slice() else {
            return Err(bad());
        };
        let token = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        check(!name.is_empty() && name.chars().all(token))?;
        check(!RESERVED.contains(&name.to_ascii_lowercase().as_str()))?;
        check(!latin1 || value.chars().all(|c| u32::from(c) <= 0xff))?;
        check(!value.contains(['\r', '\n', '\0']))?;
    }
    match map.get("body") {
        None | Some(PyValue::Str(_)) => Ok(()),
        Some(PyValue::List(chunks)) => {
            for chunk in chunks {
                if let PyValue::Dict(c) = chunk
                    && c.contains_key("repeat")
                {
                    check(c.len() == 2 && matches!(c.get("repeat"), Some(PyValue::Str(_))))?;
                    let times = c.get("times");
                    check(matches!(
                        times,
                        Some(PyValue::Int(PyInt::Small(0..=100_000)))
                    ))?;
                } else if let PyValue::Dict(c) = chunk {
                    check(keys_within(c, &["raise", "message"]))?;
                    check(c.get("raise") == Some(&s("ReadError")))?;
                    text_of(c, "message")?;
                } else {
                    check(matches!(chunk, PyValue::Str(_)))?;
                }
            }
            Ok(())
        }
        Some(_) => Err(bad()),
    }
}

fn publish(item: &PyValue) -> Result<(), PyError> {
    if matches!(item, PyValue::Bool(_)) {
        return Ok(());
    }
    let PyValue::Dict(map) = item else {
        return Err(bad());
    };
    if map.contains_key("park") {
        return check(is_park(item));
    }
    check(keys_within(map, &["raise", "message"]))?;
    let known =
        matches!(map.get("raise"), Some(PyValue::Str(e)) if OTHER_ERRORS.contains(&e.as_str()));
    check(known)?;
    text_of(map, "message").map(drop)
}

/// A hook: the `nth` event of a kind first calls a ClientStore method.
#[derive(Clone)]
struct Hook {
    on: String,
    nth: PyInt,
    method: String,
    kwargs: IndexMap<String, PyValue>,
}

/// The mutable state of a harness.
#[derive(Default)]
struct State {
    offset: f64,
    scan_interval: f64,
    token: String,
    mqtt: Option<bool>,
    sends: VecDeque<PyValue>,
    responses: VecDeque<PyValue>,
    publishes: VecDeque<PyValue>,
    hooks: Vec<Hook>,
    counts: [i64; 4],
    events: Vec<PyValue>,
    running: bool,
    channels: [Vec<PyValue>; 3],
    parked: IndexMap<&'static str, &'static str>,
    rounds: [i64; 2],
    scans: [i64; 2],
}

/// The channel of the running task (`Harness.channel()` of the twin).
fn channel() -> usize {
    match api::current_task_name() {
        Some("owner-notifications-telegram") => 0,
        Some("owner-notifications-mqtt") => 1,
        _ => 2,
    }
}

/// What the fakes share: the state, the script's clock, the ClientStore of hooks, the wake-ups.
struct Inner {
    state: Mutex<State>,
    clock: api::Clock,
    advanced: Arc<Mutex<f64>>,
    clients: Arc<dyn Store>,
    wake: tokio::sync::Notify,
    release: tokio::sync::watch::Sender<bool>,
}

impl Inner {
    fn clock(&self) -> f64 {
        (self.clock)()
    }

    fn event(&self, entry: PyValue) {
        let mut state = lock(&self.state);
        if state.running {
            state.channels[channel()].push(entry);
        } else {
            state.events.push(entry);
        }
    }

    fn hook(&self, kind: &str) {
        let due: Vec<Hook> = {
            let mut state = lock(&self.state);
            let index = HOOKS.iter().position(|k| *k == kind).unwrap_or(0);
            state.counts[index] += 1;
            let n = PyInt::Small(state.counts[index]);
            let due = state.hooks.iter().filter(|h| h.on == kind && h.nth == n);
            due.cloned().collect()
        };
        for hook in due {
            if let Ok(args) = Args::new(self.clients.methods(), &hook.method, &hook.kwargs) {
                let _ = self.clients.call(&hook.method, &args);
            }
        }
    }

    async fn park(self: Arc<Self>, kind: &'static str) {
        let at = channel();
        self.event(list([s("park"), s(kind)]));
        lock(&self.state).parked.insert(CHANNELS[at], kind);
        self.wake.notify_one();
        let mut guard = Cancelled {
            inner: Arc::clone(&self),
            at,
            kind,
            armed: true,
        };
        if kind == "send" {
            let mut released = self.release.subscribe();
            let _ = released.wait_for(|r| *r).await;
            lock(&self.state).parked.shift_remove(CHANNELS[at]);
        } else {
            std::future::pending::<()>().await;
        }
        guard.armed = false;
    }

    async fn sleep(self: Arc<Self>, seconds: f64) {
        let at = channel();
        let scan = {
            let state = lock(&self.state);
            state.running && at < 2 && seconds == state.scan_interval
        };
        if scan {
            self.event(list([s("scan"), PyValue::Float(seconds)]));
            let park = {
                let mut state = lock(&self.state);
                state.scans[at] += 1;
                state.scans[at] > state.rounds[at]
            };
            if park {
                return self.park("scan").await;
            }
        } else {
            self.hook("sleep");
            self.event(list([s("sleep"), PyValue::Float(seconds)]));
        }
        // One clock for every task: when both channels sleep in one run, the order in which
        // tokio::join! resumes them (asyncio's differs) decides what each reads afterwards
        // (the twin's docstring says which observations stay comparable).
        *lock(&self.advanced) += seconds;
        tokio::task::yield_now().await;
    }
}

/// The `except asyncio.CancelledError` of a park: the cancelled task records it.
struct Cancelled {
    inner: Arc<Inner>,
    at: usize,
    kind: &'static str,
    armed: bool,
}

impl Drop for Cancelled {
    fn drop(&mut self) {
        if self.armed {
            let entry = list([s("cancelled"), s(self.kind)]);
            let mut state = lock(&self.inner.state);
            if state.running {
                state.channels[self.at].push(entry);
            } else {
                state.events.push(entry);
            }
        }
    }
}

fn park_outside() -> PyError {
    PyError::new("RuntimeError", "park outside run")
}

/// The twin's `FakeSender`.
struct FakeSender(Arc<Inner>);

impl Sender for FakeSender {
    fn send<'a>(&'a self, notice: &'a Record) -> Pending<'a, Result<(), SendError>> {
        Box::pin(async move {
            let inner = &self.0;
            inner.hook("send");
            inner.event(list([s("send"), enc(&PyValue::Dict(notice.clone()))]));
            let outcome = lock(&inner.state).sends.pop_front();
            let Some(PyValue::Dict(map)) = outcome.as_ref() else {
                return Ok(());
            };
            if map.contains_key("park") {
                if !lock(&inner.state).running {
                    return Err(SendError::Other(park_outside()));
                }
                Arc::clone(inner).park("send").await;
                return Ok(());
            }
            let message = text_of(map, "message").unwrap_or_default();
            let Some(PyValue::Str(error)) = map.get("error") else {
                return Ok(());
            };
            if error == "TelegramDeliveryError" {
                let text = map
                    .get("message")
                    .map_or("Telegram delivery failed", |_| message);
                let status = match map.get("status") {
                    Some(PyValue::Int(i)) => Some(i.clone()),
                    _ => None,
                };
                return Err(SendError::Delivery(TelegramDeliveryError {
                    message: text.to_string(),
                    retry_after: map.get("retry_after").and_then(number),
                    status,
                    blocked_by_user: map.get("blocked_by_user") == Some(&PyValue::Bool(true)),
                }));
            }
            let class = OTHER_ERRORS
                .into_iter()
                .find(|c| c == error)
                .unwrap_or("RuntimeError");
            Err(SendError::Other(PyError::new(class, message)))
        })
    }

    fn aclose(&self) -> Pending<'_, ()> {
        Box::pin(async move { self.0.event(list([s("aclose")])) })
    }
}

/// The twin's `FakeMqtt`.
struct FakeMqtt(Arc<Inner>);

impl api::Mqtt for FakeMqtt {
    fn enabled(&self) -> bool {
        lock(&self.0.state).mqtt == Some(true)
    }

    fn publish_notification<'a>(
        &'a self,
        notice: &'a Record,
    ) -> Pending<'a, Result<bool, PyError>> {
        Box::pin(async move {
            let inner = &self.0;
            inner.hook("publish");
            inner.event(list([s("publish"), enc(&PyValue::Dict(notice.clone()))]));
            let outcome = lock(&inner.state).publishes.pop_front();
            match outcome.as_ref() {
                None => Ok(true),
                Some(PyValue::Bool(b)) => Ok(*b),
                Some(PyValue::Dict(map)) if map.contains_key("park") => {
                    if !lock(&inner.state).running {
                        return Err(park_outside());
                    }
                    Arc::clone(inner).park("publish").await;
                    Ok(true)
                }
                Some(PyValue::Dict(map)) => {
                    let message = text_of(map, "message").unwrap_or_default().to_string();
                    let class = OTHER_ERRORS
                        .into_iter()
                        .find(|c| map.get("raise") == Some(&s(c)))
                        .unwrap_or("RuntimeError");
                    Err(PyError::new(class, message))
                }
                Some(_) => Ok(true),
            }
        })
    }
}

/// The twin's `httpx.MockTransport`.
struct MockHttp(Arc<Inner>);

/// A scripted response body.
struct MockBody(VecDeque<Result<Vec<u8>, ConnectionFailed>>);

impl ResponseBody for MockBody {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, ConnectionFailed> {
        self.0.pop_front().transpose()
    }
}

impl TelegramHttp for MockHttp {
    type Body = MockBody;

    async fn post(
        &self,
        request: TelegramRequest,
    ) -> Result<TelegramResponse<MockBody>, ConnectionFailed> {
        let inner = &self.0;
        inner.hook("request");
        let headers = request.headers.iter().map(|(k, v)| list([s(k), s(v)]));
        let body = String::from_utf8_lossy(&request.body);
        inner.event(PyValue::List(vec![
            s("request"),
            s("POST"),
            s(&request.url),
            PyValue::List(headers.collect()),
            enc(&s(&body)),
        ]));
        let spec = lock(&inner.state).responses.pop_front();
        let Some(PyValue::Dict(spec)) = spec.as_ref() else {
            return Ok(TelegramResponse {
                status: 200,
                headers: py_httpx::Headers::default(),
                body: MockBody(VecDeque::from([Ok(b"{\"ok\":true}".to_vec())])),
            });
        };
        if spec.contains_key("raise") {
            return Err(ConnectionFailed);
        }
        let latin1 = spec.get("latin1") == Some(&PyValue::Bool(true));
        let encode = |text: &str| -> Vec<u8> {
            if latin1 {
                text.chars().map(|c| u32::from(c) as u8).collect()
            } else {
                text.as_bytes().to_vec()
            }
        };
        let mut raw = Vec::new();
        if let Some(PyValue::List(pairs)) = spec.get("headers") {
            for pair in pairs {
                if let PyValue::List(pair) = pair
                    && let [PyValue::Str(k), PyValue::Str(v)] = pair.as_slice()
                {
                    raw.push((encode(k), encode(v)));
                }
            }
        }
        let chunks = match spec.get("body") {
            Some(PyValue::List(items)) => items
                .iter()
                .map(|item| match item {
                    PyValue::Str(text) => Ok(text.as_bytes().to_vec()),
                    PyValue::Dict(c) => match (c.get("repeat"), c.get("times")) {
                        (Some(PyValue::Str(text)), Some(PyValue::Int(PyInt::Small(n)))) => {
                            Ok(text.repeat(usize::try_from(*n).unwrap_or(0)).into_bytes())
                        }
                        _ => Err(ConnectionFailed),
                    },
                    _ => Err(ConnectionFailed),
                })
                .filter(|c| c.as_ref().map_or(true, |b| !b.is_empty()))
                .collect(),
            Some(PyValue::Str(text)) if !text.is_empty() => {
                VecDeque::from([Ok(text.as_bytes().to_vec())])
            }
            _ => VecDeque::new(),
        };
        let status = match spec.get("status") {
            Some(PyValue::Int(PyInt::Small(status))) => *status,
            _ => 200,
        };
        Ok(TelegramResponse {
            status,
            headers: py_httpx::Headers { raw },
            body: MockBody(chunks),
        })
    }

    async fn aclose(&self) {
        self.0.event(list([s("aclose")]));
    }
}

/// The store of `["delivery", name, db]`.
struct Harness {
    inner: Arc<Inner>,
    store: Arc<NotificationStore>,
    runtime: tokio::runtime::Runtime,
    worker: Mutex<Option<Arc<NotificationDelivery>>>,
}

fn error_of(error: &SendError) -> PyValue {
    match error {
        SendError::Other(e) => dict([("class", s(e.class)), ("text", s(&e.message))]),
        SendError::Delivery(e) => dict([
            ("class", s("TelegramDeliveryError")),
            ("text", s(&e.message)),
            (
                "retry_after",
                e.retry_after.map_or(PyValue::Null, PyValue::Float),
            ),
            (
                "status",
                e.status.clone().map_or(PyValue::Null, PyValue::Int),
            ),
            ("blocked_by_user", PyValue::Bool(e.blocked_by_user)),
        ]),
    }
}

impl Harness {
    fn new(db: Arc<Database>, env: &StoreEnv) -> Result<Self, PyError> {
        let advanced = Arc::new(Mutex::new(0.0_f64));
        let (base, slept) = (Arc::clone(&env.clock), Arc::clone(&advanced));
        let store_env = StoreEnv {
            clock: Arc::new(move || base() + *lock(&slept)),
            utcnow: env.utcnow.clone(),
            tokens: Arc::clone(&env.tokens),
        };
        let store = Arc::new(NotificationStore::with_env(
            Arc::clone(&db),
            store_env.clone(),
        )?);
        let clients = Clients.store("clients", db, &store_env).ok_or_else(bad)??;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .map_err(|e| PyError::new("RuntimeError", e.to_string()))?;
        let inner = Arc::new(Inner {
            state: Mutex::new(State {
                scan_interval: 5.0,
                token: BOT.into(),
                ..State::default()
            }),
            clock: store_env.clock,
            advanced,
            clients,
            wake: tokio::sync::Notify::new(),
            release: tokio::sync::watch::Sender::new(false),
        });
        Ok(Harness {
            inner,
            store,
            runtime,
            worker: Mutex::new(None),
        })
    }

    fn worker(&self) -> Result<Arc<NotificationDelivery>, PyError> {
        lock(&self.worker).clone().ok_or_else(bad)
    }

    fn env(&self) -> Env {
        let (clock, monotonic, sleep, warn) = (
            Arc::clone(&self.inner),
            Arc::clone(&self.inner),
            Arc::clone(&self.inner),
            Arc::clone(&self.inner),
        );
        Env {
            clock: Arc::new(move || clock.clock()),
            monotonic: Arc::new(move || monotonic.clock() + lock(&monotonic.state).offset),
            sleep: Arc::new(move |seconds| Box::pin(Arc::clone(&sleep).sleep(seconds))),
            warn: Arc::new(move |message| warn.event(list([s("warning"), s(message)]))),
            spawn_blocking: Arc::new(|job| tokio::task::spawn_blocking(job)),
        }
    }

    fn sender(&self, token: &str) -> Result<TelegramSender<MockHttp>, PyError> {
        TelegramSender::new(token, MockHttp(Arc::clone(&self.inner)))
    }

    fn configure(&self, a: &Args<'_>) -> Result<PyValue, PyError> {
        let token = match a.or("token", &s(BOT)) {
            PyValue::Str(token) => token.clone(),
            _ => return Err(bad()),
        };
        let mqtt = match a.any("mqtt") {
            PyValue::Null => None,
            PyValue::Dict(map) if map.len() == 1 => match map.get("enabled") {
                Some(PyValue::Bool(b)) => Some(*b),
                _ => return Err(bad()),
            },
            _ => return Err(bad()),
        };
        let sender = a.or("sender", &s("fake")).clone();
        check(["fake", "http", "owned"].iter().any(|k| sender == s(k)))?;
        let PyValue::Bool(enable_telegram) = *a.or("enable_telegram", &PyValue::Bool(true)) else {
            return Err(bad());
        };
        let scan_interval = match a.or("scan_interval", &PyValue::Float(5.0)) {
            PyValue::Float(x) if 0.0 < *x && *x <= 1e6 => *x,
            _ => return Err(bad()),
        };
        let offset = number(a.or("monotonic", &PyValue::Int(PyInt::Small(0))));
        let offset = offset.filter(|o| o.abs() <= 1e9).ok_or_else(bad)?;
        {
            let mut state = lock(&self.inner.state);
            (state.token, state.mqtt) = (token.clone(), mqtt);
            (state.scan_interval, state.offset) = (scan_interval, offset);
        }
        *lock(&self.worker) = None;
        let given: Option<Arc<dyn Sender>> = if sender == s("fake") {
            Some(Arc::new(FakeSender(Arc::clone(&self.inner))))
        } else if sender == s("http") {
            Some(Arc::new(self.sender(&token)?))
        } else {
            None
        };
        let inner = Arc::clone(&self.inner);
        let factory: api::Factory = Arc::new(move |token: &str| {
            let made = TelegramSender::new(token, MockHttp(Arc::clone(&inner)))?;
            Ok(Arc::new(made) as Arc<dyn Sender>)
        });
        let state = Arc::clone(&self.inner);
        let mqtt = mqtt.map(|_| Arc::new(FakeMqtt(Arc::clone(&self.inner))) as Arc<dyn api::Mqtt>);
        let options = Options {
            telegram_sender: given,
            factory,
            enable_telegram,
            env: self.env(),
            scan_interval,
        };
        let token = Arc::new(move || lock(&state.state).token.clone());
        let worker = NotificationDelivery::new(Arc::clone(&self.store), token, mqtt, options)
            .with_inline_db();
        *lock(&self.worker) = Some(Arc::new(worker));
        Ok(PyValue::Null)
    }

    fn queue(&self, a: &Args<'_>) -> Result<PyValue, PyError> {
        let items = |name: &str, each: fn(&PyValue) -> Result<(), PyError>| match a.any(name) {
            PyValue::Null => Ok(Vec::new()),
            PyValue::List(items) => {
                items.iter().try_for_each(each)?;
                Ok(items.clone())
            }
            _ => Err(bad()),
        };
        let sends = items("sends", send_outcome)?;
        let responses = items("responses", response)?;
        let publishes = items("publishes", publish)?;
        let mut hooks = Vec::new();
        for item in items("hooks", |_| Ok(()))? {
            hooks.push(self.hook_of(&item)?);
        }
        let mut state = lock(&self.inner.state);
        state.sends.extend(sends);
        state.responses.extend(responses);
        state.publishes.extend(publishes);
        state.hooks.extend(hooks);
        Ok(PyValue::Null)
    }

    fn hook_of(&self, item: &PyValue) -> Result<Hook, PyError> {
        let PyValue::Dict(map) = item else {
            return Err(bad());
        };
        check(map.len() == 3 && keys_within(map, &["on", "nth", "call"]))?;
        let (Some(PyValue::Str(on)), Some(PyValue::Int(nth)), Some(PyValue::List(call))) =
            (map.get("on"), map.get("nth"), map.get("call"))
        else {
            return Err(bad());
        };
        check(HOOKS.contains(&on.as_str()))?;
        let [PyValue::Str(method), PyValue::Dict(kwargs)] = call.as_slice() else {
            return Err(bad());
        };
        Args::new(self.inner.clients.methods(), method, kwargs).map_err(|_| bad())?;
        Ok(Hook {
            on: on.clone(),
            nth: nth.clone(),
            method: method.clone(),
            kwargs: kwargs.clone(),
        })
    }

    fn state(&self) -> Result<PyValue, PyError> {
        let w = self.worker()?;
        Ok(dict([
            ("telegram_enabled", PyValue::Bool(w.telegram_enabled())),
            ("mqtt_enabled", PyValue::Bool(w.mqtt_enabled())),
            ("next_telegram_at", PyValue::Float(w.next_telegram_at())),
            (
                "telegram_not_before",
                PyValue::Float(w.telegram_not_before()),
            ),
            ("sender", PyValue::Bool(w.has_sender())),
            ("task", PyValue::Bool(w.has_task())),
        ]))
    }

    fn send(&self, a: &Args<'_>) -> Result<PyValue, PyError> {
        let (notice, pending, overrides) = (a.any("notice"), a.any("pending"), a.any("overrides"));
        check(matches!(notice, PyValue::Null) != matches!(pending, PyValue::Null))?;
        check(matches!(notice, PyValue::Null | PyValue::Dict(_)))?;
        let index = match pending {
            PyValue::Null => None,
            PyValue::Int(PyInt::Small(i @ 0..100)) => Some(*i as usize),
            _ => return Err(bad()),
        };
        check(matches!(overrides, PyValue::Null | PyValue::Dict(_)))?;
        let mut notice = match (notice, index) {
            (PyValue::Dict(map), _) => map.clone(),
            (_, Some(index)) => {
                let mut rows = self.store.pending_delivery("telegram", 100)?;
                if index >= rows.len() {
                    return Err(PyError::new("IndexError", "list index out of range"));
                }
                rows.swap_remove(index)
            }
            _ => return Err(bad()),
        };
        if let PyValue::Dict(changes) = overrides {
            notice.extend(changes.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
        let token = lock(&self.inner.state).token.clone();
        let sender = match self.sender(&token) {
            Ok(sender) => sender,
            Err(e) => return Ok(dict([("error", error_of(&SendError::Other(e)))])),
        };
        let outcome = self.runtime.block_on(async {
            let sent = sender.send(&notice).await;
            sender.aclose().await;
            sent
        });
        Ok(dict([(
            "error",
            outcome.err().as_ref().map_or(PyValue::Null, error_of),
        )]))
    }

    async fn all_parked(&self) {
        loop {
            if lock(&self.inner.state).parked.len() >= 2 {
                return;
            }
            self.inner.wake.notified().await;
        }
    }

    fn run(&self, a: &Args<'_>) -> Result<PyValue, PyError> {
        let rounds = |name: &str| match a.or(name, &PyValue::Int(PyInt::Small(0))) {
            PyValue::Int(PyInt::Small(r @ 0..=3)) => Ok(*r),
            _ => Err(bad()),
        };
        let (telegram, mqtt) = (rounds("telegram_rounds")?, rounds("mqtt_rounds")?);
        let PyValue::Bool(tick) = *a.or("tick", &PyValue::Bool(false)) else {
            return Err(bad());
        };
        {
            let state = lock(&self.inner.state);
            check(state.scan_interval > 1.0)?;
            let parks = state
                .publishes
                .iter()
                .any(|p| matches!(p, PyValue::Dict(m) if m.contains_key("park")));
            check(!(tick && parks))?;
        }
        let worker = self.worker()?;
        {
            let mut state = lock(&self.inner.state);
            state.rounds = [telegram, mqtt];
            state.scans = [0, 0];
            state.channels = Default::default();
            state.parked.clear();
            state.running = true;
        }
        self.inner.release.send_replace(false);
        let outcome = self.runtime.block_on(async {
            worker.start();
            let task = worker.task_handle();
            worker.start();
            let same = worker.task_handle().map(|t| t.id()) == task.as_ref().map(|t| t.id());
            let Some(task) = task else {
                return (false, same, false);
            };
            self.all_parked().await;
            if tick {
                let manual = tokio::spawn({
                    let worker = Arc::clone(&worker);
                    async move { worker.tick().await }
                });
                tokio::task::yield_now().await;
                self.inner.release.send_replace(true);
                lock(&self.inner.state)
                    .parked
                    .retain(|_, kind| *kind != "send");
                let _ = manual.await;
                self.all_parked().await;
            }
            worker.stop().await;
            (true, same, task.is_finished())
        });
        let mut state = lock(&self.inner.state);
        state.running = false;
        let (started, same, done) = outcome;
        let head = [
            ("started", PyValue::Bool(started)),
            ("same_task", PyValue::Bool(same)),
        ];
        if !started {
            return Ok(dict(head));
        }
        let channels = std::mem::take(&mut state.channels);
        let channels = CHANNELS
            .iter()
            .zip(channels)
            .map(|(k, v)| (k.to_string(), PyValue::List(v)));
        let mut out: IndexMap<String, PyValue> =
            head.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        out.insert("done".into(), PyValue::Bool(done));
        out.insert("cleared".into(), PyValue::Bool(!worker.has_task()));
        out.insert("channels".into(), PyValue::Dict(channels.collect()));
        Ok(PyValue::Dict(out))
    }
}

impl Store for Harness {
    fn methods(&self) -> Methods {
        DELIVERY_METHODS
    }

    fn call(&self, method: &str, a: &Args<'_>) -> Result<PyValue, PyError> {
        let out = match method {
            "configure" => self.configure(a)?,
            "set_token" => {
                let PyValue::Str(token) = a.any("token") else {
                    return Err(bad());
                };
                lock(&self.inner.state).token = token.clone();
                PyValue::Null
            }
            "set_mqtt" => {
                let mut state = lock(&self.inner.state);
                match (a.any("enabled"), state.mqtt) {
                    (PyValue::Bool(b), Some(_)) => state.mqtt = Some(*b),
                    _ => return Err(bad()),
                }
                PyValue::Null
            }
            "queue" => self.queue(a)?,
            "tick" => {
                let worker = self.worker()?;
                self.runtime.block_on(worker.tick());
                PyValue::Null
            }
            "log" => PyValue::List(std::mem::take(&mut lock(&self.inner.state).events)),
            "state" => self.state()?,
            "send" => self.send(a)?,
            "retry_delay" => {
                let PyValue::Dict(notice) = a.any("notice") else {
                    return Err(bad());
                };
                PyValue::Int(PyInt::Small(api::retry_delay(notice)?))
            }
            "run" => self.run(a)?,
            _ => return Err(PyError::new("AttributeError", method.to_string())),
        };
        Ok(enc(&out))
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(worker) = lock(&self.worker).take() {
            self.runtime.block_on(worker.stop());
        }
    }
}

/// The twin's `Delivery` extension: `["delivery", name, db]`, then client-db-rs's steps.
struct Delivery;

impl Extension for Delivery {
    fn store(
        &self,
        op: &str,
        db: Arc<Database>,
        env: &StoreEnv,
    ) -> Option<Result<Arc<dyn Store>, PyError>> {
        if op != "delivery" {
            return Clients.store(op, db, env);
        }
        Some(Harness::new(db, env).map(|h| Arc::new(h) as Arc<dyn Store>))
    }
}

/// Harness export `script(steps)`.
pub fn script(steps: &serde_json::Value) -> Result<serde_json::Value, String> {
    notifications_rs::port::harness::script(steps, Some(&Delivery))
}
