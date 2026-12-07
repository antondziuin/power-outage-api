//! The address subscription routes of app/address_api.py (`create_address_router`,
//! app/address_api.py:110-294; routes plan slice R4), mounted at main.py behind the admin gate
//! (`dependencies=ADMIN`), over the core's address service (the state's source service's
//! `addresses`: its catalogues, street cache, subscription store, polls and provider breaker).
//!
//! What FastAPI does around each endpoint is done here, in its order: the body of `subscribe`
//! and `update` is read and parsed first (a body `json.loads` cannot read is the 400; its
//! `json_invalid` is main.py's 422); then the router's dependency `source_id` (the last `source`
//! of the query; an unknown source is its 404, before any parameter is validated); then the path
//! and query parameters and the body model (`SubscriptionCreate`, `SubscriptionUpdate`), every
//! error in main.py's 422 with its `type` and `loc`; then the endpoint, address-api-rs's port.
//! Its result is written as FastAPI writes `dict[str, Any]` (201 for `subscribe`, 202 for a
//! queued poll), an `HTTPException` by FastAPI's handler, and an exception it does not catch is
//! main.py's 500. The sync endpoints run on the core's tracked blocking pool, as FastAPI runs
//! them in its thread pool.
//!
//! A provider lookup (`subscribe`, `buildings` without a fresh cache or with `refresh`, a direct
//! `poll`, the worker of a queued one) goes through the address clients, which net-guard refuses
//! under `POWER_OUTBOUND=loopback` (the provider path is proved in V1).

use std::sync::Arc;

use address_api_rs::port::api::{self as address, Refusal};
use axum::extract::Request;
use axum::response::Response;
use fastapi_compat::body::{ParseError, Payload, body_value, model_input, parse, undecodable};
use fastapi_compat::errors::validation_answer;
use fastapi_compat::query::{Bounds, Default as Absent, Field, Kind, Value, extract};
use fastapi_compat::serialize::{DICT_ANY, ResponseModel, endpoint_response};
use fastapi_compat::{BodyParam, HttpException, Resolution, RouteClass, Router};
use py_value::PyValue;
use request_models::address_api::{SubscriptionCreate, SubscriptionUpdate};
use request_models::{ErrorDetail, Loc, Model};
use starlette_compat::RawHeaders;
use starlette_compat::headers::from_latin1;

use super::front::CoreScope;
use super::residue::internal;
use super::state::Service;
use super::surrogate::{Marks, Reread};
use crate::edge;

/// An endpoint of the router, by its route in the original's table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressApi {
    Settlements,
    Streets,
    Buildings,
    StreetResponse,
    Subscriptions,
    Subscribe,
    Detail,
    State,
    Raw,
    Update,
    Archive,
    Poll,
    History,
    Snapshots,
}

const SUBSCRIPTION: &str = "/api/v1/subscriptions/{subscription_id}";

impl AddressApi {
    /// The route of `fastapi_compat::table::ROUTES` by its endpoint and path template.
    pub fn of(name: &str, path: &str) -> Option<AddressApi> {
        Some(match (name, path) {
            ("settlements", "/api/v1/address/settlements") => AddressApi::Settlements,
            ("streets", "/api/v1/address/streets") => AddressApi::Streets,
            ("buildings", "/api/v1/address/buildings") => AddressApi::Buildings,
            ("street_response", "/api/v1/address/street-response") => AddressApi::StreetResponse,
            ("subscriptions", "/api/v1/subscriptions") => AddressApi::Subscriptions,
            ("subscribe", "/api/v1/subscriptions") => AddressApi::Subscribe,
            ("detail", SUBSCRIPTION) => AddressApi::Detail,
            ("update", SUBSCRIPTION) => AddressApi::Update,
            ("archive", SUBSCRIPTION) => AddressApi::Archive,
            (name, path) => match (name, path.strip_prefix(SUBSCRIPTION)?) {
                ("state", "/state") => AddressApi::State,
                ("raw", "/raw") => AddressApi::Raw,
                ("refresh_subscription", "/poll") => AddressApi::Poll,
                ("history", "/history") => AddressApi::History,
                ("snapshots", "/snapshots") => AddressApi::Snapshots,
                _ => return None,
            },
        })
    }

