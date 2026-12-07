//! The Rust API of the service integration routes: `create_integration_router` of
//! app/integration_api.py:159-477 (without the bot and bootstrap routers it includes, slice R7),
//! the v2 routes of app/grouped_integration_api.py ([`grouped`]) and the admin integration routes
//! of app/service_auth.py:319-369 ([`admin`]), over service-auth-rs's `ServiceAuth`,
//! address-service-rs's [`AddressService`] and integration-db-rs's `IntegrationStore`, after
//! FastAPI has validated the request and solved `identity` (`auth.require`, rust/app's core mode
//! does both with request-models and fastapi-compat, routes plan slice R6).
//!
//! An endpoint gives what the route returns ([`Written`]: a value FastAPI writes with
//! `jsonable_encoder` at the route's status, a `JSONResponse` the endpoint builds in its worker
//! thread, or a body it writes itself), an `HTTPException` it raises ([`Refusal::Http`]: the
//! detail may be a dict; `integration_errors` turns the store's exceptions into 404, 409, 410,
//! 400, 503, 403 and 422), or the exception line of an error the route does not catch
//! ([`Refusal::Unhandled`], main.py's 500).

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use address_service_rs::port::api::{AddressService, Dict, Error, is_a};
use address_state_view_rs::port::api::freshness_metadata;
use client_db_rs::port::api::ClientStore;
use db_rs::port::api::Database;
use fastapi_compat::json::{SYNC_LEVELS, render_within};
use indexmap::IndexMap;
use integration_db_rs::port::api::{AddressQuery, Interest, JournalError, ReferenceSettings};
use notifications_rs::port::api::{Env, NotificationStore, Record};
use py_value::{PyError, PyInt, PyValue};
use request_models::integration_api::WatchBatch;
use rusqlite::Connection;
use sources_rs::port::api::Source;
use subscription_import_rs::port::api::model::SubscriptionImport;
use subscription_import_rs::port::api::{ImportError, SubscriptionImporter};

pub mod admin;
pub mod grouped;
mod original;

/// `integration_errors`' 404 (a `KeyError`), and the routes' own for an unknown record.
pub const NOT_FOUND: &str = "Запис не знайдено";
/// `selected_sources`' 404 and `register_watches`' for a source the integration may not use.
pub const NO_SOURCE: &str = "Джерело не знайдено";
/// `telegram_user_status` for a Telegram user the store does not know.
pub const NO_USER: &str = "Користувача не знайдено";
/// `catalog_streets` for a settlement the catalogue does not hold.
pub const NO_SETTLEMENT: &str = "Населений пункт не знайдено";
/// `integration_errors`' 403 (a `PermissionError` of `authorize_mutation`).
pub const ACCESS_CHANGED: &str = "Доступ інтеграції змінено; повторіть авторизацію";
/// `integration_errors`' 422 (any other `ValueError`).
pub const BAD_PARAMETERS: &str = "Некоректні параметри інтеграції";
/// `ValueError` subclasses the stores can raise that address-service-rs's class table does not
/// list.
const MORE_VALUE_ERRORS: [&str; 5] = [
    "UnicodeEncodeError",
    "UnicodeError",
    "GroupedJournalRequired",
    "ImportConflict",
    "FeedCursorAhead",
];

/// What an endpoint raises.
#[derive(Clone, Debug, PartialEq)]
pub enum Refusal {
    /// `HTTPException(status, detail, headers=...)`; the detail is a str or a dict.
    Http {
        status: u16,
        detail: PyValue,
        headers: Vec<(String, String)>,
    },
    /// An exception the route does not catch: `Class: message`.
    Unhandled(String),
}

/// What an endpoint returns.
#[derive(Clone, Debug, PartialEq)]
pub enum Written {
    /// A value FastAPI writes (`jsonable_encoder`, then `JSONResponse`) at the route's status.
    Value(u16, PyValue),
    /// `JSONResponse(content)` built in the `def` endpoint (app/fast_json.py's `json_response`
    /// too): rendered with a worker thread's recursion budget (`SYNC_LEVELS`), a failure being
    /// main.py's 500.
    Json(PyValue),
    /// A body the endpoint wrote itself (`Response(body, media_type="application/json")`, or a
    /// `JSONResponse` rendered inside `integration_errors`).
    Raw(Vec<u8>),
}

