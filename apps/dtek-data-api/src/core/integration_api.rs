//! The service integration routes of app/integration_api.py (`create_integration_router`, under
//! `/api/integrations/v1`; the bot and bootstrap routers it includes are slice R7's), the v2 routes
//! of app/grouped_integration_api.py (`create_grouped_integration_router`, under
//! `/api/integrations/v2`) and the admin integration routes of app/service_auth.py
//! (`create_integration_admin_router`, mounted with `dependencies=ADMIN` under
//! `/api/admin/integrations`; routes plan slice R6), over the core's service authenticator, address
//! service and integration store.
//!
//! What FastAPI, `PrivateRoute` and `IntegrationCompression` do around each endpoint is done
//! here, in FastAPI's order: the body of a body route is read and parsed first (a body `json.loads`
//! cannot read is FastAPI's 400, sent without `PRIVATE_HEADERS`; its `json_invalid` is
//! `PrivateRoute`'s 422); then `identity` (`auth.require(request, scope)` on the tracked blocking
//! pool: the 401, 403 and 429 with `PRIVATE_HEADERS`); then the path and query parameters and the
//! body model (`StateBatch`, `WatchBatch`, `TelegramUserStatus`, `SubscriptionImport`,
//! `IntegrationCreate`, `IntegrationUpdate`), any error being `PrivateRoute`'s
//! `422 {"detail": "Некоректні поля запиту"}`; then the endpoint, integration-api-rs's port, on the
//! tracked blocking pool (every endpoint is a `def`). Its value is written as FastAPI writes a
//! route without a response model (`jsonable_encoder`) with `PRIVATE_HEADERS`, a `JSONResponse` the
//! endpoint built with its worker thread's recursion budget, or the feed's own body; an
//! `HTTPException` gets `PRIVATE_HEADERS` merged into its headers, and an exception it does not
//! catch is main.py's 500. Last, under `/api/integrations` a JSON answer of at least 8192 bytes
//! gets `Vary: Accept-Encoding` and, when the first `Accept-Encoding` field accepts gzip,
//! `gzip.compress(body, 5, mtime=0)` on the tracked pool (core-runtime, byte for byte through stock
//! zlib, ADR-033 D2).

use std::sync::Arc;

use address_service_rs::port::api::AddressService;
use axum::extract::Request;
use axum::response::Response;
use core_runtime::gzip::{GZIP_LEVEL, GZIP_MINIMUM_BYTES, accepts_gzip, compress};
use core_runtime::private::{Outcome as Private, private_route};
use fastapi_compat::body::{ParseError, Payload, body_value, model_input, parse, undecodable};
use fastapi_compat::errors::{HttpException, exception_answer};
use fastapi_compat::json::{SYNC_LEVELS, json_response_within};
use fastapi_compat::query::{Bounds, Default as Absent, Field, Kind, Value, extract};
use fastapi_compat::serialize::{ResponseModel, endpoint_response};
use fastapi_compat::{BodyParam, Resolution, RouteClass, Router};
use integration_api_rs::port::api::{self as integration, Refusal, Written};
use notifications_rs::port::api::Record;
use py_value::{PyInt, PyValue};
use request_models::integration_api::{StateBatch, TelegramUserStatus, WatchBatch};
use request_models::service_auth::{IntegrationCreate, IntegrationUpdate};
use request_models::{ErrorDetail, Loc, Model};
use service_auth_rs::port::api::{RequireError, ServiceAuth};
use starlette_compat::RawHeaders;
use starlette_compat::headers::from_latin1;
use subscription_import_rs::port::api::model::{SubscriptionImport, validate_import};

use super::front::CoreScope;
use super::residue::internal;
use super::state::Service;
use super::surrogate::{Marks, Reread};
use crate::edge;

/// A route of the three routers, by its route in the original's table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntegrationApi {
    Import,
    TelegramStatus,
    Sources,
    Settlements,
    Streets,
    Addresses,
    States,
    Feed,
    State,
    Watches,
    Register,
    DeleteWatch,
    Changes,
    Status,
    GroupedChanges,
    GroupedAddresses,
    AdminList,
    AdminCreate,
    AdminUpdate,
    AdminRotate,
    AdminRevoke,
}

const V1: &str = "/api/integrations/v1";
const ADMIN: &str = "/api/admin/integrations";

