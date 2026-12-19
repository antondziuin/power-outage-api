//! The Rust API of the address subscription routes (`create_address_router`,
//! app/address_api.py:110-294): the router's `source_id` dependency and each endpoint over the
//! address service (address-service-rs's [`AddressService`]: its catalogues, street cache,
//! subscription store and polls), after FastAPI has validated the request (rust/app's core mode
//! does that with request-models and fastapi-compat, routes plan slice R4).
//!
//! An endpoint gives the dict the route returns (written as FastAPI writes `dict[str, Any]`), an
//! `HTTPException` it raises ([`Refusal::Http`]; `_api_errors` turns the service's `KeyError`,
//! `FetchError`/`AddressUnavailable` and `ValueError`s into 404, 502, 409, 503 and 422), or the
//! exception line of an error the route does not catch ([`Refusal::Unhandled`], main.py's 500).
//! The freshness of a saved state is read at the service's wall clock ([`AddressService::now`]).

use address_service_rs::port::api::{AddressService, Dict, Error};
use address_state_view_rs::port::api::freshness_metadata;
use indexmap::IndexMap;
use py_value::{PyInt, PyValue};
use request_models::address_api::{SubscriptionCreate, SubscriptionUpdate};

/// The 404 of `_api_errors` (a `KeyError`: an unknown subscription of the source).
pub const NOT_FOUND: &str = "Адресу або підписку цього джерела не знайдено";
/// The 502 of `_api_errors`, before `str(exc)`.
pub const FETCH_FAILED: &str = "Не вдалося отримати дані адреси: ";
/// `_supported`'s 422.
pub const UNSUPPORTED: &str = "Адресні підписки для цього постачальника поки не підтримуються";
/// `streets` for a settlement the catalogue does not hold (a `ValueError`, 422).
pub const NO_SETTLEMENT: &str = "Оберіть населений пункт із переліку постачальника";
/// `street_response` without a cached response.
pub const NO_RESPONSE: &str = "Збереженої відповіді для цієї вулиці ще немає";
/// `saved_snapshot` without a snapshot.
pub const NOT_SAVED: &str = "Дані цієї адреси ще не збережено";

/// `ValueError` subclasses the service can raise that address-service-rs's class table does not
/// list (`except ValueError` takes them).
const MORE_VALUE_ERRORS: [&str; 2] = ["UnicodeEncodeError", "UnicodeError"];

/// What an endpoint raises.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// `HTTPException(status, detail)`.
    Http(u16, String),
    /// An exception the route does not catch: `Class: message`.
    Unhandled(String),
}

/// What an endpoint gives back: the dict FastAPI writes.
pub type Answer = Result<PyValue, Refusal>;

fn unhandled(e: Error) -> Refusal {
    Refusal::Unhandled(format!("{}: {}", e.class, e.message))
}

fn http(status: u16, detail: &str) -> Refusal {
    Refusal::Http(status, detail.to_string())
}

/// `with _api_errors():` around the service's call.
pub fn api_error(e: Error) -> Refusal {
    if e.is("KeyError") {
        return http(404, NOT_FOUND);
    }
    if e.is("FetchError") || e.is("AddressUnavailable") {
        return Refusal::Http(502, format!("{FETCH_FAILED}{}", e.message));
    }
    if e.is("ValueError") || MORE_VALUE_ERRORS.contains(&e.class) {
        let status = match e.class {
            "AddressPollingDisabled" => 409,
            "AddressPollQueueFull" => 503,
            _ => 422,
        };
        return Refusal::Http(status, e.message);
    }
    unhandled(e)
}

fn store_error(e: py_value::PyError) -> Refusal {
    api_error(e.into())
}

fn s(text: &str) -> PyValue {
    PyValue::Str(text.to_string())
}

fn int(value: i64) -> PyValue {
    PyValue::Int(PyInt::Small(value))
}

/// A Python `int` of any size from an `i128`.
fn wide(value: i128) -> PyValue {
    PyValue::Int(i64::try_from(value).map_or_else(|_| PyInt::Big(value.to_string()), PyInt::Small))
}

fn dict<const N: usize>(items: [(&str, PyValue); N]) -> Dict {
    items.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

static NONE: PyValue = PyValue::Null;

/// `d.get(key)`: `None` when absent.
fn get<'a>(d: &'a Dict, key: &str) -> &'a PyValue {
    d.get(key).unwrap_or(&NONE)
}