/// What an endpoint gives back.
pub type Answer = Result<Written, Refusal>;

pub(crate) fn s(text: &str) -> PyValue {
    PyValue::Str(text.to_string())
}

pub(crate) fn int(value: i64) -> PyValue {
    PyValue::Int(PyInt::Small(value))
}

pub(crate) fn dict<const N: usize>(items: [(&str, PyValue); N]) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

pub(crate) fn http(status: u16, detail: &str) -> Refusal {
    Refusal::Http {
        status,
        detail: s(detail),
        headers: Vec::new(),
    }
}

pub(crate) fn unhandled(e: impl Into<Error>) -> Refusal {
    let e = e.into();
    Refusal::Unhandled(format!("{}: {}", e.class, e.message))
}

/// The dict details of `integration_errors`: class, status, code, message and recovery (none
/// when empty); `FeedPending` also has `Retry-After: 60`.
#[rustfmt::skip]
const CODED: [(&str, u16, &str, &str, &str); 5] = [
    ("CursorExpired", 410, "cursor_expired", "Історія після цього курсора вже недоступна",
     "Read a new /states/batch snapshot and continue /changes from its cursor"),
    ("FeedCursorAhead", 400, "invalid_cursor", "Позначка стрічки випереджає збережені стани",
     "Read /status and restart the feed from after=0, since=0 with a reset"),
    ("FeedPending", 503, "feed_pending", "Стрічка станів ще готується",
     "Retry after Retry-After seconds; /addresses and /states/batch remain available"),
    ("InvalidCursor", 400, "invalid_cursor", "Курсор випереджає збережені зміни", ""),
    ("WatchLimitReached", 409, "watch_limit_reached", "Перевищено ліміт вулиць інтеграції", ""),
];

/// A dict detail of code, message and recovery (none when empty), with `Retry-After: 60` when
/// `retry`.
fn coded(status: u16, code: &str, message: &str, recovery: &str, retry: bool) -> Refusal {
    let mut detail = Dict::from([("code".into(), s(code)), ("message".into(), s(message))]);
    if !recovery.is_empty() {
        detail.insert("recovery".into(), s(recovery));
    }
    let headers = match retry {
        true => vec![("Retry-After".to_string(), "60".to_string())],
        false => Vec::new(),
    };
    Refusal::Http {
        status,
        detail: PyValue::Dict(detail),
        headers,
    }
}

/// Whether `except ValueError` catches an exception of this class.
pub fn is_value_error(class: &str) -> bool {
    is_a(class, "ValueError") || MORE_VALUE_ERRORS.contains(&class)
}

/// `with integration_errors():` around a call of the stores (`GroupedJournalRequired` comes as
/// [`JournalError`], [`journal_error`]).
pub fn integration_error(e: impl Into<Error>) -> Refusal {
    let e = e.into();
    if let Some((_, status, code, message, recovery)) = CODED.iter().find(|c| c.0 == e.class) {
        return coded(*status, code, message, recovery, *status == 503);
    }
    match e.class {
        "KeyError" => http(404, NOT_FOUND),
        "PermissionError" => http(403, ACCESS_CHANGED),
        class if is_value_error(class) => http(422, BAD_PARAMETERS),
        _ => unhandled(e),
    }
}

/// `integration_errors` for `changes`: the 409 of `GroupedJournalRequired` with its sorted
/// sources, else [`integration_error`].
pub fn journal_error(e: JournalError) -> Refusal {
    match e {
        JournalError::GroupedJournalRequired(sources) => {
            let sources = PyValue::List(sources.iter().map(|x| s(x)).collect());
            Refusal::Http {
                status: 409,
                detail: dict([
                    ("code", s("grouped_journal_required")),
                    ("message", s("Журнал цих джерел використовує групові зміни")),
                    ("sources", sources),
                    (
                        "recovery",
                        s(
                            "Bootstrap /api/integrations/v2/changes and /api/integrations/v2/addresses",
                        ),
                    ),
                ]),
                headers: Vec::new(),
            }
        }
        JournalError::Py(e) => integration_error(e),
    }
}

