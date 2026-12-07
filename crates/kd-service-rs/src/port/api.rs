//! The Kyiv Digital service (`app/kd_service.py`, GLOSSARY: KD service): the account session
//! (login by phone, token rotation, logout), the emulated Google device, the DTEK address
//! subscriptions and the background push listener over FCM/MCS.
//!
//! [`KdService`] is the original's class over the [`Io`] trait: the HTTP client the original
//! shares between the Kyiv Digital API, Google checkin/register3 and the push webhook
//! (`KdClient._client`, an httpx client in the original), the MCS connection, the clock, the
//! sleep and the UUID source. The store is kd-db-rs's [`KdStore`], the API client kd-client-rs's
//! [`KdClient`], the FCM pieces kd-google-rs's and google-fcm's. Errors are [`Failure`]: the
//! original's exception class and `str(exc)`.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use db_rs::port::api::{Clock, iso};
use google_fcm::{GoogleHttp, GoogleState, HttpResponse, ListenError, PostRequest};
use indexmap::IndexMap;
use kd_client_rs::port::api::{KdClient, KdError, KdFailure, KdHttp, KdRequest, KdResponse};
use kd_db_rs::port::api::KdStore;
use kd_google_rs::port::api as kdg;
use py_value::{PyError, PyInt, PyValue};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

pub use kd_client_rs::port::api::Session;

/// A Python dict (insertion order kept).
pub type Dict = IndexMap<String, PyValue>;

const LOG: &str = "dtek.kd";
pub const NOT_AUTHORIZED: &str = "Потрібна авторизація Kyiv Digital";
pub const DISABLED: &str = "Інтеграція Kyiv Digital вимкнена";
pub const BAD_PHONE: &str = "Номер має виглядати +380XXXXXXXXX";
pub const BAD_CODE: &str = "Код підтвердження — 4–8 цифр";
pub const BAD_CAPTCHA: &str = "Некоректний результат CAPTCHA";
pub const NOT_DELIVERED: &str = "Kyiv Digital не підтвердив надсилання коду. Спробуйте ще раз.";
pub const NO_TOKEN: &str = "Сервер не повернув токен доступу";
pub const NO_ADDRESS_ID: &str = "Сервер не повернув ID адреси";
/// The queue size of a push subscriber (`asyncio.Queue(maxsize=50)`).
pub const QUEUE_SIZE: usize = 50;
/// The first listener backoff, in seconds.
pub const BACKOFF: f64 = 15.0;
/// The webhook POST's `timeout=`, in seconds.
pub const WEBHOOK_TIMEOUT: f64 = 10.0;
/// `listen`'s default `timeout=`.
pub const MCS_TIMEOUT: Duration = Duration::from_secs(30);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn text(s: impl Into<String>) -> PyValue {
    PyValue::Str(s.into())
}

fn py_err(class: &'static str, message: impl Into<String>) -> PyError {
    PyError::new(class, message)
}

/// The settings the service reads (`app/config.py`).
#[derive(Clone, Debug, PartialEq)]
pub struct KdSettings {
    pub kd_enabled: bool,
    pub kd_db_path: String,
    pub kd_base_url: String,
    pub kd_push_webhook: String,
    pub kd_ca_bundle: String,
    pub kd_cert_sha1: String,
    pub request_timeout: f64,
    pub retry_backoff_max: f64,
}

impl From<&config_rs::port::api::Settings> for KdSettings {
    fn from(s: &config_rs::port::api::Settings) -> Self {
        KdSettings {
            kd_enabled: s.kd_enabled,
            kd_db_path: s.kd_db_path.clone(),
            kd_base_url: s.kd_base_url.clone(),
            kd_push_webhook: s.kd_push_webhook.clone(),
            kd_ca_bundle: s.kd_ca_bundle.clone(),
            kd_cert_sha1: s.kd_cert_sha1.clone(),
            request_timeout: s.request_timeout,
            retry_backoff_max: s.retry_backoff_max,
        }
    }
}

/// An exception of the original: `KdError`/`KdCaptchaRequired` with their attributes, or any
/// other class (`ValueError`, `KdDisabled`, `KdNotAuthorized`, `GoogleError`, httpx, sqlite3,
/// `AttributeError`, ...) with `str(exc)`.
#[derive(Clone, Debug)]
pub enum Failure {
    Py(PyError),
    Kd(Box<KdError>),
}

impl Failure {
    pub fn class(&self) -> &'static str {
        match self {
            Failure::Py(e) => e.class,
            Failure::Kd(e) => e.class(),
        }
    }

    /// `str(exc)`.
    pub fn text(&self) -> String {
        match self {
            Failure::Py(e) => e.message.clone(),
            Failure::Kd(e) => e.text(),
        }
    }

    /// `"Class: str(exc)"`.
    pub fn to_text(&self) -> String {
        format!("{}: {}", self.class(), self.text())
    }

    fn kd(status: i64, message: &str) -> Self {
        let message = message.to_string();
        Failure::Kd(Box::new(KdError {
            status,
            message,
            captcha: None,
        }))
    }
}

impl From<PyError> for Failure {
    fn from(e: PyError) -> Self {
        Failure::Py(e)
    }
}

impl From<KdFailure<PyError>> for Failure {
    fn from(e: KdFailure<PyError>) -> Self {
        match e {
            KdFailure::Kd(e) => Failure::Kd(e),
            KdFailure::InvalidCaptcha => {
                py_err("ValueError", kd_client_rs::port::api::INVALID_CAPTCHA).into()
            }
            KdFailure::Http(e) | KdFailure::OnToken(e) | KdFailure::Json(e) => Failure::Py(e),
        }
    }
}

