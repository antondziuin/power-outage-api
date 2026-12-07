//! The Kyiv Digital routes of app/kd_api.py (`create_kd_router`, :99-233) and the YASNO routes of
//! app/yasno_api.py (`create_yasno_router`, :71-266; routes plan slice R9), mounted at main.py
//! behind the admin gate (`dependencies=ADMIN`), over the state's `KdService` and `YasnoService`.
//!
//! What FastAPI does around each endpoint is done here, in its order: the body of a route that
//! has one is read and parsed first (a body `json.loads` cannot read is FastAPI's 400; its
//! `json_invalid` is main.py's 422); then the path, query and body parameters are validated
//! (`OutageQuery` as a query model with `extra="forbid"`), every error in main.py's 422 with its
//! `type` and `loc`; then the endpoint, kd-api-rs's or yasno-api-rs's port. Its result is written
//! as FastAPI writes `dict[str, Any]` (201 for the two creates), an `HTTPException` of
//! `_api_errors` by FastAPI's handler, the browser callback's `RedirectResponse` as Starlette
//! writes it, and an exception the route lets through is main.py's 500.
//!
//! The two streams (`GET /api/kd/stream`, `GET /api/yasno/stream`) are `StreamingResponse`s whose
//! body is core-runtime's SSE helper over the service's subscriber queue, made when the body
//! starts: KD's `event: ready` frame, a keepalive after each wait without an event, an end when
//! `admin.still_valid(request)` says no (checked after every wait, as the original does with the
//! request's cookie and bearer), the end of the server's drain ([`core_runtime::sse::Drain`],
//! which `server::serve_core` puts into every request), and the end of the connection when the
//! client leaves (hyper drops the body, which unsubscribes).
//!
//! With the providers unreachable (the harness's `KD_ENABLED=0` and `YASNO_ENABLED=0`, or
//! sessions that are not authorized) no endpoint reaches the network; an authorized session's
//! provider calls go through the production clients of `core::clients`, which net-guard watches.

use std::sync::Arc;

use admin_auth_rs::port::api::{AdminAuth, COOKIE_NAME, RequestHead, bearer_token};
use axum::extract::Request;
use axum::response::Response;
use core_runtime::blocking::Blocking;
use core_runtime::sse::{Drain, Flavor, SseError};
use fastapi_compat::body::{ParseError, Payload, body_value, model_input, parse, undecodable};
use fastapi_compat::errors::validation_answer;
use fastapi_compat::query::{
    Bounds, Default as Absent, Field, Kind, Value, extract, extract_model,
};
use fastapi_compat::serialize::{DICT_ANY, ResponseModel, endpoint_response};
use fastapi_compat::{BodyParam, HttpException, Resolution, RouteClass, Router};
use futures_util::StreamExt;
use indexmap::IndexMap;
use kd_api_rs::port::api as kd;
use py_value::{PyInt, PyValue};
use request_models::kd_api::{LoginRequest, SubscriptionCreate, VerifyRequest};
use request_models::yasno_api::{AddressCreate, OutageQuery};
use request_models::{ErrorDetail, Loc, Model};
use starlette_compat::RawHeaders;
use starlette_compat::headers::from_latin1;
use yasno_api_rs::port::api as yasno;

use super::front::CoreScope;
use super::residue::internal;
use super::surrogate::{Marks, Reread};
use crate::edge;

/// An endpoint of the two routers, by its route in the original's table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KdYasno {
    KdStatus,
    KdLogin,
    KdVerify,
    KdLogout,
    KdStreets,
    KdAos,
    KdSubscriptions,
    KdAdd,
    KdNotifications,
    KdRemove,
    KdPushes,
    KdStream,
    Status,
    AuthInit,
    AuthCallback,
    BrowserCallback,
    Logout,
    Addresses,
    AddAddress,
    RemoveAddress,
    Settings,
    Notifications,
    Planned,
    Slots,
    Outages,
    Regions,
    Cities,
    Streets,
    Houses,
    Pushes,
    Stream,
}

