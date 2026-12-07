//! The Rust API of `notification_delivery.py`: Telegram and MQTT dispatch of the persistent
//! catalogue notices of [`NotificationStore`], with the original's names (GLOSSARY.md).
//!
//! The HTTP layer (httpx's `AsyncClient` with its wire transport) is the [`TelegramHttp`] trait:
//! [`TelegramSender`] builds the exact request httpx sends (URL with the bot credential, headers,
//! JSON body) and handles the response; an implementation sends it with no redirects, no proxy
//! from the environment, a 10 s timeout per phase and one connection, and decodes a
//! `Content-Encoding` as httpx does.

use indexmap::IndexMap;
use notifications_rs::port::api::{NotificationStore, Record, int_field, py};
use py_value::{PyError, PyInt, PyValue};
use std::cell::Cell;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

/// A boxed future, as the dyn traits return it.
pub type Pending<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The nonsecret URL httpx sees (and logs); the transport sends to the bot URL.
pub const TELEGRAM_SEND_URL: &str = "https://api.telegram.org/sendMessage";
/// The title of a notice without one.
pub const DEFAULT_TITLE: &str = "Вулиця відсутня в довіднику";
/// The largest response body read (decoded bytes).
pub const RESPONSE_LIMIT: usize = 65536;
/// `asyncio.timeout(20)` around one send.
pub const SEND_TIMEOUT: Duration = Duration::from_secs(20);
/// `httpx.Timeout(10)`: each of connect, read, write and pool, for the HTTP layer.
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// The logger of the original.
pub const LOGGER: &str = "power.notifications";
/// The warning of a failed dispatch.
pub const UNAVAILABLE: &str =
    "Owner notification delivery is unavailable; pending notices will retry";
/// The request headers httpx 0.28.1 sends (without brotli and zstandard, as the release).
const HEADERS: [(&str, &str); 5] = [
    ("Host", "api.telegram.org"),
    ("Accept", "*/*"),
    ("Accept-Encoding", "gzip, deflate"),
    ("Connection", "keep-alive"),
    ("User-Agent", "python-httpx/0.28.1"),
];

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `TelegramDeliveryError`: a safe classification, never a credential-bearing text.
#[derive(Clone, Debug, PartialEq)]
pub struct TelegramDeliveryError {
    pub message: String,
    pub retry_after: Option<f64>,
    pub status: Option<PyInt>,
    pub blocked_by_user: bool,
}

impl TelegramDeliveryError {
    /// `TelegramDeliveryError(message)` without attributes.
    pub fn new(message: &str) -> Self {
        TelegramDeliveryError {
            message: message.to_string(),
            retry_after: None,
            status: None,
            blocked_by_user: false,
        }
    }
}

fn failed() -> TelegramDeliveryError {
    TelegramDeliveryError::new("Telegram connection failed")
}

fn invalid() -> TelegramDeliveryError {
    TelegramDeliveryError::new("Telegram response is invalid")
}

/// What a sender raises: `TelegramDeliveryError` or any other exception.
#[derive(Clone, Debug, PartialEq)]
pub enum SendError {
    Delivery(TelegramDeliveryError),
    Other(PyError),
}

/// `_positive_seconds(value)` of a number or text: a finite count of seconds in (0, 7 days].
pub fn positive_seconds(value: &PyValue) -> Option<f64> {
    let seconds = match value {
        PyValue::Int(PyInt::Small(i)) => *i as f64,
        PyValue::Float(x) => *x,
        PyValue::Str(text) => py_text::parse_float(text).ok()?,
        // `float(int)` of an int past i64 is past 7 days (or an `OverflowError`); bools and
        // other types are refused.
        _ => return None,
    };
    (seconds.is_finite() && 0.0 < seconds && seconds <= 7.0 * 86400.0).then_some(seconds)
}