/// A `GoogleError`.
fn google_error(message: impl Into<String>) -> Failure {
    py_err("GoogleError", message).into()
}

impl From<ListenError<Failure>> for Failure {
    fn from(e: ListenError<Failure>) -> Self {
        match e {
            ListenError::Closed => py_err("ConnectionError", "MCS: з'єднання закрито").into(),
            ListenError::Timeout => py_err("TimeoutError", "").into(),
            ListenError::Io(e) => py_err("OSError", e.to_string()).into(),
            ListenError::Google(m) => google_error(m),
            ListenError::Proto(e) => kdg::state::proto_error(e).into(),
            ListenError::Json(e) => py_err(e.class, e.message).into(),
            ListenError::MissingState(key) => py_err("KeyError", py_text::repr(key)).into(),
            ListenError::Push(e) => e,
        }
    }
}

// ---------- pure steps ----------

/// `KdService._normalize_phone(phone)`: without whitespace (`str.isspace`), `-`, `(` and `)`,
/// it must be `+` and 8 to 15 decimal digits (`\d`, any script).
pub fn normalize_phone(phone: &str) -> Result<String, PyError> {
    let cleaned: String = phone
        .chars()
        .filter(|&c| !(py_text::is_space(c) || matches!(c, '-' | '(' | ')')))
        .collect();
    let digits = cleaned.strip_prefix('+').unwrap_or("+");
    let count = digits.chars().count();
    if (8..=15).contains(&count) && digits.chars().all(py_text::is_decimal) {
        Ok(cleaned)
    } else {
        Err(py_err("ValueError", BAD_PHONE))
    }
}

/// `KdService._normalize_recaptcha_token(value)`: stripped; a non-empty proof must be at most
/// 16384 visible ASCII characters.
pub fn normalize_recaptcha_token(value: &str) -> Result<String, PyError> {
    let value = py_text::strip(value);
    let visible = |c: char| ('!'..='~').contains(&c);
    if !value.is_empty() && (value.chars().count() > 16384 || !value.chars().all(visible)) {
        return Err(py_err("ValueError", BAD_CAPTCHA));
    }
    Ok(value.to_string())
}

/// The confirmation code check of `verify`: the stripped code, 4 to 8 decimal digits.
pub fn normalize_code(code: &str) -> Result<String, PyError> {
    let code = py_text::strip(code);
    let count = code.chars().count();
    if (4..=8).contains(&count) && code.chars().all(py_text::is_decimal) {
        Ok(code.to_string())
    } else {
        Err(py_err("ValueError", BAD_CODE))
    }
}

/// `(google.get("fcm_token") or "")[:14] or None`.
pub fn fcm_token_preview(token: Option<&PyValue>) -> Result<PyValue, PyError> {
    let preview = match token {
        Some(v) if v.truthy() => v,
        _ => return Ok(PyValue::Null),
    };
    match preview {
        PyValue::Str(s) => Ok(text(s.chars().take(14).collect::<String>())),
        PyValue::List(items) => Ok(PyValue::List(items.iter().take(14).cloned().collect())),
        PyValue::Dict(_) => Err(py_err("KeyError", "slice(None, 14, None)")),
        other => Err(py_err(
            "TypeError",
            format!("'{}' object is not subscriptable", other.type_name()),
        )),
    }
}

/// `str(value or "") or None`.
fn str_or_none(value: Option<&PyValue>) -> Option<String> {
    value.filter(|v| v.truthy()).map(PyValue::py_str)
}

/// `isinstance(value, int)` (bool included).
fn is_int(value: Option<&PyValue>) -> bool {
    matches!(value, Some(PyValue::Int(_) | PyValue::Bool(_)))
}

/// An int argument bound by sqlite3: bool as 0/1, `OverflowError` past 64 bits.
fn sqlite_int(value: &PyValue) -> Result<i64, PyError> {
    match value {
        PyValue::Bool(b) => Ok(i64::from(*b)),
        PyValue::Int(PyInt::Small(i)) => Ok(*i),
        _ => Err(py_err(
            "OverflowError",
            "Python int too large to convert to SQLite INTEGER",
        )),
    }
}

/// `min(a, b)` as Python computes it (the first unless the second is smaller).
fn py_min(a: f64, b: f64) -> f64 {
    if b < a { b } else { a }
}

fn dict_of(value: Option<PyValue>) -> Option<Dict> {
    value.and_then(|v| v.into_dict().ok())
}

// ---------- the I/O the service runs on ----------