/// `principal[key]`, a `KeyError` (the 500) when absent.
pub(crate) fn field<'a>(principal: &'a Record, key: &str) -> Result<&'a PyValue, Refusal> {
    principal
        .get(key)
        .ok_or_else(|| Refusal::Unhandled(format!("KeyError: {}", py_text::repr(key))))
}

/// `principal["id"]`, the integration's id.
pub(crate) fn client_id(principal: &Record) -> Result<String, Refusal> {
    match field(principal, "id")? {
        PyValue::Str(id) => Ok(id.clone()),
        other => Ok(other.py_str()),
    }
}

/// The items of `principal["allowed_sources"]` that can be a source id; an item that is not
/// hashable is the `TypeError` of `in` on a dict.
fn allowed(principal: &Record) -> Result<Vec<&str>, Refusal> {
    let PyValue::List(items) = field(principal, "allowed_sources")? else {
        let kind = field(principal, "allowed_sources")?.type_name();
        return Err(Refusal::Unhandled(format!(
            "TypeError: '{kind}' object is not iterable"
        )));
    };
    let mut out = Vec::new();
    for item in items {
        match item {
            PyValue::Str(id) => out.push(id.as_str()),
            PyValue::List(_) | PyValue::Dict(_) => {
                let kind = item.type_name();
                return Err(Refusal::Unhandled(format!(
                    "TypeError: unhashable type: '{kind}'"
                )));
            }
            _ => {}
        }
    }
    Ok(out)
}

/// `manager.supported(source_id)` of a source the parent holds.
fn supported(manager: &AddressService, source_id: &str) -> Result<bool, Refusal> {
    manager.supported(source_id).map_err(unhandled)
}

/// `permitted_sources(principal, manager)`: the integration's enabled DTEK sources the address
/// manager supports, sorted (duplicates kept, as `sorted` keeps them).
pub fn permitted_sources(
    principal: &Record,
    manager: &AddressService,
) -> Result<Vec<String>, Refusal> {
    let sources = manager.parent.sources();
    let mut out = Vec::new();
    for id in allowed(principal)? {
        let Some(source) = sources.get(id) else {
            continue;
        };
        if source.enabled && source.adapter == "dtek" && supported(manager, id)? {
            out.push(id.to_string());
        }
    }
    out.sort();
    Ok(out)
}

/// `selected_sources(principal, manager, source_id)`: one permitted source, or every one; a
/// disabled, unsupported or foreign source is the same 404.
pub fn selected_sources(
    principal: &Record,
    manager: &AddressService,
    source_id: Option<&str>,
) -> Result<Vec<String>, Refusal> {
    let sources = permitted_sources(principal, manager)?;
    match source_id {
        Some(id) if !sources.iter().any(|s| s == id) => Err(http(404, NO_SOURCE)),
        Some(id) => Ok(vec![id.to_string()]),
        None => Ok(sources),
    }
}

/// `GET /sources`: the permitted address sources and the integration's enabled OE schedule
/// sources, with their capabilities.
pub fn sources(principal: &Record, manager: &AddressService) -> Answer {
    let all = manager.parent.sources();
    let mut schedule = BTreeSet::new();
    for id in allowed(principal)? {
        let source = all.get(id);
        if source.is_some_and(|x| x.enabled && x.adapter == "oe_outage") {
            schedule.insert(id.to_string());
        }
    }
    let ids: BTreeSet<String> = permitted_sources(principal, manager)?
        .into_iter()
        .chain(schedule)
        .collect();
    // Every id is one of the parent's sources.
    let entries = ids.iter().filter_map(|id| all.get(id).map(entry)).collect();
    Ok(Written::Value(
        200,
        dict([("sources", PyValue::List(entries))]),
    ))
}

fn entry(source: &Source) -> PyValue {
    let addresses = source.adapter == "dtek";
    let granularity = if addresses { "street" } else { "region" };
    dict([
        ("id", s(&source.id)),
        ("name", s(&source.name)),
        ("provider", s(&source.provider)),
        ("region", s(&source.region)),
        (
            "capabilities",
            dict([
                ("street_watches", PyValue::Bool(addresses)),
                ("address_states", PyValue::Bool(addresses)),
                ("collection_granularity", s(granularity)),
                ("reads_use_cache", PyValue::Bool(true)),
            ]),
        ),
    ])
}

/// A catalogue as `_cached_catalog` reads it: settlement -> sorted street names.
pub type Catalog = IndexMap<String, Vec<String>>;