    /// The body parameter (FastAPI reads the body of these routes only).
    fn body(self) -> BodyParam {
        match self {
            AddressApi::Subscribe | AddressApi::Update => BodyParam::Required,
            _ => BodyParam::None,
        }
    }

    /// The path parameters, then the query parameters, in the endpoint's order.
    fn fields(self) -> (&'static [Field], &'static [Field]) {
        use AddressApi as A;
        match self {
            A::Settlements | A::Subscribe => (&[], &[]),
            A::Streets => (&[], &[SETTLEMENT, Q, STREETS_LIMIT]),
            A::Buildings => (&[], &[SETTLEMENT, STREET, REFRESH]),
            A::StreetResponse => (&[], &[SETTLEMENT, STREET]),
            A::Subscriptions => (&[], &[INCLUDE_ARCHIVED, ARCHIVED]),
            A::Detail | A::State | A::Raw | A::Update | A::Archive => (&[ID], &[]),
            A::Poll => (&[ID], &[BACKGROUND]),
            A::History | A::Snapshots => (&[ID], &[PAGE_LIMIT, OFFSET]),
        }
    }

    /// A `def` endpoint (FastAPI's thread pool), not an `async def` one.
    fn sync(self) -> bool {
        use AddressApi as A;
        !matches!(
            self,
            A::Settlements | A::Streets | A::Buildings | A::Subscribe | A::Poll
        )
    }
}

/// `app.db.MAX_SQL_INT`.
const MAX_SQL_INT: i64 = i64::MAX;

const fn text_field(name: &'static str) -> Field {
    Field {
        name,
        kind: Kind::Str {
            min: None,
            max: None,
        },
        default: Absent::Str(""),
    }
}

const fn flag_field(name: &'static str) -> Field {
    Field {
        name,
        kind: Kind::Bool,
        default: Absent::Bool(false),
    }
}

const fn int_field(name: &'static str, ge: i64, le: i64, default: Absent) -> Field {
    Field {
        name,
        kind: Kind::Int(Bounds {
            gt: None,
            ge: Some(ge),
            lt: None,
            le: Some(le),
        }),
        default,
    }
}

const SETTLEMENT: Field = text_field("settlement");
const STREET: Field = text_field("street");
const Q: Field = text_field("q");
const REFRESH: Field = flag_field("refresh");
const INCLUDE_ARCHIVED: Field = flag_field("include_archived");
const ARCHIVED: Field = flag_field("archived");
const BACKGROUND: Field = flag_field("background");
/// `limit: int = Query(200, ge=1, le=5000)` of `streets`.
const STREETS_LIMIT: Field = int_field("limit", 1, 5000, Absent::Int(200));
/// `limit: int = Query(100, ge=1, le=1000)` of `history` and `snapshots`.
const PAGE_LIMIT: Field = int_field("limit", 1, 1000, Absent::Int(100));
const OFFSET: Field = int_field("offset", 0, MAX_SQL_INT, Absent::Int(0));
/// `SubscriptionId`: `Path(ge=1, le=MAX_SQL_INT)`.
const ID: Field = int_field("subscription_id", 1, MAX_SQL_INT, Absent::Required);

/// What the route gives back: Starlette's response, the exception line of main.py's 500, or a
/// request the core cannot answer as the original would.
enum Outcome {
    Answer(starlette_compat::Response),
    Unhandled(String),
    NotPorted,
}

fn exception(status: u16, detail: &str) -> Outcome {
    match HttpException::text(status, detail).response() {
        Ok(answer) => Outcome::Answer(answer),
        Err(e) => Outcome::Unhandled(e.exception_line()),
    }
}