/// What the service needs from its host: the HTTP client (shared by the Kyiv Digital API,
/// Google checkin/register3 and the push webhook), the MCS connection, the clock, `sleep` and
/// `uuid.uuid4()`.
pub trait Io: Send + Sync + 'static {
    /// A connected MCS stream (TLS to `mtalk.google.com:5228` in production).
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;
    /// `KdClient._client.request(...)` (kd-client-rs's request).
    fn request(
        &self,
        request: KdRequest,
    ) -> impl Future<Output = Result<KdResponse, PyError>> + Send;
    /// `http.post(...)` of checkin and register3.
    fn post(
        &self,
        request: PostRequest,
    ) -> impl Future<Output = Result<HttpResponse, PyError>> + Send;
    /// `http.post(url, json=event, timeout=10.0)`; `body` is the encoded `json=`. The response
    /// is ignored.
    fn webhook(&self, url: &str, body: Vec<u8>)
    -> impl Future<Output = Result<(), PyError>> + Send;
    /// `KdClient.aclose()`: the next client of the service may need a new connection pool.
    fn close(&self) -> impl Future<Output = ()> + Send;
    /// `asyncio.wait_for(asyncio.open_connection(host, port, ssl=...), timeout)`.
    fn connect(
        &self,
        host: &str,
        port: u16,
        timeout: Duration,
    ) -> impl Future<Output = Result<Self::Stream, PyError>> + Send;
    /// The service's `sleep` (`asyncio.sleep`); also the listener's backoff wait.
    fn sleep(&self, secs: f64) -> impl Future<Output = ()> + Send;
    /// `str(uuid.uuid4())`; an error is what `os.urandom` raised.
    fn uuid4(&self) -> Result<String, PyError>;
    /// `utcnow()` of the service and its store.
    fn clock(&self) -> Clock;
    /// The clock and random generator of Google checkin, register3 and the pushes'
    /// `received_at`: kd_google's (pinned while rust-anything records) by default; rust/app's
    /// core mode gives its clock (ADR-020).
    fn google_env(&self) -> google_fcm::Env {
        kdg::env()
    }
}

/// `str(uuid.uuid4())` from the operating system's random generator. When it fails, the
/// `OSError` that `os.urandom` raises, never a fixed UUID (it becomes the stored device id).
pub fn os_uuid4() -> Result<String, PyError> {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).map_err(|e| py_err("OSError", e.to_string()))?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    ))
}

/// The shared HTTP client as kd-client-rs's and google-fcm's traits see it.
pub struct Http<I>(Arc<I>);

impl<I: Io> KdHttp for Http<I> {
    type Error = PyError;
    fn request(
        &self,
        request: KdRequest,
    ) -> impl Future<Output = Result<KdResponse, PyError>> + Send {
        self.0.request(request)
    }
}

impl<I: Io> GoogleHttp for Http<I> {
    type Error = PyError;
    fn post(
        &self,
        request: PostRequest,
    ) -> impl Future<Output = Result<HttpResponse, PyError>> + Send {
        self.0.post(request)
    }
}

// ---------- the service ----------

/// A push subscriber (`subscribe()`): up to [`QUEUE_SIZE`] events wait; more are dropped.
pub struct Subscriber {
    id: u64,
    rx: mpsc::Receiver<PyValue>,
}

impl Subscriber {
    /// `queue.get_nowait()`.
    pub fn try_recv(&mut self) -> Option<PyValue> {
        self.rx.try_recv().ok()
    }

    /// `await queue.get()`.
    pub async fn recv(&mut self) -> Option<PyValue> {
        self.rx.recv().await
    }
}

type Client<I> = KdClient<Http<I>>;

struct Inner<I: Io> {
    settings: KdSettings,
    io: Arc<I>,
    store: Mutex<Option<Arc<KdStore>>>,
    client: Mutex<Option<Arc<Client<I>>>>,
    task: Mutex<Option<JoinHandle<()>>>,
    stop: Mutex<watch::Sender<bool>>,
    google_lock: tokio::sync::Mutex<()>,
    subscribers: Mutex<Vec<(u64, mpsc::Sender<PyValue>)>>,
    next_subscriber: AtomicU64,
    last_error: Mutex<Option<String>>,
    connected_at: Mutex<Option<String>>,
}

/// `KdService`: the Kyiv Digital session, its Google FCM device and the push stream. A cheap
/// handle; clones share the service.
pub struct KdService<I: Io> {
    inner: Arc<Inner<I>>,
}

impl<I: Io> Clone for KdService<I> {
    fn clone(&self) -> Self {
        KdService {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// Runs the original's `finally: store.meta_set("google", state)` (and clears `connected_at`
/// for the listener) also when the future is dropped (task cancellation).
struct SaveGoogle<'a, I: Io> {
    service: &'a KdService<I>,
    state: Dict,
    listener: bool,
    done: bool,
    /// The listener's session state and whether a push was acknowledged (then `received_pids`
    /// is the session's).
    device: GoogleState,
    touched: Arc<AtomicBool>,
}

impl<'a, I: Io> SaveGoogle<'a, I> {
    fn new(service: &'a KdService<I>, state: Dict, listener: bool) -> Self {
        let touched = Arc::new(AtomicBool::new(false));
        let device = GoogleState::default();
        SaveGoogle {
            service,
            state,
            listener,
            done: false,
            device,
            touched,
        }
    }

    fn save(&mut self) -> Result<(), PyError> {
        self.done = true;
        if self.listener {
            *lock(&self.service.inner.connected_at) = None;
        }
        if self.touched.load(Ordering::SeqCst) {
            kdg::state::store_received(&mut self.state, &self.device);
        }
        self.service
            .store()?
            .meta_set("google", &PyValue::Dict(self.state.clone()))
    }
}

impl<I: Io> Drop for SaveGoogle<'_, I> {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.save();
        }
    }
}

impl<I: Io> KdService<I> {
    /// `KdService(settings)`; the store opens on first use.
    pub fn new(settings: KdSettings, io: Arc<I>) -> Self {
        let (stop, _) = watch::channel(false);
        KdService {
            inner: Arc::new(Inner {
                settings,
                io,
                store: Mutex::new(None),
                client: Mutex::new(None),
                task: Mutex::new(None),
                stop: Mutex::new(stop),
                google_lock: tokio::sync::Mutex::new(()),
                subscribers: Mutex::new(Vec::new()),
                next_subscriber: AtomicU64::new(0),
                last_error: Mutex::new(None),
                connected_at: Mutex::new(None),
            }),
        }
    }

