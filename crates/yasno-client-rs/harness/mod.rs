//! The harness exports (`src/port.rs`): the Rust twins of `record-env/yasno_client_twin.py`,
//! which documents the steps and what each observes. Test scaffolding, like `tests/`: it lives
//! outside `src/` and is included with `#[path]`.
//!
//! The client is the production [`HttpxClient`] over a scripted proxy-rs [`Transport`] (the
//! twin's `httpx.MockTransport`), so every observed request is what `build_request` gives.

use super::api::{Failure, HttpxClient, MetaStore, Secrets, YasnoClient};
use config_rs::port::api::Settings;
use indexmap::IndexMap;
use proxy_rs::port::api::{BoxFuture, ProxyError, Request, Response, Transport};
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyValue};
use serde_json::{Map, Value as Json, json};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Once, PoisonError};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const DRAIN: usize = 200;
const LOG: &str = "dtek.yasno_client";
const TRANSPORT: [&str; 3] = ["ConnectError", "ReadTimeout", "RemoteProtocolError"];
const FIELDS: [&str; 11] = [
    "yasno_api_base_url",
    "yasno_authority",
    "yasno_client_id",
    "yasno_auth_redirect_uri",
    "yasno_app_redirect_uri",
    "yasno_scope",
    "yasno_android_release",
    "yasno_android_sdk",
    "yasno_android_id",
    "yasno_android_device",
    "yasno_goog_api_key",
];

/// `TypeError("<name> must be a str")` for an argument that is not a str.
pub fn text_arg<'a>(name: &str, value: &'a Json) -> Result<&'a str, String> {
    value
        .as_str()
        .ok_or_else(|| format!("TypeError: {name} must be a str"))
}

thread_local! {
    /// Records of the `dtek.yasno_client` target logged on this thread (the script's runtime
    /// runs its tasks on the calling thread).
    static LOGS: RefCell<Vec<Json>> = const { RefCell::new(Vec::new()) };
}

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.target() == LOG
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            let level = match record.level() {
                log::Level::Error => "ERROR",
                log::Level::Warn => "WARNING",
                log::Level::Info => "INFO",
                _ => "DEBUG",
            };
            let entry = json!([level, record.args().to_string()]);
            LOGS.with(|logs| logs.borrow_mut().push(entry));
        }
    }

    fn flush(&self) {}
}

fn install_logger() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if log::set_logger(&Capture).is_ok() {
            log::set_max_level(log::LevelFilter::Trace);
        }
    });
}

struct Malformed;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(value: &Json) -> Result<Vec<u8>, Malformed> {
    let text = value.as_str().ok_or(Malformed)?;
    if text.len() % 2 != 0 || !text.is_ascii() {
        return Err(Malformed);
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).map_err(|_| Malformed))
        .collect()
}

/// A Python int within i64 (the bindings write one past 2**53 as an `$int` marker).
fn int_of(value: &Json) -> Option<i64> {
    match from_bridge(value) {
        Ok(PyValue::Int(py_value::PyInt::Small(i))) if !value.is_boolean() => Some(i),
        _ => None,
    }
}

fn is_int(value: &Json) -> bool {
    int_of(value).is_some()
}

/// The twin's `FakeStore`.
#[derive(Default)]
struct FakeStore(Mutex<IndexMap<String, PyValue>>);

impl MetaStore for FakeStore {
    fn meta_get(&self, key: &str) -> Result<PyValue, PyError> {
        Ok(lock(&self.0).get(key).cloned().unwrap_or(PyValue::Null))
    }

    fn meta_set(&self, key: &str, value: &PyValue) -> Result<(), PyError> {
        lock(&self.0).insert(key.to_string(), value.clone());
        Ok(())
    }

    fn meta_del(&self, keys: &[&str]) -> Result<(), PyError> {
        let mut data = lock(&self.0);
        for key in keys {
            data.shift_remove(*key);
        }
        Ok(())
    }
}

/// The twin's deterministic `secrets`: byte n of the script is `(n * 151 + 7) % 256`.
#[derive(Default)]
struct ScriptSecrets(Mutex<u64>);

