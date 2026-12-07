//! The harness export `script` (`src/port.rs`): the Rust twin of `record-env/kd_service_twin.py`,
//! which documents the steps and what each observes. Test scaffolding, like `tests/`: it lives
//! outside `src/` and is included with `#[path]`.
//!
//! The service runs on a current-thread tokio runtime driven step by step, as the twin drives an
//! asyncio loop: a step spawns its call and then lets the runtime run `DRAIN` rounds. Sleeps use
//! a virtual clock that moves only on "advance"; HTTP and MCS answer from scripted queues.

use super::api::{Dict, Failure, Io, KdService, KdSettings, Subscriber};
use super::pinned;
use db_rs::port::api::Clock;
use google_fcm::{HttpResponse, PostRequest};
use kd_client_rs::port::api::{KdRequest, KdResponse};
use py_httpx::Headers;
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyInt, PyValue};
use serde_json::{Map, Value as Json, json};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::watch;
use tokio::task::JoinHandle;

const DRAIN: usize = 200;
const TRANSPORT: [&str; 3] = ["ConnectError", "ReadTimeout", "RemoteProtocolError"];
const CONNECT: [&str; 3] = ["ConnectionRefusedError", "TimeoutError", "OSError"];

thread_local! {
    /// Records of `dtek.kd` and the "Google ..." records of `dtek.kd_google` logged on this
    /// thread (the script's runtime runs on the calling thread).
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
        matches!(metadata.target(), "dtek.kd" | "dtek.kd_google")
            && metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let message = record.args().to_string();
        if record.target() == "dtek.kd_google" && !message.starts_with("Google ") {
            return;
        }
        let level = match record.level() {
            log::Level::Error => "ERROR",
            log::Level::Warn => "WARNING",
            _ => "INFO",
        };
        let entry = json!([level, scrub(&message)]);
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

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `bytes.fromhex(text)`: pairs of hex digits, ASCII whitespace allowed between pairs.
fn unhex(value: &Json) -> Result<Vec<u8>, Malformed> {
    let text = value.as_str().ok_or(Malformed)?;
    let mut out = Vec::new();
    let mut chars = text.chars();
    let digit = |c: Option<char>| c.and_then(|c| c.to_digit(16)).ok_or(Malformed);
    while let Some(c) = chars.next() {
        if matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c') {
            continue;
        }
        let high = digit(Some(c))?;
        let low = digit(chars.next())?;
        out.push(u8::try_from(high * 16 + low).map_err(|_| Malformed)?);
    }
    Ok(out)
}

