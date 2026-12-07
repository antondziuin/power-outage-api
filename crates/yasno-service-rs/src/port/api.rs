//! The YASNO service (`app/yasno_service.py`, GLOSSARY: YASNO service): the MSAL B2C session,
//! the emulated Google FCM device, its binding to the account, the monitored addresses and the
//! outage push stream.
//!
//! [`YasnoService`] is the original's class over two traits: [`Host`] (the YASNO client factory,
//! `yasno_google.register_device` and `listen`, the push webhook, `sleep`, the clock) and
//! [`Api`] (the `YasnoClient` methods the service calls, one [`Call`] each). [`Client`] is the
//! production [`Api`] over yasno-client-rs's [`YasnoClient`]; [`listen_mcs`] is the production
//! `listen` on a connected MCS stream. The store is yasno-db-rs's [`YasnoStore`]. Errors are
//! [`Failure`]: the original's exception class and `str(exc)`.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use db_rs::port::api::{Clock, iso};
use indexmap::IndexMap;
use proxy_rs::port::api::ProxyError;
use py_value::{PyError, PyInt, PyValue};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use yasno_client_rs::port::api::{self as yc, MetaStore, YasnoClient, YasnoError, YasnoHttp};
use yasno_db_rs::port::api::YasnoStore;
use yasno_google_rs::port::api::{self as yg, ListenError};

/// A Python dict (insertion order kept).
pub type Dict = IndexMap<String, PyValue>;

const LOG: &str = "dtek.yasno";
/// "YASNо" as the original spells it in every text (a Cyrillic `о`).
pub const YASNO: &str = "YASN\u{43e}";
pub const NOT_AUTHORIZED: &str = "Потрібна авторизація YASN\u{43e}";
pub const DISABLED: &str = "Інтеграція YASN\u{43e} вимкнена";
pub const NO_ADDRESS_ID: &str = "Сервер не повернув ID адреси";
pub const NO_SETTINGS: &str = "Сервер не повернув налаштування сповіщень";
/// The default title of a push (`classify_push`).
pub const DEFAULT_TITLE: &str = "Сповіщення";
/// The queue size of a push subscriber (`asyncio.Queue(maxsize=50)`).
pub const QUEUE_SIZE: usize = 50;
/// The first listener backoff, in seconds.
pub const BACKOFF: f64 = 15.0;
/// The webhook POST's `timeout=`, in seconds.
pub const WEBHOOK_TIMEOUT: f64 = 10.0;
/// `yasno_google.listen`'s default `timeout=`.
pub const MCS_TIMEOUT: Duration = Duration::from_secs(30);
/// The fields `_search_result` matches `q` against, in order.
pub const SEARCH_FIELDS: [&str; 7] = [
    "value",
    "name",
    "title",
    "fullName",
    "cityName",
    "streetName",
    "houseNumber",
];

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn text(s: impl Into<String>) -> PyValue {
    PyValue::Str(s.into())
}