impl IntegrationApi {
    /// The route of `fastapi_compat::table::ROUTES` by its endpoint and path template.
    pub fn of(name: &str, path: &str) -> Option<IntegrationApi> {
        use IntegrationApi as I;
        if let Some(rest) = path.strip_prefix(V1) {
            return Some(match (name, rest) {
                ("import_subscriptions", "/telegram/users/{telegram_id}/subscriptions/import") => {
                    I::Import
                }
                ("telegram_user_status", "/telegram/users/{telegram_id}/status") => {
                    I::TelegramStatus
                }
                ("sources", "/sources") => I::Sources,
                ("catalog_settlements", "/catalog/settlements") => I::Settlements,
                ("catalog_streets", "/catalog/streets") => I::Streets,
                ("addresses", "/addresses") => I::Addresses,
                ("states", "/states/batch") => I::States,
                ("state_feed", "/states/feed") => I::Feed,
                ("state", "/states/{address_id}") => I::State,
                ("watches", "/watches") => I::Watches,
                ("register_watches", "/watches") => I::Register,
                ("delete_watch", "/watches/{watch_id}") => I::DeleteWatch,
                ("changes", "/changes") => I::Changes,
                ("status", "/status") => I::Status,
                _ => return None,
            });
        }
        Some(match (name, path) {
            ("changes", "/api/integrations/v2/changes") => I::GroupedChanges,
            ("addresses", "/api/integrations/v2/addresses") => I::GroupedAddresses,
            ("integrations", ADMIN) => I::AdminList,
            ("create", ADMIN) => I::AdminCreate,
            ("update", "/api/admin/integrations/{client_id}") => I::AdminUpdate,
            ("rotate", "/api/admin/integrations/{client_id}/token") => I::AdminRotate,
            ("revoke", "/api/admin/integrations/{client_id}/token") => I::AdminRevoke,
            _ => return None,
        })
    }

    /// The body parameter (FastAPI reads the body of these routes only).
    fn body(self) -> BodyParam {
        use IntegrationApi as I;
        match self {
            I::Import | I::TelegramStatus | I::States | I::Register => BodyParam::Required,
            I::AdminCreate | I::AdminUpdate => BodyParam::Required,
            _ => BodyParam::None,
        }
    }

    /// The scope `identity` asks for; `None` for the admin routes (the admin gate's).
    fn scope(self) -> Option<&'static str> {
        use IntegrationApi as I;
        Some(match self {
            I::Import => "users:subscriptions-import",
            I::TelegramStatus => "users:telegram-status",
            I::Sources | I::Settlements | I::Streets | I::Addresses => "catalog:read",
            I::States | I::Feed | I::State | I::Status | I::GroupedAddresses => "states:read",
            I::Watches | I::Register | I::DeleteWatch => "watches:write",
            I::Changes | I::GroupedChanges => "changes:read",
            _ => return None,
        })
    }

    /// The path parameters, then the query parameters, of the endpoint.
    fn fields(self) -> (&'static [Field], &'static [Field]) {
        use IntegrationApi as I;
        match self {
            I::Import | I::TelegramStatus => (&[TELEGRAM_ID], &[]),
            I::Settlements => (&[], &[SOURCE_ID, Q, LIMIT, OFFSET]),
            I::Streets => (&[], &[SOURCE_ID, SETTLEMENT, Q, LIMIT, OFFSET]),
            I::Addresses => (&[], &ADDRESSES),
            I::Feed => (&[], &FEED),
            I::State => (&[ADDRESS_ID], &[]),
            I::DeleteWatch => (&[WATCH_ID], &[]),
            I::Changes => (&[], &CHANGES),
            I::GroupedChanges => (&[], &GROUPED_CHANGES),
            I::GroupedAddresses => (&[], &GROUPED_ADDRESSES),
            I::AdminList => (&[], &ADMIN_LIST),
            I::AdminUpdate | I::AdminRotate | I::AdminRevoke => (&[CLIENT_ID], &[]),
            _ => (&[], &[]),
        }
    }

    /// The method of the route's table entry, for resolving its path parameters.
    fn method(self) -> &'static str {
        use IntegrationApi as I;
        match self {
            I::Import | I::TelegramStatus | I::States | I::Register => "POST",
            I::AdminCreate | I::AdminRotate => "POST",
            I::AdminUpdate => "PATCH",
            I::DeleteWatch | I::AdminRevoke => "DELETE",
            _ => "GET",
        }
    }

    /// Whether `IntegrationCompression` sees the answer (`/api/integrations` and below).
    fn compressed(self) -> bool {
        self.scope().is_some()
    }
}

/// `app.db.MAX_SQL_INT`.
const MAX_SQL_INT: i64 = i64::MAX;

const fn int(
    name: &'static str,
    ge: i64,
    lt: Option<i64>,
    le: Option<i64>,
    default: Absent,
) -> Field {
    Field {
        name,
        kind: Kind::Int(Bounds {
            gt: None,
            ge: Some(ge),
            lt,
            le,
        }),
        default,
    }
}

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