impl KdYasno {
    /// The route of `fastapi_compat::table::ROUTES` by its endpoint, under `/api/kd` or
    /// `/api/yasno`.
    pub fn of(name: &str, path: &str) -> Option<KdYasno> {
        use KdYasno as R;
        if path.starts_with("/api/kd/") {
            return Some(match name {
                "kd_status" => R::KdStatus,
                "kd_login" => R::KdLogin,
                "kd_verify" => R::KdVerify,
                "kd_logout" => R::KdLogout,
                "kd_streets" => R::KdStreets,
                "kd_aos" => R::KdAos,
                "kd_subscriptions" => R::KdSubscriptions,
                "kd_add_subscription" => R::KdAdd,
                "kd_notifications" => R::KdNotifications,
                "kd_remove" => R::KdRemove,
                "kd_pushes" => R::KdPushes,
                "kd_stream" => R::KdStream,
                _ => return None,
            });
        }
        if !path.starts_with("/api/yasno/") {
            return None;
        }
        Some(match name {
            "yasno_status" => R::Status,
            "yasno_auth_init" => R::AuthInit,
            "yasno_auth_callback" => R::AuthCallback,
            "yasno_browser_callback" => R::BrowserCallback,
            "yasno_logout" => R::Logout,
            "yasno_addresses" => R::Addresses,
            "yasno_add_address" => R::AddAddress,
            "yasno_remove_address" => R::RemoveAddress,
            "yasno_notification_settings" => R::Settings,
            "yasno_notifications" => R::Notifications,
            "yasno_planned_outages" => R::Planned,
            "yasno_current_slots" => R::Slots,
            "yasno_outages" => R::Outages,
            "yasno_regions" => R::Regions,
            "yasno_cities" => R::Cities,
            "yasno_streets" => R::Streets,
            "yasno_houses" => R::Houses,
            "yasno_pushes" => R::Pushes,
            "yasno_stream" => R::Stream,
            _ => return None,
        })
    }

    /// The body parameter (FastAPI reads the body of these routes only).
    fn body(self) -> BodyParam {
        use KdYasno as R;
        match self {
            R::KdLogin | R::KdVerify | R::KdAdd | R::KdNotifications => BodyParam::Required,
            R::AddAddress | R::Notifications => BodyParam::Required,
            _ => BodyParam::None,
        }
    }

    /// The path parameters, then the query parameters, in the endpoint's order.
    fn fields(self) -> (&'static [Field], &'static [Field]) {
        use KdYasno as R;
        match self {
            R::KdStreets => (&[], &[KD_SEARCH]),
            R::KdAos => (&[], &[KD_STREET, KD_AOS_SEARCH]),
            R::KdNotifications | R::KdRemove | R::RemoveAddress | R::Planned => (&[ID], &[]),
            R::KdPushes => (&[], &[SINCE_ID, LIMIT]),
            R::AuthInit => (&[], &[REDIRECT_URI]),
            R::AuthCallback => (&[], &[CODE, STATE, REDIRECT_URI]),
            R::BrowserCallback => (&[], &[CODE, STATE]),
            R::Outages => (&[], &OUTAGES),
            R::Cities => (&[], &[REGION_ID, DSO_ID, Q_150]),
            R::Streets => (&[], &[REGION_ID, DSO_ID, CITY_ID, Q_150]),
            R::Houses => (&[], &[REGION_ID, DSO_ID, CITY_ID, STREET_ID, Q_10]),
            R::Pushes => (&[], &[SINCE_ID, LIMIT, OUTAGES_ONLY]),
            _ => (&[], &[]),
        }
    }

    /// The method of the route's table entry, for resolving its path parameters.
    fn method(self) -> &'static str {
        use KdYasno as R;
        match self {
            R::KdLogin | R::KdVerify | R::KdLogout | R::KdAdd => "POST",
            R::AuthInit | R::AuthCallback | R::Logout | R::AddAddress => "POST",
            R::KdNotifications | R::Notifications => "PUT",
            R::KdRemove | R::RemoveAddress => "DELETE",
            _ => "GET",
        }
    }

    /// The route's `status_code`.
    fn status(self) -> u16 {
        match self {
            KdYasno::KdAdd | KdYasno::AddAddress => 201,
            _ => 200,
        }
    }
}

