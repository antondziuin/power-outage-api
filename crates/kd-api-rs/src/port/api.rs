//! The Kyiv Digital router of app/kd_api.py (`create_kd_router`, :99-233; routes plan slice R9):
//! one function per endpoint over a [`Kd`] service, `_api_errors` ([`api_errors`]) and the push
//! stream (`kd_stream`'s `events()`, [`stream`]) on core-runtime's SSE helper.
//!
//! rust/app's core mode routes and validates the request (the router is mounted with
//! `dependencies=ADMIN`, which the admin gate has already decided), then calls these functions
//! with the state's `KdService`, which implements [`Kd`]. Each returns a [`Reply`]: the value the
//! endpoint returns (FastAPI writes it as `dict[str, Any]`), the `HTTPException` of
//! `_api_errors`, an exception the route lets through (main.py's 500), or not ported.

use std::future::Future;
use std::sync::Arc;

use bytes::Bytes;
use core_runtime::sse::{self, Drain, Flavor, SseError, Subscription};
use fastapi_compat::json::{ASYNC_LEVELS, Dumps, dumps};
use futures_core::Stream;
use indexmap::IndexMap;
use kd_client_rs::port::api::KdError;
use kd_service_rs::port::api::{self as kd, Failure, Io, KdService, Subscriber};
use py_value::{PyError, PyInt, PyValue};
use request_models::kd_api::{
    LoginRequest, NotificationsUpdate, SubscriptionCreate, VerifyRequest,
};

pub type Dict = IndexMap<String, PyValue>;

/// The detail of `_api_errors`' 423 when the server's message says nothing.
pub const CAPTCHA_REQUIRED: &str = "Kyiv Digital вимагає перевірку CAPTCHA. Пройдіть її на цій сторінці, щоб передати результат серверу.";
/// The start of the 502 detail of `_api_errors` for `httpx.RequestError` and `GoogleError`.
pub const UNREACHABLE: &str = "Не вдалося зв'язатися з Kyiv Digital/Google: ";

/// Why a service call gave no value.
#[derive(Clone, Debug)]
pub enum Error {
    /// The exception the service raised.
    Raised(Failure),
    /// The call needs what the port cannot carry (an address id past 64 bits with an
    /// authorized session): not ported.
    NotPorted,
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Self {
        Error::Raised(failure)
    }
}

impl From<PyError> for Error {
    fn from(error: PyError) -> Self {
        Error::Raised(Failure::Py(error))
    }
}

pub type Called<T> = Result<T, Error>;

/// What `create_kd_router`'s endpoints call on `get_service()`.
pub trait Kd: Send + Sync + 'static {
    /// A subscriber's queue of pushes; dropping it is `svc.unsubscribe(queue)`.
    type Queue: Subscription<Event = PyValue>;

    fn status(&self) -> Called<PyValue>;
    /// `request_code(phone)`, or `request_code(phone, recaptcha_token=...)` for a token.
    fn request_code(
        &self,
        phone: &str,
        recaptcha_token: Option<&str>,
    ) -> impl Future<Output = Called<PyValue>> + Send;
    /// `verify(phone, code)`, or `verify(phone, code, recaptcha_token=...)` for a token.
    fn verify(
        &self,
        phone: &str,
        code: &str,
        recaptcha_token: Option<&str>,
    ) -> impl Future<Output = Called<PyValue>> + Send;
    fn logout(&self) -> impl Future<Output = Called<()>> + Send;
    fn streets(&self, search: &str) -> impl Future<Output = Called<PyValue>> + Send;
    fn aos(&self, street: &str, search: &str) -> impl Future<Output = Called<PyValue>> + Send;
    fn subscriptions(&self) -> impl Future<Output = Called<PyValue>> + Send;
    fn add_subscription(
        &self,
        ao: &str,
        premise: &str,
        label: &str,
    ) -> impl Future<Output = Called<PyValue>> + Send;
    fn set_notifications(
        &self,
        address_id: &PyInt,
        enabled: bool,
        at_night: bool,
    ) -> impl Future<Output = Called<PyValue>> + Send;
    fn remove_subscription(
        &self,
        address_id: &PyInt,
    ) -> impl Future<Output = Called<PyValue>> + Send;
    fn pushes(&self, since_id: i64, limit: i64) -> Called<PyValue>;
    fn subscribe(&self) -> Self::Queue;
}