impl Secrets for ScriptSecrets {
    fn token_bytes(&self, n: usize) -> Result<Vec<u8>, PyError> {
        let mut next = lock(&self.0);
        let out = (0..n as u64)
            .map(|i| u8::try_from(((*next + i) * 151 + 7) % 256).unwrap_or(0))
            .collect();
        *next += n as u64;
        Ok(out)
    }

    fn below(&self, n: usize) -> Result<usize, PyError> {
        Ok(usize::from(self.token_bytes(1)?[0]) % n)
    }
}

enum Answer {
    Raise(&'static str, String),
    Response(u16, Vec<(String, String)>, Vec<u8>),
}

struct Queued {
    answer: Answer,
    hold: Option<String>,
}

/// An `asyncio.Event`: whether it is set, and its waiters.
type Gate = (bool, Vec<oneshot::Sender<()>>);

#[derive(Default)]
struct World {
    queue: Mutex<VecDeque<Queued>>,
    sent: Mutex<Vec<Json>>,
    /// `asyncio.Event`s by name: set, or the waiters in arrival order.
    gates: Mutex<HashMap<String, Gate>>,
}

impl World {
    /// `await gate(name).wait()`.
    async fn wait(&self, name: &str) {
        let rx = {
            let mut gates = lock(&self.gates);
            let (set, waiters) = gates.entry(name.to_string()).or_default();
            if *set {
                return;
            }
            let (tx, rx) = oneshot::channel();
            waiters.push(tx);
            rx
        };
        let _ = rx.await;
    }

    /// `gate(name).set()`: the waiters woken in the order they came.
    fn set(&self, name: &str) {
        let waiters = {
            let mut gates = lock(&self.gates);
            let (set, waiters) = gates.entry(name.to_string()).or_default();
            *set = true;
            std::mem::take(waiters)
        };
        for waiter in waiters {
            let _ = waiter.send(());
        }
    }
}

/// The twin's `httpx.MockTransport` handler.
struct Scripted(Arc<World>);

impl Transport for Scripted {
    fn handle(&self, request: Request) -> BoxFuture<'_, Result<Response, ProxyError>> {
        Box::pin(async move {
            let world = &self.0;
            let headers: Vec<Json> = request.headers.iter().map(|(k, v)| json!([k, v])).collect();
            lock(&world.sent).push(json!({
                "method": request.method, "url": request.url.to_string(), "headers": headers,
                "body": hex(&request.body),
            }));
            let next = lock(&world.queue).pop_front();
            let Some(queued) = next else {
                return Err(ProxyError::new("ConnectError", "no scripted response"));
            };
            if let Some(name) = queued.hold {
                world.wait(&name).await;
            }
            match queued.answer {
                Answer::Raise(class, message) => Err(ProxyError::new(class, message)),
                Answer::Response(status, headers, body) => Ok(Response::new(status, headers, body)),
            }
        })
    }
}

fn hold_of(spec: &Map<String, Json>) -> Result<Option<String>, Malformed> {
    match spec.get("hold") {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(name)) => Ok(Some(name.clone())),
        Some(_) => Err(Malformed),
    }
}

fn only(spec: &Map<String, Json>, keys: &[&str]) -> bool {
    spec.keys().all(|k| keys.contains(&k.as_str()))
}