/// `d[key]`: `KeyError` when absent.
fn item<'a>(d: &'a Dict, key: &str) -> Result<&'a PyValue, Error> {
    d.get(key)
        .ok_or_else(|| Error::new("KeyError", py_text::repr(key)))
}

/// A value the original reads with `.get(...)` or `**`: a dict, else the `AttributeError` or
/// `TypeError` it raises.
fn mapping(value: &PyValue, method: bool) -> Result<&Dict, Error> {
    match value {
        PyValue::Dict(d) => Ok(d),
        other => Err(if method {
            Error::new(
                "AttributeError",
                format!("'{}' object has no attribute 'get'", other.type_name()),
            )
        } else {
            Error::new(
                "TypeError",
                format!("'{}' object is not a mapping", other.type_name()),
            )
        }),
    }
}

/// `d.get(key, d.get(other))`.
fn get_or<'a>(d: &'a Dict, key: &str, other: &str) -> &'a PyValue {
    d.get(key).unwrap_or_else(|| get(d, other))
}

/// The router's dependency `source_id(source)`: `manager.parent.source(source).id` (no or an
/// empty `source` is the default source); an unknown source is the 404 with its `repr`.
pub fn source_id(manager: &AddressService, source: Option<&str>) -> Result<String, Refusal> {
    match manager.parent.source(source.unwrap_or("")) {
        Ok(found) => Ok(found.id),
        Err(e) if e.is("KeyError") => {
            let shown = source.map_or_else(|| "None".to_string(), py_text::repr);
            Err(Refusal::Http(404, format!("Джерело {shown} не знайдено")))
        }
        Err(e) => Err(unhandled(e)),
    }
}

fn supported(manager: &AddressService, source: &str) -> Result<bool, Refusal> {
    manager.supported(source).map_err(unhandled)
}

/// `_supported(manager, source)`.
pub fn require_supported(manager: &AddressService, source: &str) -> Result<(), Refusal> {
    match supported(manager, source)? {
        true => Ok(()),
        false => Err(http(422, UNSUPPORTED)),
    }
}

/// `freshness_metadata(state, last_checked_at, is_stale=..., maximum_age=...)` at the service's
/// clock, with the settings' `integration_state_max_age_seconds`.
fn freshness(manager: &AddressService, state: &PyValue, checked: &PyValue, stale: bool) -> Dict {
    let checked = match checked {
        PyValue::Str(text) => Some(text.as_str()),
        _ => None,
    };
    let maximum = PyValue::Float(manager.settings().integration_state_max_age_seconds);
    let has_state = !matches!(state, PyValue::Null);
    let found = freshness_metadata(has_state, checked, stale, true, &maximum, manager.now());
    let status = dict([
        ("status", s(found.data_status.as_str())),
        ("message", s(found.data_status.message())),
    ]);
    dict([
        ("is_stale", PyValue::Bool(found.is_stale)),
        ("availability", s(found.replaced.unwrap_or("available"))),
        ("data_status", PyValue::Dict(status)),
    ])
}

/// `{**first, **then}` into `first` (`dict.update`).
fn update(first: &mut Dict, then: &Dict) {
    for (key, value) in then {
        first.insert(key.clone(), value.clone());
    }
}

/// `GET /api/v1/address/settlements` (`settlements`).
pub fn settlements(manager: &AddressService, source: &str) -> Answer {
    if !supported(manager, source)? {
        let reason = manager.unsupported_reason(source).map_err(unhandled)?;
        return Ok(PyValue::Dict(dict([
            ("source_id", s(source)),
            ("count", int(0)),
            ("settlements", PyValue::List(Vec::new())),
            ("required", PyValue::Bool(false)),
            ("supported", PyValue::Bool(false)),
            (
                "unsupported_reason",
                reason.map_or(PyValue::Null, PyValue::Str),
            ),
        ])));
    }
    let catalog = manager.catalog(source).map_err(api_error)?;
    let mut names: Vec<&String> = catalog.keys().filter(|name| !name.is_empty()).collect();
    names.sort();
    Ok(PyValue::Dict(dict([
        ("source_id", s(source)),
        ("count", int(names.len() as i64)),
        (
            "settlements",
            PyValue::List(names.into_iter().map(|n| s(n)).collect()),
        ),
        ("required", PyValue::Bool(!catalog.contains_key(""))),
        ("supported", PyValue::Bool(true)),
    ])))
}

