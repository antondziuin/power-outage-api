//! The harness export `script` (`src/port.rs`): the Rust twin of `record-env/kd_client_twin.py`,
//! which documents the steps and what each observes. Test scaffolding, like `tests/`: it lives
//! outside `src/` and is included with `#[path]`.

use super::api::{Call, KdClient, KdFailure, KdHttp, KdRequest, KdResponse, OnToken, Session};
use py_httpx::Headers;
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyValue};
use serde_json::{Map, Value as Json, json};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Once, PoisonError};

thread_local! {
    /// Records of the `dtek.kd_client` target logged on this thread (the script's runtime runs
    /// on the calling thread).
    static LOGS: RefCell<Vec<Json>> = const { RefCell::new(Vec::new()) };
}

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.target() == "dtek.kd_client" && metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            let level = match record.level() {
                log::Level::Error => "ERROR",
                log::Level::Warn => "WARNING",
                _ => "INFO",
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
            log::set_max_level(log::LevelFilter::Info);
        }
    });
}

struct Malformed;

/// An `httpx` transport error (or the `ValueError` of an unencodable `json=`).
#[derive(Debug)]
pub struct TransportError(String, String);

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.0, self.1)
    }
}

enum Spec {
    Raise(String, String),
    Answer(KdResponse, Option<String>),
}

#[derive(Default)]
struct Scripted {
    queue: Mutex<VecDeque<Spec>>,
    sent: Mutex<Vec<Json>>,
    owner: Mutex<Option<Arc<Mutex<Session>>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Default)]
struct Stand(Arc<Scripted>);

fn pairs(items: &[(String, String)]) -> Json {
    Json::Array(items.iter().map(|(k, v)| json!([k, v])).collect())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl KdHttp for Stand {
    type Error = TransportError;

    async fn request(&self, request: KdRequest) -> Result<KdResponse, TransportError> {
        let body = match request.body() {
            Some(Err(e)) => return Err(TransportError(e.class.into(), e.message)),
            Some(Ok(bytes)) => Json::String(hex(&bytes)),
            None => Json::Null,
        };
        lock(&self.0.sent).push(json!({
            "method": request.method, "url": request.url, "headers": pairs(&request.headers),
            "json": request.json.as_ref().map_or(Json::Null, to_bridge),
            "params": request.params.as_deref().map_or(Json::Null, pairs), "body": body,
        }));
        let next = lock(&self.0.queue).pop_front();
        match next {
            None => Err(TransportError(
                "ConnectError".into(),
                "no scripted response".into(),
            )),
            Some(Spec::Raise(class, message)) => Err(TransportError(class, message)),
            Some(Spec::Answer(response, during)) => {
                if let (Some(token), Some(owner)) = (during, lock(&self.0.owner).as_ref()) {
                    lock(owner).token = token;
                }
                Ok(response)
            }
        }
    }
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

fn response_of(spec: &Json) -> Result<Spec, Malformed> {
    let spec = spec.as_object().ok_or(Malformed)?;
    if let Some(class) = spec.get("raise") {
        let class = class.as_str().ok_or(Malformed)?;
        let message = spec
            .get("message")
            .and_then(Json::as_str)
            .ok_or(Malformed)?;
        let known = ["ConnectError", "ReadTimeout", "RemoteProtocolError"].contains(&class);
        if spec.len() != 2 || !known {
            return Err(Malformed);
        }
        return Ok(Spec::Raise(class.into(), message.into()));
    }
    let allowed = ["status", "headers", "body", "during"];
    let status = spec.get("status").and_then(Json::as_i64).ok_or(Malformed)?;
    if spec.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(Malformed);
    }
    let mut raw = Vec::new();
    for pair in spec
        .get("headers")
        .map_or(Ok(&Vec::new()), |h| h.as_array().ok_or(Malformed))?
    {
        match pair.as_array().map(Vec::as_slice) {
            Some([k, v]) => raw.push((unhex(k)?, unhex(v)?)),
            _ => return Err(Malformed),
        }
    }
    let content = spec.get("body").map_or(Ok(Vec::new()), unhex)?;
    let during = match spec.get("during") {
        None | Some(Json::Null) => None,
        Some(Json::Object(d)) if d.len() == 1 => Some(
            d.get("token")
                .and_then(Json::as_str)
                .ok_or(Malformed)?
                .to_string(),
        ),
        Some(_) => return Err(Malformed),
    };
    let response = KdResponse {
        status,
        headers: Headers { raw },
        content,
    };
    Ok(Spec::Answer(response, during))
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Any,
    Str,
    OptStr,
    Bool,
    Id,
    Params,
}

use Kind::*;

type Spec2 = &'static [(&'static str, Kind, bool)];

