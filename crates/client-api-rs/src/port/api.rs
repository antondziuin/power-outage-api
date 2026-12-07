//! The Rust API of the Telegram client routes (`create_client_router`,
//! `create_client_admin_router`, app/client_api.py:127-336) and of the client MQTT routes
//! (`create_mqtt_router`, app/mqtt_api.py:9-41): the authentication every client route shares
//! (`authenticate_client` and its `_identity_limiter`), the router's dependencies (`identity`,
//! `session_identity`, `source_id`) and each endpoint, over client-db-rs's [`ClientStore`],
//! address-service-rs's [`AddressService`] and mqtt-push-rs's [`MqttService`], after FastAPI has
//! validated the request (rust/app's core mode does that with request-models and fastapi-compat,
//! routes plan slice R5).
//!
//! An endpoint gives the value the route returns (FastAPI writes it with `jsonable_encoder`;
//! no route has a `response_model`), an `HTTPException` it raises ([`Refusal::Http`], with its
//! headers; `client_errors` turns `KeyError`, `ClientDisabled`, `AddressLimitReached`,
//! `FetchError`/`AddressUnavailable` and any other `ValueError` into 404, 403, 409, 502 and 422),
//! or the exception line of an error the route does not catch ([`Refusal::Unhandled`], main.py's
//! 500). The limiters are [`Limiters`]: the module's `_identity_limiter` and the two routers' own
//! `limiter`s, on one monotonic clock.

use address_service_rs::port::api::{AddressService, Dict, Error, Health};
use address_state_view_rs::port::DictRow;
use address_state_view_rs::port::api::{ReferenceSettings, saved_address_state};
use client_db_rs::port::api::{ClientStore, Record, SESSION_TTL, UserQuery};
use indexmap::IndexMap;
use mqtt_push_rs::port::api::saved_dict;
use py_value::{PyInt, PyValue};
use request_models::client_api::{
    ClientSubscriptionCreate, ClientSubscriptionUpdate, ClientUserUpdate,
};
use request_security_rs::port::api::{Clock, TooManyRequests, WindowLimiter};
use rusqlite::types::Value as Cell;
use telegram_auth_rs::port::api::{
    TelegramAuthError, WORKER_THREAD_JSON_DEPTH, parse_bot_tokens, validate_init_data_within,
};

/// `client_errors`' 404 (a `KeyError`).
pub const NOT_FOUND: &str = "Запис не знайдено";
/// `client_errors`' 502 (`FetchError`, `AddressUnavailable`).
pub const UPSTREAM: &str = "Постачальник тимчасово не повертає графік цієї адреси";
/// The 422 of `source_id` and `subscribe` for a disabled or unsupported source.
pub const UNSUPPORTED: &str = "Адресні підписки цього постачальника не підтримуються";
/// `authenticate_client`'s 401.
pub const NO_IDENTITY: &str = "Потрібен персональний токен або сесія Telegram";
/// `session_identity`'s 403.
pub const SESSION_ONLY: &str = "Керування токеном доступне після входу через Telegram";
/// `streets` for a settlement the catalogue does not hold (a `ValueError`, 422).
pub const NO_SETTLEMENT: &str = "Оберіть населений пункт із каталогу";
const BOT_BLOCKED: &str = "Відстеження призупинено через блокування бота в Telegram. \
                           Останні дані збережено; відновити підписку можна вручну.";
const PAUSED: &str = "Відстеження призупинено користувачем або адміністратором";
/// `ValueError` subclasses the stores can raise that address-service-rs's class table does not
/// list (`except ValueError` takes them).
const MORE_VALUE_ERRORS: [&str; 2] = ["UnicodeEncodeError", "UnicodeError"];

/// What an endpoint or a dependency raises.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// `HTTPException(status, detail, headers=...)`.
    Http {
        status: u16,
        detail: String,
        headers: Vec<(String, String)>,
    },
    /// An exception the route does not catch: `Class: message`.
    Unhandled(String),
}