fn static_name(name: &str, known: &[&'static str]) -> Option<&'static str> {
    known.iter().copied().find(|k| *k == name)
}

enum Answer {
    Raise(&'static str, String),
    Response(i64, Vec<(Vec<u8>, Vec<u8>)>, Vec<u8>),
}

struct Queued {
    answer: Answer,
    hold: Option<String>,
}

enum SessionSpec {
    Raise(&'static str, String),
    Open(Vec<u8>, bool),
}

#[derive(Default)]
struct McsRecord {
    written: Vec<u8>,
    closed: bool,
}

#[derive(Default)]
struct VirtualClock {
    now: f64,
    waiting: Vec<Waker>,
}

#[derive(Default)]
struct World {
    queue: Mutex<VecDeque<Queued>>,
    sessions: Mutex<VecDeque<SessionSpec>>,
    mcs: Mutex<Vec<Arc<Mutex<McsRecord>>>>,
    sent: Mutex<Vec<Json>>,
    gates: Mutex<HashMap<String, watch::Sender<bool>>>,
    uuids: AtomicU64,
    /// `["urandom", false]`: `uuid4` raises `OSError` until `["urandom", true]`.
    urandom_fails: AtomicBool,
    clock: Mutex<VirtualClock>,
}

impl World {
    fn gate(&self, name: &str) -> watch::Sender<bool> {
        let mut gates = lock(&self.gates);
        gates
            .entry(name.to_string())
            .or_insert_with(|| watch::channel(false).0)
            .clone()
    }

    async fn answer(&self) -> Result<(i64, Vec<(Vec<u8>, Vec<u8>)>, Vec<u8>), PyError> {
        let next = lock(&self.queue).pop_front();
        let Some(queued) = next else {
            return Err(PyError::new("ConnectError", "no scripted response"));
        };
        if let Some(name) = queued.hold {
            let mut rx = self.gate(&name).subscribe();
            let _ = rx.wait_for(|open| *open).await;
        }
        match queued.answer {
            Answer::Raise(class, message) => Err(PyError::new(class, message)),
            Answer::Response(status, headers, body) => Ok((status, headers, body)),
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

fn pairs(items: &[(String, String)]) -> Json {
    Json::Array(items.iter().map(|(k, v)| json!([k, v])).collect())
}

/// The scripted host of the service.
struct Host(Arc<World>);

/// A virtual `asyncio.sleep`.
struct Sleep {
    world: Arc<World>,
    deadline: f64,
}

impl Future for Sleep {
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

/// The client's side of a scripted MCS session: reads the server's bytes, then EOF or nothing.
struct Stream {
    data: Vec<u8>,
    at: usize,
    eof: bool,
    record: Arc<Mutex<McsRecord>>,
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.at < self.data.len() {
            let n = buf.remaining().min(self.data.len() - self.at);
            let at = self.at;
            buf.put_slice(&self.data[at..at + n]);
            self.at += n;
            Poll::Ready(Ok(()))
        } else if self.eof {
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        lock(&self.record).written.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        lock(&self.record).closed = true;
        Poll::Ready(Ok(()))
    }
}

impl Drop for Stream {
    /// The original's `finally: writer.close()` also runs on cancellation.
    fn drop(&mut self) {
        lock(&self.record).closed = true;
    }
}

impl Io for Host {
    type Stream = Stream;

    async fn request(&self, request: KdRequest) -> Result<KdResponse, PyError> {
        lock(&self.0.sent).push(json!({
            "request": request.method, "url": request.url, "headers": pairs(&request.headers),
            "json": request.json.as_ref().map_or(Json::Null, to_bridge),
            "params": request.params.as_deref().map_or(Json::Null, pairs),
        }));
        let (status, raw, content) = self.0.answer().await?;
        Ok(KdResponse {
            status,
            headers: Headers { raw },
            content,
        })
    }

    async fn post(&self, request: PostRequest) -> Result<HttpResponse, PyError> {
        let headers: Vec<(String, String)> = request
            .headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        lock(&self.0.sent).push(json!({
            "post": request.url, "headers": pairs(&headers), "body": hex(&request.body),
            "follow_redirects": request.follow_redirects, "timeout": null,
        }));
        let (status, _, content) = self.0.answer().await?;
        let status = u16::try_from(status).unwrap_or_default();
        Ok(HttpResponse { status, content })
    }

    async fn webhook(&self, url: &str, body: Vec<u8>) -> Result<(), PyError> {
        lock(&self.0.sent).push(json!({
            "post": url, "headers": null, "body": hex(&body), "follow_redirects": null,
            "timeout": super::api::WEBHOOK_TIMEOUT,
        }));
        self.0.answer().await.map(drop)
    }

    async fn close(&self) {
        lock(&self.0.sent).push(json!({"aclose": true}));
    }

    async fn connect(&self, host: &str, port: u16, _timeout: Duration) -> Result<Stream, PyError> {
        lock(&self.0.sent).push(json!({"connect": [host, port]}));
        let next = lock(&self.0.sessions).pop_front();
        match next {
            None => Err(PyError::new(
                "ConnectionRefusedError",
                "no scripted MCS session",
            )),
            Some(SessionSpec::Raise(class, message)) => Err(PyError::new(class, message)),
            Some(SessionSpec::Open(data, eof)) => {
                let record = Arc::new(Mutex::new(McsRecord::default()));
                lock(&self.0.mcs).push(Arc::clone(&record));
                Ok(Stream {
                    data,
                    at: 0,
                    eof,
                    record,
                })
            }
        }
    }

    fn sleep(&self, secs: f64) -> impl Future<Output = ()> + Send {
        let deadline = lock(&self.0.clock).now + secs;
        Sleep {
            world: Arc::clone(&self.0),
            deadline,
        }
    }

    fn uuid4(&self) -> Result<String, PyError> {
        if self.0.urandom_fails.load(Ordering::SeqCst) {
            return Err(PyError::new("OSError", "scripted urandom failure"));
        }
        let n = self.0.uuids.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(format!("00000000-0000-4000-8000-{n:012x}"))
    }

    fn clock(&self) -> Clock {
        Arc::new(|| {
            let ms = pinned::now_ms() as i64;
            jiff::Timestamp::from_millisecond(ms).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
        })
    }
}

fn hold_of(spec: &Map<String, Json>) -> Result<Option<String>, Malformed> {
    match spec.get("hold") {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(Malformed),
    }
}

fn only(spec: &Map<String, Json>, keys: &[&str]) -> bool {
    spec.keys().all(|k| keys.contains(&k.as_str()))
}

fn response_of(spec: &Json) -> Result<Queued, Malformed> {
    let spec = spec.as_object().ok_or(Malformed)?;
    if let Some(class) = spec.get("raise") {
        let class = class.as_str().and_then(|c| static_name(c, &TRANSPORT));
        let message = spec.get("message").and_then(Json::as_str);
        let (Some(class), Some(message), true) =
            (class, message, only(spec, &["raise", "message", "hold"]))
        else {
            return Err(Malformed);
        };
        let answer = Answer::Raise(class, message.to_string());
        return Ok(Queued {
            answer,
            hold: hold_of(spec)?,
        });
    }
    let status = spec.get("status").filter(|s| s.is_i64() || s.is_u64());
    let status = status.and_then(Json::as_i64).ok_or(Malformed)?;
    if !only(spec, &["status", "headers", "body", "hold"]) || !(100..=999).contains(&status) {
        return Err(Malformed);
    }
    let mut raw = Vec::new();
    let empty = Vec::new();
    let headers = match spec.get("headers") {
        None => &empty,
        Some(h) => h.as_array().ok_or(Malformed)?,
    };
    for pair in headers {
        match pair.as_array().map(Vec::as_slice) {
            Some([k, v]) => raw.push((k, v)),
            _ => return Err(Malformed),
        }
    }
    let raw = raw
        .into_iter()
        .map(|(k, v)| Ok((unhex(k)?, unhex(v)?)))
        .collect::<Result<Vec<_>, Malformed>>()?;
    let body = spec.get("body").map_or(Ok(Vec::new()), unhex)?;
    let hold = hold_of(spec)?;
    Ok(Queued {
        answer: Answer::Response(status, raw, body),
        hold,
    })
}

fn session_of(spec: &Json) -> Result<SessionSpec, Malformed> {
    let spec = spec.as_object().ok_or(Malformed)?;
    if let Some(class) = spec.get("raise") {
        let class = class.as_str().and_then(|c| static_name(c, &CONNECT));
        let message = spec.get("message").and_then(Json::as_str);
        return match (class, message, spec.len() == 2) {
            (Some(class), Some(message), true) => {
                Ok(SessionSpec::Raise(class, message.to_string()))
            }
            _ => Err(Malformed),
        };
    }
    if !only(spec, &["read", "eof"]) {
        return Err(Malformed);
    }
    let eof = match spec.get("eof") {
        None => false,
        Some(Json::Bool(b)) => *b,
        Some(_) => return Err(Malformed),
    };
    let read = spec.get("read").map_or(Ok(Vec::new()), unhex)?;
    Ok(SessionSpec::Open(read, eof))
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Str,
    Bool,
    Int,
    Dict,
    Pos,
}

use Kind::*;

fn kind_ok(kind: Kind, value: &Json) -> bool {
    match kind {
        Str => value.is_string(),
        Bool => value.is_boolean(),
        Int => value.is_i64(),
        Dict => {
            value.is_object() && from_bridge(value).is_ok_and(|v| matches!(v, PyValue::Dict(_)))
        }
        Pos => value.is_number() && value.as_f64().is_some_and(|x| 0.0 < x && x < 1e9),
    }
}

type Spec = &'static [(&'static str, Kind, bool)];

#[rustfmt::skip]
const METHODS: &[(&str, Spec)] = &[
    ("request_code", &[("phone", Str, true), ("recaptcha_token", Str, false)]),
    ("verify", &[("phone", Str, true), ("code", Str, true), ("recaptcha_token", Str, false)]),
    ("logout", &[]), ("refresh_token", &[]), ("subscriptions", &[]),
    ("streets", &[("search", Str, true)]),
    ("aos", &[("street", Str, true), ("search", Str, true)]),
    ("add_subscription", &[("ao", Str, true), ("premise", Str, false), ("label", Str, false)]),
    ("set_notifications", &[("address_id", Int, true), ("enabled", Bool, true), ("at_night", Bool, true)]),
    ("remove_subscription", &[("address_id", Int, true)]),
    ("pushes", &[("since_id", Int, false), ("limit", Int, false)]),
    ("start", &[]), ("stop", &[]), ("start_listener", &[]), ("stop_listener", &[]),
    ("status", &[]), ("authorized", &[]), ("listener_running", &[]), ("google_state", &[]),
    ("uuid", &[]), ("ensure_google", &[]), ("handle_push", &[("push", Dict, true)]),
    ("save_token", &[("token", Str, true)]),
];

#[rustfmt::skip]
const SETTINGS: &[(&str, Kind)] = &[
    ("kd_enabled", Bool), ("kd_base_url", Str), ("kd_push_webhook", Str), ("kd_cert_sha1", Str),
    ("retry_backoff_max", Pos), ("request_timeout", Pos), ("kd_db_path", Str),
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

type Outcome = Result<PyValue, Failure>;
type Call = Pin<Box<dyn Future<Output = Outcome> + Send>>;

fn none<E>(r: Result<(), E>) -> Result<PyValue, E> {
    r.map(|()| PyValue::Null)
}

fn dict(d: Dict) -> PyValue {
    PyValue::Dict(d)
}

/// The call of `method` with validated `kwargs`.
fn call_of(service: &KdService<Host>, method: &str, kwargs: &Map<String, Json>) -> Call {
    let s = service.clone();
    let text = |k: &str| {
        kwargs
            .get(k)
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string()
    };
    let flag = |k: &str| kwargs.get(k).and_then(Json::as_bool).unwrap_or(false);
    let int = |k: &str, d: i64| kwargs.get(k).and_then(Json::as_i64).unwrap_or(d);
    let (a, b, c) = (text("phone"), text("code"), text("recaptcha_token"));
    match method {
        "request_code" => Box::pin(async move { s.request_code(&a, &c).await }),
        "verify" => Box::pin(async move { s.verify(&a, &b, &c).await.map(dict) }),
        "logout" => Box::pin(async move { none(s.logout().await) }),
        "refresh_token" => Box::pin(async move { none(s.refresh_token().await) }),
        "subscriptions" => Box::pin(async move { s.subscriptions().await.map(dict) }),
        "streets" => {
            let search = text("search");
            Box::pin(async move { s.streets(&search).await })
        }
        "aos" => {
            let (street, search) = (text("street"), text("search"));
            Box::pin(async move { s.aos(&street, &search).await })
        }
        "add_subscription" => {
            let (ao, premise, label) = (text("ao"), text("premise"), text("label"));
            Box::pin(async move { s.add_subscription(&ao, &premise, &label).await.map(dict) })
        }
        "set_notifications" => {
            let (id, on, night) = (int("address_id", 0), flag("enabled"), flag("at_night"));
            Box::pin(async move { s.set_notifications(id, on, night).await })
        }
        "remove_subscription" => {
            let id = int("address_id", 0);
            Box::pin(async move { s.remove_subscription(id).await })
        }
        "pushes" => {
            let (since, limit) = (int("since_id", 0), int("limit", 50));
            Box::pin(async move { Ok(PyValue::List(s.pushes(since, limit)?)) })
        }
        "start" => Box::pin(async move { none(s.start().await) }),
        "stop" => Box::pin(async move {
            {
                s.stop().await;
                Ok(PyValue::Null)
            }
        }),
        "start_listener" => Box::pin(async move { none(s.start_listener().await) }),
        "stop_listener" => Box::pin(async move {
            {
                s.stop_listener().await;
                Ok(PyValue::Null)
            }
        }),
        "status" => Box::pin(async move { Ok(dict(s.status()?)) }),
        "authorized" => Box::pin(async move { Ok(PyValue::Bool(s.authorized()?)) }),
        "listener_running" => Box::pin(async move { Ok(PyValue::Bool(s.listener_running())) }),
        "google_state" => Box::pin(async move { Ok(dict(s.google_state()?)) }),
        "uuid" => Box::pin(async move { Ok(PyValue::Str(s.uuid()?)) }),
        "ensure_google" => Box::pin(async move { s.ensure_google().await.map(dict) }),
        "handle_push" => {
            let push = kwargs.get("push").map(from_bridge);
            let push = match push {
                Some(Ok(v)) => v.into_dict().unwrap_or_default(),
                _ => Dict::new(),
            };
            Box::pin(async move { none(s.handle_push(push).await) })
        }
        _ => {
            let token = text("token");
            Box::pin(async move { Ok(s.save_token(&token).map(|()| PyValue::Null)?) })
        }
    }
}

fn error_of(e: &Failure) -> Json {
    let mut out = Map::new();
    out.insert("class".into(), json!(e.class()));
    out.insert("text".into(), json!(scrub(&e.text())));
    if let Failure::Kd(kd) = e {
        out.insert("status".into(), json!(kd.status));
        out.insert("message".into(), json!(kd.message));
        if let Some(captcha) = &kd.captcha {
            out.insert("link".into(), to_bridge(&captcha.link));
            out.insert("site_key".into(), json!(captcha.site_key));
        }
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
        rows("SELECT key, value FROM kd_meta ORDER BY key")?,
        rows("SELECT * FROM kd_subs ORDER BY id")?,
        rows("SELECT * FROM kd_pushes ORDER BY id")?,
    ))
}

static FOLDERS: AtomicU64 = AtomicU64::new(0);

struct Run {
    rt: tokio::runtime::Runtime,
    world: Arc<World>,
    folder: std::path::PathBuf,
    db: std::path::PathBuf,
    service: Option<KdService<Host>>,
    tasks: Vec<Option<JoinHandle<Outcome>>>,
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

    fn service(&self) -> Result<&KdService<Host>, Malformed> {
        self.service.as_ref().ok_or(Malformed)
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
        let kwargs = kwargs_of(spec, kwargs)?;
        let call = call_of(self.service()?, name, &kwargs);
        let task = self.rt.spawn(call);
        self.all.push(task.abort_handle());
        Ok(task)
    }

    fn finished(&self, task: JoinHandle<Outcome>) -> Result<Json, Malformed> {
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

    fn settings(&self, settings: &Json) -> Result<KdSettings, Malformed> {
        let settings = settings.as_object().ok_or(Malformed)?;
        for (key, value) in settings {
            let (_, kind) = SETTINGS.iter().find(|(k, _)| k == key).ok_or(Malformed)?;
            if !kind_ok(*kind, value) {
                return Err(Malformed);
            }
        }
        let text = |k: &str, d: &str| {
            settings
                .get(k)
                .and_then(Json::as_str)
                .unwrap_or(d)
                .to_string()
        };
        let number = |k: &str, d: f64| settings.get(k).and_then(Json::as_f64).unwrap_or(d);
        let rel = text("kd_db_path", "kd.db");
        let bad = rel.is_empty()
            || rel.starts_with(['/', '\\'])
            || rel.contains(':')
            || rel.replace('\\', "/").split('/').any(|p| p == "..");
        let base = text("kd_base_url", "https://kd.test");
        if bad || !(base.starts_with("http://") || base.starts_with("https://")) {
            return Err(Malformed);
        }
        let db = self.folder.join(&rel);
        Ok(KdSettings {
            kd_enabled: settings
                .get("kd_enabled")
                .and_then(Json::as_bool)
                .unwrap_or(true),
            kd_db_path: db.to_string_lossy().into_owned(),
            kd_base_url: base,
            kd_push_webhook: text("kd_push_webhook", ""),
            kd_ca_bundle: String::new(),
            kd_cert_sha1: text("kd_cert_sha1", ""),
            request_timeout: number("request_timeout", 30.0),
            retry_backoff_max: number("retry_backoff_max", 300.0),
        })
    }

    fn step(&mut self, op: &str, args: &[Json]) -> Result<Json, StepError> {
        match (op, args) {
            ("service", [settings]) if self.service.is_none() => {
                let settings = self.settings(settings)?;
                self.db = settings.kd_db_path.clone().into();
                let host = Arc::new(Host(Arc::clone(&self.world)));
                self.service = Some(KdService::new(settings, host));
                Ok(Json::Null)
            }
            ("respond", specs) => {
                self.service()?;
                for spec in specs {
                    let queued = response_of(spec)?;
                    lock(&self.world.queue).push_back(queued);
                }
                Ok(Json::Null)
            }
            ("mcs", specs) => {
                self.service()?;
                for spec in specs {
                    let session = session_of(spec)?;
                    lock(&self.world.sessions).push_back(session);
                }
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
                self.world.gate(name).send_replace(true);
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
            ("urandom", [Json::Bool(ok)]) => {
                self.world.urandom_fails.store(!ok, Ordering::SeqCst);
                Ok(Json::Null)
            }
            ("meta_set", [Json::String(key), value]) => {
                let value = from_bridge(value).map_err(|_| Malformed)?;
                self.service()?.store()?.meta_set(key, &value)?;
                Ok(Json::Null)
            }
            ("upsert_sub", [id, payload, Json::String(label)])
                if kind_ok(Int, id) && payload.is_object() =>
            {
                let payload = from_bridge(payload).map_err(|_| Malformed)?;
                let id = id.as_i64().ok_or(Malformed)?;
                let store = self.service()?.store()?;
                let sub = store.upsert_sub(id, &payload, label)?;
                Ok(sub.map_or_else(|| json!({}), |s| to_bridge(&s.to_py())))
            }
            ("add_push", [push]) if push.is_object() => {
                let push = match from_bridge(push) {
                    Ok(v @ PyValue::Dict(_)) => v.into_dict().unwrap_or_default(),
                    _ => return Err(StepError::Malformed),
                };
                let id = self.service()?.store()?.add_push(&push)?;
                Ok(id.map_or(Json::Null, |i| json!(i)))
            }
            ("state", []) => {
                let service = self.service()?;
                let (meta, subs, pushes) =
                    dump(&self.db).unwrap_or((Json::Null, Json::Null, Json::Null));
                let client = service.session().map_or(
                    Json::Null,
                    |s| json!({"token": s.token, "uuid": s.uuid, "user_id": to_bridge(&s.user_id)}),
                );
                let opt = |v: Option<String>| v.map_or(Json::Null, |v| json!(scrub(&v)));
                let mcs: Vec<Json> = lock(&self.world.mcs)
                    .iter()
                    .map(|r| {
                        let r = lock(r);
                        json!({"written": hex(&r.written), "closed": r.closed})
                    })
                    .collect();
                Ok(json!({
                    "meta": meta, "subs": subs, "pushes": pushes, "client": client,
                    "running": service.listener_running(), "connected_at": opt(service.connected_at()),
                    "last_error": opt(service.last_error()), "mcs": mcs,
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
    let name = format!("kd-service-rs-{}-{n}", std::process::id());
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