/// `_cached_catalog(manager, source_id)`: the source's stored catalogue and its revision (never
/// the provider); `503 catalog_pending` with `Retry-After: 60` without a usable one.
pub fn cached_catalog(
    manager: &AddressService,
    source_id: &str,
) -> Result<(Catalog, PyValue), Refusal> {
    let database = manager.parent.database(source_id).map_err(unhandled)?;
    let found = database.current_catalog().map_err(unhandled)?;
    if let Some((revision, saved)) = found {
        let names = |list: &[String]| {
            let set: BTreeSet<&String> = list.iter().collect();
            set.into_iter().cloned().collect::<Vec<String>>()
        };
        let mut catalog = Catalog::new();
        match &saved.address_catalog {
            Some(db_rs::port::api::AddressCatalog::Names(list)) => {
                catalog.insert(String::new(), names(list));
                return Ok((catalog, int(revision)));
            }
            Some(db_rs::port::api::AddressCatalog::Settlements(map)) => {
                for (city, streets) in map {
                    catalog.insert(city.clone(), names(streets));
                }
                return Ok((catalog, int(revision)));
            }
            None => {}
        }
        let region = manager.parent.source(source_id).map_err(unhandled)?.region;
        if region == "kyiv" {
            catalog.insert(String::new(), names(&saved.streets));
            return Ok((catalog, int(revision)));
        }
    }
    Err(coded(
        503,
        "catalog_pending",
        "Локальний довідник постачальника ще не отримано",
        "Retry after background source collection has populated the catalogue",
        true,
    ))
}

/// `_catalog_page(values, query, limit, offset)`: the distinct values holding `query` under
/// `casefold`, sorted, the page, their count and the next offset.
pub fn catalog_page(
    values: &[String],
    query: &str,
    limit: i64,
    offset: i64,
) -> (Vec<String>, i64, Option<i64>) {
    let query = py_case::casefold(query);
    let matches: BTreeSet<&String> = values
        .iter()
        .filter(|v| py_case::casefold(v).contains(&query))
        .collect();
    let total = matches.len() as i128;
    let (start, end) = (i128::from(offset), i128::from(offset) + i128::from(limit));
    let page = matches
        .into_iter()
        .skip(usize::try_from(start).unwrap_or(usize::MAX))
        .take(usize::try_from(end - start).unwrap_or(0))
        .cloned()
        .collect();
    let next = (end < total).then(|| i64::try_from(end).unwrap_or(i64::MAX));
    (page, i64::try_from(total).unwrap_or(i64::MAX), next)
}

fn names(list: Vec<String>) -> PyValue {
    PyValue::List(list.into_iter().map(PyValue::Str).collect())
}

fn next_offset(next: Option<i64>) -> PyValue {
    next.map_or(PyValue::Null, int)
}

/// `GET /catalog/settlements`.
pub fn catalog_settlements(
    principal: &Record,
    manager: &AddressService,
    source_id: &str,
    q: &str,
    limit: i64,
    offset: i64,
) -> Answer {
    selected_sources(principal, manager, Some(source_id))?;
    let (catalog, revision) = cached_catalog(manager, source_id)?;
    let settlements: Vec<String> = catalog.keys().filter(|n| !n.is_empty()).cloned().collect();
    let (page, total, next) = catalog_page(&settlements, q, limit, offset);
    Ok(Written::Value(
        200,
        dict([
            ("source_id", s(source_id)),
            ("settlements", names(page)),
            ("total", int(total)),
            ("next_offset", next_offset(next)),
            ("required", PyValue::Bool(!catalog.contains_key(""))),
            ("catalog_revision", revision),
            ("reads_use_cache", PyValue::Bool(true)),
        ]),
    ))
}

/// The query of `GET /catalog/streets`.
#[derive(Clone, Debug)]
pub struct StreetsQuery<'a> {
    pub source_id: &'a str,
    pub settlement: &'a str,
    pub q: &'a str,
    pub limit: i64,
    pub offset: i64,
}