/// `app.db.MAX_SQL_INT`.
const MAX_SQL_INT: i64 = i64::MAX;

const fn text(name: &'static str, min: Option<usize>, max: usize, default: Absent) -> Field {
    Field {
        name,
        kind: Kind::Str {
            min,
            max: Some(max),
        },
        default,
    }
}

const fn int(name: &'static str, ge: Option<i64>, le: Option<i64>, default: Absent) -> Field {
    Field {
        name,
        kind: Kind::Int(Bounds {
            gt: None,
            ge,
            lt: None,
            le,
        }),
        default,
    }
}

const fn id(name: &'static str) -> Field {
    int(name, Some(0), Some(MAX_SQL_INT), Absent::Required)
}

const KD_SEARCH: Field = text("search", Some(2), 120, Absent::Required);
const KD_STREET: Field = text("street", Some(1), 200, Absent::Required);
const KD_AOS_SEARCH: Field = text("search", Some(1), 120, Absent::Required);
/// `address_id: int` (a path parameter of any size).
const ID: Field = int("address_id", None, None, Absent::Required);
const SINCE_ID: Field = int("since_id", Some(0), Some(MAX_SQL_INT), Absent::Int(0));
const LIMIT: Field = int("limit", Some(1), Some(500), Absent::Int(50));
const REDIRECT_URI: Field = text("redirect_uri", None, 1024, Absent::None);
const CODE: Field = text("code", Some(1), 16384, Absent::Required);
const STATE: Field = text("state", Some(1), 100, Absent::Required);
const REGION_ID: Field = id("region_id");
const DSO_ID: Field = id("dso_id");
const CITY_ID: Field = id("city_id");
const STREET_ID: Field = id("street_id");
const Q_150: Field = text("q", None, 150, Absent::None);
const Q_10: Field = text("q", None, 10, Absent::None);
const OUTAGES_ONLY: Field = Field {
    name: "outages",
    kind: Kind::Bool,
    default: Absent::Bool(false),
};
/// `OutageQuery`'s fields: `int | None` without bounds, `StrictStr | None` of at most 64.
const OUTAGES: [Field; 4] = [
    int("region_id", None, None, Absent::None),
    int("dso_id", None, None, Absent::None),
    text("group", None, 64, Absent::None),
    text("subgroup", None, 64, Absent::None),
];

/// What a body model's field takes when the body keeps a lone surrogate (measured on the
/// original, slices R4 and R5): a `str` without a length constraint takes it unchanged, one with
/// a constraint is `string_unicode` (pydantic-core cannot count its characters), any other field
/// refuses a `str` as it refuses any.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    Free,
    Bounded,
    NotStr,
}

const LOGIN: &[(&str, Slot)] = &[("phone", Slot::Free), ("recaptcha_token", Slot::Bounded)];
const VERIFY: &[(&str, Slot)] = &[
    ("phone", Slot::Free),
    ("code", Slot::Bounded),
    ("recaptcha_token", Slot::Bounded),
];
const KD_CREATE: &[(&str, Slot)] = &[
    ("ao", Slot::Bounded),
    ("premise", Slot::Bounded),
    ("label", Slot::Bounded),
];
const FLAGS: &[(&str, Slot)] = &[("enabled", Slot::NotStr), ("at_night", Slot::NotStr)];
const YASNO_CREATE: &[(&str, Slot)] = &[
    ("region_id", Slot::NotStr),
    ("dso_id", Slot::NotStr),
    ("city_id", Slot::NotStr),
    ("street_id", Slot::NotStr),
    ("house_id", Slot::NotStr),
    ("label", Slot::Bounded),
];

/// What the route gives back: Starlette's response, the exception line of main.py's 500, a
/// stream, or a request the core cannot answer as the original would.
enum Outcome {
    Answer(starlette_compat::Response),
    Unhandled(String),
    Stream(Flavor),
    NotPorted,
}

fn invalid(route_path: &str, errors: &[ErrorDetail]) -> Outcome {
    match validation_answer(RouteClass::Api, route_path, errors) {
        Ok(answer) => Outcome::Answer(answer),
        Err(e) => Outcome::Unhandled(e.exception_line()),
    }
}