#[rustfmt::skip]
const METHODS: &[(&str, Spec2)] = &[
    ("countries", &[]),
    ("request_code", &[("phone", Str, true), ("recaptcha_token", Any, false)]),
    ("verify", &[("phone", Str, true), ("code", Str, true), ("fcm_token", OptStr, true), ("recaptcha_token", Any, false)]),
    ("refresh", &[("fcm_token", OptStr, true)]),
    ("logout", &[]),
    ("dtek_list", &[]),
    ("dtek_schedule", &[("address_id", Id, true)]),
    ("add_dtek_address", &[("ao", OptStr, false), ("premise", OptStr, false)]),
    ("delete_dtek_address", &[("address_id", Id, true)]),
    ("set_dtek_notifications", &[("address_id", Id, true), ("enabled", Bool, true), ("at_night", Bool, true)]),
    ("guess_dtek_streets", &[("search", Str, true)]),
    ("guess_dtek_aos", &[("street", Str, true), ("search", Str, true)]),
    ("ukrenergo_state", &[]),
    ("user_subscriptions", &[]),
    ("change_notification", &[("topic_id", Id, true), ("state", Bool, true)]),
];

const REQUEST: Spec2 = &[
    ("auth", Bool, false),
    ("json_body", Any, false),
    ("params", Params, false),
    ("recaptcha_token", Any, false),
];

fn is_kind(kind: Kind, value: &Json) -> bool {
    match kind {
        Any => true,
        Str => value.is_string(),
        OptStr => value.is_null() || value.is_string(),
        Bool => value.is_boolean(),
        Id => value.is_string() || value.is_i64(),
        Params => {
            value.is_null()
                || value
                    .as_object()
                    .is_some_and(|m| m.values().all(Json::is_string))
        }
    }
}

fn arguments(spec: Spec2, kwargs: &Json) -> Result<&Map<String, Json>, Malformed> {
    let kwargs = kwargs.as_object().ok_or(Malformed)?;
    for (name, value) in kwargs {
        match spec.iter().find(|(n, _, _)| n == name) {
            Some((_, kind, _)) if is_kind(*kind, value) => {}
            _ => return Err(Malformed),
        }
    }
    if spec
        .iter()
        .any(|(n, _, required)| *required && !kwargs.contains_key(*n))
    {
        return Err(Malformed);
    }
    Ok(kwargs)
}

/// An argument the original's dynamic typing may refuse: the CAPTCHA proof, which must be a str.
enum Proof {
    Text(String),
    NotStr,
}

fn proof(kwargs: &Map<String, Json>) -> Proof {
    match kwargs.get("recaptcha_token") {
        None => Proof::Text(String::new()),
        Some(Json::String(s)) => Proof::Text(s.clone()),
        Some(_) => Proof::NotStr,
    }
}

fn s<'a>(kwargs: &'a Map<String, Json>, name: &str) -> &'a str {
    kwargs.get(name).and_then(Json::as_str).unwrap_or_default()
}

fn opt<'a>(kwargs: &'a Map<String, Json>, name: &str) -> Option<&'a str> {
    kwargs.get(name).and_then(Json::as_str)
}

fn flag(kwargs: &Map<String, Json>, name: &str) -> bool {
    kwargs.get(name).and_then(Json::as_bool).unwrap_or(true)
}