/// `_message(notice)` over a lookup that gives each present key's truth value and `str()`.
/// `KeyError` when `message` is missing.
pub fn message_with(get: impl Fn(&str) -> Option<(bool, String)>) -> Result<String, PyError> {
    let truthy = |key| get(key).filter(|(t, _)| *t).map(|(_, text)| text);
    let keys = ["settlement", "street", "building"];
    let address: Vec<String> = keys.into_iter().filter_map(truthy).collect();
    let title = truthy("title").unwrap_or_else(|| DEFAULT_TITLE.to_string());
    let label = truthy("label").unwrap_or_default();
    let Some((_, message)) = get("message") else {
        return Err(PyError::new("KeyError", "'message'"));
    };
    // Empty title, label and address parts are dropped; one blank line precedes the message.
    let parts = [title, label, address.join(", ")]
        .into_iter()
        .filter(|s| !s.is_empty());
    let text = parts
        .chain([String::new(), message])
        .collect::<Vec<_>>()
        .join("\n");
    // Telegram counts UTF-16 code units: the first 4000, a split surrogate pair dropped.
    let mut units = 0;
    Ok(text
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= 4000
        })
        .collect())
}

/// `_message(notice)` of a stored notice.
pub fn message(notice: &Record) -> Result<String, PyError> {
    message_with(|key| notice.get(key).map(|v| (v.truthy(), v.py_str())))
}

/// `primary_bot_token(token)` checked as `_TelegramTransport` does: the bot URL, or
/// `ValueError`.
pub fn bot_url(primary: &str) -> Result<String, PyError> {
    let (id, secret) = primary.split_once(':').unwrap_or(("", ""));
    let digits = id.bytes().all(|b| b.is_ascii_digit()) && (3..=20).contains(&id.len());
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
    let secret_ok = secret.bytes().all(allowed) && (20..=256).contains(&secret.len());
    if !(digits && secret_ok) {
        let text = "Telegram bot credential is not configured correctly";
        return Err(PyError::new("ValueError", text));
    }
    Ok(format!("https://api.telegram.org/bot{primary}/sendMessage"))
}

/// The request the wire transport receives: the bot URL, httpx's headers in its order, and the
/// body of `json=`. The URL holds the bot credential: its `Debug` hides the path, and a
/// [`TelegramHttp`] must never log `url` (the original lets httpx log only
/// [`TELEGRAM_SEND_URL`]).
#[derive(Clone, PartialEq, Eq)]
pub struct TelegramRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl std::fmt::Debug for TelegramRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let url = match self.url.splitn(4, '/').collect::<Vec<_>>()[..] {
            [scheme, "", host, _] if !host.contains('@') => format!("{scheme}//{host}/[redacted]"),
            _ => "[redacted]".to_string(),
        };
        f.debug_struct("TelegramRequest")
            .field("url", &url)
            .field("headers", &self.headers)
            .field("body", &format_args!("{} bytes", self.body.len()))
            .finish()
    }
}

/// The HTTP layer failed (connection, timeout, protocol, body decoding): the original's
/// "Telegram connection failed".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConnectionFailed;

/// A response: status, raw headers and the (decoded) body chunk by chunk.
pub struct TelegramResponse<B> {
    pub status: i64,
    pub headers: py_httpx::Headers,
    pub body: B,
}

/// `response.aiter_bytes()`: the next decoded chunk, `None` at the end.
pub trait ResponseBody: Send {
    fn chunk(&mut self) -> impl Future<Output = Result<Option<Vec<u8>>, ConnectionFailed>> + Send;
}

/// The wire transport of `_TelegramTransport` (httpx's `AsyncHTTPTransport(retries=0)`).
pub trait TelegramHttp: Send + Sync + 'static {
    type Body: ResponseBody;
    fn post(
        &self,
        request: TelegramRequest,
    ) -> impl Future<Output = Result<TelegramResponse<Self::Body>, ConnectionFailed>> + Send;
    fn aclose(&self) -> impl Future<Output = ()> + Send;
}

/// What the worker sends with: [`TelegramSender`], or a stand-in.
pub trait Sender: Send + Sync {
    fn send<'a>(&'a self, notice: &'a Record) -> Pending<'a, Result<(), SendError>>;
    fn aclose(&self) -> Pending<'_, ()>;
}

/// `TelegramSender(token, transport=...)`.
pub struct TelegramSender<H> {
    url: String,
    http: H,
}

impl<H: TelegramHttp> TelegramSender<H> {
    /// `TelegramSender(token)`: `ValueError` unless the first configured token is a bot
    /// credential.
    pub fn new(token: &str, http: H) -> Result<Self, PyError> {
        let primary = telegram_auth_rs::port::api::primary_bot_token([token]);
        Ok(TelegramSender {
            url: bot_url(&primary)?,
            http,
        })
    }