fn response_of(spec: &Json) -> Result<Queued, Malformed> {
    let spec = spec.as_object().ok_or(Malformed)?;
    if spec.contains_key("raise") {
        let class = spec["raise"].as_str().ok_or(Malformed)?;
        let class = TRANSPORT.iter().find(|c| **c == class).ok_or(Malformed)?;
        let message = spec
            .get("message")
            .and_then(Json::as_str)
            .ok_or(Malformed)?;
        if !only(spec, &["raise", "message", "hold"]) {
            return Err(Malformed);
        }
        return Ok(Queued {
            answer: Answer::Raise(class, message.to_string()),
            hold: hold_of(spec)?,
        });
    }
    let status = spec.get("status").ok_or(Malformed)?;
    if !only(spec, &["status", "headers", "body", "hold"]) || !is_int(status) {
        return Err(Malformed);
    }
    let status = int_of(status).ok_or(Malformed)?;
    let status = u16::try_from(status)
        .ok()
        .filter(|s| (100..=999).contains(s))
        .ok_or(Malformed)?;
    let empty = Json::Array(Vec::new());
    let fields = spec
        .get("headers")
        .unwrap_or(&empty)
        .as_array()
        .ok_or(Malformed)?;
    let mut headers = Vec::new();
    for field in fields {
        let pair = field.as_array().filter(|p| p.len() == 2).ok_or(Malformed)?;
        headers.push((unhex(&pair[0])?, unhex(&pair[1])?));
    }
    let forbidden = |k: &[u8]| {
        let k = k.to_ascii_lowercase();
        k == b"content-encoding" || k == b"set-cookie"
    };
    if headers.iter().any(|(k, _)| forbidden(k)) {
        return Err(Malformed);
    }
    let latin1 = |b: &[u8]| b.iter().map(|&c| char::from(c)).collect::<String>();
    let headers = headers
        .iter()
        .map(|(k, v)| (latin1(k), latin1(v)))
        .collect();
    let body = match spec.get("body") {
        Some(body) => unhex(body)?,
        None => Vec::new(),
    };
    Ok(Queued {
        answer: Answer::Response(status, headers, body),
        hold: hold_of(spec)?,
    })
}

type Client = YasnoClient<HttpxClient>;
type Outcome = Result<PyValue, Failure<ProxyError>>;
type Task = Pin<Box<dyn Future<Output = Outcome> + Send>>;

/// The twin's `BASE` settings with the step's fields.
fn settings(fields: &Map<String, Json>) -> Result<Settings, Malformed> {
    let vars: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    let defaults = Settings::from_vars(&vars, std::path::Path::new(".")).map_err(|_| Malformed)?;
    let mut value = serde_json::to_value(&defaults).map_err(|_| Malformed)?;
    let base = json!({
        "yasno_enabled": true,
        "yasno_api_base_url": "https://app.yasno.ua/api",
        "yasno_authority": "https://login.yasno.ua/t/B2C_1A_SIGNUP_SIGNIN",
        "yasno_client_id": "0ce1809d-fd6a-40e5-9341-4222d06c00a3",
        "yasno_auth_redirect_uri": "https://host.test/api/yasno/auth/callback",
        "yasno_app_redirect_uri": "msauth://com.dsolutions.yasnomobile/xb2DQCaO6b6UjOKP726qSV%2F7YLw%3D",
        "yasno_scope": "BackendAPI/user_access",
        "yasno_android_release": "14",
        "yasno_android_sdk": "34",
        "yasno_android_id": "",
        "yasno_android_device": "Samsung SM-S911N",
        "yasno_goog_api_key": "",
        "yasno_ca_bundle": "",
        "request_timeout": 10.0,
        "provider_proxy_required": false,
    });
    for (field, given) in fields {
        let text = given.as_str().ok_or(Malformed)?;
        let http = text.starts_with("http://") || text.starts_with("https://");
        let bad = !FIELDS.contains(&field.as_str())
            || (field == "yasno_api_base_url" && !http)
            || (field == "yasno_authority" && !text.is_empty() && !http);
        if bad {
            return Err(Malformed);
        }
    }
    for (k, v) in base.as_object().into_iter().flatten().chain(fields) {
        if value.get(k).is_none() {
            return Err(Malformed);
        }
        value[k] = v.clone();
    }
    serde_json::from_value(value).map_err(|_| Malformed)
}

/// A kwargs spec: (name, kind, required).
type Spec = &'static [(&'static str, &'static str, bool)];

const IDS: Spec = &[
    ("region_id", "int", true),
    ("dso_id", "int", true),
    ("city_id", "int", true),
    ("street_id", "int", true),
    ("house_id", "int", true),
];