/// `GET /catalog/streets`.
pub fn catalog_streets(
    principal: &Record,
    manager: &AddressService,
    query: &StreetsQuery<'_>,
) -> Answer {
    selected_sources(principal, manager, Some(query.source_id))?;
    let (catalog, revision) = cached_catalog(manager, query.source_id)?;
    let Some(streets) = catalog.get(query.settlement) else {
        return Err(http(404, NO_SETTLEMENT));
    };
    let (page, total, next) = catalog_page(streets, query.q, query.limit, query.offset);
    let optional = streets.len() == 1 && streets[0].is_empty();
    Ok(Written::Value(
        200,
        dict([
            ("source_id", s(query.source_id)),
            ("settlement", s(query.settlement)),
            ("streets", names(page)),
            ("total", int(total)),
            ("next_offset", next_offset(next)),
            ("street_optional", PyValue::Bool(optional)),
            ("catalog_revision", revision),
            ("reads_use_cache", PyValue::Bool(true)),
        ]),
    ))
}

/// The query of `GET /addresses`.
#[derive(Clone, Debug, Default)]
pub struct AddressesQuery<'a> {
    pub source_id: Option<&'a str>,
    pub settlement: Option<&'a str>,
    pub street: Option<&'a str>,
    pub include_retained: bool,
    pub limit: i64,
    pub offset: i64,
}

/// `GET /addresses`: identifiers of the stored houses only (`states:read` is a scope of its
/// own).
pub fn addresses(
    principal: &Record,
    manager: &AddressService,
    query: &AddressesQuery<'_>,
) -> Answer {
    let allowed = selected_sources(principal, manager, query.source_id)?;
    let found = manager.integration_store.addresses(
        &allowed,
        &AddressQuery {
            source_id: query.source_id,
            settlement: query.settlement,
            street: query.street,
            limit: query.limit,
            offset: query.offset,
            current_catalog_only: !query.include_retained,
            with_states: false,
        },
    );
    let page = found.map_err(integration_error)?;
    Ok(Written::Value(200, page.to_py()))
}

/// `freshness_metadata(item["state"], item["last_checked_at"], is_stale=item["is_stale"],
/// availability=item["availability"], maximum_age=...)` merged into `item` (`item.update`).
fn fresh(item: &mut Dict, maximum_age: f64, now: jiff::Timestamp) {
    let has_state = !matches!(item.get("state"), None | Some(PyValue::Null));
    let checked = match item.get("last_checked_at") {
        Some(PyValue::Str(at)) => Some(at.clone()),
        _ => None,
    };
    let is_stale = item.get("is_stale").is_some_and(PyValue::truthy);
    let available = matches!(item.get("availability"), Some(PyValue::Str(a)) if a == "available");
    let maximum_age = PyValue::Float(maximum_age);
    let found = freshness_metadata(
        has_state,
        checked.as_deref(),
        is_stale,
        available,
        &maximum_age,
        now,
    );
    item.insert("is_stale".into(), PyValue::Bool(found.is_stale));
    let availability = match found.replaced {
        Some(name) => s(name),
        None => item.get("availability").cloned().unwrap_or(PyValue::Null),
    };
    item.insert("availability".into(), availability);
    let status = found.data_status;
    let data_status = dict([
        ("status", s(status.as_str())),
        ("message", s(status.message())),
    ]);
    item.insert("data_status".into(), data_status);
}

fn text_of<'a>(item: &'a Dict, key: &str) -> Result<&'a str, Refusal> {
    match item.get(key) {
        Some(PyValue::Str(text)) => Ok(text),
        _ => Err(Refusal::Unhandled(format!(
            "KeyError: {}",
            py_text::repr(key)
        ))),
    }
}

fn presence(manager: &AddressService, item: &Dict) -> Result<PyValue, Refusal> {
    let (source, settlement, street) = (
        text_of(item, "source_id")?,
        text_of(item, "settlement")?,
        text_of(item, "street")?,
    );
    let found = manager.catalog_presence(source, settlement, street);
    found.map(PyValue::Dict).map_err(unhandled)
}

/// The house states of `address_ids` among the permitted sources (`integration_store.states`).
fn stored_states(
    principal: &Record,
    manager: &AddressService,
    address_ids: &[String],
) -> Result<(Vec<PyValue>, i64), Refusal> {
    let permitted = permitted_sources(principal, manager)?;
    let settings = manager.settings();
    let reference = ReferenceSettings::from(&*settings);
    let page = manager
        .integration_store
        .states(address_ids, &permitted, &reference)
        .map_err(integration_error)?;
    Ok((page.states, page.cursor))
}