    /// `KdService(settings, store=store)`.
    pub fn with_store(settings: KdSettings, io: Arc<I>, store: Arc<KdStore>) -> Self {
        let service = Self::new(settings, io);
        *lock(&service.inner.store) = Some(store);
        service
    }

    pub fn settings(&self) -> &KdSettings {
        &self.inner.settings
    }

    /// `last_error`.
    pub fn last_error(&self) -> Option<String> {
        lock(&self.inner.last_error).clone()
    }

    /// `connected_at`.
    pub fn connected_at(&self) -> Option<String> {
        lock(&self.inner.connected_at).clone()
    }

    /// The client's `token`, `uuid` and `user_id`, when a client exists (`_client`).
    pub fn session(&self) -> Option<Session> {
        let client = lock(&self.inner.client).clone()?;
        let session = client.session();
        let shown = lock(&session).clone();
        Some(shown)
    }

    /// `store`: `KdStore(settings.kd_db_path)` on first use.
    pub fn store(&self) -> Result<Arc<KdStore>, PyError> {
        let mut store = lock(&self.inner.store);
        if let Some(s) = store.as_ref() {
            return Ok(Arc::clone(s));
        }
        let opened = Arc::new(KdStore::open_with(
            &self.inner.settings.kd_db_path,
            self.inner.io.clock(),
        )?);
        *store = Some(Arc::clone(&opened));
        Ok(opened)
    }

    /// `client`: made on first use with the stored UUID, token and profile id; its rotated
    /// tokens are saved by [`KdService::save_token`].
    fn client(&self) -> Result<Arc<Client<I>>, Failure> {
        if let Some(c) = lock(&self.inner.client).as_ref() {
            return Ok(Arc::clone(c));
        }
        let mut client = KdClient::new(
            &self.inner.settings.kd_base_url,
            Http(Arc::clone(&self.inner.io)),
        );
        let weak: Weak<Inner<I>> = Arc::downgrade(&self.inner);
        client.set_on_token(Some(Arc::new(move |token: String| {
            let saved = weak
                .upgrade()
                .map_or(Ok(()), |inner| KdService { inner }.save_token(&token));
            Box::pin(async move { saved })
        })));
        let client = Arc::new(client);
        *lock(&self.inner.client) = Some(Arc::clone(&client));
        let session = client.session();
        let uuid = self.uuid()?;
        lock(&session).uuid = uuid;
        let store = self.store()?;
        if let Some(token) = dict_of(store.meta_get("token")?) {
            lock(&session).token = str_or_none(token.get("access_token")).unwrap_or_default();
        }
        if let Some(profile) = dict_of(store.meta_get("profile")?) {
            lock(&session).user_id = profile.get("id").cloned().unwrap_or(PyValue::Null);
        }
        Ok(client)
    }

    fn set_session(&self, client: &Client<I>, f: impl FnOnce(&mut Session)) {
        f(&mut lock(&client.session()));
    }

    /// `google_state()`: the stored device dict, `{}` for anything else.
    pub fn google_state(&self) -> Result<Dict, PyError> {
        Ok(dict_of(self.store()?.meta_get("google")?).unwrap_or_default())
    }

    /// `uuid()`: the stored device UUID, made and stored when missing or not a non-empty str.
    pub fn uuid(&self) -> Result<String, PyError> {
        let store = self.store()?;
        match store.meta_get("uuid")? {
            Some(PyValue::Str(ref s)) if !s.is_empty() => Ok(s.clone()),
            _ => {
                let value = self.inner.io.uuid4()?;
                store.meta_set("uuid", &text(value.as_str()))?;
                Ok(value)
            }
        }
    }

    /// `authorized()`: a stored token dict with a truthy `access_token`.
    pub fn authorized(&self) -> Result<bool, PyError> {
        let token = self.store()?.meta_get("token")?;
        Ok(
            matches!(token, Some(PyValue::Dict(ref t)) if t.get("access_token").is_some_and(PyValue::truthy)),
        )
    }

    /// `listener_running()`.
    pub fn listener_running(&self) -> bool {
        lock(&self.inner.task)
            .as_ref()
            .is_some_and(|t| !t.is_finished())
    }

    /// `status()`.
    pub fn status(&self) -> Result<Dict, PyError> {
        let store = self.store()?;
        let _token = store.meta_get("token")?;
        let google = self.google_state()?;
        let profile = store.meta_get("profile")?;
        let phone = store.meta_get("phone")?;
        let mut out = Dict::new();
        let mut put = |k: &str, v: PyValue| {
            out.insert(k.to_string(), v);
        };
        put("enabled", PyValue::Bool(self.inner.settings.kd_enabled));
        put("authorized", PyValue::Bool(self.authorized()?));
        put(
            "phone",
            phone
                .filter(|p| matches!(p, PyValue::Str(_)))
                .unwrap_or(PyValue::Null),
        );
        let profile = match &profile {
            Some(PyValue::Dict(p)) => {
                let field = |k: &str| p.get(k).cloned().unwrap_or(PyValue::Null);
                let fields = [("id", field("id")), ("name", field("name"))];
                PyValue::Dict(
                    fields
                        .into_iter()
                        .map(|(k, v)| (k.to_string(), v))
                        .collect(),
                )
            }
            _ => PyValue::Null,
        };
        put("profile", profile);
        let fcm = google.get("fcm_token");
        put(
            "google_registered",
            PyValue::Bool(fcm.is_some_and(PyValue::truthy)),
        );
        put("fcm_token_preview", fcm_token_preview(fcm)?);
        put("listener_running", PyValue::Bool(self.listener_running()));
        let opt = |v: Option<String>| v.map_or(PyValue::Null, PyValue::Str);
        put("connected_at", opt(self.connected_at()));
        put("last_error", opt(self.last_error()));
        let subs = i64::try_from(store.list_subs()?.len()).unwrap_or(i64::MAX);
        put("subscriptions", PyValue::Int(PyInt::Small(subs)));
        put("pushes", PyValue::Int(PyInt::Small(store.count_pushes()?)));
        Ok(out)
    }