impl From<TooManyRequests> for Refusal {
    fn from(e: TooManyRequests) -> Refusal {
        Refusal::Http {
            status: TooManyRequests::STATUS,
            detail: e.detail().to_string(),
            headers: e.headers(),
        }
    }
}

/// What an endpoint gives back: the value FastAPI writes.
pub type Answer = Result<PyValue, Refusal>;

fn http(status: u16, detail: impl Into<String>) -> Refusal {
    Refusal::Http {
        status,
        detail: detail.into(),
        headers: Vec::new(),
    }
}

fn unhandled(e: impl Into<Error>) -> Refusal {
    let e = e.into();
    Refusal::Unhandled(format!("{}: {}", e.class, e.message))
}

/// `with client_errors():` around a call.
pub fn client_error(e: impl Into<Error>) -> Refusal {
    let e = e.into();
    match e.class {
        "ClientDisabled" => return http(403, e.message),
        "AddressLimitReached" => return http(409, e.message),
        _ => {}
    }
    if e.is("KeyError") {
        return http(404, NOT_FOUND);
    }
    if e.is("FetchError") || e.is("AddressUnavailable") {
        return http(502, UPSTREAM);
    }
    if e.is("ValueError") || MORE_VALUE_ERRORS.contains(&e.class) {
        return http(422, e.message);
    }
    unhandled(e)
}

fn s(text: &str) -> PyValue {
    PyValue::Str(text.to_string())
}

fn dict<const N: usize>(items: [(&str, PyValue); N]) -> Dict {
    items.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn ok() -> PyValue {
    PyValue::Dict(dict([("ok", PyValue::Bool(true))]))
}

/// `d[key]`, a `KeyError` when absent.
fn item<'a>(d: &'a Dict, key: &str) -> Result<&'a PyValue, Error> {
    d.get(key)
        .ok_or_else(|| Error::new("KeyError", py_text::repr(key)))
}

/// An `int` field of a row the stores return.
fn int_of(d: &Dict, key: &str) -> Result<i64, Error> {
    match item(d, key)? {
        PyValue::Int(PyInt::Small(n)) => Ok(*n),
        other => Err(Error::new(
            "TypeError",
            format!("an int was expected, not {}", other.type_name()),
        )),
    }
}

/// A `str` field of a row the stores return.
fn text_of<'a>(d: &'a Dict, key: &str) -> Result<&'a str, Error> {
    match item(d, key)? {
        PyValue::Str(text) => Ok(text),
        other => Err(Error::new(
            "TypeError",
            format!("a str was expected, not {}", other.type_name()),
        )),
    }
}

/// `user["id"]` of an account.
pub fn user_id(user: &Record) -> Result<i64, Refusal> {
    int_of(user, "id").map_err(unhandled)
}

/// The limiters of the client routes: the module's `_identity_limiter` (shared by the client
/// and MQTT routers through `authenticate_client`), `create_client_router`'s `limiter` and
/// `create_mqtt_router`'s `limiter` (keyed by the user id).
pub struct Limiters {
    pub identity: WindowLimiter<(String, String)>,
    pub router: WindowLimiter<(String, String)>,
    pub mqtt: WindowLimiter<i64>,
}

impl Limiters {
    /// `WindowLimiter()` three times, on `clock` (the original's `time.monotonic`).
    pub fn new(clock: Clock) -> Limiters {
        Limiters {
            identity: WindowLimiter::new(clock.clone()),
            router: WindowLimiter::new(clock.clone()),
            mqtt: WindowLimiter::new(clock),
        }
    }
}

fn key(kind: &str, value: impl ToString) -> (String, String) {
    (kind.to_string(), value.to_string())
}