fn not_a_dict() -> Refusal {
    Refusal::Unhandled("TypeError: a store row is not a dict".into())
}

/// `POST /states/batch`: up to 100 houses at one cursor, each with its catalogue presence and
/// freshness.
pub fn states(principal: &Record, manager: &AddressService, address_ids: &[String]) -> Answer {
    let (found, cursor) = stored_states(principal, manager, address_ids)?;
    let maximum_age = manager.settings().integration_state_max_age_seconds;
    let now = manager.now();
    let mut states = Vec::with_capacity(found.len());
    for item in found {
        let Ok(mut item) = item.into_dict() else {
            return Err(not_a_dict());
        };
        let presence = presence(manager, &item)?;
        item.insert("catalog_presence".into(), presence);
        fresh(&mut item, maximum_age, now);
        states.push(PyValue::Dict(item));
    }
    Ok(Written::Json(dict([
        ("states", PyValue::List(states)),
        ("cursor", int(cursor)),
    ])))
}

/// `GET /states/{address_id}`.
pub fn state(principal: &Record, manager: &AddressService, address_id: &str) -> Answer {
    let (found, cursor) = stored_states(principal, manager, &[address_id.to_string()])?;
    let Some(item) = found.into_iter().next() else {
        return Err(http(404, NOT_FOUND));
    };
    let Ok(mut out) = item.into_dict() else {
        return Err(not_a_dict());
    };
    out.insert("cursor".into(), int(cursor));
    let maximum_age = manager.settings().integration_state_max_age_seconds;
    fresh(&mut out, maximum_age, manager.now());
    let presence = presence(manager, &out)?;
    out.insert("catalog_presence".into(), presence);
    Ok(Written::Json(PyValue::Dict(out)))
}

/// The query of `GET /states/feed`.
#[derive(Clone, Debug)]
pub struct FeedQuery<'a> {
    pub order: &'a str,
    pub after: Option<i64>,
    pub since: Option<i64>,
    pub after_id: Option<&'a str>,
    pub limit: i64,
    pub source_id: Option<&'a str>,
}

/// `GET /states/feed`: the store's encoded feed page, spliced as it is.
pub fn state_feed(principal: &Record, manager: &AddressService, query: &FeedQuery<'_>) -> Answer {
    let allowed = selected_sources(principal, manager, query.source_id)?;
    let store = &manager.integration_store;
    let body = if query.order == "touch" {
        if query.after_id.is_some() {
            return Err(integration_error(PyError::new(
                "ValueError",
                "after_id belongs to the address order",
            )));
        }
        let (after, since) = (query.after.unwrap_or(0), query.since.unwrap_or(0));
        store.feed(after, &allowed, since, query.limit)
    } else {
        if query.after.is_some() || query.since.is_some() {
            return Err(integration_error(PyError::new(
                "ValueError",
                "after and since belong to the touch order",
            )));
        }
        store.feed_by_address(query.after_id.unwrap_or(""), &allowed, query.limit)
    };
    body.map(Written::Raw).map_err(integration_error)
}

/// The watch allowance of the principal (`principal["max_watches"]`) and the value as stored.
fn watch_allowance(principal: &Record) -> Result<(Option<i64>, PyValue), Refusal> {
    let value = field(principal, "max_watches")?.clone();
    let allowance = match &value {
        PyValue::Int(PyInt::Small(n)) => Some(*n),
        _ => None,
    };
    Ok((allowance, value))
}

/// `GET /watches`: the integration's own live watches on permitted sources.
pub fn watches(principal: &Record, manager: &AddressService) -> Answer {
    let allowed: BTreeSet<String> = permitted_sources(principal, manager)?.into_iter().collect();
    let rows = manager
        .integration_store
        .watches(&client_id(principal)?)
        .map_err(unhandled)?;
    let watches = rows
        .iter()
        .filter(|w| allowed.contains(&w.source_id))
        .map(|w| w.to_py())
        .collect();
    let (_, limit) = watch_allowance(principal)?;
    Ok(Written::Value(
        200,
        dict([("watches", PyValue::List(watches)), ("limit", limit)]),
    ))
}