const TELEGRAM_ID: Field = int("telegram_id", 1, Some(1 << 52), None, Absent::Required);
const CLIENT_ID: Field = Field {
    name: "client_id",
    kind: Kind::Str {
        min: None,
        max: None,
    },
    default: Absent::Required,
};
const SOURCE_ID: Field = text("source_id", Some(1), 64, Absent::Required);
const ADDRESS_ID: Field = text("address_id", Some(1), 128, Absent::Required);
const WATCH_ID: Field = text("watch_id", Some(1), 128, Absent::Required);
const OPTIONAL_SOURCE: Field = text("source_id", None, 64, Absent::None);
const Q: Field = text("q", None, 256, Absent::Str(""));
const SETTLEMENT: Field = text("settlement", None, 256, Absent::Str(""));
const LIMIT: Field = int("limit", 1, None, Some(100), Absent::Int(100));
const OFFSET: Field = int("offset", 0, None, Some(MAX_SQL_INT), Absent::Int(0));
const ADDRESSES: [Field; 6] = [
    OPTIONAL_SOURCE,
    text("settlement", None, 256, Absent::None),
    text("street", None, 256, Absent::None),
    Field {
        name: "include_retained",
        kind: Kind::Bool,
        default: Absent::Bool(false),
    },
    LIMIT,
    OFFSET,
];
const FEED: [Field; 6] = [
    Field {
        name: "order",
        kind: Kind::Literal(&["touch", "address"]),
        default: Absent::Str("touch"),
    },
    int("after", 0, None, Some(MAX_SQL_INT), Absent::None),
    int("since", 0, None, Some(MAX_SQL_INT), Absent::None),
    text("after_id", None, 128, Absent::None),
    int(
        "limit",
        1,
        None,
        Some(integration_db_rs::port::api::FEED_MAX_LIMIT),
        Absent::Int(100),
    ),
    OPTIONAL_SOURCE,
];
const CHANGES: [Field; 3] = [
    int("after", 0, None, Some(MAX_SQL_INT), Absent::Int(0)),
    LIMIT,
    OPTIONAL_SOURCE,
];
const GROUPED_CHANGES: [Field; 5] = [
    SOURCE_ID,
    int("group_after", 0, None, Some(MAX_SQL_INT), Absent::None),
    int("address_after", 0, None, Some(MAX_SQL_INT), Absent::None),
    int("epoch", 0, None, Some(MAX_SQL_INT), Absent::None),
    LIMIT,
];
const GROUPED_ADDRESSES: [Field; 3] =
    [SOURCE_ID, text("after", Some(1), 8192, Absent::None), LIMIT];
const ADMIN_LIST: [Field; 2] = [
    int("limit", 1, None, Some(500), Absent::Int(100)),
    int("offset", 0, None, Some(MAX_SQL_INT), Absent::Int(0)),
];

/// What the route gives back: Starlette's response, the exception line of main.py's 500, or a
/// request the core cannot answer as the original would.
pub(super) enum Outcome {
    Answer(starlette_compat::Response),
    Unhandled(String),
    NotPorted,
}

/// A `PrivateRoute` outcome as its answer.
pub(super) fn private(outcome: Private) -> Outcome {
    match private_route(outcome) {
        Ok(answer) => Outcome::Answer(answer),
        Err(e) => Outcome::Unhandled(e.exception_line()),
    }
}

pub(super) fn invalid() -> Outcome {
    private(Private::RequestValidation)
}

fn refused(refusal: Refusal) -> Outcome {
    match refusal {
        Refusal::Http {
            status,
            detail,
            headers,
        } => {
            let exception = HttpException {
                status,
                detail,
                headers,
            };
            match exception_answer(RouteClass::Private, exception) {
                Ok(answer) => Outcome::Answer(answer),
                Err(e) => Outcome::Unhandled(e.exception_line()),
            }
        }
        Refusal::Unhandled(line) => Outcome::Unhandled(line),
    }
}

/// What the endpoint returned, as FastAPI writes it.
fn written(found: Written) -> Outcome {
    let response = match found {
        Written::Value(status, content) => endpoint_response(
            ResponseModel::None,
            RouteClass::Private,
            status,
            &content,
            &RawHeaders::new(),
        ),
        Written::Json(content) => json_response_within(&content, 200, &[], SYNC_LEVELS),
        Written::Raw(body) => {
            starlette_compat::response::response(200, body, &[], Some("application/json"))
                .map_err(fastapi_compat::errors::Unhandled::from)
        }
    };
    match response {
        Ok(response) => private(Private::Answer(response)),
        Err(e) => Outcome::Unhandled(e.exception_line()),
    }
}

/// A JSON body as `request.json()` reads it, before the dependencies (see client_api.rs `read`):
/// its payload; `Kept` with the value whose lone surrogates are written as their marks when
/// `json.loads` keeps one; or the answer that replaces everything after.
pub(super) enum Read {
    Payload(Payload),
    Kept(PyValue, Marks),
}