/// What an endpoint gives back.
#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    /// The endpoint's return value.
    Value(PyValue),
    /// `HTTPException(status, detail)` of `_api_errors`.
    Http(u16, PyValue),
    /// An exception the route lets through, `"Class: message"`: main.py's 500.
    Unhandled(String),
    /// Not ported ([`Error::NotPorted`]).
    NotPorted,
}

fn text(value: &str) -> PyValue {
    PyValue::Str(value.to_string())
}

fn dict(pairs: Vec<(&str, PyValue)>) -> PyValue {
    PyValue::Dict(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

/// Python classes `except ValueError` takes among those the service can raise
/// (`KdNotAuthorized` and `KdDisabled` are answered before).
pub fn is_value_error(class: &str) -> bool {
    let classes = "ValueError UnicodeError UnicodeDecodeError UnicodeEncodeError \
                   UnicodeTranslateError JSONDecodeError KdNotAuthorized KdDisabled";
    classes.split(' ').any(|c| c == class)
}

/// `httpx.RequestError` and its subclasses.
pub fn is_request_error(class: &str) -> bool {
    let classes = "RequestError TransportError TimeoutException ConnectTimeout ReadTimeout \
                   WriteTimeout PoolTimeout NetworkError ConnectError ReadError WriteError \
                   CloseError ProtocolError LocalProtocolError RemoteProtocolError ProxyError \
                   UnsupportedProtocol DecodingError TooManyRedirects";
    classes.split_whitespace().any(|c| c == class)
}

/// `_api_errors()` around a service call that raised `failure`.
pub fn api_errors(failure: &Failure) -> Reply {
    let e = match failure {
        Failure::Kd(e) => return kd_error(e),
        Failure::Py(e) => e,
    };
    match e.class {
        "KdNotAuthorized" => Reply::Http(401, text(&e.message)),
        "KdDisabled" => Reply::Http(422, text(&e.message)),
        class if is_value_error(class) => Reply::Http(422, text(&e.message)),
        class if is_request_error(class) || class == "GoogleError" => {
            Reply::Http(502, PyValue::Str(format!("{UNREACHABLE}{}", e.message)))
        }
        class => Reply::Unhandled(format!("{class}: {}", e.message)),
    }
}

/// `except KdCaptchaRequired` and `except KdError` of `_api_errors`.
fn kd_error(e: &KdError) -> Reply {
    if let Some(captcha) = &e.captcha {
        let stripped = py_text::strip(&e.message);
        let folded = py_case::casefold(stripped);
        let message = if stripped.is_empty() || folded == "error" || folded == "потрібна recaptcha"
        {
            CAPTCHA_REQUIRED
        } else {
            stripped
        };
        let mut detail = vec![
            ("message", text(message)),
            ("recaptcha_link", captcha.link.clone()),
        ];
        if !captcha.site_key.is_empty() {
            detail.push(("recaptcha_site_key", text(&captcha.site_key)));
        }
        return Reply::Http(423, dict(detail));
    }
    let status = match e.status {
        401 | 403 => 401,
        404 => 404,
        429 => 429,
        status if status >= 500 => 502,
        status => status,
    };
    match u16::try_from(status) {
        Ok(status) if status >= 100 => Reply::Http(status, text(&e.message)),
        // `HTTPException` with a status no server sends.
        _ => Reply::NotPorted,
    }
}

/// `async with _api_errors(): ...` then `done(value)`.
fn guarded<T>(called: Called<T>, done: impl FnOnce(T) -> Reply) -> Reply {
    match called {
        Ok(value) => done(value),
        Err(Error::Raised(failure)) => api_errors(&failure),
        Err(Error::NotPorted) => Reply::NotPorted,
    }
}

/// A call outside `_api_errors`: its exception is main.py's 500.
fn unguarded(called: Called<PyValue>, done: impl FnOnce(PyValue) -> PyValue) -> Reply {
    match called {
        Ok(value) => Reply::Value(done(value)),
        Err(Error::Raised(failure)) => Reply::Unhandled(failure.to_text()),
        Err(Error::NotPorted) => Reply::NotPorted,
    }
}

/// `len(value)`, or its `TypeError` line.
pub fn py_len(value: &PyValue) -> Result<usize, String> {
    match value {
        PyValue::Str(s) => Ok(s.chars().count()),
        PyValue::List(items) => Ok(items.len()),
        PyValue::Dict(map) => Ok(map.len()),
        other => Err(format!(
            "TypeError: object of type '{}' has no len()",
            other.type_name()
        )),
    }
}

/// `{"count": len(found), key: found}`.
fn counted(found: PyValue, key: &str) -> Reply {
    match py_len(&found) {
        Ok(count) => {
            let count = PyValue::Int(PyInt::Small(i64::try_from(count).unwrap_or(i64::MAX)));
            Reply::Value(dict(vec![("count", count), (key, found)]))
        }
        Err(line) => Reply::Unhandled(line),
    }
}

fn token(value: &str) -> Option<&str> {
    Some(value).filter(|token| !token.is_empty())
}

/// `kd_status`: `svc.status()`.
pub fn status<K: Kd>(svc: &K) -> Reply {
    unguarded(svc.status(), |value| value)
}

/// `kd_login`.
pub async fn login<K: Kd>(svc: &K, body: &LoginRequest) -> Reply {
    let called = svc.request_code(&body.phone, token(&body.recaptcha_token));
    guarded(called.await, Reply::Value)
}

/// `kd_verify`.
pub async fn verify<K: Kd>(svc: &K, body: &VerifyRequest) -> Reply {
    let called = svc.verify(&body.phone, &body.code, token(&body.recaptcha_token));
    guarded(called.await, Reply::Value)
}

/// `kd_logout`: `{"success": True}`.
pub async fn logout<K: Kd>(svc: &K) -> Reply {
    let success = || Reply::Value(dict(vec![("success", PyValue::Bool(true))]));
    guarded(svc.logout().await, |()| success())
}

/// `kd_streets`.
pub async fn streets<K: Kd>(svc: &K, search: &str) -> Reply {
    guarded(svc.streets(search).await, |found| counted(found, "streets"))
}

/// `kd_aos`.
pub async fn aos<K: Kd>(svc: &K, street: &str, search: &str) -> Reply {
    guarded(svc.aos(street, search).await, |found| counted(found, "aos"))
}

/// `kd_subscriptions`.
pub async fn subscriptions<K: Kd>(svc: &K) -> Reply {
    guarded(svc.subscriptions().await, Reply::Value)
}

/// `kd_add_subscription`: the three fields `strip()`ped.
pub async fn add_subscription<K: Kd>(svc: &K, body: &SubscriptionCreate) -> Reply {
    let (ao, premise) = (py_text::strip(&body.ao), py_text::strip(&body.premise));
    let called = svc.add_subscription(ao, premise, py_text::strip(&body.label));
    guarded(called.await, Reply::Value)
}

/// `kd_notifications`.
pub async fn notifications<K: Kd>(
    svc: &K,
    address_id: &PyInt,
    body: &NotificationsUpdate,
) -> Reply {
    let called = svc.set_notifications(address_id, body.enabled, body.at_night);
    guarded(called.await, Reply::Value)
}

/// `kd_remove`.
pub async fn remove<K: Kd>(svc: &K, address_id: &PyInt) -> Reply {
    guarded(svc.remove_subscription(address_id).await, Reply::Value)
}

/// `kd_pushes`: `{"pushes": svc.pushes(since_id=, limit=)}`, outside `_api_errors`.
pub fn pushes<K: Kd>(svc: &K, since_id: i64, limit: i64) -> Reply {
    unguarded(svc.pushes(since_id, limit), |list| {
        dict(vec![("pushes", list)])
    })
}

/// The options of `json.dumps(event, ensure_ascii=False)`.
pub const EVENT: Dumps = Dumps {
    ensure_ascii: false,
    allow_nan: true,
    item_separator: ", ",
    key_separator: ": ",
};

/// `json.dumps(event, ensure_ascii=False)`, or the `"Class: message"` it raises.
pub fn event_json(event: &PyValue) -> Result<String, String> {
    dumps(event, &EVENT, ASYNC_LEVELS).map_err(|e| format!("{}: {}", e.class(), e.message()))
}

/// The body of `kd_stream`'s `StreamingResponse`: `events()` over `svc.subscribe()`, made when
/// the body starts, with `still_authorized(request)` after every wait; the server's drain ends
/// it as the original's swallowed cancel does (`except asyncio.CancelledError`, since Task C).
pub fn stream<K: Kd>(
    svc: Arc<K>,
    still_valid: impl FnMut() -> bool + Send + 'static,
    drain: Drain,
) -> impl Stream<Item = Result<Bytes, SseError>> + Send {
    sse::events(
        Flavor::Kd,
        move || svc.subscribe(),
        still_valid,
        event_json,
        drain,
    )
}

// ---------- the service of the core ----------

/// `svc.subscribe()` of a `KdService`; dropping it is `svc.unsubscribe(queue)`.
pub struct Queue<I: Io> {
    service: KdService<I>,
    subscriber: Subscriber,
}

impl<I: Io> Subscription for Queue<I> {
    type Event = PyValue;

    fn recv(&mut self) -> impl Future<Output = Option<PyValue>> + Send {
        self.subscriber.recv()
    }
}

impl<I: Io> Drop for Queue<I> {
    fn drop(&mut self) {
        self.service.unsubscribe(&self.subscriber);
    }
}

/// `_require_authorized()`, which runs before an address id reaches the client: `KdDisabled`,
/// `KdNotAuthorized`, else the id goes on (not ported past 64 bits).
fn past_64_bits<I: Io>(svc: &KdService<I>) -> Error {
    if !svc.settings().kd_enabled {
        return PyError::new("KdDisabled", kd::DISABLED).into();
    }
    match svc.authorized() {
        Ok(true) => Error::NotPorted,
        Ok(false) => PyError::new("KdNotAuthorized", kd::NOT_AUTHORIZED).into(),
        Err(e) => e.into(),
    }
}

fn small(id: &PyInt) -> Option<i64> {
    match id {
        PyInt::Small(id) => Some(*id),
        PyInt::Big(_) => None,
    }
}

impl<I: Io> Kd for KdService<I> {
    type Queue = Queue<I>;

    fn status(&self) -> Called<PyValue> {
        Ok(PyValue::Dict(KdService::status(self)?))
    }

    async fn request_code(&self, phone: &str, recaptcha_token: Option<&str>) -> Called<PyValue> {
        let token = recaptcha_token.unwrap_or("");
        Ok(KdService::request_code(self, phone, token).await?)
    }

    async fn verify(
        &self,
        phone: &str,
        code: &str,
        recaptcha_token: Option<&str>,
    ) -> Called<PyValue> {
        let token = recaptcha_token.unwrap_or("");
        Ok(PyValue::Dict(
            KdService::verify(self, phone, code, token).await?,
        ))
    }

    async fn logout(&self) -> Called<()> {
        Ok(KdService::logout(self).await?)
    }

    async fn streets(&self, search: &str) -> Called<PyValue> {
        Ok(KdService::streets(self, search).await?)
    }

    async fn aos(&self, street: &str, search: &str) -> Called<PyValue> {
        Ok(KdService::aos(self, street, search).await?)
    }

    async fn subscriptions(&self) -> Called<PyValue> {
        Ok(PyValue::Dict(KdService::subscriptions(self).await?))
    }

    async fn add_subscription(&self, ao: &str, premise: &str, label: &str) -> Called<PyValue> {
        let added = KdService::add_subscription(self, ao, premise, label).await?;
        Ok(PyValue::Dict(added))
    }

    async fn set_notifications(
        &self,
        address_id: &PyInt,
        enabled: bool,
        at_night: bool,
    ) -> Called<PyValue> {
        let Some(id) = small(address_id) else {
            return Err(past_64_bits(self));
        };
        Ok(KdService::set_notifications(self, id, enabled, at_night).await?)
    }

    async fn remove_subscription(&self, address_id: &PyInt) -> Called<PyValue> {
        let Some(id) = small(address_id) else {
            return Err(past_64_bits(self));
        };
        Ok(KdService::remove_subscription(self, id).await?)
    }

    fn pushes(&self, since_id: i64, limit: i64) -> Called<PyValue> {
        Ok(PyValue::List(KdService::pushes(self, since_id, limit)?))
    }

    fn subscribe(&self) -> Queue<I> {
        Queue {
            service: self.clone(),
            subscriber: KdService::subscribe(self),
        }
    }
}