fn fields(items: Vec<(&str, PyValue)>) -> Dict {
    items.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn truthy(value: Option<&PyValue>) -> bool {
    value.is_some_and(PyValue::truthy)
}

fn field(map: &Dict, key: &str) -> PyValue {
    map.get(key).cloned().unwrap_or(PyValue::Null)
}

/// `value.get(key)` (the `AttributeError` of anything but a dict).
fn get(value: &PyValue, key: &str) -> Result<PyValue, PyError> {
    Ok(py_ops::get(value, key)?.cloned().unwrap_or(PyValue::Null))
}

/// `int(raw) if isinstance(raw, (int, str)) and not isinstance(raw, bool) else 0`, with a
/// `ValueError` as 0; `None` for an int outside SQLite's range.
fn int_or_zero(raw: &PyValue) -> Option<i64> {
    let parsed = match raw {
        PyValue::Int(i) => i.clone(),
        PyValue::Str(s) => py_text::parse_int(s).unwrap_or(PyInt::Small(0)),
        _ => PyInt::Small(0),
    };
    match parsed {
        PyInt::Small(i) => Some(i),
        PyInt::Big(_) => None,
    }
}

/// The settings the service reads (`app/config.py`).
#[derive(Clone, Debug, PartialEq)]
pub struct YasnoSettings {
    pub yasno_enabled: bool,
    pub yasno_db_path: String,
    pub yasno_push_webhook: String,
    pub yasno_cert_sha1: String,
    pub yasno_ca_bundle: String,
    pub retry_backoff_max: f64,
}

impl From<&config_rs::port::api::Settings> for YasnoSettings {
    fn from(s: &config_rs::port::api::Settings) -> Self {
        YasnoSettings {
            yasno_enabled: s.yasno_enabled,
            yasno_db_path: s.yasno_db_path.clone(),
            yasno_push_webhook: s.yasno_push_webhook.clone(),
            yasno_cert_sha1: s.yasno_cert_sha1.clone(),
            yasno_ca_bundle: s.yasno_ca_bundle.clone(),
            retry_backoff_max: s.retry_backoff_max,
        }
    }
}

/// An exception of the original: yasno_client's `YasnoError`/`YasnoAuthError` with their
/// attributes, one of the HTTP layer (httpx's, with their class hierarchy), or any other class
/// (`YasnoNotAuthorized`, `YasnoDisabled`, yasno_google's `YasnoError`, `ValueError`, sqlite3,
/// `AttributeError`, ...) with `str(exc)`.
#[derive(Clone, Debug)]
pub enum Failure {
    Yasno(YasnoError),
    Http(ProxyError),
    Py(PyError),
}

impl Failure {
    pub fn class(&self) -> &str {
        match self {
            Failure::Yasno(e) => e.class(),
            Failure::Http(e) => &e.class,
            Failure::Py(e) => e.class,
        }
    }

    /// `str(exc)`.
    pub fn text(&self) -> String {
        match self {
            Failure::Yasno(e) => e.text(),
            Failure::Http(e) => e.message.clone(),
            Failure::Py(e) => e.message.clone(),
        }
    }

    /// `"Class: str(exc)"`.
    pub fn to_text(&self) -> String {
        format!("{}: {}", self.class(), self.text())
    }

    /// `YasnoError(status, message)` of yasno_client.
    pub fn yasno(status: i64, message: &str) -> Self {
        let message = message.to_string();
        Failure::Yasno(YasnoError {
            auth: false,
            status,
            message,
        })
    }

    /// `except (YasnoAuthError, YasnoNotAuthorized)`.
    pub fn is_auth(&self) -> bool {
        matches!(self, Failure::Yasno(e) if e.auth) || self.class() == "YasnoNotAuthorized"
    }

    /// `except (httpx.HTTPError, YasnoError, YasnoNotAuthorized)`.
    pub fn is_api(&self) -> bool {
        match self {
            Failure::Yasno(_) => true,
            Failure::Http(e) => e.is_a("HTTPError"),
            Failure::Py(e) => e.class == "YasnoNotAuthorized",
        }
    }
}

impl From<PyError> for Failure {
    fn from(e: PyError) -> Self {
        Failure::Py(e)
    }
}

impl From<ProxyError> for Failure {
    fn from(e: ProxyError) -> Self {
        Failure::Http(e)
    }
}

impl<E: Into<Failure>> From<yc::Failure<E>> for Failure {
    fn from(e: yc::Failure<E>) -> Self {
        match e {
            yc::Failure::Yasno(e) => Failure::Yasno(e),
            yc::Failure::NotAuthorized(m) => PyError::new("YasnoNotAuthorized", m).into(),
            yc::Failure::Py(e) => Failure::Py(e),
            yc::Failure::Http(e) => e.into(),
        }
    }
}

// ---------- pure steps ----------

/// `base64.urlsafe_b64decode(text)` (`binascii.a2b_base64` without strict mode: characters
/// outside the alphabet are skipped, the first complete pad ends the data); `None` where it
/// raises (`ValueError`, `binascii.Error`).
pub fn urlsafe_b64decode(text: &str) -> Option<Vec<u8>> {
    if !text.is_ascii() {
        return None;
    }
    let (mut out, mut quad, mut left, mut pads) = (Vec::new(), 0u8, 0u32, 0u8);
    for c in text.bytes() {
        let value = match c {
            b'=' => {
                if quad >= 2 {
                    pads += 1;
                    if quad + pads >= 4 {
                        return Some(out);
                    }
                }
                continue;
            }
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => continue,
        };
        pads = 0;
        left = (left << 6) | u32::from(value);
        quad = (quad + 1) % 4;
        let bits = [0, 0, 4, 2][usize::from(quad)];
        if quad != 1 {
            let shift = if quad == 0 { 0 } else { bits };
            out.push(((left >> shift) & 0xff) as u8);
            left &= (1 << shift) - 1;
        }
    }
    (quad == 0).then_some(out)
}

/// The `(iss, sub)` of an `id_token` (`_account_id` after its type checks): the claims of the
/// second dot-separated part. `Ok(None)` where the original returns `None`; `Err` is the
/// `RecursionError` of claims nested past CPython's JSON limit.
pub fn account_of_id_token(id_token: &str) -> Result<Option<(String, String)>, PyError> {
    let Some(encoded) = id_token.split('.').nth(1) else {
        return Ok(None);
    };
    let pad = (4 - encoded.chars().count() % 4) % 4;
    let Some(raw) = urlsafe_b64decode(&format!("{encoded}{}", "=".repeat(pad))) else {
        return Ok(None);
    };
    let claims = match py_codecs::json::loads_bytes(&raw) {
        Ok(value @ PyValue::Dict(_)) => value.into_dict().unwrap_or_default(),
        Ok(_) => return Ok(None),
        Err(e) if e.class == "RecursionError" => return Err(e),
        Err(_) => return Ok(None),
    };
    match (claims.get("iss"), claims.get("sub")) {
        (Some(PyValue::Str(iss)), Some(PyValue::Str(sub))) => Ok(Some((iss.clone(), sub.clone()))),
        _ => Ok(None),
    }
}

/// `_account_id(token)`: the account of a stored token, `None` without a readable `id_token`.
pub fn account_id(token: &PyValue) -> Result<Option<(String, String)>, PyError> {
    match token.get("id_token") {
        Some(PyValue::Str(id_token)) => account_of_id_token(id_token),
        _ => Ok(None),
    }
}

/// `_profile(payload)`: `{"id_token": ...}` when the payload is a dict with an `id_token` that
/// is not `None`, else `{}`.
pub fn profile(payload: &PyValue) -> Dict {
    match payload.get("id_token") {
        None | Some(PyValue::Null) => Dict::new(),
        Some(id_token) => fields(vec![("id_token", id_token.clone())]),
    }
}

/// `_notification_settings(result)`: the global switches as `{enabled, at_night}`.
pub fn notification_settings(result: &PyValue) -> Result<Dict, Failure> {
    let PyValue::Dict(map) = result else {
        return Err(Failure::yasno(502, NO_SETTINGS));
    };
    let on = |key: &str| truthy(map.get(key));
    Ok(fields(vec![
        (
            "enabled",
            PyValue::Bool(on("isEnabled") && on("isBlackoutNotificationsEnabled")),
        ),
        ("at_night", PyValue::Bool(!on("notSendAtNight"))),
    ]))
}

/// `_search_result(result, key, q=q)`: the list under `key` (or `items`, `objects`, `results`,
/// `data`) or the list itself, narrowed to the items whose text fields contain `q`
/// (stripped, casefolded); `{key: items, "count": n}`.
pub fn search_result(result: &PyValue, key: &str, q: Option<&str>) -> Result<Dict, PyError> {
    let mut items = match result {
        PyValue::Dict(map) => [key, "items", "objects", "results", "data"]
            .iter()
            .find_map(|k| match map.get(*k) {
                Some(PyValue::List(items)) => Some(items.clone()),
                _ => None,
            })
            .unwrap_or_default(),
        PyValue::List(items) => items.clone(),
        _ => Vec::new(),
    };
    let query = q.map(py_text::strip).unwrap_or_default();
    if !query.is_empty() {
        let query = py_case::casefold(query);
        let mut kept = Vec::new();
        for item in items {
            let mut parts = Vec::new();
            for name in SEARCH_FIELDS {
                let found = py_ops::get(&item, name)?;
                parts.push(found.map_or_else(String::new, PyValue::py_str));
            }
            if py_case::casefold(&parts.join(" ")).contains(&query) {
                kept.push(item);
            }
        }
        items = kept;
    }
    let count = PyValue::Int(PyInt::Small(i64::try_from(items.len()).unwrap_or(i64::MAX)));
    Ok(fields(vec![(key, PyValue::List(items)), ("count", count)]))
}

/// `result if isinstance(result, dict) else {key: result if isinstance(result, list) else []}`.
fn wrapped(result: PyValue, key: &str) -> PyValue {
    match result {
        PyValue::Dict(_) => result,
        PyValue::List(_) => PyValue::Dict(fields(vec![(key, result)])),
        _ => PyValue::Dict(fields(vec![(key, PyValue::List(Vec::new()))])),
    }
}

// ---------- the client and the host ----------

/// One call of a `YasnoClient` method, with the arguments the service passes (the store
/// argument is the client's own).
#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    InitAuth {
        redirect_uri: Option<String>,
    },
    CompleteAuth {
        code: String,
        state: String,
        redirect_uri: Option<String>,
    },
    Refresh,
    Logout,
    LogoutPushData {
        device_id: String,
    },
    AttemptPushData {
        fcm_token: PyValue,
        device_id: String,
    },
    VerifyPushData {
        fcm_token: PyValue,
        code: PyValue,
        device_id: String,
    },
    NotificationDetails {
        notification_id: i64,
    },
    MarkReceived {
        ids: Vec<i64>,
        source: &'static str,
    },
    GetAddresses,
    /// `region_id, dso_id, city_id, street_id, house_id`.
    SaveAddress {
        ids: [i64; 5],
    },
    DeleteAddress {
        address_id: i64,
    },
    SetNotificationSettings {
        enabled: bool,
        at_night: bool,
    },
    GetNotificationSettings,
    PlannedOutages {
        address_id: i64,
    },
    CurrentSlots,
    ProbableOutages {
        region_id: Option<i64>,
        dso_id: Option<i64>,
        group: Option<String>,
        subgroup: Option<String>,
    },
    Regions,
    /// `region_id, dso_id`, then `city_id` and `street_id` as far as the search goes.
    SearchCities {
        ids: [i64; 2],
    },
    SearchStreets {
        ids: [i64; 3],
    },
    SearchHouses {
        ids: [i64; 4],
    },
}