fn invalid(route_path: &str, errors: &[ErrorDetail]) -> Outcome {
    match validation_answer(RouteClass::Api, route_path, errors) {
        Ok(answer) => Outcome::Answer(answer),
        Err(e) => Outcome::Unhandled(e.exception_line()),
    }
}

/// A body as FastAPI reads it before validation.
struct Read {
    payload: Payload,
    /// The marks that stand for the lone surrogates `json.loads` keeps in the value
    /// ([`super::surrogate::kept`]).
    kept: Option<Marks>,
}

/// The body as FastAPI reads it before the dependency runs: its payload, or the answer that
/// replaces everything after (the 400, a `json_invalid` 422, not ported). A lone surrogate
/// `json.loads` drops (a key repeated later) is gone from the payload; one it keeps is marked
/// ([`Read::kept`], [`validated_read`]).
fn payload(
    headers: &[(Vec<u8>, Vec<u8>)],
    bytes: Vec<u8>,
    route_path: &str,
) -> Result<Read, Outcome> {
    let plain = |payload| Read {
        payload,
        kept: None,
    };
    match parse(headers, bytes.clone()) {
        Ok(payload) => Ok(plain(payload)),
        Err(ParseError::Undecodable) => Err(Outcome::Answer(undecodable())),
        Err(ParseError::LoneSurrogate) => match super::surrogate::reread(&bytes) {
            Reread::Value(value) => Ok(plain(Payload::Json(value))),
            Reread::Undecodable => Err(Outcome::Answer(undecodable())),
            Reread::Invalid(errors) => Err(invalid(route_path, &errors)),
            Reread::Parses => match super::surrogate::kept(&bytes) {
                Some((value, marks)) => Ok(Read {
                    payload: Payload::Json(value),
                    kept: Some(marks),
                }),
                None => Err(Outcome::NotPorted),
            },
            Reread::NotPorted => Err(Outcome::NotPorted),
        },
        Err(error) => Err(invalid(
            route_path,
            &error.detail().into_iter().collect::<Vec<_>>(),
        )),
    }
}

/// pydantic's validation of a body that keeps a lone surrogate (measured on the original): a
/// key of the top-level dict that holds one is a single `string_unicode` at `["body"]`, in
/// place of every other error of the model (both models iterate their keys for
/// `extra="forbid"`); in a value, the `StrictStr` fields take it unchanged and the other checks
/// see a character like any other, so the marks give the original's errors. A body that
/// validates while it holds a surrogate comes back with its marks: the endpoint gets a `str` the
/// core cannot carry, so only its steps that do not use the text are taken ([`kept_subscribe`],
/// [`kept_update`]).
fn validated_read<M: Model>(
    read: Read,
    errors: &mut Vec<ErrorDetail>,
) -> Option<(M, Option<Marks>)> {
    let Some(marks) = read.kept else {
        return validated(read.payload, errors).map(|body| (body, None));
    };
    if let Payload::Json(PyValue::Dict(map)) = &read.payload
        && map.keys().any(|key| marks.in_text(key))
    {
        errors.push(ErrorDetail {
            kind: "string_unicode",
            loc: vec![Loc::Key("body".into())],
            msg: "Input should be a valid string, unable to parse raw data as a unicode string"
                .into(),
        });
        return None;
    }
    validated::<M>(read.payload, errors).map(|body| (body, Some(marks)))
}

/// What a body that keeps a lone surrogate gets: the original's refusal, taken before its
/// endpoint uses the text, or not ported.
enum Kept {
    Refused(Refusal),
    NotPorted,
}

impl From<Refusal> for Kept {
    fn from(refusal: Refusal) -> Kept {
        Kept::Refused(refusal)
    }
}

impl From<address_service_rs::port::api::Error> for Kept {
    fn from(e: address_service_rs::port::api::Error) -> Kept {
        Kept::Refused(address::api_error(e))
    }
}