pub(super) fn read(headers: &[(Vec<u8>, Vec<u8>)], bytes: Vec<u8>) -> Result<Read, Outcome> {
    match parse(headers, bytes.clone()) {
        Ok(payload) => Ok(Read::Payload(payload)),
        Err(ParseError::Undecodable) => Err(Outcome::Answer(undecodable())),
        Err(ParseError::JsonInvalid { .. }) => Err(invalid()),
        Err(ParseError::LoneSurrogate) => match super::surrogate::reread(&bytes) {
            Reread::Value(value) => Ok(Read::Payload(Payload::Json(value))),
            Reread::Undecodable => Err(Outcome::Answer(undecodable())),
            Reread::Invalid(_) => Err(invalid()),
            Reread::Parses => match super::surrogate::kept(&bytes) {
                Some((value, marks)) => Ok(Read::Kept(value, marks)),
                None => Err(Outcome::NotPorted),
            },
            Reread::NotPorted => Err(Outcome::NotPorted),
        },
    }
}

/// The body's value for the route's model, its errors added to `errors`.
pub(super) fn body_input(payload: Payload, errors: &mut Vec<ErrorDetail>) -> Option<PyValue> {
    let value = match body_value(payload, BodyParam::Required) {
        Ok(Some(value)) => value,
        Ok(None) => return None,
        Err(e) => {
            errors.push(e);
            return None;
        }
    };
    match model_input(&value) {
        Ok(input) => Some(input.clone()),
        Err(e) => {
            errors.push(e);
            None
        }
    }
}

pub(super) fn validated<M: Model>(value: &PyValue, errors: &mut Vec<ErrorDetail>) -> Option<M> {
    match M::validate_body(value, &[Loc::Key("body".into())]) {
        Ok(body) => Some(body),
        Err(found) => {
            errors.extend(found);
            None
        }
    }
}

/// The error that stands for a refused body (`PrivateRoute`'s 422 shows none of them).
pub(super) fn refusal() -> ErrorDetail {
    ErrorDetail {
        kind: "string_unicode",
        loc: vec![Loc::Key("body".into())],
        msg: "Input should be a valid string, unable to parse raw data as a unicode string".into(),
    }
}

/// A validated body of the route; `Kept*` when the value keeps a lone surrogate in a place its
/// model takes it (measured on the original: a `StrictStr` item of a list without a length
/// constraint, `StateBatch.address_ids` and `ImportAddress.external_ids`; every other `str` field
/// of these models has a length constraint or a validator that refuses it).
enum Body {
    States(StateBatch),
    KeptStates(StateBatch),
    Register(WatchBatch),
    Status(TelegramUserStatus),
    Import(SubscriptionImport),
    KeptImport(bool),
    Create(IntegrationCreate),
    Update(IntegrationUpdate),
}

fn validate(route: IntegrationApi, read: Read, errors: &mut Vec<ErrorDetail>) -> Option<Body> {
    use IntegrationApi as I;
    let (value, marks) = match read {
        Read::Payload(payload) => (body_input(payload, errors)?, None),
        Read::Kept(value, marks) => (body_input(Payload::Json(value), errors)?, Some(marks)),
    };
    let marked = |text: &str| marks.as_ref().is_some_and(|m| m.in_text(text));
    let body = match route {
        I::States => {
            let body: StateBatch = validated(&value, errors)?;
            match body.address_ids.iter().any(|id| marked(id)) {
                true => Body::KeptStates(body),
                false => Body::States(body),
            }
        }
        I::Import => match validate_import(&value) {
            Ok(body) => {
                let fields = body.addresses.iter().flat_map(|a| {
                    [
                        &a.source_id,
                        &a.settlement,
                        &a.street,
                        &a.building,
                        &a.label,
                    ]
                });
                if fields.into_iter().any(|t| marked(t)) {
                    errors.push(refusal());
                    return None;
                }
                let ids = body.addresses.iter().flat_map(|a| a.external_ids.iter());
                match ids.into_iter().any(|t| marked(t)) {
                    true => Body::KeptImport(body.dry_run),
                    false => Body::Import(body),
                }
            }
            Err(_) => {
                errors.push(refusal());
                return None;
            }
        },
        // Every `str` these models take has a length constraint or a validator that refuses a
        // lone surrogate.
        _ if marks.is_some() => {
            errors.push(refusal());
            return None;
        }
        I::Register => Body::Register(validated(&value, errors)?),
        I::TelegramStatus => Body::Status(validated(&value, errors)?),
        I::AdminCreate => Body::Create(validated(&value, errors)?),
        _ => Body::Update(validated(&value, errors)?),
    };
    Some(body)
}

/// What the routes reach of the core's state, shared with the blocking jobs.
#[derive(Clone)]
struct Ctx {
    service: Arc<Service>,
    auth: Arc<ServiceAuth>,
    env: notifications_rs::port::api::Env,
    blocking: blocking_pool::BlockingPool,
}

impl Ctx {
    fn manager(&self) -> &AddressService {
        &self.service.addresses
    }

    /// `def` work on the tracked blocking pool, as FastAPI runs it in its thread pool.
    async fn sync<T: Send + 'static>(
        &self,
        work: impl FnOnce(Ctx) -> Result<T, Refusal> + Send + 'static,
    ) -> Result<T, Refusal> {
        let ctx = self.clone();
        let ran = self.blocking.run(move || work(ctx)).await;
        ran.unwrap_or_else(|e| Err(Refusal::Unhandled(format!("RuntimeError: {e}"))))
    }
}