    // ---------- lifecycle ----------

    /// `start()`: starts the listener when enabled and authorized.
    pub async fn start(&self) -> Result<(), Failure> {
        if self.inner.settings.kd_enabled && self.authorized()? {
            self.start_listener().await?;
        }
        Ok(())
    }

    /// `stop()`: stops the listener and closes the client.
    pub async fn stop(&self) {
        lock(&self.inner.stop).send_replace(true);
        let task = lock(&self.inner.task).take();
        cancel(task).await;
        let client = lock(&self.inner.client).clone();
        if client.is_some() {
            self.inner.io.close().await;
            *lock(&self.inner.client) = None;
        }
    }

    // ---------- authorization ----------

    fn require_enabled(&self) -> Result<(), Failure> {
        if self.inner.settings.kd_enabled {
            Ok(())
        } else {
            Err(py_err("KdDisabled", DISABLED).into())
        }
    }

    fn require_authorized(&self) -> Result<(), Failure> {
        self.require_enabled()?;
        if self.authorized()? {
            Ok(())
        } else {
            Err(py_err("KdNotAuthorized", NOT_AUTHORIZED).into())
        }
    }

    /// A `KdCaptchaRequired` gets the widget's sitekey (the link itself is never visited).
    fn with_site_key<T>(result: Result<T, Failure>) -> Result<T, Failure> {
        result.map_err(|e| match e {
            Failure::Kd(mut e) => {
                if let Some(captcha) = e.captcha.as_mut() {
                    let link = match &captcha.link {
                        PyValue::Str(s) => Some(s.as_str()),
                        _ => None,
                    };
                    captcha.site_key = kd_captcha_rs::port::api::site_key_from_env(link);
                }
                Failure::Kd(e)
            }
            other => other,
        })
    }

    /// `request_code(phone, recaptcha_token)`: registers the Google device, then asks for the
    /// SMS; the phone is kept as `pending_phone`.
    pub async fn request_code(
        &self,
        phone: &str,
        recaptcha_token: &str,
    ) -> Result<PyValue, Failure> {
        self.require_enabled()?;
        let phone = normalize_phone(phone)?;
        let proof = normalize_recaptcha_token(recaptcha_token)?;
        Self::with_site_key(self.request_code_inner(&phone, &proof).await)
    }

    async fn request_code_inner(&self, phone: &str, proof: &str) -> Result<PyValue, Failure> {
        self.ensure_google().await?;
        let info = self.client()?.request_code(phone, proof).await?;
        if py_ops::is_false(info.get("success")) {
            let mut message = py_ops::str_or(info.get("message").unwrap_or(&PyValue::Null), "");
            let folded = py_case::casefold(py_text::strip(&message));
            if message.is_empty() || folded == "error" {
                message = NOT_DELIVERED.to_string();
            }
            return Err(Failure::kd(400, &message));
        }
        self.store()?.meta_set("pending_phone", &text(phone))?;
        Ok(info)
    }

    /// `verify(phone, code, recaptcha_token)`: confirms the code, stores the token, phone and
    /// profile (clearing the subscriptions of another account) and restarts the listener.
    pub async fn verify(
        &self,
        phone: &str,
        code: &str,
        recaptcha_token: &str,
    ) -> Result<Dict, Failure> {
        self.require_enabled()?;
        let phone = normalize_phone(phone)?;
        let code = normalize_code(code)?;
        let proof = normalize_recaptcha_token(recaptcha_token)?;
        Self::with_site_key(self.verify_inner(&phone, &code, &proof).await)
    }

    async fn verify_inner(&self, phone: &str, code: &str, proof: &str) -> Result<Dict, Failure> {
        let store = self.store()?;
        let previous_phone = store.meta_get("phone")?.unwrap_or(PyValue::Null);
        let previous_profile = store.meta_get("profile")?;
        self.ensure_google().await?;
        let fcm = str_or_none(self.google_state()?.get("fcm_token"));
        let client = self.client()?;
        let result = client.verify(phone, code, fcm.as_deref(), proof).await?;
        let mut result = result.into_dict().unwrap_or_default();
        let token = match result.get("token") {
            Some(PyValue::Dict(t)) if t.get("access_token").is_some_and(PyValue::truthy) => {
                t.clone()
            }
            _ => return Err(Failure::kd(502, NO_TOKEN)),
        };
        self.stop_listener().await;
        let client = self.client()?;
        let access = str_or_none(token.get("access_token")).unwrap_or_default();
        self.set_session(&client, |s| {
            s.token = access;
            s.user_id = PyValue::Null;
        });
        let profile = result.shift_remove("profile");
        let mut changed = previous_phone.truthy() && !py_ops::py_eq(&previous_phone, &text(phone));
        if let (Some(PyValue::Dict(old)), Some(PyValue::Dict(new))) = (&previous_profile, &profile)
        {
            let (old_id, new_id) = (old.get("id"), new.get("id"));
            let set = |v: Option<&PyValue>| v.is_some_and(|v| *v != PyValue::Null);
            changed |= set(old_id)
                && set(new_id)
                && !py_ops::py_eq(
                    old_id.unwrap_or(&PyValue::Null),
                    new_id.unwrap_or(&PyValue::Null),
                );
        }
        let store = self.store()?;
        if changed {
            store.clear_subscriptions()?;
        }
        store.meta_set("token", &PyValue::Dict(token))?;
        store.meta_set("phone", &text(phone))?;
        store.meta_del(&["pending_phone", "profile"])?;
        if let Some(PyValue::Dict(p)) = &profile {
            store.meta_set("profile", &PyValue::Dict(p.clone()))?;
            let id = p.get("id").cloned().unwrap_or(PyValue::Null);
            self.set_session(&client, |s| s.user_id = id);
        }
        log::info!(target: LOG, "Kyiv Digital: авторизовано {phone}");
        self.start_listener().await?;
        let profile = profile
            .filter(PyValue::truthy)
            .unwrap_or_else(|| PyValue::Dict(Dict::new()));
        let min_version = result.shift_remove("min_version").unwrap_or(PyValue::Null);
        let mut out = Dict::new();
        out.insert("profile".into(), profile);
        out.insert("min_version".into(), min_version);
        Ok(out)
    }