/// `GET /api/v1/address/streets` (`streets`): the settlement's streets whose casefolded name
/// holds the casefolded `q`, at most `limit`.
pub fn streets(
    manager: &AddressService,
    source: &str,
    settlement: &str,
    q: &str,
    limit: i64,
) -> Answer {
    require_supported(manager, source)?;
    let catalog = manager.catalog(source).map_err(api_error)?;
    let Some(names) = catalog.get(settlement) else {
        return Err(http(422, NO_SETTLEMENT));
    };
    let optional = names.len() == 1 && names[0].is_empty();
    let query = py_case::casefold(q);
    let filtered: Vec<PyValue> = names
        .iter()
        .filter(|name| py_case::casefold(name).contains(&query))
        .take(usize::try_from(limit).unwrap_or(0))
        .map(|name| s(name))
        .collect();
    Ok(PyValue::Dict(dict([
        ("source_id", s(source)),
        ("settlement", s(settlement)),
        ("count", int(filtered.len() as i64)),
        ("streets", PyValue::List(filtered)),
        ("street_optional", PyValue::Bool(optional)),
    ])))
}

/// `GET /api/v1/address/buildings` (`buildings`): the service's houses of the street, from its
/// fresh cache or the provider.
pub async fn buildings(
    manager: &AddressService,
    source: &str,
    settlement: &str,
    street: &str,
    refresh: bool,
) -> Answer {
    require_supported(manager, source)?;
    let found = manager.buildings(source, settlement, street, refresh).await;
    found.map(PyValue::Dict).map_err(api_error)
}

/// `GET /api/v1/address/street-response` (`street_response`): the last cached response.
pub fn street_response(
    manager: &AddressService,
    source: &str,
    settlement: &str,
    street: &str,
) -> Answer {
    require_supported(manager, source)?;
    let store = manager.store(source).map_err(api_error)?;
    let record = store.latest_street_response(settlement, street);
    match record.map_err(store_error)? {
        Some(record) => Ok(PyValue::Dict(record)),
        None => Err(http(404, NO_RESPONSE)),
    }
}

/// `GET /api/v1/subscriptions` (`subscriptions`): each with its `last_checked` alias.
pub fn subscriptions(
    manager: &AddressService,
    source: &str,
    include_archived: bool,
    archived: bool,
) -> Answer {
    let store = manager.store(source).map_err(api_error)?;
    let items = store
        .subscriptions(include_archived || archived)
        .map_err(store_error)?;
    let supported = supported(manager, source)?;
    let paused = manager.paused_for(source) > 0.0;
    let items: Vec<PyValue> = items
        .into_iter()
        .map(|mut item| {
            AddressService::annotate_deferred(&mut item, paused);
            let checked = get(&item, "last_checked_at").clone();
            item.insert("last_checked".into(), checked);
            PyValue::Dict(item)
        })
        .collect();
    Ok(PyValue::Dict(dict([
        ("source_id", s(source)),
        ("count", int(items.len() as i64)),
        ("supported", PyValue::Bool(supported)),
        ("subscriptions", PyValue::List(items)),
    ])))
}

/// `POST /api/v1/subscriptions` (`subscribe`, 201).
pub async fn subscribe(
    manager: &AddressService,
    source: &str,
    body: &SubscriptionCreate,
) -> Answer {
    require_supported(manager, source)?;
    let b = body;
    let found = manager
        .subscribe(source, &b.settlement, &b.street, &b.building, &b.label)
        .await;
    found.map(PyValue::Dict).map_err(api_error)
}

/// `GET /api/v1/subscriptions/{id}` (`detail`): the service's detail with the freshness of its
/// snapshot merged under the service's own `data_status`.
pub fn detail(manager: &AddressService, source: &str, subscription_id: i64) -> Answer {
    require_supported(manager, source)?;
    detail_view(manager, source, subscription_id).map_err(api_error)
}