/// `CatalogMismatch` of a street that is not in the settlement's catalogue.
const NO_STREET: &str = "Оберіть вулицю із переліку цього населеного пункту";

/// `subscribe` with a body whose `settlement`, `street`, `building` or `label` keeps a lone
/// surrogate (marked), as far as the original gets without using that text: `_supported`'s
/// 422; under the source's lock, `_validate`'s `AddressPollingDisabled` (409) and the
/// catalogue's `CatalogMismatch` (422; a `str` with a surrogate is in no catalogue). With no
/// catalogue the `FetchError` waits while `building_responses(settlement, street)` binds both
/// (sqlite3's `UnicodeEncodeError`, a `ValueError`: 422 with its text) and, unless the group
/// lookup reads a hint for an exact Kyiv address, is raised (502). Anything after that (the
/// street cache, the provider, the group hint, the new row) would use the text: not ported.
async fn kept_subscribe(
    m: &address_service_rs::port::api::AddressService,
    source: &str,
    body: &SubscriptionCreate,
    marks: &Marks,
) -> Kept {
    if let Err(refusal) = address::require_supported(m, source) {
        return refusal.into();
    }
    let lock = match m.source_lock(source) {
        Ok(lock) => lock,
        Err(e) => return e.into(),
    };
    let _guard = lock.lock().await;
    let found = match m.parent.source(source) {
        Ok(found) => found,
        Err(e) => return e.into(),
    };
    if !found.enabled {
        let off = address_service_rs::port::api::POLLING_OFF;
        return Refusal::Http(409, off.to_string()).into();
    }
    let (settlement, street) = (body.settlement.as_str(), body.street.as_str());
    let membership = match m.catalog_membership(source) {
        Ok(membership) => membership,
        Err(e) => return e.into(),
    };
    if let Some(membership) = membership.filter(|m| m.keys.is_some()) {
        let listed = membership.settlements.as_ref();
        if marks.in_text(settlement) || !listed.is_some_and(|s| s.contains(settlement)) {
            return Refusal::Http(422, address::NO_SETTLEMENT.to_string()).into();
        }
        let key = (settlement.to_string(), street.to_string());
        if marks.in_text(street) || !membership.keys.as_ref().is_some_and(|k| k.contains(&key)) {
            return Refusal::Http(422, NO_STREET.to_string()).into();
        }
        return Kept::NotPorted;
    }
    if let Some(error) = [settlement, street]
        .iter()
        .find_map(|t| marks.encode_error(t))
    {
        return Refusal::Http(422, error).into();
    }
    // `cached_group` reads a hint only for an exact Kyiv address, binding the key (a mark is no
    // more a Kyiv name, stripped text or a control character than the surrogate is).
    let key = [source, settlement, street, &body.building].map(str::to_string);
    if m.settings().group_lookup_enabled && group_lookup_rs::port::api::supported(&key) {
        return Kept::NotPorted;
    }
    let failure = address_service_rs::port::api::CATALOG_NOT_LOADED;
    Refusal::Http(502, format!("{}{failure}", address::FETCH_FAILED)).into()
}

/// `update` with a `label` that keeps a lone surrogate (marked): `_supported`'s 422, then
/// `update_subscription` reads the row (`KeyError`: 404) and binds the label first, where
/// sqlite3 raises `UnicodeEncodeError` (422 with its text); nothing is written.
fn kept_update(
    m: &address_service_rs::port::api::AddressService,
    source: &str,
    id: i64,
    body: &SubscriptionUpdate,
    marks: &Marks,
) -> Kept {
    if let Err(refusal) = address::require_supported(m, source) {
        return refusal.into();
    }
    let store = match m.store(source) {
        Ok(store) => store,
        Err(e) => return e.into(),
    };
    if let Err(e) = store.subscription(id) {
        return Kept::from(address_service_rs::port::api::Error::from(e));
    }
    match body
        .label
        .as_deref()
        .and_then(|label| marks.encode_error(label))
    {
        Some(error) => Refusal::Http(422, error).into(),
        None => Kept::NotPorted,
    }
}