/// `f"{value}"` of an id (an int or a str).
fn id(kwargs: &Map<String, Json>, name: &str) -> String {
    match kwargs.get(name) {
        Some(Json::String(text)) => text.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

type Done = Result<Option<PyValue>, KdFailure<TransportError>>;

async fn call(client: &KdClient<Stand>, method: &str, kw: &Map<String, Json>) -> Done {
    let proof = proof(kw);
    let token = match &proof {
        Proof::Text(t) => t.as_str(),
        Proof::NotStr => return Err(KdFailure::InvalidCaptcha),
    };
    let value = match method {
        "countries" => client.countries().await,
        "request_code" => client.request_code(s(kw, "phone"), token).await,
        "verify" => {
            let (phone, code) = (s(kw, "phone"), s(kw, "code"));
            client
                .verify(phone, code, opt(kw, "fcm_token"), token)
                .await
        }
        "refresh" => client.refresh(opt(kw, "fcm_token")).await,
        "logout" => return client.logout().await.map(|()| None),
        "dtek_list" => client.dtek_list().await,
        "dtek_schedule" => client.dtek_schedule(id(kw, "address_id")).await,
        "add_dtek_address" => {
            client
                .add_dtek_address(opt(kw, "ao"), opt(kw, "premise"))
                .await
        }
        "delete_dtek_address" => client.delete_dtek_address(id(kw, "address_id")).await,
        "set_dtek_notifications" => {
            let (enabled, at_night) = (flag(kw, "enabled"), flag(kw, "at_night"));
            let address = id(kw, "address_id");
            client
                .set_dtek_notifications(address, enabled, at_night)
                .await
        }
        "guess_dtek_streets" => client.guess_dtek_streets(s(kw, "search")).await,
        "guess_dtek_aos" => {
            client
                .guess_dtek_aos(s(kw, "street"), s(kw, "search"))
                .await
        }
        "ukrenergo_state" => client.ukrenergo_state().await,
        "user_subscriptions" => client.user_subscriptions().await,
        _ => {
            client
                .change_notification(id(kw, "topic_id"), flag(kw, "state"))
                .await
        }
    };
    value.map(Some)
}

async fn request(
    client: &KdClient<Stand>,
    method: &str,
    path: &str,
    kw: &Map<String, Json>,
) -> Done {
    let Proof::Text(token) = proof(kw) else {
        return Err(KdFailure::InvalidCaptcha);
    };
    let json_body = match kw.get("json_body") {
        None | Some(Json::Null) => None,
        // INFALLIBLE in effect: `step` checked that the value decodes.
        Some(value) => from_bridge(value).ok(),
    };
    let params = kw.get("params").and_then(Json::as_object).map(|m| {
        let text = |v: &Json| v.as_str().unwrap_or_default().to_string();
        m.iter().map(|(k, v)| (k.clone(), text(v))).collect()
    });
    let call = Call {
        auth: flag(kw, "auth"),
        json_body,
        params,
        recaptcha_token: &token,
    };
    client.request(method, path, call).await.map(Some)
}

fn error_of(failure: &KdFailure<TransportError>) -> Json {
    let text = failure.to_text();
    let (class, message) = text.split_once(": ").unwrap_or((&text, ""));
    let mut out = json!({ "class": class, "text": message });
    if let KdFailure::Kd(e) = failure {
        out["status"] = json!(e.status);
        out["message"] = json!(e.message);
        if let Some(captcha) = &e.captcha {
            out["link"] = to_bridge(&captcha.link);
            out["site_key"] = json!(captcha.site_key);
        }
    }
    out
}

struct State {
    client: Option<KdClient<Stand>>,
    http: Stand,
    saved: Arc<Mutex<Vec<String>>>,
    /// A result nested deeper than the bindings carry (`MAX_BRIDGE_DEPTH`, ADR-030): the script
    /// raises `RecursionError`, as the recorder does when it writes the original's result.
    deep: std::cell::Cell<bool>,
}

/// The deepest value a script hands back to Python (rust/scraper-rs, ADR-030).
const MAX_BRIDGE_DEPTH: usize = 1000;

fn on_token(mode: &Json, saved: &Arc<Mutex<Vec<String>>>) -> Result<Option<OnToken>, Malformed> {
    let saved = Arc::clone(saved);
    let callback: OnToken = match mode.as_str() {
        _ if mode.is_null() => return Ok(None),
        Some("sync" | "async") => Arc::new(move |token| {
            lock(&saved).push(token);
            Box::pin(async { Ok(()) })
        }),
        Some("raise") => {
            Arc::new(|_| Box::pin(async { Err(PyError::new("RuntimeError", "on_token failed")) }))
        }
        _ => return Err(Malformed),
    };
    Ok(Some(callback))
}

fn observe(
    rt: &tokio::runtime::Runtime,
    state: &State,
    run: impl std::future::Future<Output = Done>,
) -> Json {
    lock(&state.http.0.sent).clear();
    lock(&state.saved).clear();
    LOGS.with(|logs| logs.borrow_mut().clear());
    let outcome = rt.block_on(run);
    let deep = |v: &PyValue| py_value::bridge::deeper_than(v, MAX_BRIDGE_DEPTH);
    let link_deep = |e: &KdFailure<TransportError>| match e {
        KdFailure::Kd(e) => e.captcha.as_ref().is_some_and(|c| deep(&c.link)),
        _ => false,
    };
    if outcome
        .as_ref()
        .map_or_else(link_deep, |v| v.as_ref().is_some_and(deep))
    {
        state.deep.set(true);
        return Json::Null;
    }
    let (result, error) = match outcome {
        Ok(value) => (value.as_ref().map_or(Json::Null, to_bridge), Json::Null),
        Err(e) => (Json::Null, error_of(&e)),
    };
    let token = state
        .client
        .as_ref()
        .map(|c| lock(&c.session()).token.clone());
    json!({
        "result": result, "error": error, "sent": std::mem::take(&mut *lock(&state.http.0.sent)),
        "saved": lock(&state.saved).clone(), "token": token,
        "logs": LOGS.with(|logs| std::mem::take(&mut *logs.borrow_mut())),
    })
}

fn step(
    rt: &tokio::runtime::Runtime,
    state: &mut State,
    op: &str,
    args: &[Json],
) -> Result<Json, Malformed> {
    match (op, args) {
        ("client", [Json::String(base)]) => {
            let http = Stand::default();
            let client = KdClient::new(base, http.clone());
            *lock(&http.0.owner) = Some(client.session());
            state.http = http;
            state.client = Some(client);
            Ok(Json::Null)
        }
        ("set", [Json::String(name), value]) => {
            let client = state.client.as_ref().ok_or(Malformed)?;
            let session = client.session();
            let mut session = lock(&session);
            match (name.as_str(), value) {
                ("token", Json::String(v)) => session.token = v.clone(),
                ("uuid", Json::String(v)) => session.uuid = v.clone(),
                ("user_id", v) => session.user_id = from_bridge(v).map_err(|_| Malformed)?,
                _ => return Err(Malformed),
            }
            Ok(Json::Null)
        }
        ("on_token", [mode]) => {
            let callback = on_token(mode, &state.saved)?;
            state
                .client
                .as_mut()
                .ok_or(Malformed)?
                .set_on_token(callback);
            Ok(Json::Null)
        }
        ("respond", specs) => {
            state.client.as_ref().ok_or(Malformed)?;
            let specs: Vec<Spec> = specs.iter().map(response_of).collect::<Result<_, _>>()?;
            lock(&state.http.0.queue).extend(specs);
            Ok(Json::Null)
        }
        ("call", [Json::String(method), kwargs]) => {
            let spec = METHODS
                .iter()
                .find(|(m, _)| m == method)
                .ok_or(Malformed)?
                .1;
            let kw = arguments(spec, kwargs)?;
            let client = state.client.as_ref().ok_or(Malformed)?;
            Ok(observe(rt, state, call(client, method, kw)))
        }
        ("request", [Json::String(method), Json::String(path), kwargs]) => {
            let kw = arguments(REQUEST, kwargs)?;
            if kw.get("json_body").is_some_and(|v| from_bridge(v).is_err()) {
                return Err(Malformed);
            }
            let client = state.client.as_ref().ok_or(Malformed)?;
            Ok(observe(rt, state, request(client, method, path, kw)))
        }
        ("headers", [Json::Bool(auth)]) => {
            let client = state.client.as_ref().ok_or(Malformed)?;
            Ok(pairs(&client.headers(*auth)))
        }
        _ => Err(Malformed),
    }
}

/// `script(steps)`: one `{"ok": observation}` per step.
pub fn script(steps: &Json) -> Result<Json, String> {
    install_logger();
    let steps = steps.as_array().ok_or("TypeError: steps must be a list")?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|e| format!("OSError: {e}"))?;
    let saved = Arc::default();
    let mut state = State {
        client: None,
        http: Stand::default(),
        saved,
        deep: std::cell::Cell::new(false),
    };
    let mut results = Vec::new();
    for (index, item) in steps.iter().enumerate() {
        let malformed = || format!("TypeError: malformed step {index}");
        let item = item.as_array().ok_or_else(malformed)?;
        let Some((Json::String(op), args)) = item.split_first() else {
            return Err(malformed());
        };
        let observed = step(&rt, &mut state, op, args).map_err(|Malformed| malformed())?;
        results.push(json!({ "ok": observed }));
    }
    if state.deep.get() {
        return Err("RecursionError: maximum recursion depth exceeded".into());
    }
    Ok(Json::Array(results))
}