    /// The request of one message (`chat_id`, `text`, previews off).
    pub fn request(&self, chat_id: i64, text: &str) -> TelegramRequest {
        let fields = [
            ("chat_id", PyValue::Int(PyInt::Small(chat_id))),
            ("text", PyValue::Str(text.to_string())),
            (
                "link_preview_options",
                dict([("is_disabled", PyValue::Bool(true))]),
            ),
        ];
        let body = py_httpx::encode_json(&dict(fields)).unwrap_or_default();
        let mut headers: Vec<(String, String)> = HEADERS
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        headers.push(("Content-Length".into(), body.len().to_string()));
        headers.push(("Content-Type".into(), "application/json".into()));
        TelegramRequest {
            url: self.url.clone(),
            headers,
            body,
        }
    }

    /// `send(notice)`: `Ok` once Telegram confirms the message.
    pub async fn send(&self, notice: &Record) -> Result<(), SendError> {
        let Some(telegram_id) = notice.get("telegram_id") else {
            return Err(SendError::Other(PyError::new("KeyError", "'telegram_id'")));
        };
        let recipient = match telegram_id {
            PyValue::Int(PyInt::Small(id)) if 0 < *id && *id < 1 << 52 => *id,
            _ => {
                let error = TelegramDeliveryError::new("Telegram recipient is invalid");
                return Err(SendError::Delivery(error));
            }
        };
        let exchange = self.exchange(recipient, notice);
        let outcome = tokio::time::timeout(SEND_TIMEOUT, exchange).await;
        outcome
            .unwrap_or_else(|_| Err(failed()))
            .map_err(SendError::Delivery)
    }

    async fn exchange(&self, recipient: i64, notice: &Record) -> Result<(), TelegramDeliveryError> {
        let text = message(notice).map_err(|_| failed())?;
        let request = self.request(recipient, &text);
        let mut response = self.http.post(request).await.map_err(|_| failed())?;
        let mut data = Vec::new();
        while let Some(chunk) = response.body.chunk().await.map_err(|_| failed())? {
            if data.len() + chunk.len() > RESPONSE_LIMIT {
                return Err(invalid());
            }
            data.extend(chunk);
        }
        let body = match py_httpx::json(&data) {
            Ok(body) => body.into_dict().map_err(|_| invalid())?,
            Err(e) if py_httpx::is_value_error(e.class) => return Err(invalid()),
            Err(_) => return Err(failed()),
        };
        match rejection(response.status, &response.headers, &body) {
            None => Ok(()),
            Some(error) => Err(error),
        }
    }

    /// `aclose()`.
    pub async fn aclose(&self) {
        self.http.aclose().await;
    }
}

/// The error of a response that is not a confirmed delivery, `None` for one.
fn rejection(
    status: i64,
    headers: &py_httpx::Headers,
    body: &IndexMap<String, PyValue>,
) -> Option<TelegramDeliveryError> {
    let ok = body.get("ok");
    if (200..300).contains(&status) && matches!(ok, Some(PyValue::Bool(true))) {
        return None;
    }
    let code = match body.get("error_code") {
        Some(PyValue::Int(code)) => code.clone(),
        _ => PyInt::Small(status),
    };
    let retry = match body.get("parameters") {
        Some(PyValue::Dict(parameters)) => parameters.get("retry_after").and_then(positive_seconds),
        _ => None,
    };
    let header = || {
        headers
            .get("retry-after")
            .and_then(|v| positive_seconds(&PyValue::Str(v)))
    };
    let blocked = status == 403
        && matches!(ok, Some(PyValue::Bool(false)))
        && matches!(
            body.get("error_code"),
            Some(PyValue::Int(PyInt::Small(403)))
        )
        && matches!(body.get("description"), Some(PyValue::Str(d))
            if py_case::casefold(d).contains("bot was blocked by the user"));
    Some(TelegramDeliveryError {
        message: "Telegram rejected delivery".into(),
        retry_after: retry.or_else(header),
        status: Some(code),
        blocked_by_user: blocked,
    })
}