/// What a request brings to the authentication: its `Authorization` field (`""` when absent,
/// latin-1 as Starlette reads it) and `client_key(request)`.
#[derive(Clone, Copy, Debug)]
pub struct Caller<'a> {
    pub authorization: &'a str,
    pub client: &'a str,
}

impl Caller<'_> {
    /// `bearer_token(request) or ""`.
    pub fn token(&self) -> String {
        admin_auth_rs::port::api::bearer_token(self.authorization).unwrap_or_default()
    }
}

/// `authenticate_client(request, store, session_only=...)`: the account of a live credential
/// (its last use written at most once a minute), counted per user (120 a minute); without one,
/// the 401, counted per client (30 a minute).
pub fn authenticate_client(
    store: &ClientStore,
    limiters: &Limiters,
    caller: Caller<'_>,
    session_only: bool,
) -> Result<Record, Refusal> {
    let user = store
        .authenticate(&caller.token(), session_only)
        .map_err(unhandled)?;
    let Some(user) = user else {
        limiters
            .identity
            .check(key("unauth", caller.client), 30, 60)?;
        return Err(Refusal::Http {
            status: 401,
            detail: NO_IDENTITY.to_string(),
            headers: vec![("WWW-Authenticate".to_string(), "Bearer".to_string())],
        });
    };
    let id = user_id(&user)?;
    limiters.identity.check(key("user", id), 120, 60)?;
    Ok(user)
}

/// The router's dependency `session_identity`: after `identity`, the 403 unless the bearer is
/// a Mini App session.
pub fn session_identity(store: &ClientStore, caller: Caller<'_>) -> Result<(), Refusal> {
    match store.authenticate(&caller.token(), true) {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(http(403, SESSION_ONLY)),
        Err(e) => Err(unhandled(e)),
    }
}

/// The router's dependency `source_id(source)`: the source's id, 404 for an unknown one, 422
/// for a disabled or unsupported one.
pub fn source_id(manager: &AddressService, source: &str) -> Result<String, Refusal> {
    let entry = manager.parent.source(source).map_err(client_error)?;
    if !entry.enabled || !manager.supported(&entry.id).map_err(client_error)? {
        return Err(http(422, UNSUPPORTED));
    }
    Ok(entry.id)
}

/// `upstream_budget(request, user)`: 20 provider-backed requests a minute per user, 60 per
/// client.
pub fn upstream_budget(limiters: &Limiters, user: i64, client: &str) -> Result<(), Refusal> {
    limiters.router.check(key("upstream-user", user), 20, 60)?;
    limiters.router.check(key("upstream-ip", client), 60, 60)?;
    Ok(())
}

