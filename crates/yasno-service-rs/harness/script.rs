//! The harness export `script` (`src/port.rs`): the Rust twin of
//! `record-env/yasno_service_twin.py`, which documents the steps and what each observes. Test
//! scaffolding, like `tests/`: it lives outside `src/` and is included with `#[path]`.
//!
//! The service runs on a current-thread tokio runtime driven step by step, as the twin drives an
//! asyncio loop: a step spawns its call and then lets the runtime run `DRAIN` rounds. The
//! backoff timer uses a virtual clock that moves only on "advance"; the client, the Google
//! registration and the MCS session answer from scripted queues.

use super::api::{Api, Call, Dict, Failure, Host, OnPush, Subscriber, YasnoService, YasnoSettings};
use super::pinned;
use db_rs::port::api::Clock;
use proxy_rs::port::api::ProxyError;
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyInt, PyValue};
use serde_json::{Map, Value as Json, json};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, PoisonError};
use std::task::{Context, Poll, Waker};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use yasno_client_rs::port::api::YasnoError;
use yasno_db_rs::port::api::YasnoStore;

const DRAIN: usize = 200;
#[rustfmt::skip]
const RAISE: [&str; 11] = [
    "YasnoError", "YasnoAuthError", "YasnoNotAuthorized", "ConnectError", "ReadTimeout",
    "RemoteProtocolError", "InvalidURL", "ValueError", "RuntimeError", "AttributeError",
    "RecursionError",
];
const HTTPX: [&str; 4] = [
    "ConnectError",
    "ReadTimeout",
    "RemoteProtocolError",
    "InvalidURL",
];
const REGISTER_RAISE: [&str; 4] = ["YasnoError", "ConnectError", "ValueError", "TypeError"];
#[rustfmt::skip]
const LISTEN_RAISE: [&str; 5] =
    ["YasnoError", "ConnectionError", "TimeoutError", "OSError", "ValueError"];
const SUFFIX: &str = "hecysGsplf1";
const ANDROID_ID: &str = "a1b2c3d4e5f60718";

thread_local! {
    /// Records of `dtek.yasno` logged on this thread (the script's runtime runs on the calling
    /// thread).
    static LOGS: RefCell<Vec<Json>> = const { RefCell::new(Vec::new()) };
    static FOLDER: RefCell<String> = const { RefCell::new(String::new()) };
}

fn scrub(text: &str) -> String {
    FOLDER.with(|f| {
        let folder = f.borrow();
        if folder.is_empty() {
            text.to_string()
        } else {
            text.replace(folder.as_str(), "<tmp>")
        }
    })
}

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.target() == "dtek.yasno" && metadata.level() <= log::Level::Info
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
        let entry = json!([level, scrub(&record.args().to_string())]);
        LOGS.with(|logs| logs.borrow_mut().push(entry));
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