impl<H: TelegramHttp> Sender for TelegramSender<H> {
    fn send<'a>(&'a self, notice: &'a Record) -> Pending<'a, Result<(), SendError>> {
        Box::pin(TelegramSender::send(self, notice))
    }

    fn aclose(&self) -> Pending<'_, ()> {
        Box::pin(TelegramSender::aclose(self))
    }
}

fn dict<const N: usize>(items: [(&str, PyValue); N]) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// The part of `MQTTService` the worker uses.
pub trait Mqtt: Send + Sync {
    /// `mqtt.enabled`.
    fn enabled(&self) -> bool;
    /// `await mqtt.publish_notification(notice)`.
    fn publish_notification<'a>(&'a self, notice: &'a Record)
    -> Pending<'a, Result<bool, PyError>>;
}

impl Mqtt for mqtt_push_rs::port::api::MqttService {
    fn enabled(&self) -> bool {
        mqtt_push_rs::port::api::MqttService::enabled(self)
    }

    fn publish_notification<'a>(
        &'a self,
        notice: &'a Record,
    ) -> Pending<'a, Result<bool, PyError>> {
        Box::pin(mqtt_push_rs::port::api::MqttService::publish_notification(
            self, notice,
        ))
    }
}

/// Builds the worker's own sender from `settings.telegram_bot_token`.
pub type Factory = Arc<dyn Fn(&str) -> Result<Arc<dyn Sender>, PyError> + Send + Sync>;
/// `asyncio.sleep`.
pub type Sleep = Arc<dyn Fn(f64) -> Pending<'static, ()> + Send + Sync>;
/// A clock in seconds.
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

/// `TelegramSender(token)` over HTTP layers made by `http`.
pub fn sender_factory<H: TelegramHttp>(http: impl Fn() -> H + Send + Sync + 'static) -> Factory {
    Arc::new(
        move |token: &str| Ok(Arc::new(TelegramSender::new(token, http())?) as Arc<dyn Sender>),
    )
}

/// Callback spawning tracked blocking store work onto the runtime pool.
pub type SpawnBlockingFn =
    Arc<dyn Fn(Box<dyn FnOnce() + Send>) -> tokio::task::JoinHandle<()> + Send + Sync>;

/// The clocks, sleep and warning of a worker (`clock=`, `monotonic=`, `sleep=`, the logger).
#[derive(Clone)]
pub struct Env {
    pub clock: Clock,
    pub monotonic: Clock,
    pub sleep: Sleep,
    pub warn: Arc<dyn Fn(&str) + Send + Sync>,
    pub spawn_blocking: SpawnBlockingFn,
}

impl Env {
    /// `time.time`, `time.monotonic`, `asyncio.sleep` and logger `power.notifications`.
    pub fn system() -> Self {
        let start = std::time::Instant::now();
        Env {
            clock: Arc::new(|| {
                let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
                since.map_or(0.0, |d| d.as_secs_f64())
            }),
            monotonic: Arc::new(move || start.elapsed().as_secs_f64()),
            sleep: Arc::new(|seconds| {
                Box::pin(async move {
                    match Duration::try_from_secs_f64(seconds.max(0.0)) {
                        Ok(d) => tokio::time::sleep(d).await,
                        Err(_) => std::future::pending().await,
                    }
                })
            }),
            warn: Arc::new(|message| log::warn!(target: LOGGER, "{message}")),
            spawn_blocking: Arc::new(|job| tokio::task::spawn_blocking(job)),
        }
    }
}

thread_local! {
    static TASK: Cell<Option<&'static str>> = const { Cell::new(None) };
}

/// `asyncio.current_task().get_name()` of the worker's tasks (`owner-notifications`,
/// `owner-notifications-telegram`, `owner-notifications-mqtt`), `None` elsewhere.
pub fn current_task_name() -> Option<&'static str> {
    TASK.with(Cell::get)
}

/// A future that runs as a named task.
struct Named<F> {
    name: &'static str,
    inner: Pin<Box<F>>,
}

struct Restore(Option<&'static str>);

impl Drop for Restore {
    fn drop(&mut self) {
        TASK.with(|t| t.set(self.0));
    }
}

impl<F: Future> Future for Named<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        let _restore = Restore(TASK.with(|t| t.replace(Some(self.name))));
        self.inner.as_mut().poll(cx)
    }
}