fn detail_view(manager: &AddressService, source: &str, id: i64) -> Result<PyValue, Error> {
    let mut result = manager.detail(source, id)?;
    let snapshot = get(&result, "snapshot");
    let state = match snapshot.truthy() {
        true => item(mapping(snapshot, false)?, "state")?.clone(),
        false => PyValue::Null,
    };
    let subscription = mapping(item(&result, "subscription")?, true)?;
    let checked = get_or(subscription, "last_checked_at", "last_checked");
    let stale = get(subscription, "last_error").truthy();
    let status = freshness(manager, &state, checked, stale);
    let mut merged = mapping(get(&status, "data_status"), false)?.clone();
    if let Some(own) = result.get("data_status") {
        update(&mut merged, mapping(own, false)?);
    }
    result.insert("data_status".into(), PyValue::Dict(merged));
    Ok(PyValue::Dict(result))
}

/// `saved_snapshot(manager, source, subscription_id)`: the metadata of the saved snapshot, the
/// subscription and the snapshot.
fn saved_snapshot(manager: &AddressService, source: &str, id: i64) -> Result<[Dict; 3], Refusal> {
    require_supported(manager, source)?;
    let detail = manager.detail(source, id).map_err(api_error)?;
    let found = (|| {
        let subscription = item(&detail, "subscription")?.clone();
        let snapshot = item(&detail, "snapshot")?.clone();
        Ok::<_, Error>((subscription, snapshot))
    })();
    let (subscription, snapshot) = found.map_err(api_error)?;
    if matches!(snapshot, PyValue::Null) {
        return Err(http(404, NOT_SAVED));
    }
    let shape = |e: Error| unhandled(e);
    let snap = mapping(&snapshot, true).map_err(shape)?.clone();
    let sub = mapping(&subscription, true).map_err(shape)?.clone();
    let stale = get(&snap, "is_stale").truthy() || get(&sub, "last_error").truthy();
    let mut metadata = dict([
        ("source_id", s(source)),
        ("subscription_id", int(id)),
        (
            "observed_at",
            get_or(&snap, "observed_at", "fetched_at").clone(),
        ),
        (
            "last_checked_at",
            get_or(&sub, "last_checked_at", "last_checked").clone(),
        ),
        ("is_stale", PyValue::Bool(stale)),
        ("last_error", get(&sub, "last_error").clone()),
    ]);
    let state = item(&snap, "state").map_err(shape)?;
    let fresh = freshness(manager, state, get(&metadata, "last_checked_at"), stale);
    update(&mut metadata, &fresh);
    if let Some(own) = detail.get("data_status") {
        let own = mapping(own, false).map_err(shape)?;
        if let Some(PyValue::Dict(status)) = metadata.get_mut("data_status") {
            update(status, own);
        }
    }
    Ok([metadata, sub, snap])
}

/// `GET /api/v1/subscriptions/{id}/state` (`state`): the saved state with its metadata, or the
/// reference schedule while no snapshot is saved.
pub fn state(manager: &AddressService, source: &str, subscription_id: i64) -> Answer {
    require_supported(manager, source)?;
    let result = manager.detail(source, subscription_id).map_err(api_error)?;
    let reference = get(&result, "schedule_fallback").clone();
    let snapshot = item(&result, "snapshot").map_err(unhandled)?;
    if matches!(snapshot, PyValue::Null) && !matches!(reference, PyValue::Null) {
        let subscription = mapping(item(&result, "subscription").map_err(unhandled)?, true);
        let checked = get(subscription.map_err(unhandled)?, "last_checked_at").clone();
        let pending = freshness(manager, &PyValue::Null, &PyValue::Null, false);
        let mut out = dict([
            ("source_id", s(source)),
            ("subscription_id", int(subscription_id)),
            ("state", PyValue::Null),
            ("last_checked_at", checked),
            ("schedule_fallback", reference),
        ]);
        update(&mut out, &pending);
        let own = result.get("data_status").cloned();
        let status = own.unwrap_or_else(|| get(&pending, "data_status").clone());
        out.insert("data_status".into(), status);
        return Ok(PyValue::Dict(out));
    }
    let [mut out, _, snapshot] = saved_snapshot(manager, source, subscription_id)?;
    out.insert("state".into(), get(&snapshot, "state").clone());
    if !matches!(reference, PyValue::Null) {
        out.insert("schedule_fallback".into(), reference);
    }
    Ok(PyValue::Dict(out))
}

