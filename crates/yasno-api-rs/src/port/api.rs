//! The YASNO router of app/yasno_api.py (`create_yasno_router`, :71-266; routes plan slice R9):
//! one function per endpoint over a [`Yasno`] service, `_api_errors` ([`api_errors`]), the browser
//! callback's `RedirectResponse` and the push stream (`yasno_stream`'s `events()`, [`stream`]) on
//! core-runtime's SSE helper.
//!
//! rust/app's core mode routes and validates the request (the router is mounted with
//! `dependencies=ADMIN`, which the admin gate has already decided), then calls these functions
//! with the state's `YasnoService`, which implements [`Yasno`].

use std::future::Future;
use std::sync::Arc;

use bytes::Bytes;
use core_runtime::sse::{self, Drain, Flavor, SseError, Subscription};
use fastapi_compat::json::{ASYNC_LEVELS, Dumps, dumps};
use futures_core::Stream;
use py_value::{PyError, PyInt, PyValue};
use request_models::yasno_api::{AddressCreate, NotificationsUpdate, OutageQuery};
use starlette_compat::headers::{NotLatin1, RawHeaders};
use yasno_service_rs::port::api::{self as ys, Failure, Host, Subscriber, YasnoService};

/// The start of `_api_errors`' 502 detail for any other exception.
pub const UNREACHABLE: &str = "Не вдалося зв'язатися з YASN\u{43e}: ";
/// The browser callback's redirect target: `request.scope.get("root_path", "") + "/yasno"`
/// (uvicorn sets no root path).
pub const AFTER_CALLBACK: &str = "/yasno";

/// Why a service call gave no value.
#[derive(Clone, Debug)]
pub enum Error {
    /// The exception the service raised.
    Raised(Failure),
    /// The call needs what the port cannot carry (an id past 64 bits with an authorized
    /// session): not ported.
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

/// What `create_yasno_router`'s endpoints call on `get_service()`.
pub trait Yasno: Send + Sync + 'static {
    /// A subscriber's queue of pushes; dropping it is `svc.unsubscribe(queue)`.
    type Queue: Subscription<Event = PyValue>;

    fn status(&self) -> Called<PyValue>;
    fn init_auth(&self, redirect_uri: Option<&str>)
    -> impl Future<Output = Called<PyValue>> + Send;
    /// `complete_auth(code, state, redirect_uri=...)`; `None` when the keyword is not passed
    /// (the browser callback).
    fn complete_auth(
        &self,
        code: &str,
        state: &str,
        redirect_uri: Option<Option<&str>>,
    ) -> impl Future<Output = Called<PyValue>> + Send;
    fn logout(&self) -> impl Future<Output = Called<()>> + Send;
    fn get_addresses(&self) -> impl Future<Output = Called<PyValue>> + Send;
    fn add_address(
        &self,
        ids: [i64; 5],
        label: &str,
    ) -> impl Future<Output = Called<PyValue>> + Send;
    fn remove_address(&self, address_id: &PyInt) -> impl Future<Output = Called<PyValue>> + Send;
    fn get_notification_settings(&self) -> impl Future<Output = Called<PyValue>> + Send;
    fn set_notification_settings(
        &self,
        enabled: bool,
        at_night: bool,
    ) -> impl Future<Output = Called<PyValue>> + Send;
    fn get_planned_outages(
        &self,
        address_id: &PyInt,
    ) -> impl Future<Output = Called<PyValue>> + Send;
    fn get_current_slots(&self) -> impl Future<Output = Called<PyValue>> + Send;
    fn get_probable_outages(
        &self,
        query: &OutageQuery,
    ) -> impl Future<Output = Called<PyValue>> + Send;
    fn get_regions(&self) -> impl Future<Output = Called<PyValue>> + Send;
    /// `search_cities`, `search_streets` or `search_houses` by the number of ids (2, 3, 4).
    fn search(&self, ids: &[i64], q: Option<&str>) -> impl Future<Output = Called<PyValue>> + Send;
    fn pushes(&self, since_id: i64, limit: i64, only_outages: bool) -> Called<PyValue>;
    fn subscribe(&self) -> Self::Queue;
}