fn named<F: Future>(name: &'static str, inner: F) -> Named<F> {
    Named {
        name,
        inner: Box::pin(inner),
    }
}

/// A delivery channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    Telegram,
    Mqtt,
}

/// The constructor's keyword arguments.
pub struct Options {
    pub telegram_sender: Option<Arc<dyn Sender>>,
    /// Builds `TelegramSender(settings.telegram_bot_token)` when no sender is given.
    pub factory: Factory,
    pub enable_telegram: bool,
    pub env: Env,
    pub scan_interval: f64,
}

/// `NotificationDelivery(store, settings, mqtt, ...)`.
pub struct NotificationDelivery {
    pub store: Arc<NotificationStore>,
    /// `settings.telegram_bot_token`, read on every use.
    pub token: Arc<dyn Fn() -> String + Send + Sync>,
    pub mqtt: Option<Arc<dyn Mqtt>>,
    enable_telegram: bool,
    env: Env,
    sender: Mutex<Option<Arc<dyn Sender>>>,
    owns_sender: bool,
    factory: Factory,
    scan_interval: f64,
    next_telegram_at: Mutex<f64>,
    telegram_not_before: Mutex<f64>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    lock: tokio::sync::Mutex<()>,
    channel_locks: [tokio::sync::Mutex<()>; 2],
    offload_blocking: bool,
}

/// `_retry_delay(notice)`: 30 s doubling per earlier attempt, at most an hour.
pub fn retry_delay(notice: &Record) -> Result<i64, PyError> {
    let attempts = match notice.get("delivery_attempts") {
        None => 0,
        Some(value) => value.py_int()?.saturating_i64().max(0),
    };
    Ok((30 << attempts.min(7)).min(3600))
}

fn claim_token(record: &Record) -> Option<&str> {
    match record.get("delivery_token") {
        Some(PyValue::Str(token)) => Some(token),
        _ => None,
    }
}

impl NotificationDelivery {
    pub fn new(
        store: Arc<NotificationStore>,
        token: Arc<dyn Fn() -> String + Send + Sync>,
        mqtt: Option<Arc<dyn Mqtt>>,
        options: Options,
    ) -> Self {
        NotificationDelivery {
            store,
            token,
            mqtt,
            enable_telegram: options.enable_telegram,
            env: options.env,
            owns_sender: options.telegram_sender.is_none(),
            sender: Mutex::new(options.telegram_sender),
            factory: options.factory,
            scan_interval: options.scan_interval,
            next_telegram_at: Mutex::new(0.0),
            telegram_not_before: Mutex::new(0.0),
            task: Mutex::new(None),
            lock: tokio::sync::Mutex::new(()),
            channel_locks: [tokio::sync::Mutex::new(()), tokio::sync::Mutex::new(())],
            offload_blocking: true,
        }
    }

    /// Runs store operations inline for the deterministic single-threaded `cases.jsonl` replay
    /// harness, matching single-threaded Python asyncio task scheduling without blocking-pool
    /// thread interleaving. Production callers always use `tokio::task::spawn_blocking`.
    pub(crate) fn with_inline_db(mut self) -> Self {
        self.offload_blocking = false;
        self
    }

    async fn run_store<T, F>(&self, work: F) -> Result<T, PyError>
    where
        T: Send + 'static,
        F: FnOnce(Arc<NotificationStore>) -> Result<T, PyError> + Send + 'static,
    {
        let store = Arc::clone(&self.store);
        if !self.offload_blocking {
            return work(store);
        }
        let (send, mut receive) = tokio::sync::oneshot::channel();
        (self.env.spawn_blocking)(Box::new(move || {
            let _ = send.send(work(store));
        }))
        .await
        .map_err(|e| PyError::new("RuntimeError", format!("blocking task failed: {e}")))?;
        receive
            .try_recv()
            .map_err(|e| PyError::new("RuntimeError", format!("blocking task failed: {e}")))?
    }

    /// `telegram_enabled`.
    pub fn telegram_enabled(&self) -> bool {
        self.enable_telegram && !(self.token)().is_empty()
    }

    /// `mqtt_enabled`.
    pub fn mqtt_enabled(&self) -> bool {
        self.mqtt.as_ref().is_some_and(|m| m.enabled())
    }