#[rustfmt::skip]
const METHODS: &[(&str, Spec)] = &[
    ("init_auth", &[("store", "store", true), ("redirect_uri", "opt_str", false)]),
    ("complete_auth", &[("store", "store", true), ("code", "str", true), ("state", "any", true), ("redirect_uri", "opt_str", false)]),
    ("refresh", &[("store", "store", true)]),
    ("logout", &[("store", "store", true)]),
    ("aclose", &[]),
    ("register_push_data", &[("fcm_token", "str", true), ("device_id", "str", true)]),
    ("attempt_push_data", &[("fcm_token", "str", true), ("device_id", "str", true)]),
    ("verify_push_data", &[("fcm_token", "str", true), ("code", "opt_str", true), ("device_id", "str", true)]),
    ("logout_push_data", &[("device_id", "str", true)]),
    ("set_notification_settings", &[("enabled", "bool", true), ("at_night", "bool", true)]),
    ("get_notification_settings", &[]),
    ("get_notifications_list", &[("limit", "int", false), ("offset", "int", false)]),
    ("get_notification_details", &[("notification_id", "id", true)]),
    ("get_notification_status", &[("device_id", "str", true)]),
    ("reset_notification_status", &[]),
    ("mark_notifications_received", &[("ids", "any", true), ("source", "str", false)]),
    ("get_account_notifications", &[]),
    ("mark_notification_read", &[("notification_id", "id", true)]),
    ("get_addresses", &[]),
    ("save_address", IDS),
    ("update_address", &[("address_id", "id", true), ("region_id", "int", true), ("dso_id", "int", true), ("city_id", "int", true), ("street_id", "int", true), ("house_id", "int", true)]),
    ("delete_address", &[("address_id", "id", true)]),
    ("get_planned_outages", &[("address_id", "id", true)]),
    ("get_current_slots", &[]),
    ("get_regions", &[]),
    ("get_probable_outages", &[("region_id", "opt_int", false), ("dso_id", "opt_int", false), ("group", "opt_str", false), ("subgroup", "opt_str", false)]),
    ("search_cities", &[("region_id", "int", true), ("dso_id", "int", true)]),
    ("search_streets", &[("region_id", "int", true), ("dso_id", "int", true), ("city_id", "int", true)]),
    ("search_houses", &[("region_id", "int", true), ("dso_id", "int", true), ("city_id", "int", true), ("street_id", "int", true)]),
    ("_request", &[("method", "str", true), ("path", "str", true), ("json_body", "any", false), ("params", "params", false)]),
];

#[rustfmt::skip]
const SYNC: &[(&str, Spec)] = &[
    ("auth_state", &[]),
    ("access_token", &[]),
    ("android_device_id", &[("store", "store", false)]),
    ("_user_agent", &[]),
    ("_headers", &[]),
    ("base_url", &[]),
    ("service_base", &[]),
];

fn kind_ok(kind: &str, value: &Json) -> bool {
    match kind {
        "any" => true,
        "store" | "bool" => value.is_boolean(),
        "str" => value.is_string(),
        "opt_str" => value.is_null() || value.is_string(),
        "int" => is_int(value),
        "opt_int" => value.is_null() || is_int(value),
        "id" => value.is_string() || is_int(value),
        "params" => value.is_null() || value.is_object(),
        _ => false,
    }
}

fn kwargs_of(spec: Spec, kwargs: &Json) -> Result<Map<String, Json>, Malformed> {
    let kwargs = kwargs.as_object().ok_or(Malformed)?;
    for (name, value) in kwargs {
        let (_, kind, _) = spec.iter().find(|(n, ..)| n == name).ok_or(Malformed)?;
        if !kind_ok(kind, value) {
            return Err(Malformed);
        }
    }
    if spec
        .iter()
        .any(|(n, _, req)| *req && !kwargs.contains_key(*n))
    {
        return Err(Malformed);
    }
    Ok(kwargs.clone())
}

fn value_of(json: &Json) -> Result<PyValue, Malformed> {
    from_bridge(json).map_err(|_| Malformed)
}