/// What an endpoint gives back.
#[derive(Clone, Debug, PartialEq)]
pub enum Reply {
    /// The endpoint's return value.
    Value(PyValue),
    /// `HTTPException(status, detail)` of `_api_errors`.
    Http(u16, String),
    /// The browser callback's `RedirectResponse` (303).
    Redirect,
    /// An exception the route lets through, `"Class: message"`: main.py's 500.
    Unhandled(String),
    /// Not ported ([`Error::NotPorted`]).
    NotPorted,
}

/// Python classes `except ValueError` takes among those the service can raise.
pub fn is_value_error(class: &str) -> bool {
    let classes = "ValueError UnicodeError UnicodeDecodeError UnicodeEncodeError \
                   UnicodeTranslateError JSONDecodeError";
    classes.split_whitespace().any(|c| c == class)
}

/// `_api_errors()` around a service call that raised `failure`.
pub fn api_errors(failure: &Failure) -> Reply {
    let (class, message) = match failure {
        Failure::Yasno(e) if e.auth => return Reply::Http(401, e.message.clone()),
        Failure::Yasno(e) => {
            let status = if e.status == 404 { 404 } else { 502 };
            return Reply::Http(status, e.message.clone());
        }
        Failure::Py(e) => (e.class, e.message.as_str()),
        Failure::Http(e) => (e.class.as_str(), e.message.as_str()),
    };
    match class {
        "YasnoNotAuthorized" => Reply::Http(401, message.to_string()),
        "YasnoDisabled" => Reply::Http(422, message.to_string()),
        class if is_value_error(class) => Reply::Http(422, message.to_string()),
        _ => Reply::Http(502, format!("{UNREACHABLE}{message}")),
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

fn value(called: Called<PyValue>) -> Reply {
    guarded(called, Reply::Value)
}

/// `yasno_status`.
pub fn status<Y: Yasno>(svc: &Y) -> Reply {
    value(svc.status())
}

/// `yasno_auth_init`.
pub async fn auth_init<Y: Yasno>(svc: &Y, redirect_uri: Option<&str>) -> Reply {
    value(svc.init_auth(redirect_uri).await)
}

/// `yasno_auth_callback` (`POST`).
pub async fn auth_callback<Y: Yasno>(
    svc: &Y,
    code: &str,
    state: &str,
    redirect_uri: Option<&str>,
) -> Reply {
    value(svc.complete_auth(code, state, Some(redirect_uri)).await)
}

/// `yasno_browser_callback` (`GET`): `complete_auth(code, state)`, then the redirect.
pub async fn browser_callback<Y: Yasno>(svc: &Y, code: &str, state: &str) -> Reply {
    guarded(svc.complete_auth(code, state, None).await, |_| {
        Reply::Redirect
    })
}

/// The head of the browser callback's `RedirectResponse(root_path + "/yasno", 303, headers=...)`.
pub fn redirect_head() -> Result<RawHeaders, NotLatin1> {
    let headers = [
        ("Cache-Control", "no-store"),
        ("Referrer-Policy", "no-referrer"),
    ];
    let mut head = starlette_compat::response::init_headers(303, &headers, Some(0), None)?;
    // `quote(str(url), safe=":/%#?=@[]!$&'()*+,;")` of "/yasno".
    head.push_raw(b"location".to_vec(), AFTER_CALLBACK.as_bytes().to_vec());
    Ok(head)
}

/// `yasno_logout`: `{"success": True}`.
pub async fn logout<Y: Yasno>(svc: &Y) -> Reply {
    let success = [("success".to_string(), PyValue::Bool(true))];
    guarded(svc.logout().await, |()| {
        Reply::Value(PyValue::Dict(success.into_iter().collect()))
    })
}

/// `yasno_addresses`.
pub async fn addresses<Y: Yasno>(svc: &Y) -> Reply {
    value(svc.get_addresses().await)
}

/// `yasno_add_address`.
pub async fn add_address<Y: Yasno>(svc: &Y, body: &AddressCreate) -> Reply {
    let ids = [
        body.region_id,
        body.dso_id,
        body.city_id,
        body.street_id,
        body.house_id,
    ];
    value(svc.add_address(ids, &body.label).await)
}

/// `yasno_remove_address`.
pub async fn remove_address<Y: Yasno>(svc: &Y, address_id: &PyInt) -> Reply {
    value(svc.remove_address(address_id).await)
}

/// `yasno_notification_settings`.
pub async fn notification_settings<Y: Yasno>(svc: &Y) -> Reply {
    value(svc.get_notification_settings().await)
}

/// `yasno_notifications`.
pub async fn notifications<Y: Yasno>(svc: &Y, body: &NotificationsUpdate) -> Reply {
    value(
        svc.set_notification_settings(body.enabled, body.at_night)
            .await,
    )
}

/// `yasno_planned_outages`.
pub async fn planned_outages<Y: Yasno>(svc: &Y, address_id: &PyInt) -> Reply {
    value(svc.get_planned_outages(address_id).await)
}

/// `yasno_current_slots`.
pub async fn current_slots<Y: Yasno>(svc: &Y) -> Reply {
    value(svc.get_current_slots().await)
}

/// `yasno_outages`.
pub async fn outages<Y: Yasno>(svc: &Y, query: &OutageQuery) -> Reply {
    value(svc.get_probable_outages(query).await)
}

/// `yasno_regions`.
pub async fn regions<Y: Yasno>(svc: &Y) -> Reply {
    value(svc.get_regions().await)
}

/// `yasno_cities` (two ids), `yasno_streets` (three) and `yasno_houses` (four).
pub async fn search<Y: Yasno>(svc: &Y, ids: &[i64], q: Option<&str>) -> Reply {
    value(svc.search(ids, q).await)
}

/// `yasno_pushes`: `{"pushes": svc.pushes(...)}`, outside `_api_errors`.
pub fn pushes<Y: Yasno>(svc: &Y, since_id: i64, limit: i64, only_outages: bool) -> Reply {
    match svc.pushes(since_id, limit, only_outages) {
        Ok(list) => Reply::Value(PyValue::Dict(
            [("pushes".to_string(), list)].into_iter().collect(),
        )),
        Err(Error::Raised(failure)) => Reply::Unhandled(failure.to_text()),
        Err(Error::NotPorted) => Reply::NotPorted,
    }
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

/// The body of `yasno_stream`'s `StreamingResponse`: `events()` over `svc.subscribe()`, made
/// when the body starts, with `still_authorized(request)` after every wait; the server's drain
/// ends it as the original's swallowed cancel does.
pub fn stream<Y: Yasno>(
    svc: Arc<Y>,
    still_valid: impl FnMut() -> bool + Send + 'static,
    drain: Drain,
) -> impl Stream<Item = Result<Bytes, SseError>> + Send {
    sse::events(
        Flavor::Yasno,
        move || svc.subscribe(),
        still_valid,
        event_json,
        drain,
    )
}

// ---------- the service of the core ----------

/// `svc.subscribe()` of a `YasnoService`; dropping it is `svc.unsubscribe(queue)`.
pub struct Queue<H: Host> {
    service: YasnoService<H>,
    subscriber: Subscriber,
}

impl<H: Host> Subscription for Queue<H> {
    type Event = PyValue;

    fn recv(&mut self) -> impl Future<Output = Option<PyValue>> + Send {
        self.subscriber.recv()
    }
}

impl<H: Host> Drop for Queue<H> {
    fn drop(&mut self) {
        self.service.unsubscribe(&self.subscriber);
    }
}

/// `_require_authorized()`, which runs before an id reaches the client: `YasnoDisabled`,
/// `YasnoNotAuthorized`, else the id goes on (not ported past 64 bits).
fn past_64_bits<H: Host>(svc: &YasnoService<H>) -> Error {
    if !svc.settings().yasno_enabled {
        return PyError::new("YasnoDisabled", ys::DISABLED).into();
    }
    match svc.authorized() {
        Ok(true) => Error::NotPorted,
        Ok(false) => PyError::new("YasnoNotAuthorized", ys::NOT_AUTHORIZED).into(),
        Err(e) => e.into(),
    }
}

fn small(id: &PyInt) -> Option<i64> {
    match id {
        PyInt::Small(id) => Some(*id),
        PyInt::Big(_) => None,
    }
}

fn dict(called: Result<indexmap::IndexMap<String, PyValue>, Failure>) -> Called<PyValue> {
    Ok(PyValue::Dict(called?))
}

impl<H: Host> Yasno for YasnoService<H> {
    type Queue = Queue<H>;

    fn status(&self) -> Called<PyValue> {
        Ok(PyValue::Dict(YasnoService::status(self)?))
    }

    async fn init_auth(&self, redirect_uri: Option<&str>) -> Called<PyValue> {
        Ok(YasnoService::init_auth(self, redirect_uri).await?)
    }

    async fn complete_auth(
        &self,
        code: &str,
        state: &str,
        redirect_uri: Option<Option<&str>>,
    ) -> Called<PyValue> {
        let redirect_uri = redirect_uri.flatten();
        dict(YasnoService::complete_auth(self, code, state, redirect_uri).await)
    }

    async fn logout(&self) -> Called<()> {
        Ok(YasnoService::logout(self).await?)
    }

    async fn get_addresses(&self) -> Called<PyValue> {
        dict(YasnoService::get_addresses(self).await)
    }

    async fn add_address(&self, ids: [i64; 5], label: &str) -> Called<PyValue> {
        dict(YasnoService::add_address(self, ids, label).await)
    }

    async fn remove_address(&self, address_id: &PyInt) -> Called<PyValue> {
        let Some(id) = small(address_id) else {
            return Err(past_64_bits(self));
        };
        dict(YasnoService::remove_address(self, id).await)
    }

    async fn get_notification_settings(&self) -> Called<PyValue> {
        dict(YasnoService::get_notification_settings(self).await)
    }

    async fn set_notification_settings(&self, enabled: bool, at_night: bool) -> Called<PyValue> {
        dict(YasnoService::set_notification_settings(self, enabled, at_night).await)
    }

    async fn get_planned_outages(&self, address_id: &PyInt) -> Called<PyValue> {
        let Some(id) = small(address_id) else {
            return Err(past_64_bits(self));
        };
        Ok(YasnoService::get_planned_outages(self, id).await?)
    }

    async fn get_current_slots(&self) -> Called<PyValue> {
        Ok(YasnoService::get_current_slots(self).await?)
    }

    async fn get_probable_outages(&self, query: &OutageQuery) -> Called<PyValue> {
        outages_with(self, query).await
    }

    async fn get_regions(&self) -> Called<PyValue> {
        dict(YasnoService::get_regions(self).await)
    }

    async fn search(&self, ids: &[i64], q: Option<&str>) -> Called<PyValue> {
        match *ids {
            [a, b] => dict(YasnoService::search_cities(self, [a, b], q).await),
            [a, b, c] => dict(YasnoService::search_streets(self, [a, b, c], q).await),
            [a, b, c, d] => dict(YasnoService::search_houses(self, [a, b, c, d], q).await),
            _ => Err(PyError::new("TypeError", "search takes 2 to 4 ids").into()),
        }
    }

    fn pushes(&self, since_id: i64, limit: i64, only_outages: bool) -> Called<PyValue> {
        let found = YasnoService::pushes(self, since_id, limit, only_outages)?;
        Ok(PyValue::List(found))
    }

    fn subscribe(&self) -> Queue<H> {
        Queue {
            service: self.clone(),
            subscriber: YasnoService::subscribe(self),
        }
    }
}

/// [`Yasno::get_probable_outages`] when `region_id` or `dso_id` is `None` or past 64 bits.
async fn outages_with<H: Host>(svc: &YasnoService<H>, query: &OutageQuery) -> Called<PyValue> {
    let id = |given: &Option<PyInt>| given.as_ref().map(small);
    let (region, dso) = (id(&query.region_id), id(&query.dso_id));
    if matches!(region, Some(None)) || matches!(dso, Some(None)) {
        return Err(past_64_bits(svc));
    }
    let (group, subgroup) = (query.group.as_deref(), query.subgroup.as_deref());
    let (region, dso) = (region.flatten(), dso.flatten());
    Ok(YasnoService::get_probable_outages(svc, region, dso, group, subgroup).await?)
}