/// `GET /api/v1/subscriptions/{id}/raw` (`raw`): the saved provider response with its metadata
/// and the house's own entry.
pub fn raw(manager: &AddressService, source: &str, subscription_id: i64) -> Answer {
    let [mut out, subscription, snapshot] = saved_snapshot(manager, source, subscription_id)?;
    let original = item(&snapshot, "raw").map_err(unhandled)?.clone();
    out.insert("raw".into(), original.clone());
    if let PyValue::Dict(original) = &original
        && let Some(PyValue::Dict(buildings)) = original.get("data")
    {
        let building = item(&subscription, "building").map_err(unhandled)?;
        if let PyValue::Str(building) = building
            && let Some(data) = buildings.get(building)
        {
            out.insert("building_data".into(), data.clone());
        }
    }
    Ok(PyValue::Dict(out))
}

/// `store.update_subscription(id, **changes)`, then `manager.detail(source, id)`.
fn changed(manager: &AddressService, source: &str, id: i64, changes: &Dict) -> Answer {
    require_supported(manager, source)?;
    let store = manager.store(source).map_err(api_error)?;
    store
        .update_subscription(id, changes)
        .map_err(store_error)?;
    let detail = manager.detail(source, id);
    detail.map(PyValue::Dict).map_err(api_error)
}

/// `PATCH /api/v1/subscriptions/{id}` (`update`): `body.model_dump(exclude_unset=True)`.
pub fn update_subscription(
    manager: &AddressService,
    source: &str,
    subscription_id: i64,
    body: &SubscriptionUpdate,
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
    changed(manager, source, subscription_id, &changes)
}

/// `DELETE /api/v1/subscriptions/{id}` (`archive`): disabled and archived, history kept.
pub fn archive(manager: &AddressService, source: &str, subscription_id: i64) -> Answer {
    let changes = dict([
        ("enabled", PyValue::Bool(false)),
        ("archived", PyValue::Bool(true)),
    ]);
    changed(manager, source, subscription_id, &changes)
}

/// `POST /api/v1/subscriptions/{id}/poll` (`refresh_subscription`): with `background`, the
/// queued check and 202; else the check itself (the provider is asked) and 200.
pub async fn poll(
    manager: &AddressService,
    source: &str,
    subscription_id: i64,
    background: bool,
) -> Result<(u16, PyValue), Refusal> {
    require_supported(manager, source)?;
    if background {
        let queued = manager.queue_subscription_poll(source, subscription_id);
        return queued.map(|d| (202, PyValue::Dict(d))).map_err(api_error);
    }
    let checked = manager.refresh_subscription(source, subscription_id).await;
    checked.map(|d| (200, PyValue::Dict(d))).map_err(api_error)
}

/// A page of `limit` rows read with `limit + 1`, as `history` and `snapshots` answer it.
fn page(source: &str, id: i64, rows: Vec<Dict>, name: &str, limit: i64, offset: i64) -> PyValue {
    let more = i128::try_from(rows.len()).unwrap_or(i128::MAX) > i128::from(limit);
    let rows: Vec<PyValue> = rows
        .into_iter()
        .take(usize::try_from(limit).unwrap_or(0))
        .map(PyValue::Dict)
        .collect();
    let next = match more {
        true => wide(i128::from(offset) + i128::from(limit)),
        false => PyValue::Null,
    };
    PyValue::Dict(dict([
        ("source_id", s(source)),
        ("subscription_id", int(id)),
        ("count", int(rows.len() as i64)),
        (name, PyValue::List(rows)),
        ("offset", int(offset)),
        ("next_offset", next),
    ]))
}

/// `GET /api/v1/subscriptions/{id}/history` (`history`): a page of the address's events.
pub fn history(
    manager: &AddressService,
    source: &str,
    subscription_id: i64,
    limit: i64,
    offset: i64,
) -> Answer {
    require_supported(manager, source)?;
    let store = manager.store(source).map_err(api_error)?;
    let rows = store.events(subscription_id, limit + 1, offset);
    let rows = rows.map_err(store_error)?;
    Ok(page(source, subscription_id, rows, "events", limit, offset))
}

/// `GET /api/v1/subscriptions/{id}/snapshots` (`snapshots`): a page of the saved snapshots.
pub fn snapshots(
    manager: &AddressService,
    source: &str,
    subscription_id: i64,
    limit: i64,
    offset: i64,
) -> Answer {
    require_supported(manager, source)?;
    let store = manager.store(source).map_err(api_error)?;
    let rows = store.address_snapshots(subscription_id, limit + 1, offset);
    let rows = rows.map_err(store_error)?;
    Ok(page(
        source,
        subscription_id,
        rows,
        "snapshots",
        limit,
        offset,
    ))
}