/// An `int | str` path id as the f-string shows it.
fn id_text(value: &Json) -> String {
    match (value, int_of(value)) {
        (Json::String(s), _) => s.clone(),
        (_, Some(i)) => i.to_string(),
        (other, None) => other.to_string(),
    }
}

struct Args(Map<String, Json>);

impl Args {
    fn text(&self, name: &str) -> String {
        self.0
            .get(name)
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string()
    }
    fn opt_text(&self, name: &str) -> Option<String> {
        self.0.get(name).and_then(Json::as_str).map(str::to_string)
    }
    fn int(&self, name: &str, default: i64) -> i64 {
        self.0.get(name).and_then(int_of).unwrap_or(default)
    }
    fn opt_int(&self, name: &str) -> Option<i64> {
        self.0.get(name).and_then(int_of)
    }
    fn flag(&self, name: &str) -> bool {
        self.0.get(name).and_then(Json::as_bool).unwrap_or(false)
    }
    fn id(&self, name: &str) -> String {
        self.0.get(name).map(id_text).unwrap_or_default()
    }
    fn ids(&self) -> [i64; 5] {
        ["region_id", "dso_id", "city_id", "street_id", "house_id"].map(|n| self.int(n, 0))
    }
}

/// The future of one async method call, owning everything it needs.
fn call_of(
    client: Arc<Client>,
    store: Option<Arc<FakeStore>>,
    name: &str,
    args: Args,
) -> Result<Task, Malformed> {
    let store = if args.flag("store") { store } else { None };
    let any = |n: &str| value_of(args.0.get(n).unwrap_or(&Json::Null));
    let state = any("state")?;
    let ids_value = any("ids")?;
    let json_body = match args.0.get("json_body") {
        None | Some(Json::Null) => None,
        Some(v) => Some(value_of(v)?),
    };
    let params = match args.0.get("params") {
        Some(Json::Object(map)) => Some(
            map.iter()
                .map(|(k, v)| Ok((k.clone(), value_of(v)?)))
                .collect::<Result<Vec<_>, Malformed>>()?,
        ),
        _ => None,
    };
    let name = name.to_string();
    Ok(Box::pin(async move {
        let c = &client;
        let s = store.as_deref().map(|s| s as &dyn MetaStore);
        let a = &args;
        match name.as_str() {
            "init_auth" => c.init_auth(s, a.opt_text("redirect_uri").as_deref()).await,
            "complete_auth" => {
                let redirect = a.opt_text("redirect_uri");
                c.complete_auth(s, &a.text("code"), &state, redirect.as_deref())
                    .await
            }
            "refresh" => c.refresh(s).await,
            "logout" => c.logout(s).await.map(|()| PyValue::Null),
            "aclose" => {
                c.aclose().await;
                Ok(PyValue::Null)
            }
            "register_push_data" => {
                c.register_push_data(&a.text("fcm_token"), &a.text("device_id"))
                    .await
            }
            "attempt_push_data" => {
                c.attempt_push_data(&a.text("fcm_token"), &a.text("device_id"))
                    .await
            }
            "verify_push_data" => {
                let code = a.opt_text("code");
                c.verify_push_data(&a.text("fcm_token"), code.as_deref(), &a.text("device_id"))
                    .await
            }
            "logout_push_data" => c.logout_push_data(&a.text("device_id")).await,
            "set_notification_settings" => {
                c.set_notification_settings(a.flag("enabled"), a.flag("at_night"))
                    .await
            }
            "get_notification_settings" => c.get_notification_settings().await,
            "get_notifications_list" => {
                c.get_notifications_list(a.int("limit", 50), a.int("offset", 0))
                    .await
            }
            "get_notification_details" => c.get_notification_details(a.id("notification_id")).await,
            "get_notification_status" => c.get_notification_status(&a.text("device_id")).await,
            "reset_notification_status" => c.reset_notification_status().await,
            "mark_notifications_received" => {
                let source = a.opt_text("source").unwrap_or_else(|| "Push".into());
                c.mark_notifications_received(ids_value, &source).await
            }
            "get_account_notifications" => c.get_account_notifications().await,
            "mark_notification_read" => c.mark_notification_read(a.id("notification_id")).await,
            "get_addresses" => c.get_addresses().await,
            "save_address" => c.save_address(a.ids()).await,
            "update_address" => c.update_address(a.id("address_id"), a.ids()).await,
            "delete_address" => c.delete_address(a.id("address_id")).await,
            "get_planned_outages" => c.get_planned_outages(a.id("address_id")).await,
            "get_current_slots" => c.get_current_slots().await,
            "get_regions" => c.get_regions().await,
            "get_probable_outages" => {
                let (group, subgroup) = (a.opt_text("group"), a.opt_text("subgroup"));
                c.get_probable_outages(
                    a.opt_int("region_id"),
                    a.opt_int("dso_id"),
                    group.as_deref(),
                    subgroup.as_deref(),
                )
                .await
            }
            "search_cities" => {
                c.search_cities(a.int("region_id", 0), a.int("dso_id", 0))
                    .await
            }
            "search_streets" => {
                c.search_streets(
                    a.int("region_id", 0),
                    a.int("dso_id", 0),
                    a.int("city_id", 0),
                )
                .await
            }
            "search_houses" => {
                c.search_houses(
                    a.int("region_id", 0),
                    a.int("dso_id", 0),
                    a.int("city_id", 0),
                    a.int("street_id", 0),
                )
                .await
            }
            _ => {
                c.request(&a.text("method"), &a.text("path"), json_body, params)
                    .await
            }
        }
    }))
}