    /// `_next_telegram_at` (monotonic seconds).
    pub fn next_telegram_at(&self) -> f64 {
        *lock(&self.next_telegram_at)
    }

    /// `_telegram_not_before` (wall-clock seconds).
    pub fn telegram_not_before(&self) -> f64 {
        *lock(&self.telegram_not_before)
    }

    /// Whether `_telegram_sender` is set.
    pub fn has_sender(&self) -> bool {
        lock(&self.sender).is_some()
    }

    /// The running task (`_task`): its id and whether it finished.
    pub fn task_handle(&self) -> Option<tokio::task::AbortHandle> {
        lock(&self.task)
            .as_ref()
            .map(tokio::task::JoinHandle::abort_handle)
    }

    /// Whether `_task` is set.
    pub fn has_task(&self) -> bool {
        lock(&self.task).is_some()
    }

    /// `start()`: the delivery loops as a task, unless one runs or no channel is configured.
    /// Call inside a tokio runtime.
    pub fn start(self: &Arc<Self>) {
        if !(self.telegram_enabled() || self.mqtt_enabled()) {
            return;
        }
        let mut task = lock(&self.task);
        if task.as_ref().is_none_or(|t| t.is_finished()) {
            let me = Arc::clone(self);
            *task = Some(tokio::spawn(named("owner-notifications", me.run())));
        }
    }

    /// `stop()`: cancel the loops, then close the worker's own sender.
    pub async fn stop(&self) {
        let task = lock(&self.task).take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
        if self.owns_sender {
            let sender = lock(&self.sender).take();
            if let Some(sender) = sender {
                sender.aclose().await;
            }
        }
    }

    /// `_current(claimed, channel)`: the delivery while the claim still holds it, else the lease
    /// is given back.
    async fn current(
        &self,
        claimed: &Record,
        channel: &'static str,
    ) -> Result<Option<Record>, PyError> {
        let claimed = claimed.clone();
        self.run_store(move |store| {
            let id = int_field(&claimed, "id")?;
            let current = store.delivery_current(id, channel)?;
            let null = PyValue::Null;
            let token = claimed.get("delivery_token").unwrap_or(&null);
            match current {
                Some(current) if current.get("delivery_token").unwrap_or(&null) == token => {
                    Ok(Some(current))
                }
                _ => {
                    store.release_delivery(id, channel, claim_token(&claimed))?;
                    Ok(None)
                }
            }
        })
        .await
    }

    async fn send(&self, notice: &Record) -> Result<(), SendError> {
        let sender = {
            let mut slot = lock(&self.sender);
            match &*slot {
                Some(sender) => Arc::clone(sender),
                None => {
                    let made = (self.factory)(&(self.token)()).map_err(SendError::Other)?;
                    *slot = Some(Arc::clone(&made));
                    made
                }
            }
        };
        sender.send(notice).await
    }

    /// `_telegram()`: one batch, at most one message a second, a flood wait for the channel.
    async fn telegram(&self) -> Result<(), PyError> {
        let clock = &self.env.clock;
        if !self.telegram_enabled() || clock() < self.telegram_not_before() {
            return Ok(());
        }
        let pending = self
            .run_store(|store| store.pending_delivery("telegram", 20))
            .await?;
        for candidate in pending {
            if clock() < self.telegram_not_before() {
                break;
            }
            let delay = self.next_telegram_at() - (self.env.monotonic)();
            if delay > 0.0 {
                (self.env.sleep)(delay).await;
            }
            let id = int_field(&candidate, "id")?;
            let Some(claimed) = self
                .run_store(move |store| store.claim_delivery(id, "telegram", 60))
                .await?
            else {
                continue;
            };
            let Some(current) = self.current(&claimed, "telegram").await? else {
                continue;
            };
            let id = int_field(&claimed, "id")?;
            let token = claim_token(&claimed).map(str::to_owned);
            *lock(&self.next_telegram_at) = (self.env.monotonic)() + 1.0;
            let error = match self.send(&current).await {
                Ok(()) => {
                    self.run_store(move |store| {
                        store.delivery_success(id, "telegram", token.as_deref())
                    })
                    .await?;
                    continue;
                }
                Err(error) => error,
            };
            if let SendError::Delivery(e) = &error
                && e.blocked_by_user
            {
                // Persist the owner's pause before considering another queued recipient.
                let recipient = current.get("telegram_id").cloned().unwrap_or(PyValue::Null);
                self.run_store(move |store| {
                    if !store.telegram_blocked(id, token.as_deref())? {
                        let (telegram_id, _) = py::block_report(&recipient, &PyValue::Bool(true))?;
                        store.set_telegram_blocked(telegram_id, true, None)?;
                    }
                    Ok(())
                })
                .await?;
                continue;
            }
            let mut retry = retry_delay(&claimed)? as f64;
            let mut flood = false;
            if let SendError::Delivery(e) = &error {
                flood = e.status == Some(PyInt::Small(429));
                let unauthorized = matches!(e.status, Some(PyInt::Small(401 | 403)));
                retry = match e.retry_after {
                    Some(after) if after != 0.0 => after,
                    _ if unauthorized => 3600.0,
                    _ => retry,
                };
            }
            let text = "Telegram delivery failed";
            self.run_store(move |store| {
                store.delivery_failed(id, "telegram", text, retry, token.as_deref())
            })
            .await?;
            if flood {
                *lock(&self.telegram_not_before) = clock() + retry;
                break;
            }
        }
        Ok(())
    }