struct Malformed;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn static_name(name: &str, known: &[&'static str]) -> Option<&'static str> {
    known.iter().copied().find(|k| *k == name)
}

fn value_of(value: &Json) -> Result<PyValue, Malformed> {
    from_bridge(value).map_err(|_| Malformed)
}

fn dict_of(value: &Json) -> Result<Dict, Malformed> {
    value_of(value)?.into_dict().map_err(|_| Malformed)
}

/// An exception the fakes raise.
fn raised(class: &'static str, message: &str, status: Option<i64>) -> Failure {
    let message = message.to_string();
    match class {
        "YasnoError" | "YasnoAuthError" => Failure::Yasno(YasnoError {
            auth: class == "YasnoAuthError",
            status: status.unwrap_or(401),
            message,
        }),
        c if HTTPX.contains(&c) => Failure::Http(ProxyError::new(c, message)),
        c => Failure::Py(PyError::new(c, message)),
    }
}

// ---------- scripted answers ----------

enum StoreOp {
    Set(String, PyValue),
    Del(Vec<String>),
}

enum Outcome {
    Return(PyValue),
    Raise(&'static str, String, Option<i64>),
}

struct Answer {
    hold: Option<String>,
    store: Vec<StoreOp>,
    outcome: Outcome,
}

struct Register {
    hold: Option<String>,
    sleeps: Vec<f64>,
    update: Dict,
    raise: Option<(&'static str, String)>,
}

enum Action {
    Push(Dict),
    Update(Dict),
    Hold(String),
    Raise(&'static str, String),
    Return,
}

fn only(spec: &Map<String, Json>, keys: &[&str]) -> bool {
    spec.keys().all(|k| keys.contains(&k.as_str()))
}

fn hold_of(spec: &Map<String, Json>) -> Result<Option<String>, Malformed> {
    match spec.get("hold") {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(Malformed),
    }
}

fn store_op(op: &Json) -> Result<StoreOp, Malformed> {
    match op.as_array().map(Vec::as_slice) {
        Some([Json::String(o), Json::String(key), value]) if o == "set" => {
            Ok(StoreOp::Set(key.clone(), value_of(value)?))
        }
        Some([Json::String(o), keys @ ..]) if o == "del" => {
            let keys = keys.iter().map(|k| k.as_str().map(str::to_string));
            Ok(StoreOp::Del(keys.collect::<Option<_>>().ok_or(Malformed)?))
        }
        _ => Err(Malformed),
    }
}

fn answer_of(spec: &Json) -> Result<Answer, Malformed> {
    let spec = spec.as_object().ok_or(Malformed)?;
    if spec.contains_key("return") == spec.contains_key("raise") {
        return Err(Malformed);
    }
    let store = match spec.get("store") {
        None => Vec::new(),
        Some(ops) => ops
            .as_array()
            .ok_or(Malformed)?
            .iter()
            .map(store_op)
            .collect::<Result<_, _>>()?,
    };
    let hold = hold_of(spec)?;
    if let Some(value) = spec.get("return") {
        if !only(spec, &["return", "hold", "store"]) {
            return Err(Malformed);
        }
        let outcome = Outcome::Return(value_of(value)?);
        return Ok(Answer {
            hold,
            store,
            outcome,
        });
    }
    let class = spec["raise"].as_str().and_then(|c| static_name(c, &RAISE));
    let message = spec.get("message").and_then(Json::as_str);
    let status = match spec.get("status") {
        None | Some(Json::Null) => None,
        Some(s) => Some(s.as_i64().ok_or(Malformed)?),
    };
    let keys = ["raise", "message", "status", "hold", "store"];
    let (Some(class), Some(message), true) = (class, message, only(spec, &keys)) else {
        return Err(Malformed);
    };
    let with_status = matches!(class, "YasnoError" | "YasnoAuthError");
    if (status.is_none() && class == "YasnoError") || (status.is_some() && !with_status) {
        return Err(Malformed);
    }
    let outcome = Outcome::Raise(class, message.to_string(), status);
    Ok(Answer {
        hold,
        store,
        outcome,
    })
}

fn register_of(spec: &Json) -> Result<Register, Malformed> {
    let spec = spec.as_object().ok_or(Malformed)?;
    if !only(spec, &["hold", "sleeps", "update", "raise", "message"])
        || spec.contains_key("raise") != spec.contains_key("message")
    {
        return Err(Malformed);
    }
    let sleeps = match spec.get("sleeps") {
        None => Vec::new(),
        Some(s) => s
            .as_array()
            .ok_or(Malformed)?
            .iter()
            .map(|x| match x.as_f64() {
                Some(f) if x.is_f64() && (0.0..1e9).contains(&f) => Ok(f),
                _ => Err(Malformed),
            })
            .collect::<Result<_, _>>()?,
    };
    let update = spec.get("update").map_or(Ok(Dict::new()), dict_of)?;
    let raise = match (spec.get("raise"), spec.get("message")) {
        (Some(c), Some(Json::String(m))) => {
            let class = c.as_str().and_then(|c| static_name(c, &REGISTER_RAISE));
            Some((class.ok_or(Malformed)?, m.clone()))
        }
        (None, None) => None,
        _ => return Err(Malformed),
    };
    Ok(Register {
        hold: hold_of(spec)?,
        sleeps,
        update,
        raise,
    })
}

/// A push dict as handle_push and add_push take it: `persistent_id` a str or `None`, `data` a
/// dict or falsy.
fn push_of(value: &Json) -> Result<Dict, Malformed> {
    let push = dict_of(value)?;
    let pid_ok = matches!(
        push.get("persistent_id"),
        None | Some(PyValue::Null | PyValue::Str(_))
    );
    let data_ok = match push.get("data") {
        Some(PyValue::Dict(_)) => true,
        Some(d) => !d.truthy(),
        None => true,
    };
    if pid_ok && data_ok {
        Ok(push)
    } else {
        Err(Malformed)
    }
}

fn session_of(actions: &Json) -> Result<Vec<Action>, Malformed> {
    let actions = actions.as_array().ok_or(Malformed)?;
    actions
        .iter()
        .map(|action| {
            let action = action.as_array().ok_or(Malformed)?;
            let (op, args) = action.split_first().ok_or(Malformed)?;
            Ok(match (op.as_str().ok_or(Malformed)?, args) {
                ("push", [push]) => Action::Push(push_of(push)?),
                ("update", [update]) if update.is_object() => Action::Update(dict_of(update)?),
                ("hold", [Json::String(name)]) => Action::Hold(name.clone()),
                ("raise", [class, Json::String(m)]) => {
                    let class = class.as_str().and_then(|c| static_name(c, &LISTEN_RAISE));
                    Action::Raise(class.ok_or(Malformed)?, m.clone())
                }
                ("return", []) => Action::Return,
                _ => return Err(Malformed),
            })
        })
        .collect()
}

// ---------- the world of one script ----------

#[derive(Default)]
struct Gate {
    open: bool,
    waiting: Vec<oneshot::Sender<()>>,
}

#[derive(Default)]
struct VirtualClock {
    now: f64,
    waiting: Vec<Waker>,
}

#[derive(Default)]
struct World {
    answers: Mutex<VecDeque<Answer>>,
    registers: Mutex<VecDeque<Register>>,
    sessions: Mutex<VecDeque<Vec<Action>>>,
    sent: Mutex<Vec<Json>>,
    gates: Mutex<HashMap<String, Gate>>,
    client_error: Mutex<Option<String>>,
    clock: Mutex<VirtualClock>,
}

impl World {
    fn record(&self, entry: Json) {
        lock(&self.sent).push(entry);
    }

    /// `await gate(name).wait()`: waiters go on in the order they came (`asyncio.Event`).
    async fn wait(&self, name: &str) {
        let rx = {
            let mut gates = lock(&self.gates);
            let gate = gates.entry(name.to_string()).or_default();
            if gate.open {
                return;
            }
            let (tx, rx) = oneshot::channel();
            gate.waiting.push(tx);
            rx
        };
        let _ = rx.await;
    }

    fn release(&self, name: &str) {
        let mut gates = lock(&self.gates);
        let gate = gates.entry(name.to_string()).or_default();
        gate.open = true;
        for tx in gate.waiting.drain(..) {
            let _ = tx.send(());
        }
    }

    async fn answer(&self, store: &YasnoStore) -> Result<PyValue, Failure> {
        let next = lock(&self.answers).pop_front();
        let Some(answer) = next else {
            return Err(raised("ConnectError", "no scripted answer", None));
        };
        if let Some(name) = &answer.hold {
            self.wait(name).await;
        }
        for op in &answer.store {
            match op {
                StoreOp::Set(key, value) => store.meta_set(key, value)?,
                StoreOp::Del(keys) => {
                    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
                    store.meta_del(&keys)?;
                }
            }
        }
        match answer.outcome {
            Outcome::Return(value) => Ok(value),
            Outcome::Raise(class, message, status) => Err(raised(class, &message, status)),
        }
    }

    fn advance(&self, secs: f64) {
        let waiting = {
            let mut clock = lock(&self.clock);
            clock.now += secs;
            std::mem::take(&mut clock.waiting)
        };
        waiting.into_iter().for_each(Waker::wake);
    }
}

/// A virtual timer of the event loop.
struct Timer {
    world: Arc<World>,
    deadline: f64,
}

impl Future for Timer {
    type Output = ();
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut clock = lock(&self.world.clock);
        if clock.now >= self.deadline {
            Poll::Ready(())
        } else {
            clock.waiting.push(cx.waker().clone());
            Poll::Pending
        }
    }
}

// ---------- the fakes ----------

/// `YasnoClient` without a network: every call is recorded and answered from the script.
struct FakeClient {
    world: Arc<World>,
    store: Arc<YasnoStore>,
    token: Mutex<Dict>,
    auth_state: Mutex<PyValue>,
}

fn int(i: i64) -> Json {
    json!(i)
}

fn opt<T: Into<Json>>(v: Option<T>) -> Json {
    v.map_or(Json::Null, Into::into)
}

/// The method's name and keyword arguments, as the Python fake records them.
fn shown(call: &Call) -> (&'static str, Json) {
    match call {
        Call::InitAuth { redirect_uri } => (
            "init_auth",
            json!({"redirect_uri": opt(redirect_uri.clone())}),
        ),
        Call::CompleteAuth {
            code,
            state,
            redirect_uri,
        } => (
            "complete_auth",
            json!({"code": code, "state": state, "redirect_uri": opt(redirect_uri.clone())}),
        ),
        Call::Refresh => ("refresh", json!({})),
        Call::Logout => ("logout", json!({})),
        Call::LogoutPushData { device_id } => {
            ("logout_push_data", json!({ "device_id": device_id }))
        }
        Call::AttemptPushData {
            fcm_token,
            device_id,
        } => (
            "attempt_push_data",
            json!({"fcm_token": to_bridge(fcm_token), "device_id": device_id}),
        ),
        Call::VerifyPushData {
            fcm_token,
            code,
            device_id,
        } => (
            "verify_push_data",
            json!({"fcm_token": to_bridge(fcm_token), "code": to_bridge(code), "device_id": device_id}),
        ),
        Call::NotificationDetails { notification_id } => (
            "get_notification_details",
            json!({ "notification_id": notification_id }),
        ),
        Call::MarkReceived { ids, source } => (
            "mark_notifications_received",
            json!({"ids": ids, "source": source}),
        ),
        Call::GetAddresses => ("get_addresses", json!({})),
        Call::SaveAddress { ids } => (
            "save_address",
            json!({"region_id": ids[0], "dso_id": ids[1], "city_id": ids[2],
                   "street_id": ids[3], "house_id": ids[4]}),
        ),
        Call::DeleteAddress { address_id } => {
            ("delete_address", json!({ "address_id": address_id }))
        }
        Call::SetNotificationSettings { enabled, at_night } => (
            "set_notification_settings",
            json!({"enabled": enabled, "at_night": at_night}),
        ),
        Call::GetNotificationSettings => ("get_notification_settings", json!({})),
        Call::PlannedOutages { address_id } => {
            ("get_planned_outages", json!({ "address_id": address_id }))
        }
        Call::CurrentSlots => ("get_current_slots", json!({})),
        Call::ProbableOutages {
            region_id,
            dso_id,
            group,
            subgroup,
        } => (
            "get_probable_outages",
            json!({"region_id": opt(*region_id), "dso_id": opt(*dso_id),
                   "group": opt(group.clone()), "subgroup": opt(subgroup.clone())}),
        ),
        Call::Regions => ("get_regions", json!({})),
        Call::SearchCities { ids } => (
            "search_cities",
            json!({"region_id": int(ids[0]), "dso_id": int(ids[1])}),
        ),
        Call::SearchStreets { ids } => (
            "search_streets",
            json!({"region_id": ids[0], "dso_id": ids[1], "city_id": ids[2]}),
        ),
        Call::SearchHouses { ids } => (
            "search_houses",
            json!({"region_id": ids[0], "dso_id": ids[1], "city_id": ids[2], "street_id": ids[3]}),
        ),
    }
}

impl Api for FakeClient {
    async fn call(&self, call: Call) -> Result<PyValue, Failure> {
        let (name, args) = shown(&call);
        self.world.record(json!({"call": name, "args": args}));
        self.world.answer(&self.store).await
    }

    fn android_device_id(&self) -> Result<String, Failure> {
        let store = &self.store;
        if let Some(Ok(full)) = store.meta_get("device_id")?.map(PyValue::into_str)
            && !full.is_empty()
        {
            return Ok(full);
        }
        let android_id = match store.meta_get("android_id")?.map(PyValue::into_str) {
            Some(Ok(id)) if !id.is_empty() => id,
            _ => {
                store.meta_set("android_id", &PyValue::Str(ANDROID_ID.into()))?;
                ANDROID_ID.to_string()
            }
        };
        let full = format!("{android_id}{SUFFIX}");
        store.meta_set("device_id", &PyValue::Str(full.clone()))?;
        Ok(full)
    }

    fn set_token(&self, token: Dict) {
        *lock(&self.token) = token;
    }

    fn forget_auth_state(&self) {
        *lock(&self.auth_state) = PyValue::Null;
    }

    async fn aclose(&self) {
        self.world.record(json!({"aclose": true}));
    }
}

/// The scripted host of the service.
struct ScriptHost(Arc<World>);

impl ScriptHost {
    async fn stopped(stop: &mut watch::Receiver<bool>) {
        if stop.wait_for(|set| *set).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

impl Host for ScriptHost {
    type Client = FakeClient;

    fn client(&self, store: Arc<YasnoStore>) -> Result<FakeClient, Failure> {
        self.0.record(json!({"client": "new"}));
        if let Some(message) = lock(&self.0.client_error).clone() {
            return Err(PyError::new("ValueError", message).into());
        }
        Ok(FakeClient {
            world: Arc::clone(&self.0),
            store,
            token: Mutex::new(Dict::new()),
            auth_state: Mutex::new(PyValue::Null),
        })
    }

    async fn register_device(
        &self,
        _client: &FakeClient,
        state: &mut Dict,
        cert_sha1: Option<&str>,
    ) -> Result<(), Failure> {
        let shown = to_bridge(&PyValue::Dict(state.clone()));
        self.0
            .record(json!({"register": shown, "cert_sha1": opt(cert_sha1)}));
        let next = lock(&self.0.registers).pop_front();
        let Some(spec) = next else {
            return Ok(());
        };
        if let Some(name) = &spec.hold {
            self.0.wait(name).await;
        }
        for secs in spec.sleeps {
            self.sleep(secs).await;
        }
        state.extend(spec.update);
        match spec.raise {
            Some(("YasnoError", message)) => Err(PyError::new("YasnoError", message).into()),
            Some((class, message)) => Err(raised(class, &message, None)),
            None => Ok(()),
        }
    }

    async fn listen(
        &self,
        state: &mut Dict,
        on_push: OnPush,
        mut stop: watch::Receiver<bool>,
    ) -> Result<(), Failure> {
        self.0
            .record(json!({ "listen": to_bridge(&PyValue::Dict(state.clone())) }));
        let next = lock(&self.0.sessions).pop_front();
        let Some(actions) = next else {
            let message = "no scripted MCS session";
            return Err(PyError::new("ConnectionRefusedError", message).into());
        };
        for action in actions {
            match action {
                Action::Push(push) => on_push(push).await?,
                Action::Update(update) => state.extend(update),
                Action::Hold(name) => self.0.wait(&name).await,
                Action::Raise(class, message) => return Err(PyError::new(class, message).into()),
                Action::Return => return Ok(()),
            }
        }
        Self::stopped(&mut stop).await;
        Ok(())
    }

    async fn webhook(
        &self,
        client: &FakeClient,
        url: &str,
        event: &PyValue,
    ) -> Result<(), Failure> {
        let timeout = super::api::WEBHOOK_TIMEOUT;
        let entry = json!({"webhook": url, "json": to_bridge(event), "timeout": timeout});
        self.0.record(entry);
        self.0.answer(&client.store).await.map(drop)
    }

    async fn sleep(&self, secs: f64) {
        self.0.record(json!({ "sleep": secs }));
    }

    fn timer(&self, secs: f64) -> impl Future<Output = ()> + Send {
        let deadline = lock(&self.0.clock).now + secs;
        Timer {
            world: Arc::clone(&self.0),
            deadline,
        }
    }

    fn clock(&self) -> Clock {
        Arc::new(|| {
            let ms = pinned::now_ms() as i64;
            jiff::Timestamp::from_millisecond(ms).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
        })
    }
}

// ---------- steps ----------

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Str,
    StrOpt,
    Bool,
    Int,
    IntOpt,
    Any,
    Push,
    Pos,
}

use Kind::*;

fn kind_ok(kind: Kind, value: &Json) -> bool {
    match kind {
        Str => value.is_string(),
        StrOpt => value.is_null() || value.is_string(),
        Bool => value.is_boolean(),
        Int => value.is_i64(),
        IntOpt => value.is_null() || value.is_i64(),
        Any => from_bridge(value).is_ok(),
        Push => push_of(value).is_ok(),
        Pos => value.is_number() && value.as_f64().is_some_and(|x| 0.0 < x && x < 1e9),
    }
}

type Spec = &'static [(&'static str, Kind, bool)];

const IDS: [(&str, Kind, bool); 5] = [
    ("region_id", Int, true),
    ("dso_id", Int, true),
    ("city_id", Int, true),
    ("street_id", Int, true),
    ("house_id", Int, true),
];

#[rustfmt::skip]
const METHODS: &[(&str, Spec)] = &[
    ("init_auth", &[("redirect_uri", StrOpt, false)]),
    ("complete_auth", &[("code", Str, true), ("state", Str, true), ("redirect_uri", StrOpt, false)]),
    ("refresh", &[]), ("logout", &[]), ("ensure_google", &[]), ("ensure_registered", &[]),
    ("get_addresses", &[]),
    ("add_address", &[IDS[0], IDS[1], IDS[2], IDS[3], IDS[4], ("label", Str, false)]),
    ("remove_address", &[("address_id", Int, true)]),
    ("get_notification_settings", &[]),
    ("set_notification_settings", &[("enabled", Bool, true), ("at_night", Bool, true)]),
    ("get_planned_outages", &[("address_id", Int, true)]),
    ("get_current_slots", &[]),
    ("get_probable_outages", &[("region_id", IntOpt, false), ("dso_id", IntOpt, false),
                               ("group", StrOpt, false), ("subgroup", StrOpt, false)]),
    ("get_regions", &[]),
    ("search_cities", &[IDS[0], IDS[1], ("q", StrOpt, false)]),
    ("search_streets", &[IDS[0], IDS[1], IDS[2], ("q", StrOpt, false)]),
    ("search_houses", &[IDS[0], IDS[1], IDS[2], IDS[3], ("q", StrOpt, false)]),
    ("search_result", &[("result", Any, true), ("key", Str, true), ("q", StrOpt, false)]),
    ("pushes", &[("since_id", Int, false), ("limit", Int, false), ("only_outages", Bool, false)]),
    ("start", &[]), ("stop", &[]), ("start_listener", &[]), ("stop_listener", &[]),
    ("status", &[]), ("authorized", &[]), ("listener_running", &[]), ("google_state", &[]),
    ("device_id", &[]),
    ("handle_push", &[("push", Push, true)]),
    ("verify_push", &[("code", Any, true)]),
];

#[rustfmt::skip]
const SETTINGS: &[(&str, Kind)] = &[
    ("yasno_enabled", Bool), ("yasno_push_webhook", Str), ("yasno_cert_sha1", Str),
    ("retry_backoff_max", Pos), ("yasno_db_path", Str),
];

fn kwargs_of(spec: Spec, kwargs: &Json) -> Result<Map<String, Json>, Malformed> {
    let kwargs = kwargs.as_object().ok_or(Malformed)?;
    for (name, value) in kwargs {
        let known = spec.iter().find(|(n, _, _)| n == name).ok_or(Malformed)?;
        if !kind_ok(known.1, value) {
            return Err(Malformed);
        }
    }
    if spec
        .iter()
        .any(|(n, _, required)| *required && !kwargs.contains_key(*n))
    {
        return Err(Malformed);
    }
    Ok(kwargs.clone())
}

type Outcome2 = Result<PyValue, Failure>;
type CallFuture = Pin<Box<dyn Future<Output = Outcome2> + Send>>;
type Service = YasnoService<ScriptHost>;

fn dict(d: Dict) -> PyValue {
    PyValue::Dict(d)
}

/// The call of `method` with validated `kwargs`.
fn call_of(service: &Service, method: &str, kwargs: &Map<String, Json>) -> CallFuture {
    let s = service.clone();
    let text = |k: &str| kwargs.get(k).and_then(Json::as_str).map(str::to_string);
    let flag = |k: &str| kwargs.get(k).and_then(Json::as_bool).unwrap_or(false);
    let num = |k: &str| kwargs.get(k).and_then(Json::as_i64);
    let id = |k: &str| num(k).unwrap_or(0);
    let value = |k: &str| kwargs.get(k).map_or(Ok(PyValue::Null), from_bridge);
    let value = |k: &str| value(k).unwrap_or(PyValue::Null);
    let (q, label) = (text("q"), text("label").unwrap_or_default());
    match method {
        "init_auth" => {
            let uri = text("redirect_uri");
            Box::pin(async move { s.init_auth(uri.as_deref()).await })
        }
        "complete_auth" => {
            let (code, state) = (
                text("code").unwrap_or_default(),
                text("state").unwrap_or_default(),
            );
            let uri = text("redirect_uri");
            Box::pin(async move {
                s.complete_auth(&code, &state, uri.as_deref())
                    .await
                    .map(dict)
            })
        }
        "refresh" => Box::pin(async move { s.refresh().await.map(dict) }),
        "logout" => Box::pin(async move { s.logout().await.map(|()| PyValue::Null) }),
        "ensure_google" => Box::pin(async move { s.ensure_google().await.map(dict) }),
        "ensure_registered" => {
            Box::pin(async move { s.ensure_registered().await.map(|()| PyValue::Null) })
        }
        "get_addresses" => Box::pin(async move { s.get_addresses().await.map(dict) }),
        "add_address" => {
            let ids = ["region_id", "dso_id", "city_id", "street_id", "house_id"].map(id);
            Box::pin(async move { s.add_address(ids, &label).await.map(dict) })
        }
        "remove_address" => {
            let address_id = id("address_id");
            Box::pin(async move { s.remove_address(address_id).await.map(dict) })
        }
        "get_notification_settings" => {
            Box::pin(async move { s.get_notification_settings().await.map(dict) })
        }
        "set_notification_settings" => {
            let (on, night) = (flag("enabled"), flag("at_night"));
            Box::pin(async move { s.set_notification_settings(on, night).await.map(dict) })
        }
        "get_planned_outages" => {
            let address_id = id("address_id");
            Box::pin(async move { s.get_planned_outages(address_id).await })
        }
        "get_current_slots" => Box::pin(async move { s.get_current_slots().await }),
        "get_probable_outages" => {
            let (region, dso) = (num("region_id"), num("dso_id"));
            let (group, subgroup) = (text("group"), text("subgroup"));
            Box::pin(async move {
                let (group, subgroup) = (group.as_deref(), subgroup.as_deref());
                s.get_probable_outages(region, dso, group, subgroup).await
            })
        }
        "get_regions" => Box::pin(async move { s.get_regions().await.map(dict) }),
        "search_cities" => {
            let ids = ["region_id", "dso_id"].map(id);
            Box::pin(async move { s.search_cities(ids, q.as_deref()).await.map(dict) })
        }
        "search_streets" => {
            let ids = ["region_id", "dso_id", "city_id"].map(id);
            Box::pin(async move { s.search_streets(ids, q.as_deref()).await.map(dict) })
        }
        "search_houses" => {
            let ids = ["region_id", "dso_id", "city_id", "street_id"].map(id);
            Box::pin(async move { s.search_houses(ids, q.as_deref()).await.map(dict) })
        }
        "search_result" => {
            let (result, key) = (value("result"), text("key").unwrap_or_default());
            Box::pin(async move {
                Ok(dict(super::api::search_result(
                    &result,
                    &key,
                    q.as_deref(),
                )?))
            })
        }
        "pushes" => {
            let (since, limit) = (num("since_id").unwrap_or(0), num("limit").unwrap_or(50));
            let only = flag("only_outages");
            Box::pin(async move { Ok(PyValue::List(s.pushes(since, limit, only)?)) })
        }
        "start" => Box::pin(async move { s.start().await.map(|()| PyValue::Null) }),
        "stop" => Box::pin(async move {
            s.stop().await;
            Ok(PyValue::Null)
        }),
        "start_listener" => {
            Box::pin(async move { s.start_listener().await.map(|()| PyValue::Null) })
        }
        "stop_listener" => Box::pin(async move {
            s.stop_listener().await;
            Ok(PyValue::Null)
        }),
        "status" => Box::pin(async move { Ok(dict(s.status()?)) }),
        "authorized" => Box::pin(async move { Ok(PyValue::Bool(s.authorized()?)) }),
        "listener_running" => Box::pin(async move { Ok(PyValue::Bool(s.listener_running())) }),
        "google_state" => Box::pin(async move { Ok(dict(s.google_state()?)) }),
        "device_id" => Box::pin(async move { Ok(PyValue::Str(s.device_id()?)) }),
        "handle_push" => {
            let push = value("push").into_dict().unwrap_or_default();
            Box::pin(async move { s.handle_push(push).await.map(|()| PyValue::Null) })
        }
        _ => {
            let code = value("code");
            Box::pin(async move { s.verify_push(code).await.map(|()| PyValue::Null) })
        }
    }
}

fn error_of(e: &Failure) -> Json {
    let mut out = Map::new();
    out.insert("class".into(), json!(e.class()));
    out.insert("text".into(), json!(scrub(&e.text())));
    if let Failure::Yasno(y) = e {
        out.insert("status".into(), json!(y.status));
        out.insert("message".into(), json!(y.message));
    }
    Json::Object(out)
}

fn cell(value: rusqlite::types::Value) -> Json {
    use rusqlite::types::Value as V;
    match value {
        V::Null => Json::Null,
        V::Integer(i) => json!(i),
        V::Real(x) => json!(x),
        V::Text(t) => json!(t),
        V::Blob(b) => json!({ "$bytes": b }),
    }
}

/// The rows of the store's three tables, read by another connection.
fn dump(path: &std::path::Path) -> Option<(Json, Json, Json)> {
    if !path.exists() {
        return None;
    }
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE;
    let conn = rusqlite::Connection::open_with_flags(path, flags).ok()?;
    let rows = |sql: &str| -> Option<Json> {
        let mut stmt = conn.prepare(sql).ok()?;
        let n = stmt.column_count();
        let rows = stmt
            .query_map([], |row| {
                (0..n)
                    .map(|i| row.get::<_, rusqlite::types::Value>(i).map(cell))
                    .collect::<Result<Vec<_>, _>>()
            })
            .ok()?;
        let rows: Result<Vec<_>, _> = rows.map(|r| r.map(Json::Array)).collect();
        rows.ok().map(Json::Array)
    };
    Some((
        rows("SELECT key, value FROM yasno_meta ORDER BY key")?,
        rows("SELECT * FROM yasno_subs ORDER BY id")?,
        rows("SELECT * FROM yasno_pushes ORDER BY id")?,
    ))
}

static FOLDERS: AtomicU64 = AtomicU64::new(0);

struct Run {
    rt: tokio::runtime::Runtime,
    world: Arc<World>,
    folder: std::path::PathBuf,
    db: std::path::PathBuf,
    service: Option<Service>,
    tasks: Vec<Option<JoinHandle<Outcome2>>>,
    all: Vec<tokio::task::AbortHandle>,
    queues: Vec<Subscriber>,
}

/// A step's value, or the exception the original's step raises out of the script.
enum StepError {
    Malformed,
    Raised(String),
}

impl From<Malformed> for StepError {
    fn from(_: Malformed) -> Self {
        StepError::Malformed
    }
}

impl From<PyError> for StepError {
    fn from(e: PyError) -> Self {
        StepError::Raised(format!("{}: {}", e.class, scrub(&e.message)))
    }
}

impl Run {
    fn drain(&self) {
        self.rt.block_on(async {
            for _ in 0..DRAIN {
                tokio::task::yield_now().await;
            }
        });
    }

    fn take(&self) -> (Json, Json) {
        let sent = std::mem::take(&mut *lock(&self.world.sent));
        let logs = LOGS.with(|l| std::mem::take(&mut *l.borrow_mut()));
        (Json::Array(sent), Json::Array(logs))
    }

    fn drained(&self) -> Json {
        self.drain();
        let (sent, logs) = self.take();
        json!({"sent": sent, "logs": logs})
    }

    fn service(&self) -> Result<&Service, Malformed> {
        self.service.as_ref().ok_or(Malformed)
    }

    fn observe(&self, outcome: Outcome2) -> Json {
        let (result, error) = match outcome {
            Ok(v) => (to_bridge(&v), Json::Null),
            Err(e) => (Json::Null, error_of(&e)),
        };
        let (sent, logs) = self.take();
        json!({"result": result, "error": error, "sent": sent, "logs": logs})
    }

    fn start(&mut self, name: &Json, kwargs: &Json) -> Result<JoinHandle<Outcome2>, Malformed> {
        let name = name.as_str().ok_or(Malformed)?;
        let (_, spec) = METHODS.iter().find(|(n, _)| *n == name).ok_or(Malformed)?;
        let kwargs = kwargs_of(spec, kwargs)?;
        let call = call_of(self.service()?, name, &kwargs);
        let task = self.rt.spawn(call);
        self.all.push(task.abort_handle());
        Ok(task)
    }

    fn finished(&self, task: JoinHandle<Outcome2>) -> Result<Json, Malformed> {
        if !task.is_finished() {
            return Err(Malformed);
        }
        let outcome = self.rt.block_on(task).map_err(|_| Malformed)?;
        Ok(self.observe(outcome))
    }

    fn queue(&mut self, index: &Json) -> Result<&mut Subscriber, Malformed> {
        let index = index.as_u64().and_then(|i| usize::try_from(i).ok());
        index.and_then(|i| self.queues.get_mut(i)).ok_or(Malformed)
    }

    fn settings(&self, settings: &Json) -> Result<YasnoSettings, Malformed> {
        let settings = settings.as_object().ok_or(Malformed)?;
        for (key, value) in settings {
            let (_, kind) = SETTINGS.iter().find(|(k, _)| k == key).ok_or(Malformed)?;
            if !kind_ok(*kind, value) {
                return Err(Malformed);
            }
        }
        let text = |k: &str, d: &str| {
            let found = settings.get(k).and_then(Json::as_str);
            found.unwrap_or(d).to_string()
        };
        let rel = text("yasno_db_path", "yasno.db");
        let bad = rel.is_empty()
            || rel.starts_with(['/', '\\'])
            || rel.contains(':')
            || rel.replace('\\', "/").split('/').any(|p| p == "..");
        if bad {
            return Err(Malformed);
        }
        let db = self.folder.join(&rel);
        let enabled = settings.get("yasno_enabled").and_then(Json::as_bool);
        let backoff = settings.get("retry_backoff_max").and_then(Json::as_f64);
        Ok(YasnoSettings {
            yasno_enabled: enabled.unwrap_or(true),
            yasno_db_path: db.to_string_lossy().into_owned(),
            yasno_push_webhook: text("yasno_push_webhook", ""),
            yasno_cert_sha1: text("yasno_cert_sha1", ""),
            yasno_ca_bundle: String::new(),
            retry_backoff_max: backoff.unwrap_or(300.0),
        })
    }

    fn step(&mut self, op: &str, args: &[Json]) -> Result<Json, StepError> {
        match (op, args) {
            ("service", [settings]) if self.service.is_none() => {
                let settings = self.settings(settings)?;
                self.db = settings.yasno_db_path.clone().into();
                let host = Arc::new(ScriptHost(Arc::clone(&self.world)));
                self.service = Some(YasnoService::new(settings, host));
                Ok(Json::Null)
            }
            ("answer", specs) => {
                self.service()?;
                let parsed = specs.iter().map(answer_of).collect::<Result<Vec<_>, _>>()?;
                lock(&self.world.answers).extend(parsed);
                Ok(Json::Null)
            }
            ("register", specs) => {
                self.service()?;
                let parsed = specs
                    .iter()
                    .map(register_of)
                    .collect::<Result<Vec<_>, _>>()?;
                lock(&self.world.registers).extend(parsed);
                Ok(Json::Null)
            }
            ("session", specs) => {
                self.service()?;
                let parsed = specs
                    .iter()
                    .map(session_of)
                    .collect::<Result<Vec<_>, _>>()?;
                lock(&self.world.sessions).extend(parsed);
                Ok(Json::Null)
            }
            ("client_error", [message]) if kind_ok(StrOpt, message) => {
                self.service()?;
                *lock(&self.world.client_error) = message.as_str().map(str::to_string);
                Ok(Json::Null)
            }
            ("call" | "spawn", [name, kwargs]) => {
                let task = self.start(name, kwargs)?;
                self.drain();
                if op == "spawn" {
                    self.tasks.push(Some(task));
                    return Ok(json!(self.tasks.len() - 1));
                }
                Ok(self.finished(task)?)
            }
            ("join", [index]) => {
                let index = index.as_u64().and_then(|i| usize::try_from(i).ok());
                let slot = index.and_then(|i| self.tasks.get_mut(i)).ok_or(Malformed)?;
                let task = slot.take().ok_or(Malformed)?;
                self.drain();
                Ok(self.finished(task)?)
            }
            ("release", [Json::String(name)]) => {
                self.service()?;
                self.world.release(name);
                Ok(self.drained())
            }
            ("advance", [secs]) => {
                let secs = secs.as_f64().filter(|s| (0.0..=100_000.0).contains(s));
                let secs = secs.ok_or(Malformed)?;
                self.service()?;
                self.world.advance(secs);
                Ok(self.drained())
            }
            ("subscribe", []) => {
                let queue = self.service()?.subscribe();
                self.queues.push(queue);
                Ok(json!(self.queues.len() - 1))
            }
            ("unsubscribe", [index]) => {
                let service = self.service()?.clone();
                service.unsubscribe(self.queue(index)?);
                Ok(Json::Null)
            }
            ("events", [index]) => {
                let queue = self.queue(index)?;
                let mut out = Vec::new();
                while let Some(event) = queue.try_recv() {
                    out.push(to_bridge(&event));
                }
                Ok(Json::Array(out))
            }
            ("meta_set", [Json::String(key), value]) => {
                let value = value_of(value)?;
                self.service()?.store()?.meta_set(key, &value)?;
                Ok(Json::Null)
            }
            ("upsert_sub", [id, payload, Json::String(label)])
                if kind_ok(Int, id) && payload.is_object() =>
            {
                let payload = PyValue::Dict(dict_of(payload)?);
                let id = id.as_i64().ok_or(Malformed)?;
                let store = self.service()?.store()?;
                let sub = store.upsert_sub(id, &payload, label)?;
                Ok(sub.map_or_else(|| json!({}), |s| to_bridge(&s.to_py())))
            }
            ("add_push", [push]) => {
                let push = push_of(push)?;
                let id = self.service()?.store()?.add_push(&push)?;
                Ok(id.map_or(Json::Null, |i| json!(i)))
            }
            ("state", []) => {
                let service = self.service()?;
                let (meta, subs, pushes) =
                    dump(&self.db).unwrap_or((Json::Null, Json::Null, Json::Null));
                let client = service.current_client().map_or(Json::Null, |c| {
                    let token = to_bridge(&PyValue::Dict(lock(&c.token).clone()));
                    json!({"token": token, "auth_state": to_bridge(&lock(&c.auth_state))})
                });
                let opt = |v: Option<String>| v.map_or(Json::Null, |v| json!(scrub(&v)));
                Ok(json!({
                    "meta": meta, "subs": subs, "pushes": pushes, "client": client,
                    "running": service.listener_running(),
                    "connected_at": opt(service.connected_at()),
                    "last_error": opt(service.last_error()),
                }))
            }
            _ => Err(StepError::Malformed),
        }
    }

    fn cleanup(mut self) {
        for task in &self.all {
            task.abort();
        }
        if let Some(service) = self.service.take() {
            self.rt.block_on(service.stop());
            if let Some(store) = service.current_store() {
                store.close();
            }
        }
        self.drain();
        self.queues.clear();
        self.tasks.clear();
        drop(self.rt);
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

fn steps_of(steps: &Json, run: &mut Run) -> Result<Json, String> {
    let steps = steps
        .as_array()
        .ok_or_else(|| "TypeError: steps must be a list".to_string())?;
    let mut results = Vec::new();
    for (index, item) in steps.iter().enumerate() {
        let malformed = || format!("TypeError: malformed step {index}");
        let item = item
            .as_array()
            .filter(|i| !i.is_empty())
            .ok_or_else(malformed)?;
        let op = item[0].as_str().ok_or_else(malformed)?;
        match run.step(op, &item[1..]) {
            Ok(value) => results.push(json!({ "ok": value })),
            Err(StepError::Malformed) => return Err(malformed()),
            Err(StepError::Raised(text)) => return Err(text),
        }
    }
    Ok(Json::Array(results))
}

pub fn script(steps: &Json) -> Result<Json, String> {
    install_logger();
    LOGS.with(|l| l.borrow_mut().clear());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|e| format!("RuntimeError: {e}"))?;
    let n = FOLDERS.fetch_add(1, Ordering::SeqCst) + 1;
    let name = format!("yasno-service-rs-{}-{n}", std::process::id());
    let folder = std::env::temp_dir().join(name);
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).map_err(|e| format!("OSError: {e}"))?;
    FOLDER.with(|f| *f.borrow_mut() = folder.to_string_lossy().into_owned());
    let mut run = Run {
        rt,
        world: Arc::new(World::default()),
        folder: folder.clone(),
        db: folder,
        service: None,
        tasks: Vec::new(),
        all: Vec::new(),
        queues: Vec::new(),
    };
    let result = steps_of(steps, &mut run);
    run.cleanup();
    FOLDER.with(|f| f.borrow_mut().clear());
    LOGS.with(|l| l.borrow_mut().clear());
    let _ = PyInt::Small(0);
    result
}