fn error_of(failure: &Failure<ProxyError>) -> Json {
    match failure {
        Failure::Yasno(e) => json!({"class": e.class(), "text": e.text(), "status": e.status,
            "message": e.message}),
        Failure::NotAuthorized(m) => json!({"class": "YasnoNotAuthorized", "text": m}),
        Failure::Py(e) => json!({"class": e.class, "text": e.message}),
        Failure::Http(e) => json!({"class": e.class, "text": e.message}),
    }
}

fn pairs(items: &[(String, String)]) -> Json {
    Json::Array(items.iter().map(|(k, v)| json!([k, v])).collect())
}

struct Run {
    rt: tokio::runtime::Runtime,
    world: Arc<World>,
    store: Arc<FakeStore>,
    secrets: Arc<ScriptSecrets>,
    client: Option<Arc<Client>>,
    tasks: Vec<Option<JoinHandle<Outcome>>>,
    all: Vec<tokio::task::AbortHandle>,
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
        StepError::Raised(e.to_string())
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

    fn client(&self) -> Result<Arc<Client>, Malformed> {
        self.client.clone().ok_or(Malformed)
    }

    fn observe(&self, outcome: Outcome) -> Json {
        let (result, error) = match outcome {
            Ok(v) => (to_bridge(&v), Json::Null),
            Err(e) => (Json::Null, error_of(&e)),
        };
        let (sent, logs) = self.take();
        json!({"result": result, "error": error, "sent": sent, "logs": logs})
    }

    fn start(&mut self, name: &Json, kwargs: &Json) -> Result<JoinHandle<Outcome>, Malformed> {
        let name = name.as_str().ok_or(Malformed)?;
        let (_, spec) = METHODS.iter().find(|(n, _)| *n == name).ok_or(Malformed)?;
        let args = Args(kwargs_of(spec, kwargs)?);
        let task = call_of(self.client()?, Some(self.store.clone()), name, args)?;
        let handle = self.rt.spawn(task);
        self.all.push(handle.abort_handle());
        Ok(handle)
    }

    fn finished(&self, task: JoinHandle<Outcome>) -> Result<Json, Malformed> {
        if !task.is_finished() {
            return Err(Malformed);
        }
        let outcome = self.rt.block_on(task).map_err(|_| Malformed)?;
        Ok(self.observe(outcome))
    }