/// `auth.authorize_mutation(conn, principal["id"], bearer_token(request) or "", scope)`.
fn authorize(conn: &Connection, client: &str, token: &str, scope: &str) -> Result<(), PyError> {
    service_auth_rs::port::api::authorize_mutation(conn, client, token, scope)
}

/// `POST /watches` (202): register background demand for streets, within the allowance, after
/// the identity is checked again inside the write transaction.
pub fn register_watches(
    principal: &Record,
    manager: &AddressService,
    token: &str,
    body: &WatchBatch,
) -> Answer {
    let allowed: BTreeSet<String> = permitted_sources(principal, manager)?.into_iter().collect();
    if body.watches.iter().any(|w| !allowed.contains(&w.source_id)) {
        return Err(http(404, NO_SOURCE));
    }
    let client = client_id(principal)?;
    let (allowance, limit) = watch_allowance(principal)?;
    let found = (|| {
        let allowance =
            allowance.ok_or_else(|| PyError::new("ValueError", "Invalid watch allowance"))?;
        let interests = body
            .watches
            .iter()
            .map(|w| Interest::checked(&w.source_id, &w.settlement, &w.street))
            .collect::<Result<Vec<_>, _>>()?;
        let check = |conn: &Connection| authorize(conn, &client, token, "watches:write");
        manager.integration_store.register_watches(
            &client,
            &interests,
            allowance,
            body.replace,
            body.ttl_seconds,
            Some(&check),
        )
    })();
    let rows = found.map_err(integration_error)?;
    let watches = rows
        .iter()
        .filter(|w| allowed.contains(&w.source_id))
        .map(|w| w.to_py())
        .collect();
    Ok(Written::Value(
        202,
        dict([
            ("watches", PyValue::List(watches)),
            ("limit", limit),
            ("collection", s("background")),
            ("reads_use_cache", PyValue::Bool(true)),
        ]),
    ))
}

/// `DELETE /watches/{watch_id}`.
pub fn delete_watch(principal: &Record, manager: &AddressService, watch_id: &str) -> Answer {
    let client = client_id(principal)?;
    let deleted = manager.integration_store.delete_watch(&client, watch_id);
    match deleted.map_err(integration_error)? {
        true => Ok(Written::Value(
            200,
            dict([("deleted", PyValue::Bool(true))]),
        )),
        false => Err(http(404, NOT_FOUND)),
    }
}

/// `GET /changes`: the legacy journal after a cursor, its `JSONResponse` rendered inside
/// `integration_errors` (an unencodable page is the 422, a `RecursionError` the 500).
pub fn changes(
    principal: &Record,
    manager: &AddressService,
    after: i64,
    limit: i64,
    source_id: Option<&str>,
) -> Answer {
    let allowed = selected_sources(principal, manager, source_id)?;
    let page = manager
        .integration_store
        .changes(after, &allowed, limit)
        .map_err(journal_error)?;
    match render_within(&page.to_py(), SYNC_LEVELS) {
        Ok(body) => Ok(Written::Raw(body)),
        Err(e) if e.class() == "ValueError" => Err(http(422, BAD_PARAMETERS)),
        Err(e) => Err(Refusal::Unhandled(format!(
            "{}: {}",
            e.class(),
            e.message()
        ))),
    }
}

/// `GET /status`: the store's status of the permitted sources and the projection's settings.
pub fn status(principal: &Record, manager: &AddressService) -> Answer {
    let permitted = permitted_sources(principal, manager)?;
    let found = manager
        .integration_store
        .status(&permitted)
        .map_err(unhandled)?;
    let Ok(mut out) = found.to_py().into_dict() else {
        return Err(not_a_dict());
    };
    let settings = manager.settings();
    out.insert(
        "backfill_pending".into(),
        PyValue::Bool(manager.backfill_pending()),
    );
    out.insert("reads_use_cache".into(), PyValue::Bool(true));
    out.insert("schema_version".into(), int(1));
    out.insert(
        "retention_days".into(),
        int(settings.integration_event_retention_days),
    );
    let max_age = PyValue::Float(settings.integration_state_max_age_seconds);
    out.insert("state_max_age_seconds".into(), max_age);
    Ok(Written::Value(200, PyValue::Dict(out)))
}