fn kept_outcome(kept: Kept) -> Outcome {
    match kept {
        Kept::Refused(refusal) => refused(refusal),
        Kept::NotPorted => Outcome::NotPorted,
    }
}

/// The body validated by the route's model, its errors added to `errors`.
fn validated<M: Model>(payload: Payload, errors: &mut Vec<ErrorDetail>) -> Option<M> {
    let value = match body_value(payload, BodyParam::Required) {
        Ok(Some(value)) => value,
        Ok(None) => return None,
        Err(e) => {
            errors.push(e);
            return None;
        }
    };
    let input = match model_input(&value) {
        Ok(input) => input,
        Err(e) => {
            errors.push(e);
            return None;
        }
    };
    match M::validate_body(input, &[Loc::Key("body".into())]) {
        Ok(body) => Some(body),
        Err(found) => {
            errors.extend(found);
            None
        }
    }
}

/// The validated parameters of a request.
struct Params {
    texts: Vec<String>,
    ints: Vec<i64>,
    flags: Vec<bool>,
}

fn params(values: Vec<Option<Value>>) -> Params {
    let mut out = Params {
        texts: Vec::new(),
        ints: Vec::new(),
        flags: Vec::new(),
    };
    for value in values.into_iter().flatten() {
        match value {
            Value::Str(text) => out.texts.push(text),
            Value::Int(int) => out.ints.push(int.saturating_i64()),
            Value::Bool(flag) => out.flags.push(flag),
            Value::None => {}
        }
    }
    out
}

/// What a request brings to its endpoint, taken out of it before any `.await`.
struct Taken {
    route_path: String,
    path: String,
    query: String,
    headers: Vec<(Vec<u8>, Vec<u8>)>,
}

/// The answer of `route` to an admitted, routed request of core mode whose body
/// `front::route` has let through `BodyLimitMiddleware`.
pub async fn answer(route: AddressApi, service: Arc<Service>, request: Request) -> Response {
    let scope = request.extensions().get::<CoreScope>();
    let taken = Taken {
        route_path: edge::route_path(&request).unwrap_or_default(),
        path: scope.map(|s| s.path.clone()).unwrap_or_default(),
        query: scope.map(|s| from_latin1(&s.query)).unwrap_or_default(),
        headers: request
            .headers()
            .iter()
            .map(|(k, v)| (k.as_str().as_bytes().to_vec(), v.as_bytes().to_vec()))
            .collect(),
    };
    let Some(blocking) = crate::core::of(&request).map(|core| core.blocking_pool()) else {
        return crate::core::unproxied(request).await;
    };
    // FastAPI reads the body of a route with a body parameter only; the others answer with it
    // unread, as the residue routes do.
    let (request, bytes) = if route.body() != BodyParam::None {
        let (parts, received) = request.into_parts();
        let bytes = match axum::body::to_bytes(received, usize::MAX).await {
            Ok(bytes) => bytes.to_vec(),
            Err(e) => {
                let request = Request::from_parts(parts, axum::body::Body::empty());
                return internal(request, &taken.route_path, &format!("OSError: {e}"));
            }
        };
        (Request::from_parts(parts, axum::body::Body::empty()), bytes)
    } else {
        (request, Vec::new())
    };
    let route_path = taken.route_path.clone();
    match endpoint(route, service, blocking, taken, bytes).await {
        Outcome::Answer(response) => edge::answer(request, response, route_path).await,
        Outcome::Unhandled(line) => internal(request, &route_path, &line),
        Outcome::NotPorted => crate::core::unproxied(request).await,
    }
}