/// What the service calls on its `YasnoClient`.
pub trait Api: Send + Sync + 'static {
    /// The method's result (a dict, a list, `None` for `logout`).
    fn call(&self, call: Call) -> impl Future<Output = Result<PyValue, Failure>> + Send;
    /// `android_device_id(store)`, with the client's store.
    fn android_device_id(&self) -> Result<String, Failure>;
    /// `client._token = token`.
    fn set_token(&self, token: Dict);
    /// `client._auth_state = None`.
    fn forget_auth_state(&self);
    fn aclose(&self) -> impl Future<Output = ()> + Send;
}

/// The future of `_handle_push(push)`.
pub type PushFuture = Pin<Box<dyn Future<Output = Result<(), Failure>> + Send>>;
/// `self._handle_push` as `listen` receives it.
pub type OnPush = Arc<dyn Fn(Dict) -> PushFuture + Send + Sync>;

/// What the service needs from its host.
pub trait Host: Send + Sync + 'static {
    type Client: Api;
    /// `YasnoClient(settings, store=store, ca_bundle=settings.yasno_ca_bundle)`.
    fn client(&self, store: Arc<YasnoStore>) -> Result<Self::Client, Failure>;
    /// `yasno_google.register_device(client._client, state, cert_sha1=..., sleep=sleep)`.
    fn register_device(
        &self,
        client: &Self::Client,
        state: &mut Dict,
        cert_sha1: Option<&str>,
    ) -> impl Future<Output = Result<(), Failure>> + Send;
    /// `yasno_google.listen(state, on_push, stop)`; production: [`listen_mcs`] on a TLS stream
    /// to `mtalk.google.com:5228`.
    fn listen(
        &self,
        state: &mut Dict,
        on_push: OnPush,
        stop: watch::Receiver<bool>,
    ) -> impl Future<Output = Result<(), Failure>> + Send;
    /// `client._client.post(url, json=event, timeout=10.0)`; the response is ignored.
    fn webhook(
        &self,
        client: &Self::Client,
        url: &str,
        event: &PyValue,
    ) -> impl Future<Output = Result<(), Failure>> + Send;
    /// The service's `sleep` (`asyncio.sleep`).
    fn sleep(&self, secs: f64) -> impl Future<Output = ()> + Send;
    /// The event loop's timer (the listener's backoff, `asyncio.wait_for(..., timeout=)`).
    fn timer(&self, secs: f64) -> impl Future<Output = ()> + Send;
    /// `utcnow()` of the service and its store.
    fn clock(&self) -> Clock;
}

/// A [`YasnoStore`] as the client's token store.
pub struct Meta(pub Arc<YasnoStore>);

impl MetaStore for Meta {
    fn meta_get(&self, key: &str) -> Result<PyValue, PyError> {
        Ok(self.0.meta_get(key)?.unwrap_or(PyValue::Null))
    }
    fn meta_set(&self, key: &str, value: &PyValue) -> Result<(), PyError> {
        self.0.meta_set(key, value)
    }
    fn meta_del(&self, keys: &[&str]) -> Result<(), PyError> {
        self.0.meta_del(keys)
    }
}

/// The production client: yasno-client-rs's [`YasnoClient`] with the service's store.
pub struct Client<H> {
    pub client: YasnoClient<H>,
    store: Meta,
}

impl<H: YasnoHttp> Client<H> {
    /// The client of `YasnoClient(settings, store=store, ...)`; give `client` the same store.
    pub fn new(client: YasnoClient<H>, store: Arc<YasnoStore>) -> Self {
        Client {
            client,
            store: Meta(store),
        }
    }
}