    /// `logout()`: tells the server when authorized (a failure is only logged), stops the
    /// listener and forgets the account and its subscriptions.
    pub async fn logout(&self) -> Result<(), Failure> {
        if self.authorized()? {
            let done = async { self.client()?.logout().await.map_err(Failure::from) }.await;
            if let Err(e) = done {
                log::warn!(target: LOG, "Kyiv Digital logout: {}", e.text());
            }
        }
        self.stop_listener().await;
        let store = self.store()?;
        store.meta_del(&["token", "profile", "phone", "pending_phone"])?;
        store.clear_subscriptions()?;
        if let Some(client) = lock(&self.inner.client).clone() {
            self.set_session(&client, |s| {
                s.token = String::new();
                s.user_id = PyValue::Null;
            });
        }
        Ok(())
    }

    /// `refresh_token()`: refreshes the token and binds the FCM token to the account again.
    pub async fn refresh_token(&self) -> Result<(), Failure> {
        let fcm = str_or_none(self.google_state()?.get("fcm_token"));
        let client = self.client()?;
        let result = client.refresh(fcm.as_deref()).await?;
        let store = self.store()?;
        if let Some(PyValue::Dict(token)) = result.get("token")
            && token.get("access_token").is_some_and(PyValue::truthy)
        {
            let mut stored = dict_of(store.meta_get("token")?).unwrap_or_default();
            stored.extend(token.iter().map(|(k, v)| (k.clone(), v.clone())));
            store.meta_set("token", &PyValue::Dict(stored))?;
            let access = str_or_none(token.get("access_token")).unwrap_or_default();
            self.set_session(&client, |s| s.token = access);
        }
        if let Some(PyValue::Dict(profile)) = result.get("profile") {
            store.meta_set("profile", &PyValue::Dict(profile.clone()))?;
            let id = profile.get("id").cloned().unwrap_or(PyValue::Null);
            self.set_session(&client, |s| s.user_id = id);
        }
        Ok(())
    }

    /// `_save_token(token)`: an `X-Auth-Token` of any response (token rotation).
    pub fn save_token(&self, token: &str) -> Result<(), PyError> {
        let store = self.store()?;
        let mut stored = dict_of(store.meta_get("token")?).unwrap_or_default();
        stored.insert("access_token".into(), text(token));
        store.meta_set("token", &PyValue::Dict(stored))
    }

    // ---------- Google FCM ----------

    /// `_ensure_google()`: registers the Google device under a lock; the state is stored
    /// whatever happens.
    pub async fn ensure_google(&self) -> Result<Dict, Failure> {
        let _guard = self.inner.google_lock.lock().await;
        let state = self.google_state()?;
        let mut save = SaveGoogle::new(self, state, false);
        let cert = Some(self.inner.settings.kd_cert_sha1.as_str()).filter(|c| !c.is_empty());
        let io = Arc::clone(&self.inner.io);
        let registered: Result<(), Failure> = async {
            self.client()?;
            let http = Http(Arc::clone(&io));
            let env = io.google_env();
            let sleep = |secs| io.sleep(secs);
            Ok(kdg::state::register_device_in(&env, &http, &mut save.state, cert, sleep).await?)
        }
        .await;
        save.save()?;
        registered?;
        Ok(save.state.clone())
    }

    // ---------- subscriptions ----------

    /// `subscriptions()`: the live address list, marked with the local labels; notification
    /// settings from the server are cached, missing ones come from the cache.
    pub async fn subscriptions(&self) -> Result<Dict, Failure> {
        self.require_authorized()?;
        let payload = self.client()?.dtek_list().await?;
        let store = self.store()?;
        let local = store.list_subs()?;
        let mut merged = Vec::new();
        for obj in py_ops::iterate_or(payload.get("objects"))? {
            let obj = obj.as_ref();
            let address_id = py_ops::get(obj, "id")?.cloned();
            let int = is_int(address_id.as_ref());
            let sub = match (&address_id, int) {
                (Some(id), true) => local
                    .iter()
                    .find(|s| py_ops::py_eq_item(id, &PyValue::Int(PyInt::Small(s.id)))),
                _ => None,
            };
            let mut item = py_ops::mapping_items(obj)?.clone();
            let label = sub.map_or_else(String::new, |s| s.label.clone());
            item.insert("label".into(), text(label));
            let added = sub.map_or(PyValue::Null, |s| text(s.created_at.as_str()));
            item.insert("added_at".into(), added);
            let mut notifications = obj.get("notifications").cloned();
            if let (Some(id), true) = (&address_id, int) {
                let key = format!("notifications_{}", id.py_str());
                match &notifications {
                    Some(n @ PyValue::Dict(_)) => store.meta_set(&key, n)?,
                    _ => notifications = store.meta_get(&key)?,
                }
            }
            if let Some(n @ PyValue::Dict(_)) = notifications {
                item.insert("notifications".into(), n);
            }
            merged.push(PyValue::Dict(item));
            if let (Some(_), Some(id)) = (sub, &address_id) {
                store.upsert_sub(sqlite_int(id)?, obj, "")?;
            }
        }
        let mut out = Dict::new();
        out.insert("objects".into(), PyValue::List(merged));
        let state = payload.get("schedule_state").cloned();
        out.insert("schedule_state".into(), state.unwrap_or(PyValue::Null));
        Ok(out)
    }