/// Reading the body, the dependency, validation, then the endpoint and its answer.
async fn endpoint(
    route: AddressApi,
    service: Arc<Service>,
    blocking: blocking_pool::BlockingPool,
    taken: Taken,
    bytes: Vec<u8>,
) -> Outcome {
    let route_path = taken.route_path.as_str();
    // `request.json()` comes before the dependency and the parameters.
    let payload = match route.body() {
        BodyParam::None => None,
        _ => match payload(&taken.headers, bytes, route_path) {
            Ok(payload) => Some(payload),
            Err(outcome) => return outcome,
        },
    };
    let pairs = fastapi_compat::query::parse_qsl(&taken.query, None).unwrap_or_default();
    let given = fastapi_compat::query::last(&pairs, "source");
    let source = match address::source_id(&service.addresses, given) {
        Ok(source) => source,
        Err(refusal) => return refused(refusal),
    };
    let path_params = match Router::app().resolve(&method_of(route), &taken.path) {
        Resolution::Found { params, .. } => params,
        _ => return Outcome::NotPorted,
    };
    let mut errors = Vec::new();
    let (path_fields, query_fields) = route.fields();
    let mut values = extract("path", &path_params, path_fields, &mut errors);
    values.extend(extract("query", &pairs, query_fields, &mut errors));
    let (mut create, mut update, mut marks) = (None, None, None);
    if let Some(read) = payload {
        match route {
            AddressApi::Subscribe => {
                if let Some((body, kept)) = validated_read::<SubscriptionCreate>(read, &mut errors)
                {
                    (create, marks) = (Some(body), kept);
                }
            }
            _ => {
                if let Some((body, kept)) = validated_read::<SubscriptionUpdate>(read, &mut errors)
                {
                    (update, marks) = (Some(body), kept);
                }
            }
        }
    }
    if !errors.is_empty() {
        return invalid(route_path, &errors);
    }
    let p = params(values);
    let id = p.ints.first().copied().unwrap_or(0);
    if let Some(marks) = marks {
        let kept = match (create.as_ref(), update) {
            (Some(body), _) => kept_subscribe(&service.addresses, &source, body, &marks).await,
            (None, Some(body)) => {
                let service = Arc::clone(&service);
                let work = move || kept_update(&service.addresses, &source, id, &body, &marks);
                let ran = blocking.run(work).await;
                ran.unwrap_or_else(|e| Refusal::Unhandled(format!("RuntimeError: {e}")).into())
            }
            (None, None) => Kept::NotPorted,
        };
        return kept_outcome(kept);
    }
    let text = |i: usize| p.texts.get(i).cloned().unwrap_or_default();
    let flag = |i: usize| p.flags.get(i).copied().unwrap_or(false);
    let m = &service.addresses;
    let answer: Result<(u16, PyValue), Refusal> = match route {
        AddressApi::Settlements => address::settlements(m, &source).map(ok),
        AddressApi::Streets => {
            let limit = p.ints.first().copied().unwrap_or(200);
            address::streets(m, &source, &text(0), &text(1), limit).map(ok)
        }
        AddressApi::Buildings => {
            let found = address::buildings(m, &source, &text(0), &text(1), flag(0)).await;
            found.map(ok)
        }
        AddressApi::Subscribe => match create {
            Some(body) => address::subscribe(m, &source, &body)
                .await
                .map(|v| (201, v)),
            None => return Outcome::Unhandled("TypeError: no body".into()),
        },
        AddressApi::Poll => address::poll(m, &source, id, flag(0)).await,
        sync => {
            let (texts, ints, flags) = (p.texts.clone(), p.ints.clone(), p.flags.clone());
            let service = Arc::clone(&service);
            let work = move || {
                let m = &service.addresses;
                let int = |i: usize| ints.get(i).copied().unwrap_or(0);
                let text = |i: usize| texts.get(i).cloned().unwrap_or_default();
                let flag = |i: usize| flags.get(i).copied().unwrap_or(false);
                match sync {
                    AddressApi::StreetResponse => {
                        address::street_response(m, &source, &text(0), &text(1))
                    }
                    AddressApi::Subscriptions => {
                        address::subscriptions(m, &source, flag(0), flag(1))
                    }
                    AddressApi::Detail => address::detail(m, &source, int(0)),
                    AddressApi::State => address::state(m, &source, int(0)),
                    AddressApi::Raw => address::raw(m, &source, int(0)),
                    AddressApi::Archive => address::archive(m, &source, int(0)),
                    AddressApi::Update => match &update {
                        Some(body) => address::update_subscription(m, &source, int(0), body),
                        None => Err(Refusal::Unhandled("TypeError: no body".into())),
                    },
                    AddressApi::History => address::history(m, &source, int(0), int(1), int(2)),
                    _ => address::snapshots(m, &source, int(0), int(1), int(2)),
                }
            };
            debug_assert!(sync.sync());
            let ran = blocking.run(work).await;
            ran.unwrap_or_else(|e| Err(Refusal::Unhandled(format!("RuntimeError: {e}"))))
                .map(ok)
        }
    };
    match answer {
        Ok((status, content)) => match endpoint_response(
            ResponseModel::Model(&DICT_ANY),
            RouteClass::Api,
            status,
            &content,
            &RawHeaders::new(),
        ) {
            Ok(response) => Outcome::Answer(response),
            Err(e) => Outcome::Unhandled(e.exception_line()),
        },
        Err(refusal) => refused(refusal),
    }
}