/// The request's `Authorization` field (latin-1, the first one) and `request.client.host`.
#[derive(Clone)]
pub(super) struct Who {
    pub(super) authorization: Option<String>,
    pub(super) host: Option<String>,
}

/// `auth.require(request, scope)`.
fn require(auth: &ServiceAuth, who: &Who, scope: &str) -> Result<Record, Refusal> {
    let request = service_auth_rs::port::api::Request {
        authorization: who.authorization.as_deref(),
        client_host: who.host.as_deref(),
    };
    auth.require(&request, scope).map_err(|e| match e {
        RequireError::Http(e) => Refusal::Http {
            status: e.status,
            detail: PyValue::Str(e.detail),
            headers: e.headers,
        },
        RequireError::Py(e) => Refusal::Unhandled(format!("{}: {}", e.class, e.message)),
    })
}

/// The answer of `route` to an admitted, routed request of core mode whose body
/// `front::route` has let through `BodyLimitMiddleware`.
pub async fn answer(route: IntegrationApi, core: Arc<super::Core>, request: Request) -> Response {
    let route_path = edge::route_path(&request).unwrap_or_default();
    let scope = request.extensions().get::<CoreScope>();
    let (path, query) = (
        scope.map(|s| s.path.clone()).unwrap_or_default(),
        scope.map(|s| from_latin1(&s.query)).unwrap_or_default(),
    );
    let head = edge::gated(&request).map(|gated| Arc::clone(&gated.head));
    let (Some(state), Some(head)) = (core.state.as_ref(), head) else {
        return crate::core::unproxied(request).await;
    };
    let ctx = Ctx {
        service: Arc::clone(&state.module.service),
        auth: Arc::clone(&state.module.service_auth),
        env: super::state::store_env(&state.wiring),
        blocking: core.blocking_pool(),
    };
    let field = |name: &[u8]| {
        let found = head
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name));
        found.map(|(_, value)| from_latin1(value))
    };
    let who = Who {
        authorization: field(b"authorization"),
        host: head.client.clone(),
    };
    let accept = field(b"accept-encoding").unwrap_or_default();
    // FastAPI reads the body of a route with a body parameter only.
    let (request, bytes) = if route.body() != BodyParam::None {
        let (parts, received) = request.into_parts();
        let bytes = match axum::body::to_bytes(received, usize::MAX).await {
            Ok(bytes) => bytes.to_vec(),
            Err(e) => {
                let request = Request::from_parts(parts, axum::body::Body::empty());
                return internal(request, &route_path, &format!("OSError: {e}"));
            }
        };
        (Request::from_parts(parts, axum::body::Body::empty()), bytes)
    } else {
        (request, Vec::new())
    };
    let params = match Router::app().resolve(route.method(), &path) {
        Resolution::Found { params, .. } => params,
        _ => return crate::core::unproxied(request).await,
    };
    let pairs = fastapi_compat::query::parse_qsl(&query, None).unwrap_or_default();
    let outcome = endpoint(route, &ctx, who, &head.headers, bytes, &params, &pairs).await;
    match outcome {
        Outcome::Answer(response) if route.compressed() => {
            let response = compression(response, &accept, &ctx.blocking).await;
            match response {
                Ok(response) => edge::answer(request, response, route_path).await,
                Err(line) => internal(request, &route_path, &line),
            }
        }
        Outcome::Answer(response) => edge::answer(request, response, route_path).await,
        Outcome::Unhandled(line) => internal(request, &route_path, &line),
        Outcome::NotPorted => crate::core::unproxied(request).await,
    }
}

/// `IntegrationCompression._send`: a JSON answer of at least 8192 bytes without a
/// `Content-Encoding` gets `Vary: Accept-Encoding` (`add_vary_header`), and, when `accept` (the
/// request's first `Accept-Encoding` field) accepts gzip, its body `gzip.compress(body, 5,
/// mtime=0)` on the tracked pool with `Content-Encoding: gzip` and the new `Content-Length`.
pub(super) async fn compression(
    mut response: starlette_compat::Response,
    accept: &str,
    blocking: &blocking_pool::BlockingPool,
) -> Result<starlette_compat::Response, String> {
    let headers = &response.headers;
    let json = headers
        .get("content-type")
        .is_some_and(|value| value.starts_with(b"application/json"));
    if headers.get("content-encoding").is_some()
        || !json
        || response.body.len() < GZIP_MINIMUM_BYTES
    {
        return Ok(response);
    }
    let vary = match response.headers.get("vary") {
        Some(existing) => [existing, b", Accept-Encoding"].concat(),
        None => b"Accept-Encoding".to_vec(),
    };
    response.headers.set("vary", vary);
    if accepts_gzip(accept) {
        let body = std::mem::take(&mut response.body);
        let packed = blocking.run(move || compress(&body, GZIP_LEVEL)).await;
        let packed = packed.map_err(|e| format!("RuntimeError: {e}"))?;
        response.body = packed.map_err(|e| format!("OSError: {e}"))?;
        response.headers.set("content-encoding", "gzip");
        response
            .headers
            .set("content-length", response.body.len().to_string());
    }
    Ok(response)
}