    /// `_mqtt()`: one batch of private MQTT notices.
    async fn mqtt(&self) -> Result<(), PyError> {
        let Some(mqtt) = self.mqtt.as_ref().filter(|m| m.enabled()) else {
            return Ok(());
        };
        let pending = self
            .run_store(|store| store.pending_delivery("mqtt", 20))
            .await?;
        for candidate in pending {
            let id = int_field(&candidate, "id")?;
            let Some(claimed) = self
                .run_store(move |store| store.claim_delivery(id, "mqtt", 60))
                .await?
            else {
                continue;
            };
            let Some(current) = self.current(&claimed, "mqtt").await? else {
                continue;
            };
            let id = int_field(&claimed, "id")?;
            let token = claim_token(&claimed).map(str::to_owned);
            match mqtt.publish_notification(&current).await {
                Err(_) => {
                    let (text, retry) =
                        ("MQTT notification delivery failed", retry_delay(&claimed)?);
                    self.run_store(move |store| {
                        store.delivery_failed(id, "mqtt", text, retry as f64, token.as_deref())
                    })
                    .await?;
                }
                Ok(true) => {
                    self.run_store(move |store| {
                        store.delivery_success(id, "mqtt", token.as_deref())
                    })
                    .await?;
                }
                Ok(false) => {
                    self.run_store(move |store| {
                        store.release_delivery(id, "mqtt", token.as_deref())
                    })
                    .await?;
                }
            }
        }
        Ok(())
    }

    async fn dispatch(&self, channel: Channel) -> Result<(), PyError> {
        let index = channel as usize;
        let _guard = self.channel_locks[index].lock().await;
        match channel {
            Channel::Telegram => self.telegram().await,
            Channel::Mqtt => self.mqtt().await,
        }
    }

    /// `tick()`: one batch of each channel, sharing the loops' dispatch locks; a failure is a
    /// warning.
    pub async fn tick(&self) {
        let _guard = self.lock.lock().await;
        let (telegram, mqtt) = tokio::join!(
            self.dispatch(Channel::Telegram),
            self.dispatch(Channel::Mqtt)
        );
        for result in [telegram, mqtt] {
            if result.is_err() {
                (self.env.warn)(UNAVAILABLE);
            }
        }
    }

    async fn channel_loop(&self, channel: Channel) {
        loop {
            if self.dispatch(channel).await.is_err() {
                (self.env.warn)(UNAVAILABLE);
            }
            (self.env.sleep)(self.scan_interval).await;
        }
    }

    /// `_run()`: one repeat loop per channel, so a stalled MQTT batch does not postpone the next
    /// Telegram batch; dropping it cancels both.
    async fn run(self: Arc<Self>) {
        tokio::join!(
            named(
                "owner-notifications-telegram",
                self.channel_loop(Channel::Telegram)
            ),
            named("owner-notifications-mqtt", self.channel_loop(Channel::Mqtt)),
        );
    }
}