fn ok(value: PyValue) -> (u16, PyValue) {
    (200, value)
}

fn refused(refusal: Refusal) -> Outcome {
    match refusal {
        Refusal::Http(status, detail) => exception(status, &detail),
        Refusal::Unhandled(line) => Outcome::Unhandled(line),
    }
}

/// The method of the route's table entry, for resolving its path parameters.
fn method_of(route: AddressApi) -> String {
    match route {
        AddressApi::Subscribe | AddressApi::Poll => "POST",
        AddressApi::Update => "PATCH",
        AddressApi::Archive => "DELETE",
        _ => "GET",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_routes_are_found_by_their_endpoint_and_path() {
        let table = fastapi_compat::table::ROUTES.iter().filter(|r| {
            r.path.starts_with("/api/v1/address/") || r.path.starts_with("/api/v1/subscriptions")
        });
        let mut found = 0;
        for route in table {
            let api = AddressApi::of(route.name, route.path).expect("an address route");
            assert_eq!(route.class, RouteClass::Api, "{route:?}");
            assert_eq!(route.body, api.body(), "{route:?}");
            assert_eq!(route.method, method_of(api), "{route:?}");
            found += 1;
        }
        assert_eq!(found, 14);
        assert_eq!(
            AddressApi::of("update", "/api/admin/street-sweep/{source_id}/{mode}"),
            None
        );
        assert_eq!(
            AddressApi::of("detail", "/api/client/subscriptions/{subscription_id}"),
            None
        );
        assert_eq!(
            AddressApi::of("state", "/api/v1/subscriptions/{subscription_id}/raw"),
            None
        );
    }

    #[test]
    fn the_parameters_follow_the_endpoints() {
        let names = |fields: &[Field]| fields.iter().map(|f| f.name).collect::<Vec<_>>();
        let (path, query) = AddressApi::History.fields();
        assert_eq!(names(path), ["subscription_id"]);
        assert_eq!(names(query), ["limit", "offset"]);
        assert_eq!(
            names(AddressApi::Streets.fields().1),
            ["settlement", "q", "limit"]
        );
        assert_eq!(
            names(AddressApi::Buildings.fields().1),
            ["settlement", "street", "refresh"]
        );
        assert!(AddressApi::Detail.sync() && !AddressApi::Poll.sync());
    }

    /// The answer `payload` and validation give `data` sent as `application/json` to
    /// `POST /api/v1/subscriptions`: its status and the errors' types, 0 for a body the model
    /// takes while it keeps a lone surrogate (`kept_subscribe`), or 200 for a body the model
    /// takes.
    fn status_of(data: &[u8]) -> (u16, Vec<&'static str>) {
        let headers = [(b"content-type".to_vec(), b"application/json".to_vec())];
        let route_path = "/api/v1/subscriptions";
        let payload = match payload(&headers, data.to_vec(), route_path) {
            Ok(payload) => payload,
            Err(Outcome::Answer(answer)) => return (answer.status, Vec::new()),
            Err(Outcome::Unhandled(line)) => panic!("{line}"),
            Err(Outcome::NotPorted) => return (0, Vec::new()),
        };
        let mut errors = Vec::new();
        match validated_read::<SubscriptionCreate>(payload, &mut errors) {
            Some((_, None)) => (200, Vec::new()),
            Some((_, Some(_))) => (0, Vec::new()),
            None => (422, errors.iter().map(|e| e.kind).collect()),
        }
    }

    #[test]
    fn bodies_get_main_py_answers() {
        assert_eq!(
            status_of(br#"{"street": "a", "building": "1"}"#),
            (200, vec![])
        );
        assert_eq!(status_of(br#"{"street": "a"}"#), (422, vec!["missing"]));
        assert_eq!(
            status_of(br#"{"building": 1, "x": 2}"#).1,
            ["string_type", "extra_forbidden"]
        );
        assert_eq!(status_of(b"[]"), (422, vec!["model_attributes_type"]));
        assert_eq!(status_of(b"{").0, 422);
        assert_eq!(status_of(b"{\"x\": \"\xff\"}").0, 400);
    }

    /// Lone surrogates `json.loads` keeps, as pydantic validates them (probed against the
    /// original, slice R4): a top-level key that holds one is one `string_unicode` in place of
    /// every other error; one in a value is a character like any other for the checks, and a
    /// body that then validates goes to `kept_subscribe` (the endpoint would get the `str`).
    #[test]
    fn a_surrogate_json_loads_keeps_is_validated_as_pydantic_does() {
        for key in [
            &br#"{"\ud800": 1}"#[..],
            br#"{"label": 1, "\udfff": 1, "\udfff": 2}"#,
            b"{\"building\": 2, \"\xed\xa0\x80\": 1}",
        ] {
            let shown = String::from_utf8_lossy(key);
            assert_eq!(status_of(key), (422, vec!["string_unicode"]), "{shown}");
        }
        assert_eq!(
            status_of(br#""\ud800""#),
            (422, vec!["model_attributes_type"])
        );
        assert_eq!(
            status_of(br#"["\ud800"]"#),
            (422, vec!["model_attributes_type"])
        );
        let kept = |body: &[u8]| status_of(body);
        assert_eq!(
            kept(br#"{"street": "x", "street": "\udc00"}"#),
            (422, vec!["missing"])
        );
        assert_eq!(
            kept(b"{\"street\": \"\xed\xb3\xbf\"}"),
            (422, vec!["missing"])
        );
        assert_eq!(
            kept(br#"{"building": "\ud800", "street": " "}"#),
            (422, vec!["value_error"])
        );
        assert_eq!(
            kept(br#"{"label": ["\ud800"], "zz": 1}"#),
            (422, vec!["missing", "string_type", "extra_forbidden"])
        );
        assert_eq!(kept(br#"{"street": "\ud800", "building": "1"}"#).0, 0);
        assert_eq!(
            kept(br#"{"street": "x", "building": "1", "label": "\udc00"}"#).0,
            0
        );
    }

    /// `json.loads` keeps the last value of a repeated key: a lone surrogate in an earlier one
    /// is gone from the value the original validates.
    #[test]
    fn a_surrogate_json_loads_drops_is_validated_away() {
        let taken = br#"{"street": "\ud800", "street": "a", "building": "1"}"#;
        assert_eq!(status_of(taken), (200, vec![]));
        let typed = br#"{"building": "\udc00", "building": 1, "street": "a"}"#;
        assert_eq!(status_of(typed), (422, vec!["string_type"]));
    }
}