    fn sync(&self, name: &Json, kwargs: &Json) -> Result<Json, StepError> {
        let name = name.as_str().ok_or(Malformed)?;
        let (_, spec) = SYNC.iter().find(|(n, _)| *n == name).ok_or(Malformed)?;
        let args = Args(kwargs_of(spec, kwargs)?);
        let client = self.client()?;
        Ok(match name {
            "auth_state" => to_bridge(&client.auth_state()),
            "access_token" => to_bridge(&client.access_token()),
            "android_device_id" => {
                let store = args
                    .flag("store")
                    .then(|| self.store.clone() as Arc<dyn MetaStore>);
                Json::String(client.android_device_id(store.as_deref())?)
            }
            "_user_agent" => Json::String(client.user_agent()?),
            "_headers" => pairs(&client.headers()?),
            "base_url" => Json::String(client.base_url()),
            _ => Json::Object(
                client
                    .service_base()
                    .into_iter()
                    .map(|(k, v)| (k, Json::String(v)))
                    .collect(),
            ),
        })
    }

    fn step(&mut self, op: &str, args: &[Json]) -> Result<Json, StepError> {
        match (op, args) {
            ("client", [fields, Json::Bool(with_store)]) if fields.is_object() => {
                let settings = settings(fields.as_object().ok_or(Malformed)?)?;
                let transport = Arc::new(Scripted(self.world.clone()));
                let http = HttpxClient::new(transport, settings.request_timeout);
                let store = with_store.then(|| self.store.clone() as Arc<dyn MetaStore>);
                let secrets = self.secrets.clone() as Arc<dyn Secrets>;
                self.client = Some(Arc::new(YasnoClient::new(settings, store, http, secrets)));
                Ok(Json::Null)
            }
            ("attach", [Json::Bool(attach)]) => {
                let store = attach.then(|| self.store.clone() as Arc<dyn MetaStore>);
                self.client()?.set_store(store);
                Ok(Json::Null)
            }
            ("token", [Json::Object(_)]) => {
                let token = value_of(&args[0])?.into_dict().map_err(|_| Malformed)?;
                self.client()?.set_token(token);
                Ok(Json::Null)
            }
            ("auth_state", [value]) => {
                let value = value_of(value)?;
                self.client()?.set_auth_state(value);
                Ok(Json::Null)
            }
            ("store_set", [Json::String(key), value]) => {
                let value = value_of(value)?;
                self.store.meta_set(key, &value)?;
                Ok(Json::Null)
            }
            ("respond", specs) => {
                self.client()?;
                let queued = specs
                    .iter()
                    .map(response_of)
                    .collect::<Result<Vec<_>, _>>()?;
                lock(&self.world.queue).extend(queued);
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
                self.world.set(name);
                self.drain();
                let (sent, logs) = self.take();
                Ok(json!({"sent": sent, "logs": logs}))
            }
            ("sync", [name, kwargs]) => self.sync(name, kwargs),
            ("state", []) => {
                let client = self.client()?;
                let state = client.state();
                let store = lock(&self.store.0).clone();
                Ok(json!({"token": to_bridge(&PyValue::Dict(state.token)),
                    "auth_state": to_bridge(&state.auth_state), "android_id": state.android_id,
                    "store": to_bridge(&PyValue::Dict(store))}))
            }
            _ => Err(StepError::Malformed),
        }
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

/// Harness export `script(steps)`.
pub fn script(steps: &Json) -> Result<Json, String> {
    install_logger();
    LOGS.with(|l| l.borrow_mut().clear());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|e| format!("RuntimeError: {e}"))?;
    let mut run = Run {
        rt,
        world: Arc::new(World::default()),
        store: Arc::new(FakeStore::default()),
        secrets: Arc::new(ScriptSecrets::default()),
        client: None,
        tasks: Vec::new(),
        all: Vec::new(),
    };
    let result = steps_of(steps, &mut run);
    for task in &run.all {
        task.abort();
    }
    run.drain();
    LOGS.with(|l| l.borrow_mut().clear());
    result
}