/// The validated parameters of a request, in the endpoint's order.
pub(super) struct Params(pub(super) Vec<Value>);

impl Params {
    pub(super) fn int(&self, i: usize) -> Option<i64> {
        match self.0.get(i) {
            Some(Value::Int(n)) => Some(n.saturating_i64()),
            _ => None,
        }
    }

    pub(super) fn text(&self, i: usize) -> Option<String> {
        match self.0.get(i) {
            Some(Value::Str(text)) => Some(text.clone()),
            _ => None,
        }
    }

    fn flag(&self, i: usize) -> bool {
        matches!(self.0.get(i), Some(Value::Bool(true)))
    }

    fn value(&self, i: usize) -> PyValue {
        match self.0.get(i) {
            Some(Value::Int(n)) => PyValue::Int(n.clone()),
            _ => PyValue::Int(PyInt::Small(0)),
        }
    }
}

/// Reading the body, `identity`, validation, then the endpoint and its answer.
async fn endpoint(
    route: IntegrationApi,
    ctx: &Ctx,
    who: Who,
    headers: &[(Vec<u8>, Vec<u8>)],
    bytes: Vec<u8>,
    path_params: &[(&'static str, String)],
    pairs: &[(String, String)],
) -> Outcome {
    // `request.json()` comes before the dependencies and the parameters.
    let body = match route.body() {
        BodyParam::None => None,
        _ => match read(headers, bytes) {
            Ok(read) => Some(read),
            Err(outcome) => return outcome,
        },
    };
    // `identity`: `auth.require(request, scope)` (a `def` dependency).
    let mut principal = None;
    if let Some(scope) = route.scope() {
        let w = who.clone();
        match ctx.sync(move |c| require(&c.auth, &w, scope)).await {
            Ok(found) => principal = Some(found),
            Err(refusal) => return refused(refusal),
        }
    }
    let mut errors = Vec::new();
    let (path_fields, query_fields) = route.fields();
    let mut values = extract("path", path_params, path_fields, &mut errors);
    values.extend(extract("query", pairs, query_fields, &mut errors));
    let body = body.and_then(|read| validate(route, read, &mut errors));
    if !errors.is_empty() {
        return invalid();
    }
    let params = Params(
        values
            .into_iter()
            .map(|v| v.unwrap_or(Value::None))
            .collect(),
    );
    let token = who
        .authorization
        .as_deref()
        .and_then(admin_auth_rs::port::api::bearer_token)
        .unwrap_or_default();
    let principal = principal.unwrap_or_default();
    let found = ctx
        .sync(move |c| run(route, &c, &principal, &token, &params, body))
        .await;
    match found {
        Ok(Some(found)) => written(found),
        Ok(None) => Outcome::NotPorted,
        Err(refusal) => refused(refusal),
    }
}

/// The endpoint itself, after `identity` and validation; `None` for what is not ported.
fn run(
    route: IntegrationApi,
    c: &Ctx,
    p: &Record,
    token: &str,
    q: &Params,
    body: Option<Body>,
) -> Result<Option<Written>, Refusal> {
    use IntegrationApi as I;
    use integration::grouped;
    let m = c.manager();
    let text = |i: usize| q.text(i).unwrap_or_default();
    let found = match (route, body) {
        (I::Import, Some(Body::Import(body))) => {
            let id = q.int(0).unwrap_or(0);
            integration::import_subscriptions(p, m, c.env.clone(), token, id, &body)
        }
        (I::Import, Some(Body::KeptImport(dry_run))) => {
            kept_import(p, m, c.env.clone(), token, dry_run)
        }
        (I::TelegramStatus, Some(Body::Status(body))) => {
            let id = q.int(0).unwrap_or(0);
            integration::telegram_user_status(p, m, c.env.clone(), token, id, body.blocked)
        }
        (I::Sources, _) => integration::sources(p, m),
        (I::Settlements, _) => {
            let (limit, offset) = (q.int(2).unwrap_or(100), q.int(3).unwrap_or(0));
            integration::catalog_settlements(p, m, &text(0), &text(1), limit, offset)
        }
        (I::Streets, _) => {
            let (source_id, settlement, query) = (text(0), text(1), text(2));
            let query = integration::StreetsQuery {
                source_id: &source_id,
                settlement: &settlement,
                q: &query,
                limit: q.int(3).unwrap_or(100),
                offset: q.int(4).unwrap_or(0),
            };
            integration::catalog_streets(p, m, &query)
        }
        (I::Addresses, _) => {
            let (source_id, settlement, street) = (q.text(0), q.text(1), q.text(2));
            let query = integration::AddressesQuery {
                source_id: source_id.as_deref(),
                settlement: settlement.as_deref(),
                street: street.as_deref(),
                include_retained: q.flag(3),
                limit: q.int(4).unwrap_or(100),
                offset: q.int(5).unwrap_or(0),
            };
            integration::addresses(p, m, &query)
        }
        (I::States, Some(Body::States(body))) => integration::states(p, m, &body.address_ids),
        (I::States, Some(Body::KeptStates(body))) => kept_states(p, m, &body),
        (I::Feed, _) => {
            let (order, after_id, source_id) = (text(0), q.text(3), q.text(5));
            let query = integration::FeedQuery {
                order: &order,
                after: q.int(1),
                since: q.int(2),
                after_id: after_id.as_deref(),
                limit: q.int(4).unwrap_or(100),
                source_id: source_id.as_deref(),
            };
            integration::state_feed(p, m, &query)
        }
        (I::State, _) => integration::state(p, m, &text(0)),
        (I::Watches, _) => integration::watches(p, m),
        (I::Register, Some(Body::Register(body))) => {
            integration::register_watches(p, m, token, &body)
        }
        (I::DeleteWatch, _) => integration::delete_watch(p, m, &text(0)),
        (I::Changes, _) => {
            let source_id = q.text(2);
            let (after, limit) = (q.int(0).unwrap_or(0), q.int(1).unwrap_or(100));
            integration::changes(p, m, after, limit, source_id.as_deref())
        }
        (I::Status, _) => integration::status(p, m),
        (I::GroupedChanges, _) => {
            let at = grouped::Cursor {
                group_after: q.int(1),
                address_after: q.int(2),
                epoch: q.int(3),
            };
            grouped::changes(p, m, &text(0), at, q.int(4).unwrap_or(100))
        }
        (I::GroupedAddresses, _) => {
            let after = q.text(1);
            grouped::addresses(p, m, &text(0), after.as_deref(), q.int(2).unwrap_or(100))
        }
        (I::AdminList, _) => integration::admin::integrations(&c.auth, &q.value(0), &q.value(1)),
        (I::AdminCreate, Some(Body::Create(body))) => integration::admin::create(&c.auth, m, &body),
        (I::AdminUpdate, Some(Body::Update(body))) => {
            integration::admin::update(&c.auth, m, &text(0), &body)
        }
        (I::AdminRotate, _) => integration::admin::rotate(&c.auth, &text(0)),
        (I::AdminRevoke, _) => integration::admin::revoke(&c.auth, &text(0)),
        _ => Err(Refusal::Unhandled("TypeError: no body".into())),
    };
    found.map(Some)
}

/// `POST /states/batch` with a body whose `address_ids` keep a lone surrogate: the store binds
/// each id to its lookup, and sqlite3's `UnicodeEncodeError` (a `ValueError`) is
/// `integration_errors`' 422 — unless the integration has no permitted source, when nothing is
/// looked up and the answer is the empty batch at the cursor (measured on the original).
fn kept_states(
    principal: &Record,
    m: &AddressService,
    body: &StateBatch,
) -> Result<Written, Refusal> {
    let permitted = integration::permitted_sources(principal, m)?;
    if !permitted.is_empty() {
        return Err(Refusal::Http {
            status: 422,
            detail: PyValue::Str(integration::BAD_PARAMETERS.to_string()),
            headers: Vec::new(),
        });
    }
    integration::states(principal, m, &body.address_ids)
}

/// `POST /telegram/users/{id}/subscriptions/import` with a body whose `external_ids` keep a lone
/// surrogate: `SubscriptionImporter(manager, auth)` makes its tables as for any import, then
/// `run_on_connection` checks the identity again inside the transaction (a snapshot for a
/// preview), reads the integration's grant, and binds every external id to its mapping lookup,
/// where sqlite3's `UnicodeEncodeError` (a `ValueError`) is `integration_errors`' 422; nothing is
/// written before it (measured on the original).
fn kept_import(
    principal: &Record,
    m: &AddressService,
    env: notifications_rs::port::api::Env,
    token: &str,
    dry_run: bool,
) -> Result<Written, Refusal> {
    use subscription_import_rs::port::api::{IMPORT_SCOPE, SCHEMA};
    let client = match principal.get("id") {
        Some(PyValue::Str(id)) => id.clone(),
        _ => return Err(Refusal::Unhandled("KeyError: 'id'".into())),
    };
    let db = Arc::clone(&m.parent.db);
    let check = |conn: &rusqlite::Connection| {
        service_auth_rs::port::api::authorize_mutation(conn, &client, token, IMPORT_SCOPE)?;
        let sql = "SELECT allowed_sources FROM integration_clients WHERE id=?";
        let found = conn.query_row(sql, [&client], |r| r.get::<_, rusqlite::types::Value>(0));
        let text = match found {
            Ok(rusqlite::types::Value::Text(text)) => text,
            Ok(_) | Err(rusqlite::Error::QueryReturnedNoRows) => {
                let message = "'NoneType' object is not subscriptable";
                return Err(py_value::PyError::new("TypeError", message));
            }
            Err(e) => return Err(db_rs::port::api::sqlite_error(e)),
        };
        // `set(json.loads(...))`: a JSON error is a ValueError, an item a set cannot hold a TypeError.
        let grant = py_value::loads(&text)
            .map_err(|_| py_value::PyError::new("JSONDecodeError", "the stored grant"))?;
        let items = grant.iter_items()?;
        if let Some(item) = items
            .iter()
            .find(|i| matches!(i, PyValue::List(_) | PyValue::Dict(_)))
        {
            let message = format!("unhashable type: '{}'", item.type_name());
            return Err(py_value::PyError::new("TypeError", message));
        }
        Err(py_value::PyError::new(
            "UnicodeEncodeError",
            "surrogates not allowed",
        ))
    };
    let found = client_db_rs::port::api::ClientStore::with_env(Arc::clone(&db), env)
        .and_then(|_| db.transaction(|conn| notifications_rs::port::api::run(conn, SCHEMA, vec![])))
        .and_then(|_| match dry_run {
            true => db.snapshot_read(check),
            false => db.transaction(check),
        });
    match found {
        Ok(()) => Err(Refusal::Unhandled(
            "UnicodeEncodeError: surrogates not allowed".into(),
        )),
        Err(e) => Err(integration::integration_error(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_routes_are_found_by_their_endpoint_and_path() {
        let table = fastapi_compat::table::ROUTES.iter().filter(|r| {
            (r.path.starts_with("/api/integrations/") || r.path.starts_with(ADMIN))
                && IntegrationApi::of(r.name, r.path).is_some()
        });
        let mut found = 0;
        for route in table {
            let api = IntegrationApi::of(route.name, route.path).expect("an integration route");
            assert_eq!(route.class, RouteClass::Private, "{route:?}");
            assert_eq!(route.body, api.body(), "{route:?}");
            assert_eq!(route.method, api.method(), "{route:?}");
            found += 1;
        }
        assert_eq!(found, 21);
        // The bot and bootstrap routes under the same prefix are slice R7's.
        let v1 = fastapi_compat::table::ROUTES
            .iter()
            .filter(|r| r.path.starts_with("/api/integrations/v1/"))
            .filter(|r| IntegrationApi::of(r.name, r.path).is_none())
            .count();
        assert!(v1 > 0);
    }

    /// The bodies a kept lone surrogate leaves: `StateBatch.address_ids` and
    /// `ImportAddress.external_ids` take it, every other `str` refuses it.
    #[test]
    fn kept_surrogates_follow_the_models() {
        let headers = [(b"content-type".to_vec(), b"application/json".to_vec())];
        let body = |route: IntegrationApi, data: &[u8]| {
            let mut errors = Vec::new();
            let read = match read(&headers, data.to_vec()) {
                Ok(read) => read,
                Err(_) => return "answered",
            };
            match validate(route, read, &mut errors) {
                Some(Body::KeptStates(_)) => "kept states",
                Some(Body::KeptImport(_)) => "kept import",
                Some(_) => "valid",
                None => "invalid",
            }
        };
        use IntegrationApi as I;
        assert_eq!(
            body(I::States, br#"{"address_ids": ["\ud800"]}"#),
            "kept states"
        );
        assert_eq!(
            body(I::States, br#"{"address_ids": ["a\ud800b", "x"]}"#),
            "kept states"
        );
        assert_eq!(
            body(I::States, br#"{"address_ids": ["x"], "\ud800": 1}"#),
            "invalid"
        );
        assert_eq!(
            body(I::States, br#"{"address_ids": [["\ud800"]]}"#),
            "invalid"
        );
        assert_eq!(
            body(
                I::States,
                br#"{"address_ids": ["\ud800"], "address_ids": ["x"]}"#
            ),
            "valid"
        );
        let address = r#"{"source_id": "dtek-kyiv", "street": "s", "building": "1", "external_ids": ["e\ud800"]}"#;
        let import = format!(r#"{{"addresses": [{address}]}}"#);
        assert_eq!(body(I::Import, import.as_bytes()), "kept import");
        let label = import.replace(
            r#""building": "1""#,
            r#""building": "1", "label": "\ud800""#,
        );
        assert_eq!(body(I::Import, label.as_bytes()), "invalid");
        for (route, data) in [
            (
                I::Register,
                &br#"{"watches": [{"source_id": "s", "street": "\ud800"}]}"#[..],
            ),
            (I::TelegramStatus, br#"{"blocked": "\ud800"}"#),
            (I::AdminCreate, br#"{"name": "n", "scopes": ["\ud800"]}"#),
            (I::AdminUpdate, br#"{"allowed_sources": ["\ud800"]}"#),
        ] {
            assert_eq!(body(route, data), "invalid", "{route:?}");
        }
    }
}