impl<H> Api for Client<H>
where
    H: YasnoHttp + 'static,
    H::Error: Into<Failure> + 'static,
{
    async fn call(&self, call: Call) -> Result<PyValue, Failure> {
        let (c, s) = (&self.client, Some(&self.store as &dyn MetaStore));
        let token = |v: &PyValue| match v {
            PyValue::Str(t) => Ok(t.clone()),
            other => Err(PyError::new(
                "TypeError",
                format!("fcm_token is a {}, not a str", other.type_name()),
            )),
        };
        Ok(match call {
            Call::InitAuth { redirect_uri } => c.init_auth(s, redirect_uri.as_deref()).await?,
            Call::CompleteAuth {
                code,
                state,
                redirect_uri,
            } => {
                c.complete_auth(s, &code, &text(state), redirect_uri.as_deref())
                    .await?
            }
            Call::Refresh => c.refresh(s).await?,
            Call::Logout => c.logout(s).await.map(|()| PyValue::Null)?,
            Call::LogoutPushData { device_id } => c.logout_push_data(&device_id).await?,
            Call::AttemptPushData {
                fcm_token,
                device_id,
            } => c.attempt_push_data(&token(&fcm_token)?, &device_id).await?,
            Call::VerifyPushData {
                fcm_token,
                code,
                device_id,
            } => {
                let code = match &code {
                    PyValue::Str(code) => Some(code.as_str()),
                    falsy if !falsy.truthy() => None,
                    other => return Err(py_ops::no_attribute(other, "strip").into()),
                };
                c.verify_push_data(&token(&fcm_token)?, code, &device_id)
                    .await?
            }
            Call::NotificationDetails { notification_id } => {
                c.get_notification_details(notification_id).await?
            }
            Call::MarkReceived { ids, source } => {
                let ids = ids.into_iter().map(|i| PyValue::Int(PyInt::Small(i)));
                c.mark_notifications_received(PyValue::List(ids.collect()), source)
                    .await?
            }
            Call::GetAddresses => c.get_addresses().await?,
            Call::SaveAddress { ids } => c.save_address(ids).await?,
            Call::DeleteAddress { address_id } => c.delete_address(address_id).await?,
            Call::SetNotificationSettings { enabled, at_night } => {
                c.set_notification_settings(enabled, at_night).await?
            }
            Call::GetNotificationSettings => c.get_notification_settings().await?,
            Call::PlannedOutages { address_id } => c.get_planned_outages(address_id).await?,
            Call::CurrentSlots => c.get_current_slots().await?,
            Call::ProbableOutages {
                region_id,
                dso_id,
                group,
                subgroup,
            } => {
                let (group, subgroup) = (group.as_deref(), subgroup.as_deref());
                c.get_probable_outages(region_id, dso_id, group, subgroup)
                    .await?
            }
            Call::Regions => c.get_regions().await?,
            Call::SearchCities { ids: [r, d] } => c.search_cities(r, d).await?,
            Call::SearchStreets { ids: [r, d, city] } => c.search_streets(r, d, city).await?,
            Call::SearchHouses {
                ids: [r, d, city, street],
            } => c.search_houses(r, d, city, street).await?,
        })
    }

    fn android_device_id(&self) -> Result<String, Failure> {
        Ok(self
            .client
            .android_device_id(Some(&self.store as &dyn MetaStore))?)
    }

    fn set_token(&self, token: Dict) {
        self.client.set_token(token);
    }

    fn forget_auth_state(&self) {
        self.client.set_auth_state(PyValue::Null);
    }

    async fn aclose(&self) {
        self.client.aclose().await;
    }
}

/// A failure of the MCS session as the original's exception.
fn listen_error(e: ListenError<Failure>) -> Failure {
    let py = |class, message: String| Failure::Py(PyError::new(class, message));
    match e {
        ListenError::Closed => py("ConnectionError", "MCS: з'єднання закрито".into()),
        ListenError::Timeout => py("TimeoutError", String::new()),
        ListenError::Io(e) => py("OSError", e.to_string()),
        ListenError::Google(m) => py(yg::YASNO_ERROR, m),
        ListenError::Proto(e) => yg::state::proto_error(e).into(),
        ListenError::Json(e) => py(e.class, e.message),
        ListenError::MissingState(key) => py("KeyError", py_text::repr(key)),
        ListenError::Push(e) => e,
    }
}

/// `yasno_google.listen(state, on_push, stop, timeout=...)` on a connected MCS `stream`: the
/// session on the stored device; `received_pids` reaches `state` as each push is handled, as in
/// the original. The stream is shut down whatever the outcome.
pub async fn listen_mcs<S>(
    stream: S,
    state: &mut Dict,
    on_push: OnPush,
    stop: watch::Receiver<bool>,
    timeout: Duration,
) -> Result<(), Failure>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    listen_mcs_in(&yg::env(), stream, state, on_push, stop, timeout).await
}

/// [`listen_mcs`] with the pushes' `received_at` read from `env` (rust/app's core mode: its
/// clock, ADR-020).
pub async fn listen_mcs_in<S>(
    env: &yg::Env,
    mut stream: S,
    state: &mut Dict,
    on_push: OnPush,
    stop: watch::Receiver<bool>,
    timeout: Duration,
) -> Result<(), Failure>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut device = match yg::state::listen_state(state) {
        Ok(device) => device,
        Err(e) => {
            let _ = stream.shutdown().await;
            return Err(e.into());
        }
    };
    let mut received = device.received_pids.clone();
    let handle = async |push: yg::Push| {
        let pid = push.persistent_id.clone().unwrap_or_default();
        on_push(yg::state::push_dict(push)).await?;
        if !pid.is_empty() {
            received.push(pid);
            received.drain(..received.len().saturating_sub(100));
            let pids = received.iter().map(|p| text(p.as_str())).collect();
            state.insert("received_pids".into(), PyValue::List(pids));
        }
        Ok::<(), Failure>(())
    };
    let stop = move || *stop.borrow();
    yg::listen_on_in(env, stream, &mut device, handle, stop, timeout)
        .await
        .map_err(listen_error)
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

struct Inner<H: Host> {
    settings: YasnoSettings,
    host: Arc<H>,
    store: Mutex<Option<Arc<YasnoStore>>>,
    client: Mutex<Option<Arc<H::Client>>>,
    task: Mutex<Option<JoinHandle<()>>>,
    stop: Mutex<watch::Sender<bool>>,
    google_lock: tokio::sync::Mutex<()>,
    subscribers: Mutex<Vec<(u64, mpsc::Sender<PyValue>)>>,
    next_subscriber: AtomicU64,
    last_error: Mutex<Option<String>>,
    connected_at: Mutex<Option<String>>,
}

/// `YasnoService`: the YASNO session, its Google FCM device and the push stream. A cheap handle;
/// clones share the service.
pub struct YasnoService<H: Host> {
    inner: Arc<Inner<H>>,
}

impl<H: Host> Clone for YasnoService<H> {
    fn clone(&self) -> Self {
        YasnoService {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// Runs the original's `finally: store.meta_set("google", state)` (and clears `connected_at`
/// for the listener) also when the future is dropped (task cancellation).
struct SaveGoogle<'a, H: Host> {
    service: &'a YasnoService<H>,
    state: Dict,
    listener: bool,
    done: bool,
}

impl<H: Host> SaveGoogle<'_, H> {
    fn save(&mut self) -> Result<(), PyError> {
        self.done = true;
        if self.listener {
            *lock(&self.service.inner.connected_at) = None;
        }
        let state = PyValue::Dict(self.state.clone());
        self.service.store()?.meta_set("google", &state)
    }
}

impl<H: Host> Drop for SaveGoogle<'_, H> {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.save();
        }
    }
}