/// A body as FastAPI reads it before validation, with the marks of the lone surrogates
/// `json.loads` keeps in it ([`super::surrogate::kept`]).
struct Read {
    payload: Payload,
    kept: Option<Marks>,
}

/// The body as FastAPI reads it: its payload, or the answer that replaces everything after (the
/// 400, a `json_invalid` 422, not ported).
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

/// The body validated by the route's model, its errors added to `errors`.
fn plain<M: Model>(payload: Payload, errors: &mut Vec<ErrorDetail>) -> Option<M> {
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

fn unicode(loc: Vec<Loc>) -> ErrorDetail {
    ErrorDetail {
        kind: "string_unicode",
        loc,
        msg: "Input should be a valid string, unable to parse raw data as a unicode string".into(),
    }
}

fn key(loc: &Loc, name: &str) -> bool {
    matches!(loc, Loc::Key(k) if k == name)
}

/// The body validated as pydantic validates it, also when it keeps a lone surrogate (marked): a
/// top-level key that holds one is a single `string_unicode` at `["body"]` (every model forbids
/// extra keys, so it iterates them); in a value, each `str` field with a length constraint that
/// holds one is `string_unicode` at its place, in field order, in place of its other errors, and
/// the model's own check (`model_post_init`) does not run; a `str` field without a constraint
/// (KD's `phone`) takes it, and the endpoint gets the mark in its place, which every step it
/// reaches treats as the surrogate (`_require_enabled`, `_normalize_phone`'s refusal).
fn validated<M: Model>(
    read: Read,
    slots: &[(&str, Slot)],
    errors: &mut Vec<ErrorDetail>,
) -> Option<M> {
    let Some(marks) = read.kept else {
        return plain(read.payload, errors);
    };
    let map = match &read.payload {
        Payload::Json(PyValue::Dict(map)) => map.clone(),
        _ => return plain(read.payload, errors),
    };
    if map.keys().any(|k| marks.in_text(k)) {
        errors.push(unicode(vec![Loc::Key("body".into())]));
        return None;
    }
    let mut found = Vec::new();
    let model = plain::<M>(read.payload, &mut found);
    let marked = |name: &str| matches!(map.get(name), Some(PyValue::Str(s)) if marks.in_text(s));
    let refused: Vec<&str> = slots
        .iter()
        .filter(|(name, slot)| *slot == Slot::Bounded && marked(name))
        .map(|(name, _)| *name)
        .collect();
    if refused.is_empty() {
        errors.extend(found);
        return model;
    }
    let at = |e: &ErrorDetail, name: &str| {
        e.loc.len() >= 2 && key(&e.loc[0], "body") && key(&e.loc[1], name)
    };
    for (name, _) in slots {
        if refused.contains(name) {
            let loc = vec![Loc::Key("body".into()), Loc::Key((*name).into())];
            errors.push(unicode(loc));
        } else {
            errors.extend(found.iter().filter(|e| at(e, name)).cloned());
        }
    }
    let other = |e: &ErrorDetail| e.loc.len() >= 2 && !slots.iter().any(|(n, _)| at(e, n));
    errors.extend(found.iter().filter(|e| other(e)).cloned());
    None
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
pub async fn answer(route: KdYasno, core: Arc<super::Core>, request: Request) -> Response {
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
    let drain = request
        .extensions()
        .get::<Drain>()
        .cloned()
        .unwrap_or_default();
    let Some(state) = core.state.as_ref() else {
        return crate::core::unproxied(request).await;
    };
    let module = &state.module;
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
    let headers = taken.headers.clone();
    let outcome = endpoint(route, module, &state.wiring.blocking, &taken, bytes).await;
    match outcome {
        Outcome::Answer(response) => edge::answer(request, response, route_path).await,
        Outcome::Unhandled(line) => internal(request, &route_path, &line),
        Outcome::NotPorted => crate::core::unproxied(request).await,
        Outcome::Stream(flavor) => {
            let admin = Arc::clone(&module.admin);
            let still_valid = move || still_valid(&admin, &headers);
            let drained = drain.clone();
            let body = match flavor {
                Flavor::Kd => {
                    let svc = Arc::new(module.kd_service.clone());
                    let frames = kd::stream(svc, still_valid, drain).inspect(log_failure);
                    axum::body::Body::from_stream(frames.chain(cancelled(drained)))
                }
                Flavor::Yasno => {
                    let svc = Arc::new(module.yasno_service.clone());
                    let frames = yasno::stream(svc, still_valid, drain).inspect(log_failure);
                    axum::body::Body::from_stream(frames.chain(cancelled(drained)))
                }
            };
            match flavor.head() {
                Ok(head) => edge::answer_stream(request, head, body, route_path).await,
                Err(_) => internal(request, &route_path, "UnicodeEncodeError: latin-1"),
            }
        }
    }
}

/// `admin.still_valid(request)` (app/admin.py:417-422): a valid session cookie, else a bearer
/// that matches the password or the token, without counting a failure.
fn still_valid(admin: &AdminAuth, headers: &[(Vec<u8>, Vec<u8>)]) -> bool {
    let head = RequestHead {
        method: String::new(),
        path: String::new(),
        root_path: String::new(),
        query: Vec::new(),
        scheme: String::new(),
        client: None,
        headers: headers.to_vec(),
    };
    if admin.session(head.cookie(COOKIE_NAME).as_deref()).is_some() {
        return true;
    }
    let authorization = head.header("authorization").unwrap_or_default();
    bearer_token(&authorization).is_some_and(|value| admin.match_bearer(&value).is_some())
}

/// The validated parameters of a request.
#[derive(Default)]
struct Params {
    texts: Vec<Option<String>>,
    ints: Vec<PyInt>,
    flags: Vec<bool>,
}

fn params(values: Vec<Option<Value>>) -> Params {
    let mut out = Params::default();
    for value in values.into_iter().flatten() {
        match value {
            Value::Str(text) => out.texts.push(Some(text)),
            Value::None => out.texts.push(None),
            Value::Int(int) => out.ints.push(int),
            Value::Bool(flag) => out.flags.push(flag),
        }
    }
    out
}

/// The bodies of the routes, validated.
enum Body {
    Login(LoginRequest),
    Verify(VerifyRequest),
    KdAdd(SubscriptionCreate),
    KdFlags(request_models::kd_api::NotificationsUpdate),
    YasnoAdd(AddressCreate),
    YasnoFlags(request_models::yasno_api::NotificationsUpdate),
}

fn read_body(route: KdYasno, read: Read, errors: &mut Vec<ErrorDetail>) -> Option<Body> {
    use KdYasno as R;
    match route {
        R::KdLogin => validated(read, LOGIN, errors).map(Body::Login),
        R::KdVerify => validated(read, VERIFY, errors).map(Body::Verify),
        R::KdAdd => validated(read, KD_CREATE, errors).map(Body::KdAdd),
        R::KdNotifications => validated(read, FLAGS, errors).map(Body::KdFlags),
        R::AddAddress => validated(read, YASNO_CREATE, errors).map(Body::YasnoAdd),
        _ => validated(read, FLAGS, errors).map(Body::YasnoFlags),
    }
}

/// `OutageQuery` of the query's values (the last of each name), as the model validates them.
fn outage_query(pairs: &[(String, String)]) -> Option<OutageQuery> {
    let mut given = IndexMap::new();
    for field in OUTAGES {
        if let Some(value) = fastapi_compat::query::last(pairs, field.name) {
            given.insert(field.name.to_string(), PyValue::Str(value.to_string()));
        }
    }
    OutageQuery::model_validate(&PyValue::Dict(given)).ok()
}

/// Reading the body, validation, then the endpoint and its answer.
async fn endpoint(
    route: KdYasno,
    module: &super::state::Module,
    blocking: &Blocking,
    taken: &Taken,
    bytes: Vec<u8>,
) -> Outcome {
    use KdYasno as R;
    let route_path = taken.route_path.as_str();
    // `request.json()` comes before the parameters.
    let read = match route.body() {
        BodyParam::None => None,
        _ => match payload(&taken.headers, bytes, route_path) {
            Ok(read) => Some(read),
            Err(outcome) => return outcome,
        },
    };
    let path_params = match Router::app().resolve(route.method(), &taken.path) {
        Resolution::Found { params, .. } => params,
        _ => return Outcome::NotPorted,
    };
    let pairs = fastapi_compat::query::parse_qsl(&taken.query, None).unwrap_or_default();
    let mut errors = Vec::new();
    let (path_fields, query_fields) = route.fields();
    let mut values = extract("path", &path_params, path_fields, &mut errors);
    if route == R::Outages {
        extract_model(&pairs, query_fields, &mut errors);
    } else {
        values.extend(extract("query", &pairs, query_fields, &mut errors));
    }
    let body = read.and_then(|read| read_body(route, read, &mut errors));
    if !errors.is_empty() {
        return invalid(route_path, &errors);
    }
    let p = params(values);
    let id = || p.ints.first().cloned().unwrap_or(PyInt::Small(0));
    let small = |i: usize| match p.ints.get(i) {
        Some(PyInt::Small(n)) => *n,
        _ => 0,
    };
    let text = |i: usize| p.texts.get(i).cloned().flatten();
    let flag = |i: usize| p.flags.get(i).copied().unwrap_or(false);
    let (k, y) = (&module.kd_service, &module.yasno_service);
    let reply = match (route, body) {
        (R::KdStream, _) => return Outcome::Stream(Flavor::Kd),
        (R::Stream, _) => return Outcome::Stream(Flavor::Yasno),
        (R::KdStatus, _) => {
            let k = k.clone();
            let ran = blocking.run(move || kd::status(&k)).await;
            Reply::Kd(ran.unwrap_or_else(|e| kd::Reply::Unhandled(format!("RuntimeError: {e}"))))
        }
        (R::KdLogin, Some(Body::Login(body))) => Reply::Kd(kd::login(k, &body).await),
        (R::KdVerify, Some(Body::Verify(body))) => Reply::Kd(kd::verify(k, &body).await),
        (R::KdLogout, _) => Reply::Kd(kd::logout(k).await),
        (R::KdStreets, _) => Reply::Kd(kd::streets(k, &text(0).unwrap_or_default()).await),
        (R::KdAos, _) => {
            let (street, search) = (text(0).unwrap_or_default(), text(1).unwrap_or_default());
            Reply::Kd(kd::aos(k, &street, &search).await)
        }
        (R::KdSubscriptions, _) => Reply::Kd(kd::subscriptions(k).await),
        (R::KdAdd, Some(Body::KdAdd(body))) => Reply::Kd(kd::add_subscription(k, &body).await),
        (R::KdNotifications, Some(Body::KdFlags(body))) => {
            Reply::Kd(kd::notifications(k, &id(), &body).await)
        }
        (R::KdRemove, _) => Reply::Kd(kd::remove(k, &id()).await),
        (R::KdPushes, _) => {
            let (k, since_id, limit) = (k.clone(), small(0), small(1));
            let ran = blocking.run(move || kd::pushes(&k, since_id, limit)).await;
            Reply::Kd(ran.unwrap_or_else(|e| kd::Reply::Unhandled(format!("RuntimeError: {e}"))))
        }
        (R::Status, _) => {
            let y = y.clone();
            let ran = blocking.run(move || yasno::status(&y)).await;
            Reply::Yasno(
                ran.unwrap_or_else(|e| yasno::Reply::Unhandled(format!("RuntimeError: {e}"))),
            )
        }
        (R::AuthInit, _) => Reply::Yasno(yasno::auth_init(y, text(0).as_deref()).await),
        (R::AuthCallback, _) => {
            let (code, state) = (text(0).unwrap_or_default(), text(1).unwrap_or_default());
            let uri = text(2);
            Reply::Yasno(yasno::auth_callback(y, &code, &state, uri.as_deref()).await)
        }
        (R::BrowserCallback, _) => {
            let (code, state) = (text(0).unwrap_or_default(), text(1).unwrap_or_default());
            Reply::Yasno(yasno::browser_callback(y, &code, &state).await)
        }
        (R::Logout, _) => Reply::Yasno(yasno::logout(y).await),
        (R::Addresses, _) => Reply::Yasno(yasno::addresses(y).await),
        (R::AddAddress, Some(Body::YasnoAdd(body))) => {
            Reply::Yasno(yasno::add_address(y, &body).await)
        }
        (R::RemoveAddress, _) => Reply::Yasno(yasno::remove_address(y, &id()).await),
        (R::Settings, _) => Reply::Yasno(yasno::notification_settings(y).await),
        (R::Notifications, Some(Body::YasnoFlags(body))) => {
            Reply::Yasno(yasno::notifications(y, &body).await)
        }
        (R::Planned, _) => Reply::Yasno(yasno::planned_outages(y, &id()).await),
        (R::Slots, _) => Reply::Yasno(yasno::current_slots(y).await),
        (R::Outages, _) => match outage_query(&pairs) {
            Some(query) => Reply::Yasno(yasno::outages(y, &query).await),
            None => return Outcome::NotPorted,
        },
        (R::Regions, _) => Reply::Yasno(yasno::regions(y).await),
        (R::Cities, _) => {
            Reply::Yasno(yasno::search(y, &[small(0), small(1)], text(0).as_deref()).await)
        }
        (R::Streets, _) => {
            let ids = [small(0), small(1), small(2)];
            Reply::Yasno(yasno::search(y, &ids, text(0).as_deref()).await)
        }
        (R::Houses, _) => {
            let ids = [small(0), small(1), small(2), small(3)];
            Reply::Yasno(yasno::search(y, &ids, text(0).as_deref()).await)
        }
        (R::Pushes, _) => {
            let (y, since_id, limit, outages) = (y.clone(), small(0), small(1), flag(0));
            let ran = blocking
                .run(move || yasno::pushes(&y, since_id, limit, outages))
                .await;
            Reply::Yasno(
                ran.unwrap_or_else(|e| yasno::Reply::Unhandled(format!("RuntimeError: {e}"))),
            )
        }
        _ => return Outcome::Unhandled("TypeError: no body".into()),
    };
    reply.outcome(route.status())
}

/// The reply of either router's port.
enum Reply {
    Kd(kd::Reply),
    Yasno(yasno::Reply),
}

fn written(status: u16, content: &PyValue) -> Outcome {
    let answer = endpoint_response(
        ResponseModel::Model(&DICT_ANY),
        RouteClass::Api,
        status,
        content,
        &RawHeaders::new(),
    );
    match answer {
        Ok(response) => Outcome::Answer(response),
        Err(e) => Outcome::Unhandled(e.exception_line()),
    }
}

fn exception(status: u16, detail: PyValue) -> Outcome {
    let raised = HttpException {
        status,
        detail,
        headers: Vec::new(),
    };
    match raised.response() {
        Ok(answer) => Outcome::Answer(answer),
        Err(e) => Outcome::Unhandled(e.exception_line()),
    }
}

impl Reply {
    fn outcome(self, status: u16) -> Outcome {
        match self {
            Reply::Kd(kd::Reply::Value(value)) | Reply::Yasno(yasno::Reply::Value(value)) => {
                written(status, &value)
            }
            Reply::Kd(kd::Reply::Http(code, detail)) => exception(code, detail),
            Reply::Yasno(yasno::Reply::Http(code, detail)) => exception(code, PyValue::Str(detail)),
            Reply::Yasno(yasno::Reply::Redirect) => match yasno::redirect_head() {
                Ok(headers) => Outcome::Answer(starlette_compat::Response {
                    status: 303,
                    headers,
                    body: Vec::new(),
                }),
                Err(_) => Outcome::Unhandled("UnicodeEncodeError: latin-1".into()),
            },
            Reply::Kd(kd::Reply::Unhandled(line)) | Reply::Yasno(yasno::Reply::Unhandled(line)) => {
                Outcome::Unhandled(line)
            }
            Reply::Kd(kd::Reply::NotPorted) | Reply::Yasno(yasno::Reply::NotPorted) => {
                Outcome::NotPorted
            }
        }
    }
}

/// What follows the end of a stream: uvicorn's `Exception in ASGI application` record when the end
/// was the drain's. Both generators swallow their `CancelledError` (kd_api.py since Task C), so
/// the chunked end goes out, but Starlette's `StreamingResponse` (ASGI spec 2.3) waits in
/// `listen_for_disconnect` in the request's own task, and the cancel fails that task all the
/// same: `run_asgi` logs it. Yields nothing.
fn cancelled(
    drain: Drain,
) -> impl futures_util::Stream<Item = Result<axum::body::Bytes, SseError>> + Send {
    futures_util::stream::once(async move {
        if drain.is_cancelled() {
            log_failure(&Err(SseError::Cancelled));
        }
    })
    .filter_map(|()| std::future::ready(None))
}

/// uvicorn's `Exception in ASGI application` line for a stream that fails: a stream at the end
/// of the drain (the task's `CancelledError`, which `run_asgi` logs after the stream's chunked
/// end, see [`cancelled`]), or an event `json.dumps` cannot write.
fn log_failure(item: &Result<axum::body::Bytes, SseError>) {
    let Err(error) = item else {
        return;
    };
    let line = match error {
        SseError::Cancelled => format!("CancelledError: {error}"),
        SseError::Encode(line) => line.clone(),
    };
    super::logging::exception(
        "uvicorn.error",
        "Exception in ASGI application
",
        &line,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_routes_are_found_by_their_endpoint() {
        let table = fastapi_compat::table::ROUTES
            .iter()
            .filter(|r| r.path.starts_with("/api/kd/") || r.path.starts_with("/api/yasno/"));
        let mut found = 0;
        for route in table {
            let api = KdYasno::of(route.name, route.path).expect("a KD or YASNO route");
            assert_eq!(route.class, RouteClass::Api, "{route:?}");
            assert_eq!(route.body, api.body(), "{route:?}");
            assert_eq!(route.method, api.method(), "{route:?}");
            found += 1;
        }
        assert_eq!(found, 31);
        assert_eq!(KdYasno::of("kd_status", "/api/yasno/status"), None);
        assert_eq!(KdYasno::of("status", "/status"), None);
    }

    /// The 422 errors `validated` gives a body that keeps a lone surrogate (`\ud800`).
    fn kept_errors<M: Model>(text: &str, slots: &[(&str, Slot)]) -> (bool, Vec<(String, String)>) {
        let bytes = text.replace('~', "\\ud800").into_bytes();
        let Some((value, marks)) = super::super::surrogate::kept(&bytes) else {
            panic!("no kept surrogate in {text}");
        };
        let read = Read {
            payload: Payload::Json(value),
            kept: Some(marks),
        };
        let mut errors = Vec::new();
        let model = validated::<M>(read, slots, &mut errors);
        let shown = errors
            .iter()
            .map(|e| (e.kind.to_string(), format!("{:?}", e.loc)))
            .collect();
        (model.is_some(), shown)
    }

    #[test]
    fn a_kept_lone_surrogate_is_validated_as_pydantic_does() {
        // An unconstrained `phone` takes it.
        let (ok, errors) = kept_errors::<LoginRequest>(r#"{"phone": "~"}"#, LOGIN);
        assert!(ok && errors.is_empty(), "{errors:?}");
        // A constrained field is `string_unicode` at its place, before the next field's errors.
        let (ok, errors) =
            kept_errors::<VerifyRequest>(r#"{"phone": 1, "code": "~", "x": 2}"#, VERIFY);
        assert!(!ok);
        let kinds: Vec<&str> = errors.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(kinds, ["string_type", "string_unicode", "extra_forbidden"]);
        // A key that holds one: a single error at `["body"]`.
        let (_, errors) = kept_errors::<SubscriptionCreate>(r#"{"ao": "1", "~": 2}"#, KD_CREATE);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].0, "string_unicode");
        // `model_post_init` does not run once a field failed.
        let (_, errors) = kept_errors::<SubscriptionCreate>(r#"{"label": "~"}"#, KD_CREATE);
        let kinds: Vec<&str> = errors.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(kinds, ["string_unicode"]);
        let (_, errors) = kept_errors::<AddressCreate>(r#"{"label": "~"}"#, YASNO_CREATE);
        let kinds: Vec<&str> = errors.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            kinds,
            [
                "missing",
                "missing",
                "missing",
                "missing",
                "missing",
                "string_unicode"
            ]
        );
    }
}