    /// `streets(search)`.
    pub async fn streets(&self, search: &str) -> Result<PyValue, Failure> {
        self.require_authorized()?;
        Ok(self.client()?.guess_dtek_streets(search).await?)
    }

    /// `aos(street, search)`.
    pub async fn aos(&self, street: &str, search: &str) -> Result<PyValue, Failure> {
        self.require_authorized()?;
        Ok(self.client()?.guess_dtek_aos(street, search).await?)
    }

    /// `add_subscription(ao=, premise=, label=)`: adds the address in Kyiv Digital, turns its
    /// notifications on (daytime) when they are off, and keeps it locally with `label`.
    pub async fn add_subscription(
        &self,
        ao: &str,
        premise: &str,
        label: &str,
    ) -> Result<Dict, Failure> {
        self.require_authorized()?;
        let client = self.client()?;
        let some = |s: &str| Some(s.to_string()).filter(|s| !s.is_empty());
        let (ao, premise) = (some(ao), some(premise));
        let result = client
            .add_dtek_address(ao.as_deref(), premise.as_deref())
            .await?;
        let obj = match result.get("object") {
            Some(o) if o.truthy() => o.clone(),
            _ => PyValue::Dict(Dict::new()),
        };
        let address_id = py_ops::get(&obj, "id")?.cloned();
        let address_id = match address_id {
            Some(id) if is_int(Some(&id)) => id,
            _ => return Err(Failure::kd(502, NO_ADDRESS_ID)),
        };
        let mut notifications = match result.get("notifications") {
            Some(n) if n.truthy() => n.clone(),
            _ => PyValue::Dict(Dict::new()),
        };
        if !py_ops::truthy(
            py_ops::get(&notifications, "get")?
                .and(None)
                .or(py_ops::get(&notifications, "enabled")?),
        ) {
            let shown = address_id.py_str();
            let saved = client.set_dtek_notifications(shown, true, false).await?;
            if let Some(n) = saved.get("notifications").filter(|n| n.truthy()) {
                notifications = n.clone();
            }
        }
        let store = self.store()?;
        let sub = store.upsert_sub(sqlite_int(&address_id)?, &obj, label)?;
        let key = format!("notifications_{}", address_id.py_str());
        store.meta_set(&key, &notifications)?;
        let mut out = match sub {
            Some(sub) => sub.to_py().into_dict().unwrap_or_default(),
            None => Dict::new(),
        };
        out.insert("notifications".into(), notifications);
        let faq = result.get("faq_link").cloned().unwrap_or(PyValue::Null);
        out.insert("faq_link".into(), faq);
        Ok(out)
    }