static NOTIFICATION_DBS: Mutex<Vec<Weak<Database>>> = Mutex::new(Vec::new());
static IMPORTER_DBS: Mutex<Vec<Weak<Database>>> = Mutex::new(Vec::new());

fn schema_ready(cache: &Mutex<Vec<Weak<Database>>>, db: &Arc<Database>) -> bool {
    let weak = Arc::downgrade(db);
    let mut seen = cache.lock().unwrap_or_else(PoisonError::into_inner);
    seen.retain(|entry| entry.strong_count() > 0);
    seen.iter().any(|entry| entry.ptr_eq(&weak))
}

fn mark_schema_ready(cache: &Mutex<Vec<Weak<Database>>>, db: &Arc<Database>) {
    let weak = Arc::downgrade(db);
    let mut seen = cache.lock().unwrap_or_else(PoisonError::into_inner);
    seen.retain(|entry| entry.strong_count() > 0);
    if !seen.iter().any(|entry| entry.ptr_eq(&weak)) {
        seen.push(weak);
    }
}

/// `POST /telegram/users/{telegram_id}/status`: a block of the bot reported by the bot service,
/// applied after the identity is checked again inside the write transaction.
pub fn telegram_user_status(
    principal: &Record,
    manager: &AddressService,
    env: Env,
    token: &str,
    telegram_id: i64,
    blocked: bool,
) -> Answer {
    let client = client_id(principal)?;
    let found = (|| {
        let db = Arc::clone(&manager.parent.db);
        let store = if schema_ready(&NOTIFICATION_DBS, &db) {
            NotificationStore { db, env }
        } else {
            let made = NotificationStore::with_env(Arc::clone(&db), env)?;
            mark_schema_ready(&NOTIFICATION_DBS, &db);
            made
        };
        let check = |conn: &Connection| authorize(conn, &client, token, "users:telegram-status");
        store.set_telegram_blocked(telegram_id, blocked, Some(&check))
    })();
    match found.map_err(integration_error)? {
        Some(report) => Ok(Written::Value(200, report.to_py())),
        None => Err(http(404, NO_USER)),
    }
}

/// `manager.parent.sources.get` and `manager.supported` for the importer.
struct Sources<'a>(&'a AddressService);

impl subscription_import_rs::port::api::Manager for Sources<'_> {
    fn source(&self, source_id: &str) -> Option<Source> {
        self.0.parent.source(source_id).ok()
    }

    fn supported(&self, source_id: &str) -> bool {
        self.0.supported(source_id).unwrap_or(false)
    }
}

/// `auth.authorize_mutation`, the static method.
struct Mutations;

impl subscription_import_rs::port::api::Authorize for Mutations {
    fn authorize_mutation(
        &self,
        conn: &Connection,
        client: &str,
        token: &str,
        scope: &str,
    ) -> Result<(), PyError> {
        authorize(conn, client, token, scope)
    }
}

/// `POST /telegram/users/{telegram_id}/subscriptions/import`: a preview or the import of the
/// bot's personal addresses; `ImportConflict` is the 409 with its report.
pub fn import_subscriptions(
    principal: &Record,
    manager: &AddressService,
    env: Env,
    token: &str,
    telegram_id: i64,
    body: &SubscriptionImport,
) -> Answer {
    let client = client_id(principal)?;
    let db = Arc::clone(&manager.parent.db);
    let importer = if schema_ready(&IMPORTER_DBS, &db) {
        let notifications = Arc::new(NotificationStore {
            db: Arc::clone(&db),
            env: env.clone(),
        });
        let store = ClientStore {
            db: Arc::clone(&db),
            env,
            notifications,
        };
        SubscriptionImporter {
            manager: Sources(manager),
            auth: Mutations,
            store,
            db,
        }
    } else {
        let made =
            SubscriptionImporter::with_env(Sources(manager), Mutations, Arc::clone(&db), env)
                .map_err(integration_error)?;
        mark_schema_ready(&IMPORTER_DBS, &db);
        made
    };
    match importer.run(&int(telegram_id), body, &client, token) {
        Ok(report) => Ok(Written::Value(200, report.to_py())),
        Err(ImportError::Conflict(report)) => Err(Refusal::Http {
            status: 409,
            detail: report.to_py(),
            headers: Vec::new(),
        }),
        Err(ImportError::Py(e)) => Err(integration_error(e)),
    }
}