impl<H: Host> YasnoService<H> {
    /// `YasnoService(settings)`; the store opens on first use.
    pub fn new(settings: YasnoSettings, host: Arc<H>) -> Self {
        let (stop, _) = watch::channel(false);
        YasnoService {
            inner: Arc::new(Inner {
                settings,
                host,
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

    /// `YasnoService(settings, store=store)`.
    pub fn with_store(settings: YasnoSettings, host: Arc<H>, store: Arc<YasnoStore>) -> Self {
        let service = Self::new(settings, host);
        *lock(&service.inner.store) = Some(store);
        service
    }

    pub fn settings(&self) -> &YasnoSettings {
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

    /// `_client`: the client, when one exists.
    pub fn current_client(&self) -> Option<Arc<H::Client>> {
        lock(&self.inner.client).clone()
    }

    /// `_store`: the store, when it is open.
    pub fn current_store(&self) -> Option<Arc<YasnoStore>> {
        lock(&self.inner.store).clone()
    }

    fn now(&self) -> PyValue {
        text(iso((self.inner.host.clock())()))
    }

    /// `store`: `YasnoStore(settings.yasno_db_path)` on first use.
    pub fn store(&self) -> Result<Arc<YasnoStore>, PyError> {
        let mut store = lock(&self.inner.store);
        if let Some(s) = store.as_ref() {
            return Ok(Arc::clone(s));
        }
        let path = &self.inner.settings.yasno_db_path;
        let opened = Arc::new(YasnoStore::open_with(path, self.inner.host.clock())?);
        *store = Some(Arc::clone(&opened));
        Ok(opened)
    }

    /// `client`: made on first use with the store, then given the stored token.
    pub fn client(&self) -> Result<Arc<H::Client>, Failure> {
        if let Some(c) = lock(&self.inner.client).as_ref() {
            return Ok(Arc::clone(c));
        }
        let client = Arc::new(self.inner.host.client(self.store()?)?);
        *lock(&self.inner.client) = Some(Arc::clone(&client));
        self.sync_token()?;
        Ok(client)
    }

    /// `_sync_token()`: the client's token is the stored token dict, `{}` for anything else.
    fn sync_token(&self) -> Result<(), Failure> {
        let token = self.store()?.meta_get("token")?;
        let message = "'NoneType' object has no attribute '_token' and no __dict__ for setting new attributes";
        let client = self.current_client();
        let client = client.ok_or_else(|| PyError::new("AttributeError", message))?;
        let token = token.and_then(|t| t.into_dict().ok()).unwrap_or_default();
        client.set_token(token);
        Ok(())
    }

    /// `google_state()`: the stored device dict, `{}` for anything else.
    pub fn google_state(&self) -> Result<Dict, PyError> {
        let state = self.store()?.meta_get("google")?;
        Ok(state.and_then(|s| s.into_dict().ok()).unwrap_or_default())
    }

    fn fcm_token(&self) -> Result<PyValue, PyError> {
        Ok(field(&self.google_state()?, "fcm_token"))
    }

    /// `device_id()`: the DeviceId of the User-Agent and of push data, from the client.
    pub fn device_id(&self) -> Result<String, Failure> {
        let client = self.client()?;
        self.store()?;
        client.android_device_id()
    }

    /// `authorized()`: a stored token dict with a truthy `access_token`.
    pub fn authorized(&self) -> Result<bool, PyError> {
        let token = self.store()?.meta_get("token")?;
        Ok(token.is_some_and(|t| truthy(t.get("access_token"))))
    }

    /// `listener_running()`.
    pub fn listener_running(&self) -> bool {
        lock(&self.inner.task)
            .as_ref()
            .is_some_and(|t| !t.is_finished())
    }

    /// `status()`.
    pub fn status(&self) -> Result<Dict, PyError> {
        let google = self.google_state()?;
        let store = self.store()?;
        let fcm = google.get("fcm_token");
        let verified = truthy(fcm)
            && truthy(store.meta_get("last_verified_at")?.as_ref())
            && py_ops::py_eq(
                &store.meta_get("verified_fcm")?.unwrap_or(PyValue::Null),
                fcm.unwrap_or(&PyValue::Null),
            );
        let opt = |v: Option<String>| v.map_or(PyValue::Null, PyValue::Str);
        let count = |n: i64| PyValue::Int(PyInt::Small(n));
        let subs = i64::try_from(store.list_subs()?.len()).unwrap_or(i64::MAX);
        Ok(fields(vec![
            ("enabled", PyValue::Bool(self.inner.settings.yasno_enabled)),
            ("authorized", PyValue::Bool(self.authorized()?)),
            ("fcm_registered", PyValue::Bool(truthy(fcm))),
            ("push_verified", PyValue::Bool(verified)),
            (
                "fcm_token_preview",
                kd_service_rs::port::api::fcm_token_preview(fcm)?,
            ),
            ("listener_running", PyValue::Bool(self.listener_running())),
            ("connected_at", opt(self.connected_at())),
            ("last_error", opt(self.last_error())),
            ("subscriptions", count(subs)),
            ("pushes", count(store.count_pushes(false)?)),
            ("outage_pushes", count(store.count_pushes(true)?)),
        ]))
    }

    // ---------- lifecycle ----------

    /// `start()`: starts the listener when enabled, and authorized or with an FCM token.
    pub async fn start(&self) -> Result<(), Failure> {
        if self.inner.settings.yasno_enabled && (self.authorized()? || self.fcm_token()?.truthy()) {
            self.start_listener().await?;
        }
        Ok(())
    }

    /// `stop()`: stops the listener and closes the client.
    pub async fn stop(&self) {
        lock(&self.inner.stop).send_replace(true);
        let task = lock(&self.inner.task).take();
        cancel(task).await;
        if let Some(client) = self.current_client() {
            client.aclose().await;
            *lock(&self.inner.client) = None;
        }
    }

    fn require_enabled(&self) -> Result<(), Failure> {
        if self.inner.settings.yasno_enabled {
            Ok(())
        } else {
            Err(PyError::new("YasnoDisabled", DISABLED).into())
        }
    }

    fn require_authorized(&self) -> Result<(), Failure> {
        self.require_enabled()?;
        if self.authorized()? {
            Ok(())
        } else {
            Err(PyError::new("YasnoNotAuthorized", NOT_AUTHORIZED).into())
        }
    }

    /// `self.client.<method>(...)`.
    async fn call(&self, call: Call) -> Result<PyValue, Failure> {
        let client = self.client()?;
        client.call(call).await
    }

    // ---------- authorization (MSAL B2C) ----------

    /// `init_auth(redirect_uri=)`: the client's PKCE start, `{auth_url, state}`.
    pub async fn init_auth(&self, redirect_uri: Option<&str>) -> Result<PyValue, Failure> {
        self.require_enabled()?;
        let redirect_uri = redirect_uri.map(str::to_string);
        self.call(Call::InitAuth { redirect_uri }).await
    }

    /// `complete_auth(code, state, redirect_uri=)`: the listener stops while the code is
    /// exchanged (and runs again if it ran before a failure); the subscriptions of another
    /// account are cleared and the device is bound anew.
    pub async fn complete_auth(
        &self,
        code: &str,
        state: &str,
        redirect_uri: Option<&str>,
    ) -> Result<Dict, Failure> {
        self.require_enabled()?;
        let previous = self.store()?.meta_get("token")?.unwrap_or(PyValue::Null);
        let was_running = self.listener_running();
        self.stop_listener().await;
        let call = Call::CompleteAuth {
            code: code.to_string(),
            state: state.to_string(),
            redirect_uri: redirect_uri.map(str::to_string),
        };
        let result = match self.call(call).await {
            Ok(result) => result,
            Err(e) => {
                if was_running {
                    self.start_listener().await?;
                }
                return Err(e);
            }
        };
        self.sync_token()?;
        let previous = account_id(&previous)?;
        let store = self.store()?;
        let current = account_id(&store.meta_get("token")?.unwrap_or(PyValue::Null))?;
        if previous.is_none() || previous != current {
            store.clear_subscriptions()?;
        }
        store.meta_del(&["push_registered", "last_verified_at", "verified_fcm"])?;
        self.start_listener().await?;
        let profile = PyValue::Dict(profile(&result));
        let min_version = get(&result, "min_version")?;
        Ok(fields(vec![
            ("profile", profile),
            ("min_version", min_version),
        ]))
    }

    /// `refresh()`: `{"refreshed": bool}`.
    pub async fn refresh(&self) -> Result<Dict, Failure> {
        self.require_enabled()?;
        let result = self.call(Call::Refresh).await?;
        self.sync_token()?;
        let refreshed = get(&result, "access_token")?.truthy();
        Ok(fields(vec![("refreshed", PyValue::Bool(refreshed))]))
    }

    /// `logout()`: unbinds the push device and signs out when authorized (failures only
    /// logged), then forgets the session and the subscriptions; the push history stays.
    pub async fn logout(&self) -> Result<(), Failure> {
        self.stop_listener().await;
        if self.authorized()? {
            if self.fcm_token()?.truthy() {
                let unbound = async {
                    let client = self.client()?;
                    let device_id = self.device_id()?;
                    client.call(Call::LogoutPushData { device_id }).await
                };
                if let Err(e) = unbound.await {
                    log::warn!(target: LOG, "{YASNO} push logout: {}", e.text());
                }
            }
            if self.call(Call::Logout).await.is_err() {
                log::warn!(target: LOG, "{YASNO} logout: ignored");
            }
        }
        if let Some(client) = self.current_client() {
            client.set_token(Dict::new());
            client.forget_auth_state();
        }
        let store = self.store()?;
        store.clear_subscriptions()?;
        let keys = [
            "token",
            "auth_state",
            "push_registered",
            "last_verified_at",
            "verified_fcm",
        ];
        store.meta_del(&keys)?;
        log::info!(target: LOG, "{YASNO}: вийдено з акаунта");
        Ok(())
    }

    // ---------- FCM ----------

    /// `_ensure_google()`: registers the Google device under a lock; the state is stored
    /// whatever happens.
    pub async fn ensure_google(&self) -> Result<Dict, Failure> {
        let _guard = self.inner.google_lock.lock().await;
        let state = self.google_state()?;
        let mut save = SaveGoogle {
            service: self,
            state,
            listener: false,
            done: false,
        };
        let cert = Some(self.inner.settings.yasno_cert_sha1.as_str()).filter(|c| !c.is_empty());
        let registered = async {
            let client = self.client()?;
            let host = &self.inner.host;
            host.register_device(&client, &mut save.state, cert).await
        }
        .await;
        save.save()?;
        registered?;
        Ok(save.state.clone())
    }

    /// `_ensure_registered()`: binds the FCM token to the account once per token.
    pub async fn ensure_registered(&self) -> Result<(), Failure> {
        if !self.authorized()? {
            return Ok(());
        }
        let fcm = self.fcm_token()?;
        if !fcm.truthy() {
            return Ok(());
        }
        let store = self.store()?;
        if let Some(already) = store
            .meta_get("push_registered")?
            .and_then(|v| v.into_dict().ok())
            && py_ops::py_eq(&field(&already, "fcm"), &fcm)
        {
            return Ok(());
        }
        store.meta_del(&["last_verified_at", "verified_fcm"])?;
        let client = self.client()?;
        let device_id = self.device_id()?;
        let fcm_token = fcm.clone();
        client
            .call(Call::AttemptPushData {
                fcm_token,
                device_id,
            })
            .await?;
        let registered = fields(vec![("fcm", fcm), ("at", self.now())]);
        store.meta_set("push_registered", &PyValue::Dict(registered))?;
        Ok(())
    }

    // ---------- addresses ----------

    /// `get_addresses()`: the account's addresses, marked with the local labels; the payloads
    /// of the monitored ones are refreshed.
    pub async fn get_addresses(&self) -> Result<Dict, Failure> {
        self.require_authorized()?;
        let mut payload = self.call(Call::GetAddresses).await?;
        if let PyValue::Dict(map) = &payload {
            let keys = ["addresses", "objects", "items"];
            let found = keys.iter().find_map(|k| map.get(*k).cloned());
            payload = found.unwrap_or(PyValue::List(Vec::new()));
        }
        let store = self.store()?;
        let local = store.list_subs()?;
        let Ok(objects) = payload.into_list() else {
            return Ok(fields(vec![
                ("count", PyValue::Int(PyInt::Small(0))),
                ("addresses", PyValue::List(Vec::new())),
            ]));
        };
        let mut items = Vec::new();
        for obj in &objects {
            let address_id = get(obj, "id")?;
            // A bool id matches no subscription (commit 9e7f64c: `True == 1` matched subscription 1).
            let sub = match address_id {
                PyValue::Int(_) => local
                    .iter()
                    .find(|s| py_ops::py_eq_item(&address_id, &PyValue::Int(PyInt::Small(s.id)))),
                _ => None,
            };
            let mut item = py_ops::mapping_items(obj)?.clone();
            let label = sub.map_or_else(String::new, |s| s.label.clone());
            item.insert("label".into(), text(label));
            let added = sub.map_or(PyValue::Null, |s| text(s.created_at.as_str()));
            item.insert("added_at".into(), added);
            if let Some(sub) = sub {
                store.upsert_sub(sub.id, obj, "")?;
            }
            items.push(PyValue::Dict(item));
        }
        let count = i64::try_from(items.len()).unwrap_or(i64::MAX);
        Ok(fields(vec![
            ("count", PyValue::Int(PyInt::Small(count))),
            ("addresses", PyValue::List(items)),
        ]))
    }

    /// `add_address(region_id=, dso_id=, city_id=, street_id=, house_id=, label=)` (`ids` in
    /// that order): saved in YASNO, then kept locally with `label`.
    pub async fn add_address(&self, ids: [i64; 5], label: &str) -> Result<Dict, Failure> {
        self.require_authorized()?;
        let result = self.call(Call::SaveAddress { ids }).await?;
        let payload = result.into_dict().unwrap_or_default();
        let obj = match payload.get("object") {
            Some(PyValue::Dict(obj)) => obj.clone(),
            _ => payload.clone(),
        };
        let found = [
            obj.get("id"),
            obj.get("addressId"),
            payload.get("id"),
            payload.get("addressId"),
        ];
        let last = field(&payload, "addressId");
        let address_id = found.into_iter().flatten().find(|v| v.truthy());
        let address_id = int_or_zero(address_id.unwrap_or(&last)).unwrap_or(0);
        if address_id <= 0 {
            return Err(Failure::yasno(502, NO_ADDRESS_ID));
        }
        let sub = self
            .store()?
            .upsert_sub(address_id, &PyValue::Dict(obj), label)?;
        Ok(sub.map_or_else(Dict::new, |s| s.to_py().into_dict().unwrap_or_default()))
    }

    /// `remove_address(address_id)`: removed locally unless YASNO says it was not.
    pub async fn remove_address(&self, address_id: i64) -> Result<Dict, Failure> {
        self.require_authorized()?;
        let result = self.call(Call::DeleteAddress { address_id }).await?;
        let removed = match &result {
            PyValue::Dict(map) => match map.get("removed") {
                Some(removed) => removed.truthy(),
                None => map.get("success").is_none_or(PyValue::truthy),
            },
            _ => true,
        };
        if removed {
            self.store()?.delete_sub(address_id)?;
        }
        Ok(fields(vec![("removed", PyValue::Bool(removed))]))
    }

    /// `get_notification_settings()`.
    pub async fn get_notification_settings(&self) -> Result<Dict, Failure> {
        self.require_authorized()?;
        notification_settings(&self.call(Call::GetNotificationSettings).await?)
    }

    /// `set_notification_settings(enabled=, at_night=)`.
    pub async fn set_notification_settings(
        &self,
        enabled: bool,
        at_night: bool,
    ) -> Result<Dict, Failure> {
        self.require_authorized()?;
        let call = Call::SetNotificationSettings { enabled, at_night };
        let result = self.call(call).await?;
        if result.get("isEnabled").is_some() {
            return notification_settings(&result);
        }
        let flags = [("enabled", enabled), ("at_night", at_night)];
        Ok(flags
            .into_iter()
            .map(|(k, v)| (k.to_string(), PyValue::Bool(v)))
            .collect())
    }

    // ---------- outage data ----------

    /// `get_planned_outages(address_id)`.
    pub async fn get_planned_outages(&self, address_id: i64) -> Result<PyValue, Failure> {
        self.require_authorized()?;
        let result = self.call(Call::PlannedOutages { address_id }).await?;
        Ok(wrapped(result, "plans"))
    }

    /// `get_current_slots()`.
    pub async fn get_current_slots(&self) -> Result<PyValue, Failure> {
        self.require_authorized()?;
        Ok(wrapped(self.call(Call::CurrentSlots).await?, "slots"))
    }

    /// `get_probable_outages(region_id=, dso_id=, group=, subgroup=)`.
    pub async fn get_probable_outages(
        &self,
        region_id: Option<i64>,
        dso_id: Option<i64>,
        group: Option<&str>,
        subgroup: Option<&str>,
    ) -> Result<PyValue, Failure> {
        self.require_authorized()?;
        let call = Call::ProbableOutages {
            region_id,
            dso_id,
            group: group.map(str::to_string),
            subgroup: subgroup.map(str::to_string),
        };
        Ok(wrapped(self.call(call).await?, "outages"))
    }

    /// `get_regions()`.
    pub async fn get_regions(&self) -> Result<Dict, Failure> {
        self.require_authorized()?;
        Ok(search_result(
            &self.call(Call::Regions).await?,
            "regions",
            None,
        )?)
    }

    /// `search_cities(region_id=, dso_id=, q=)`.
    pub async fn search_cities(&self, ids: [i64; 2], q: Option<&str>) -> Result<Dict, Failure> {
        self.search(Call::SearchCities { ids }, "cities", q).await
    }

    /// `search_streets(region_id=, dso_id=, city_id=, q=)`.
    pub async fn search_streets(&self, ids: [i64; 3], q: Option<&str>) -> Result<Dict, Failure> {
        self.search(Call::SearchStreets { ids }, "streets", q).await
    }

    /// `search_houses(region_id=, dso_id=, city_id=, street_id=, q=)`.
    pub async fn search_houses(&self, ids: [i64; 4], q: Option<&str>) -> Result<Dict, Failure> {
        self.search(Call::SearchHouses { ids }, "houses", q).await
    }

    async fn search(&self, call: Call, key: &str, q: Option<&str>) -> Result<Dict, Failure> {
        self.require_authorized()?;
        Ok(search_result(&self.call(call).await?, key, q)?)
    }

    /// `pushes(since_id=, limit=, only_outages=)`.
    pub fn pushes(
        &self,
        since_id: i64,
        limit: i64,
        only_outages: bool,
    ) -> Result<Vec<PyValue>, PyError> {
        let pushes = self.store()?.list_pushes(since_id, limit, only_outages)?;
        Ok(pushes
            .iter()
            .map(yasno_db_rs::port::api::Push::to_py)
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
        self.require_enabled()?;
        if self.listener_running() {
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
                    log::warn!(target: LOG, "{YASNO} push-слухач: {shown}");
                    tokio::select! {
                        biased;
                        () = stopped(&mut stop) => {}
                        () = self.inner.host.timer(backoff) => {}
                    }
                    let max = self.inner.settings.retry_backoff_max;
                    backoff = if max < backoff * 2.0 {
                        max
                    } else {
                        backoff * 2.0
                    };
                }
            }
        }
    }

    async fn listen_once(&self, stop: watch::Receiver<bool>) -> Result<(), Failure> {
        self.ensure_google().await?;
        let mut auth_error = None;
        if self.authorized()? {
            let bound = async {
                self.refresh().await?;
                self.ensure_registered().await
            };
            match bound.await {
                Ok(()) => {}
                Err(e) if e.is_auth() => {
                    log::warn!(target: LOG, "{YASNO} HTTP-авторизація push: {}", e.text());
                    auth_error = Some(e.text());
                }
                Err(e) => return Err(e),
            }
        }
        *lock(&self.inner.last_error) = auth_error;
        let google = self.google_state()?;
        *lock(&self.inner.connected_at) = Some(iso((self.inner.host.clock())()));
        let mut save = SaveGoogle {
            service: self,
            state: google,
            listener: true,
            done: false,
        };
        let service = self.clone();
        let on_push: OnPush = Arc::new(move |push: Dict| -> PushFuture {
            let service = service.clone();
            Box::pin(async move { service.handle_push(push).await })
        });
        let host = &self.inner.host;
        let listened = host.listen(&mut save.state, on_push, stop).await;
        save.save()?;
        listened
    }

    /// `_handle_push(push)`: drops a push already stored; verifies the device on a system push
    /// and enriches a user push with its notification details (marked received); stores it,
    /// hands the event to every subscriber with room and posts it to the webhook.
    pub async fn handle_push(&self, mut push: Dict) -> Result<(), Failure> {
        match push.get("persistent_id") {
            Some(PyValue::Str(pid)) if !pid.is_empty() => {
                if self.store()?.has_push(pid)? {
                    return Ok(());
                }
            }
            Some(other) if other.truthy() => {
                let message = format!("persistent_id is a {}, not a str", other.type_name());
                return Err(PyError::new("TypeError", message).into());
            }
            _ => {}
        }
        let mut data = match push.get("data") {
            Some(PyValue::Dict(data)) => data.clone(),
            Some(other) if other.truthy() => {
                let message = format!("push data is a {}, not a dict", other.type_name());
                return Err(PyError::new("TypeError", message).into());
            }
            _ => Dict::new(),
        };
        let kind = |k: &str| py_ops::is_str(push.get("kind"), k);
        if kind("system_message") && self.authorized()? {
            let code = field(&data, "verificationCode");
            if code.truthy() {
                self.verify_push(code).await?;
            }
        } else if kind("user_message") && self.authorized()? {
            let id = int_or_zero(&field(&data, "notificationId")).unwrap_or(0);
            if id > 0 {
                match self.details(id, &mut push, &mut data).await {
                    Err(e) if e.is_api() => {
                        log::warn!(target: LOG, "{YASNO} деталі сповіщення {id}: {}", e.text());
                    }
                    other => other?,
                }
                let received = || {
                    let call = Call::MarkReceived {
                        ids: vec![id],
                        source: "Push",
                    };
                    async move { self.call(call).await.map(drop) }
                };
                self.retry_push_operation(received, "mark-received").await;
            }
        }
        if truthy(push.get("outage_inferred")) {
            let source = field(&push, "outage_source");
            let inference = fields(vec![("inferred", PyValue::Bool(true)), ("source", source)]);
            data.insert("outageInference".into(), PyValue::Dict(inference));
        }
        push.insert("data".into(), PyValue::Dict(data));
        let Some(row_id) = self.store()?.add_push(&push)? else {
            return Ok(());
        };
        let mut event = fields(vec![("id", PyValue::Int(PyInt::Small(row_id)))]);
        event.extend(push.iter().map(|(k, v)| (k.clone(), v.clone())));
        let event = PyValue::Dict(event);
        let queues: Vec<_> = lock(&self.inner.subscribers)
            .iter()
            .map(|(_, q)| q.clone())
            .collect();
        for queue in queues {
            let _ = queue.try_send(event.clone());
        }
        let webhook = &self.inner.settings.yasno_push_webhook;
        if !webhook.is_empty() {
            let posted = async {
                let client = self.client()?;
                self.inner.host.webhook(&client, webhook, &event).await
            };
            if let Err(e) = posted.await {
                log::warn!(target: LOG, "{YASNO} webhook: {}", e.text());
            }
        }
        let shown = |k: &str| field(&push, k).py_str();
        log::info!(target: LOG, "{YASNO} push {}: {}", shown("kind"), shown("title"));
        Ok(())
    }

    /// The notification details of a user push: kept in `data`, they fill a default title and
    /// a missing body, and mark the push as an outage when their texts say so.
    async fn details(&self, id: i64, push: &mut Dict, data: &mut Dict) -> Result<(), Failure> {
        let call = Call::NotificationDetails {
            notification_id: id,
        };
        let Ok(details) = self.call(call).await?.into_dict() else {
            return Ok(());
        };
        data.insert("notificationDetails".into(), PyValue::Dict(details.clone()));
        let default_title = match push.get("title") {
            None | Some(PyValue::Null) => true,
            Some(PyValue::Str(t)) => t.is_empty() || t == DEFAULT_TITLE,
            _ => false,
        };
        let (title, subtitle) = (field(&details, "title"), field(&details, "subtitle"));
        if default_title && title.truthy() {
            push.insert("title".into(), title.clone());
        }
        if !truthy(push.get("body")) && subtitle.truthy() {
            push.insert("body".into(), subtitle.clone());
        }
        let view = fields(vec![
            ("type", text("UserMessage")),
            ("title", title),
            ("body", subtitle),
        ]);
        let classified = yg::classify_data(&view);
        if classified.is_outage {
            push.insert("is_outage".into(), PyValue::Bool(true));
            push.insert("outage_inferred".into(), PyValue::Bool(true));
            push.insert("outage_source".into(), text("notification_details"));
        }
        Ok(())
    }

    /// `_retry_push_operation(action, name)`: up to three tries, sleeping 1 s then 2 s; after
    /// the last failure `last_error` says so.
    async fn retry_push_operation<F, Fut>(&self, action: F, name: &str) -> bool
    where
        F: Fn() -> Fut,
        Fut: Future<Output = Result<(), Failure>>,
    {
        for attempt in 0..3u32 {
            match action().await {
                Ok(()) => return true,
                Err(e) => {
                    let shown = e.text();
                    log::warn!(target: LOG, "{YASNO} {name} ({}/3): {shown}", attempt + 1);
                    if attempt < 2 {
                        self.inner.host.sleep(f64::from(1u32 << attempt)).await;
                    }
                }
            }
        }
        let shown = format!("{YASNO} {name}: не вдалося виконати після 3 спроб");
        *lock(&self.inner.last_error) = Some(shown);
        false
    }

    /// `_verify_push(code)`: confirms the device with the code of a system push.
    pub async fn verify_push(&self, code: PyValue) -> Result<(), Failure> {
        let fcm = self.fcm_token()?;
        if !fcm.truthy() {
            log::info!(target: LOG, "{YASNO} verify: FCM-токен ще не зареєстрований");
            return Ok(());
        }
        let verify = || {
            let (fcm_token, code) = (fcm.clone(), code.clone());
            async move {
                let client = self.client()?;
                let device_id = self.device_id()?;
                let call = Call::VerifyPushData {
                    fcm_token,
                    code,
                    device_id,
                };
                client.call(call).await.map(drop)
            }
        };
        if self.retry_push_operation(verify, "verify").await {
            let store = self.store()?;
            store.meta_set("last_verified_at", &self.now())?;
            store.meta_set("verified_fcm", &fcm)?;
            log::info!(target: LOG, "{YASNO}: підтверджено push-пристрій");
        }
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