    /// `set_notifications(address_id, enabled=, at_night=)`.
    pub async fn set_notifications(
        &self,
        address_id: i64,
        enabled: bool,
        at_night: bool,
    ) -> Result<PyValue, Failure> {
        self.require_authorized()?;
        let client = self.client()?;
        let result = client
            .set_dtek_notifications(address_id, enabled, at_night)
            .await?;
        let notifications = match result.get("notifications") {
            Some(n) if n.truthy() => n.clone(),
            _ => {
                let fields = [("enabled", enabled), ("at_night", at_night)];
                let map = fields
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), PyValue::Bool(v)));
                PyValue::Dict(map.collect())
            }
        };
        let key = format!("notifications_{address_id}");
        self.store()?.meta_set(&key, &notifications)?;
        Ok(notifications)
    }

    /// `remove_subscription(address_id)`: the server's answer.
    pub async fn remove_subscription(&self, address_id: i64) -> Result<PyValue, Failure> {
        self.require_authorized()?;
        let result = self.client()?.delete_dtek_address(address_id).await?;
        let store = self.store()?;
        store.delete_sub(address_id)?;
        store.meta_del(&[&format!("notifications_{address_id}")])?;
        Ok(result)
    }

    /// `pushes(since_id=, limit=)`.
    pub fn pushes(&self, since_id: i64, limit: i64) -> Result<Vec<PyValue>, PyError> {
        let pushes = self.store()?.list_pushes(since_id, limit)?;
        Ok(pushes
            .iter()
            .map(kd_db_rs::port::api::Push::to_py)
            .collect())
    }

    // ---------- push listener ----------

    /// `subscribe()`.
    pub fn subscribe(&self) -> Subscriber {
        let (tx, rx) = mpsc::channel(QUEUE_SIZE);
        let id = self.inner.next_subscriber.fetch_add(1, Ordering::SeqCst);
        lock(&self.inner.subscribers).push((id, tx));
        Subscriber { id, rx }
    }

    /// `unsubscribe(queue)`.
    pub fn unsubscribe(&self, subscriber: &Subscriber) {
        lock(&self.inner.subscribers).retain(|(id, _)| *id != subscriber.id);
    }

    /// `start_listener()`.
    pub async fn start_listener(&self) -> Result<(), Failure> {
        self.require_authorized()?;
        if !self.inner.settings.kd_enabled || self.listener_running() {
            return Ok(());
        }
        let (tx, rx) = watch::channel(false);
        *lock(&self.inner.stop) = tx;
        let service = self.clone();
        let task = tokio::spawn(async move { service.run_listener(rx).await });
        *lock(&self.inner.task) = Some(task);
        Ok(())
    }

    /// `stop_listener()`: cancels the listener and waits for it.
    pub async fn stop_listener(&self) {
        let task = lock(&self.inner.task).take();
        lock(&self.inner.stop).send_replace(true);
        cancel(task).await;
    }

    async fn run_listener(self, mut stop: watch::Receiver<bool>) {
        let mut backoff = BACKOFF;
        while !*stop.borrow() {
            match self.listen_once(stop.clone()).await {
                Ok(()) => backoff = BACKOFF,
                Err(e) => {
                    *lock(&self.inner.connected_at) = None;
                    let shown = e.text();
                    *lock(&self.inner.last_error) = Some(shown.clone());
                    log::warn!(target: LOG, "Kyiv Digital push-слухач: {shown}");
                    tokio::select! {
                        () = stopped(&mut stop) => {}
                        () = self.inner.io.sleep(backoff) => {}
                    }
                    backoff = py_min(backoff * 2.0, self.inner.settings.retry_backoff_max);
                }
            }
        }
    }

    async fn listen_once(&self, stop: watch::Receiver<bool>) -> Result<(), Failure> {
        self.ensure_google().await?;
        self.refresh_token().await?;
        *lock(&self.inner.last_error) = None;
        let google = self.google_state()?;
        let now = iso((self.inner.io.clock())());
        *lock(&self.inner.connected_at) = Some(now);
        let mut save = SaveGoogle::new(self, google, true);
        let listened = self.listen(&mut save, stop).await;
        save.save()?;
        listened
    }

    /// `kd_google.listen(google, self._handle_push, stop)`: the MCS session on the stored
    /// device; `received_pids` reaches the dict as each push is acknowledged.
    async fn listen(
        &self,
        save: &mut SaveGoogle<'_, I>,
        stop: watch::Receiver<bool>,
    ) -> Result<(), Failure> {
        let io = &self.inner.io;
        let mut stream = io
            .connect(google_fcm::MCS_HOST, google_fcm::MCS_PORT, MCS_TIMEOUT)
            .await?;
        save.device = match kdg::state::listen_state(&save.state) {
            Ok(device) => device,
            Err(e) => {
                let _ = stream.shutdown().await;
                return Err(e.into());
            }
        };
        let (service, touched) = (self.clone(), Arc::clone(&save.touched));
        let on_push = move |push: kdg::Push| {
            let (service, touched) = (service.clone(), Arc::clone(&touched));
            async move {
                let acked = push.persistent_id.as_ref().is_some_and(|p| !p.is_empty());
                service.handle_push(kdg::state::push_dict(push)).await?;
                touched.fetch_or(acked, Ordering::SeqCst);
                Ok::<(), Failure>(())
            }
        };
        let (is_stopped, env, device) = (move || *stop.borrow(), io.google_env(), &mut save.device);
        kdg::listen_on_in(&env, stream, device, on_push, is_stopped, MCS_TIMEOUT)
            .await
            .map_err(Failure::from)
    }

    /// `_handle_push(push)`: stores the push (a repeated `persistent_id` is dropped), hands the
    /// event to every subscriber with room, posts it to the webhook (failures only logged).
    pub async fn handle_push(&self, push: Dict) -> Result<(), Failure> {
        let Some(row_id) = self.store()?.add_push(&push)? else {
            return Ok(());
        };
        let mut event = Dict::new();
        event.insert("id".into(), PyValue::Int(PyInt::Small(row_id)));
        event.extend(push.iter().map(|(k, v)| (k.clone(), v.clone())));
        let event = PyValue::Dict(event);
        let queues: Vec<_> = lock(&self.inner.subscribers)
            .iter()
            .map(|(_, q)| q.clone())
            .collect();
        for queue in queues {
            let _ = queue.try_send(event.clone());
        }
        let webhook = &self.inner.settings.kd_push_webhook;
        if !webhook.is_empty() {
            let posted = async {
                self.client()?;
                let body = py_httpx::encode_json(&event)?;
                self.inner.io.webhook(webhook, body).await?;
                Ok::<(), Failure>(())
            }
            .await;
            if let Err(e) = posted {
                log::warn!(target: LOG, "Kyiv Digital webhook: {}", e.text());
            }
        }
        let shown = |k: &str| {
            push.get(k)
                .map_or_else(|| "None".to_string(), PyValue::py_str)
        };
        log::info!(target: LOG, "Kyiv Digital push {}: {}", shown("kind"), shown("title"));
        Ok(())
    }
}

/// `stop.wait()` of the listener; pends forever once the event is gone.
async fn stopped(stop: &mut watch::Receiver<bool>) {
    if stop.wait_for(|set| *set).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// `task.cancel(); await task` (errors swallowed).
async fn cancel(task: Option<JoinHandle<()>>) {
    if let Some(task) = task
        && !task.is_finished()
    {
        task.abort();
        let _ = task.await;
    }
}