/// `POST /api/client/auth/telegram` (`login`): 10 a minute per client, then the verified
/// Telegram user's account and a new session; `now` is `time.time()`. A `def` endpoint, so
/// FastAPI runs it in a worker thread, where the `user` JSON decodes at most
/// `WORKER_THREAD_JSON_DEPTH` containers (telegram-auth-rs tests/fixtures/depth.json).
pub fn login(
    store: &ClientStore,
    limiters: &Limiters,
    client: &str,
    init_data: &str,
    bot_token: &str,
    now: f64,
) -> Answer {
    limiters.router.check(key("login", client), 10, 60)?;
    let tokens = parse_bot_tokens([bot_token]);
    let verified =
        match validate_init_data_within(init_data, &tokens, now, WORKER_THREAD_JSON_DEPTH) {
            Ok(user) => user,
            Err(TelegramAuthError::NotConfigured) => {
                return Err(http(503, TelegramAuthError::NotConfigured.to_string()));
            }
            Err(e) => return Err(http(401, e.to_string())),
        };
    let user: Record = [
        ("id", PyValue::Int(PyInt::Small(verified.id))),
        ("first_name", s(&verified.first_name)),
        ("last_name", s(&verified.last_name)),
        ("username", s(&verified.username)),
        ("language_code", s(&verified.language_code)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    let (token, user) = store.login(&user).map_err(|e| match e.class {
        "ClientDisabled" => http(403, e.message),
        _ => unhandled(e),
    })?;
    Ok(PyValue::Dict(dict([
        ("session_token", s(&token)),
        ("expires_in", PyValue::Int(PyInt::Small(SESSION_TTL))),
        ("user", PyValue::Dict(user)),
    ])))
}

/// `GET /api/client/notifications` (`notifications`).
pub fn notifications(
    store: &ClientStore,
    user: i64,
    unread_only: bool,
    limit: i64,
    offset: i64,
) -> Answer {
    let page = store.notifications.list(user, unread_only, limit, offset);
    page.map(|p| p.to_py()).map_err(client_error)
}

/// `POST /api/client/notifications/{id}/ack` (`acknowledge_notification`).
pub fn acknowledge(store: &ClientStore, user: i64, notification_id: i64) -> Answer {
    let notice = store.notifications.acknowledge(user, notification_id);
    notice.map(PyValue::Dict).map_err(client_error)
}

/// `POST /api/client/token` (`token`): a new personal API token.
pub fn issue_token(store: &ClientStore, user: i64) -> Answer {
    let token = store.issue_token(user).map_err(client_error)?;
    Ok(PyValue::Dict(dict([("token", s(&token))])))
}

/// `DELETE /api/client/token` (`revoke`) and `DELETE /api/admin/users/{id}/token`.
pub fn revoke_token(store: &ClientStore, user: i64) -> Answer {
    store.revoke_token(user).map_err(client_error)?;
    Ok(ok())
}

/// `GET /api/client/sources` (`sources`): the enabled sources with address subscriptions.
pub fn sources(manager: &AddressService) -> Answer {
    let mut out = Vec::new();
    for entry in manager.parent.sources().values() {
        if entry.enabled && manager.supported(&entry.id).map_err(unhandled)? {
            out.push(PyValue::Dict(dict([
                ("id", s(&entry.id)),
                ("name", s(&entry.name)),
                ("provider", s(&entry.provider)),
                ("region", s(&entry.region)),
                ("supported", PyValue::Bool(true)),
            ])));
        }
    }
    Ok(PyValue::Dict(dict([("sources", PyValue::List(out))])))
}

/// `GET /api/client/address/settlements` (`settlements`), after `upstream_budget`.
pub fn settlements(manager: &AddressService, source: &str) -> Answer {
    let catalog = manager.catalog(source).map_err(client_error)?;
    let mut names: Vec<&String> = catalog.keys().filter(|name| !name.is_empty()).collect();
    names.sort();
    Ok(PyValue::Dict(dict([
        ("source_id", s(source)),
        (
            "settlements",
            PyValue::List(names.into_iter().map(|n| s(n)).collect()),
        ),
        ("required", PyValue::Bool(!catalog.contains_key(""))),
    ])))
}

/// `GET /api/client/address/streets` (`streets`), after `upstream_budget`: the settlement's
/// streets whose casefolded name holds the casefolded `q`, at most `limit`.
pub fn streets(
    manager: &AddressService,
    source: &str,
    settlement: &str,
    q: &str,
    limit: i64,
) -> Answer {
    let catalog = manager.catalog(source).map_err(client_error)?;
    let Some(names) = catalog.get(settlement) else {
        return Err(http(422, NO_SETTLEMENT));
    };
    let query = py_case::casefold(q);
    let found: Vec<PyValue> = names
        .iter()
        .filter(|name| py_case::casefold(name).contains(&query))
        .take(usize::try_from(limit).unwrap_or(0))
        .map(|name| s(name))
        .collect();
    let optional = names.len() == 1 && names[0].is_empty();
    Ok(PyValue::Dict(dict([
        ("source_id", s(source)),
        ("streets", PyValue::List(found)),
        ("street_optional", PyValue::Bool(optional)),
    ])))
}

/// `GET /api/client/address/buildings` (`buildings`), after `upstream_budget`: the service's
/// houses of the street (`refresh=False`).
pub async fn buildings(
    manager: &AddressService,
    source: &str,
    settlement: &str,
    street: &str,
) -> Answer {
    let answer = manager.buildings(source, settlement, street, false).await;
    let answer = answer.map_err(client_error)?;
    let mut out = dict([
        ("source_id", s(source)),
        (
            "buildings",
            item(&answer, "buildings").map_err(client_error)?.clone(),
        ),
        (
            "count",
            item(&answer, "count").map_err(client_error)?.clone(),
        ),
    ]);
    if let Some(unconfirmed) = answer.get("unconfirmed_buildings")
        && unconfirmed.truthy()
    {
        out.insert("unconfirmed_buildings".into(), unconfirmed.clone());
    }
    Ok(PyValue::Dict(out))
}

/// A dict row of the stores as `saved_address_state` reads it by name.
fn row_of(link: &Record) -> DictRow {
    let cell = |value: &PyValue| match value {
        PyValue::Null => Cell::Null,
        PyValue::Bool(b) => Cell::Integer(i64::from(*b)),
        PyValue::Int(PyInt::Small(n)) => Cell::Integer(*n),
        PyValue::Float(x) => Cell::Real(*x),
        PyValue::Str(text) => Cell::Text(text.clone()),
        other => Cell::Text(other.repr()),
    };
    DictRow(link.iter().map(|(k, v)| (k.clone(), cell(v))).collect())
}

/// `subscription_view(store, manager, user_id, link_id)`: a personal link with its saved state,
/// its freshness and polling health, its catalogue presence and whether it is monitored; no raw
/// street response, global label, supplier error or other owner.
pub fn subscription_view(
    store: &ClientStore,
    manager: &AddressService,
    user: i64,
    link_id: i64,
) -> Result<Dict, Error> {
    let link = store.subscription(user, link_id)?;
    let source = text_of(&link, "source_id")?;
    let physical = manager.store(source)?;
    let subscription = physical.subscription(int_of(&link, "address_subscription_id")?)?;
    let settings = manager.settings();
    let maximum = PyValue::Float(settings.integration_state_max_age_seconds);
    let reference = ReferenceSettings::from(&*settings);
    let row = row_of(&link);
    let now = manager.now();
    let (saved, _, _) = store
        .db
        .snapshot_read(|conn| saved_address_state(conn, &row, &maximum, &reference, now))?;
    let truthy = |d: &Dict, key: &str| item(d, key).map(PyValue::truthy);
    let active = truthy(&link, "enabled")?
        && truthy(&subscription, "enabled")?
        && !truthy(&subscription, "archived")?
        && manager.parent.source(source)?.enabled;
    let mut saved = saved_dict(&saved)?;
    let status = match saved.get("data_status") {
        Some(PyValue::Dict(status)) => status.clone(),
        _ => Dict::new(),
    };
    let last_error = match item(&subscription, "last_error")? {
        PyValue::Str(text) => Some(text.as_str()),
        _ => None,
    };
    let health = Health {
        last_error,
        enabled: active,
        archived: false,
        connection: None,
    };
    let (settlement, street) = (text_of(&link, "settlement")?, text_of(&link, "street")?);
    let health = manager.polling_health(source, settlement, street, &status, &health)?;
    if let Some(PyValue::Dict(status)) = saved.get_mut("data_status") {
        status.extend(health);
    }
    let blocked = !truthy(&link, "enabled")?
        && store
            .notifications
            .telegram_blocked_at(user)?
            .is_some_and(|at| at != PyValue::Null);
    let note = match (active, blocked) {
        (true, _) => "",
        (false, true) => BOT_BLOCKED,
        (false, false) => PAUSED,
    };
    let mut out = Dict::new();
    for name in [
        "id",
        "source_id",
        "settlement",
        "street",
        "building",
        "label",
        "enabled",
        "created_at",
        "updated_at",
    ] {
        out.insert(name.to_string(), item(&link, name)?.clone());
    }
    out.extend(saved);
    let presence = manager.catalog_presence(source, settlement, street)?;
    out.insert("catalog_presence".into(), PyValue::Dict(presence));
    out.insert("monitoring_active".into(), PyValue::Bool(active));
    out.insert("monitoring_note".into(), s(note));
    Ok(out)
}

fn view(store: &ClientStore, manager: &AddressService, user: i64, link_id: i64) -> Answer {
    let found = subscription_view(store, manager, user, link_id);
    found.map(PyValue::Dict).map_err(client_error)
}

/// `GET /api/client/subscriptions` (`subscriptions`).
pub fn subscriptions(store: &ClientStore, manager: &AddressService, user: i64) -> Answer {
    let links = store.subscriptions(user).map_err(client_error)?;
    let mut out = Vec::new();
    for link in &links {
        let id = int_of(link, "id").map_err(client_error)?;
        out.push(view(store, manager, user, id)?);
    }
    Ok(PyValue::Dict(dict([("subscriptions", PyValue::List(out))])))
}

/// `POST /api/client/subscriptions` (`subscribe`, 201), after `upstream_budget`: the address
/// checked with the provider, then linked to the user.
pub async fn subscribe(
    store: &ClientStore,
    manager: &AddressService,
    user: i64,
    body: &ClientSubscriptionCreate,
) -> Answer {
    let entry = manager.parent.source(&body.source).map_err(client_error)?;
    if !entry.enabled || !manager.supported(&entry.id).map_err(client_error)? {
        return Err(http(422, UNSUPPORTED));
    }
    let b = body;
    let link = manager
        .subscribe_client(
            store,
            user,
            &entry.id,
            &b.settlement,
            &b.street,
            &b.building,
            &b.label,
        )
        .await
        .map_err(client_error)?;
    let id = int_of(&link, "id").map_err(client_error)?;
    view(store, manager, user, id)
}

/// `GET /api/client/subscriptions/{id}` and `.../state` (`subscription`).
pub fn subscription(
    store: &ClientStore,
    manager: &AddressService,
    user: i64,
    link_id: i64,
) -> Answer {
    view(store, manager, user, link_id)
}

/// `PATCH /api/client/subscriptions/{id}` (`update`): `body.model_dump(exclude_unset=True)`.
pub fn update(
    store: &ClientStore,
    manager: &AddressService,
    user: i64,
    link_id: i64,
    body: &ClientSubscriptionUpdate,
) -> Answer {
    let mut changes = IndexMap::new();
    if body.fields_set.contains("label") {
        let label = body.label.clone().map_or(PyValue::Null, PyValue::Str);
        changes.insert("label".to_string(), label);
    }
    if body.fields_set.contains("enabled") {
        let enabled = body.enabled.map_or(PyValue::Null, PyValue::Bool);
        changes.insert("enabled".to_string(), enabled);
    }
    store
        .update_subscription(user, link_id, &changes)
        .map_err(client_error)?;
    view(store, manager, user, link_id)
}

/// `DELETE /api/client/subscriptions/{id}` (`delete`).
pub fn delete(store: &ClientStore, user: i64, link_id: i64) -> Answer {
    store
        .delete_subscription(user, link_id)
        .map_err(client_error)?;
    Ok(ok())
}

/// `GET /api/admin/users` (`users`): its errors are not caught. `offset` has no upper bound in
/// the route; past `MAX_SQL_INT` sqlite3 cannot bind it (`OverflowError`, after the count).
pub fn users(store: &ClientStore, query: &UserQuery<'_>, offset: &PyInt) -> Answer {
    let PyInt::Small(offset) = *offset else {
        let overflow = "OverflowError: Python int too large to convert to SQLite INTEGER";
        return Err(Refusal::Unhandled(overflow.to_string()));
    };
    let page = store.users(&UserQuery {
        offset,
        ..query.clone()
    });
    page.map(|p| p.to_py()).map_err(unhandled)
}

/// `PATCH /api/admin/users/{id}` (`update`): `body.model_dump(exclude_unset=True)`.
pub fn update_user(store: &ClientStore, user: i64, body: &ClientUserUpdate) -> Answer {
    let mut changes = IndexMap::new();
    if body.fields_set.contains("address_limit") {
        let limit = body
            .address_limit
            .map_or(PyValue::Null, |n| PyValue::Int(PyInt::Small(n)));
        changes.insert("address_limit".to_string(), limit);
    }
    if body.fields_set.contains("enabled") {
        let enabled = body.enabled.map_or(PyValue::Null, PyValue::Bool);
        changes.insert("enabled".to_string(), enabled);
    }
    let account = store.update_user(user, &changes).map_err(client_error)?;
    Ok(PyValue::Dict(account))
}

/// The routes of `create_mqtt_router` (app/mqtt_api.py), after `authenticate_client`.
pub mod mqtt {
    use super::{Answer, Limiters, Refusal, unhandled};
    use mqtt_push_rs::port::api::{MqttService, UNAVAILABLE};
    use py_value::PyError;

    /// `MQTTUnavailable` as the route raises it: 503 with its own headers.
    fn unavailable(e: PyError) -> Refusal {
        if e.class != UNAVAILABLE {
            return unhandled(e);
        }
        let headers = [
            ("Cache-Control", "private, no-store"),
            ("Retry-After", "10"),
        ];
        Refusal::Http {
            status: 503,
            detail: e.message,
            headers: headers.map(|(k, v)| (k.into(), v.into())).to_vec(),
        }
    }

    /// `GET /api/client/mqtt` (`info`).
    pub fn info(service: &MqttService, user: i64) -> Answer {
        let info = service.info(user).map_err(unhandled)?;
        info.to_py().map_err(unhandled)
    }

    /// `POST /api/client/mqtt/credentials` (`credentials`), after the session-only
    /// authentication: 5 a minute per user.
    pub async fn credentials(service: &MqttService, limiters: &Limiters, user: i64) -> Answer {
        limiters.mqtt.check(user, 5, 60)?;
        let made = service.credentials(user).await.map_err(unavailable)?;
        made.to_py().map_err(unhandled)
    }

    /// `DELETE /api/client/mqtt/credentials` (`revoke`): `Ok` is the route's 204.
    pub async fn revoke(
        service: &MqttService,
        limiters: &Limiters,
        user: i64,
    ) -> Result<(), Refusal> {
        limiters.mqtt.check(user, 5, 60)?;
        service.revoke(user).await.map_err(unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mqtt_push_rs::port::api::UNAVAILABLE;
    use py_value::PyError;

    #[test]
    fn client_errors_map_the_original_classes() {
        let refused = |class: &'static str| client_error(PyError::new(class, "m"));
        assert_eq!(refused("KeyError"), http(404, NOT_FOUND));
        assert_eq!(refused("ClientDisabled"), http(403, "m"));
        assert_eq!(refused("AddressLimitReached"), http(409, "m"));
        assert_eq!(refused("FetchError"), http(502, UPSTREAM));
        assert_eq!(refused("TemporaryAddressUnavailable"), http(502, UPSTREAM));
        assert_eq!(refused("CatalogMismatch"), http(422, "m"));
        assert_eq!(refused("UnicodeEncodeError"), http(422, "m"));
        assert_eq!(refused("ValueError"), http(422, "m"));
        assert_eq!(
            refused("OperationalError"),
            Refusal::Unhandled("OperationalError: m".into())
        );
        assert_eq!(
            refused(UNAVAILABLE),
            Refusal::Unhandled(format!("{UNAVAILABLE}: m"))
        );
    }
}
