//! The Telegram bot routes of app/bot_api.py (`create_bot_router`) and the bootstrap routes of
//! app/subscription_bootstrap.py (`create_bootstrap_router`), both included by
//! `create_integration_router` under `/api/integrations/v1` (routes plan slice R7), over the
//! core's service authenticator and address service: bot-api-rs's port.
//!
//! What FastAPI, `PrivateRoute`, `BoundedBootstrapRoute` and `IntegrationCompression` do around
//! each endpoint is done here, in FastAPI's order, as [`super::integration_api`] does it: the body
//! of a body route is read and parsed first; then `identity` (`auth.require(request, scope)` on
//! the tracked blocking pool) and the store dependency (`get_store`: the router's one bot store,
//! [`bot_api_rs::port::api::Shared`]; the bootstrap router's `store`: a `SubscriptionBootstrap`
//! made for each request); then the path and query parameters and the body model (`BotProfile`,
//! `BotSubscriptionCreate`, `BotSubscriptionUpdate`, `BootstrapRequest`), any error being
//! `PrivateRoute`'s constant 422; then the endpoint. `POST /telegram/bootstrap` authenticates
//! before anything else (`BoundedBootstrapRoute`: its `HTTPException` with `PRIVATE_HEADERS`,
//! before a byte of the body is looked at). The long poll (`GET /telegram/changes`), the
//! buildings picker and a new house's state (`GET /catalog/building-state`, merged from
//! fix/live-building-state, stage O step O0.2) are `async` endpoints and run on the runtime,
//! their reads on the tracked pool;
//! every other endpoint is a `def` and runs on the tracked pool. Last, every answer under
//! `/api/integrations` goes through `IntegrationCompression` (gzip of JSON of at least 8192 bytes,
//! case 5-integration-bot-155).

use std::sync::Arc;

use axum::extract::Request;
use axum::response::Response;
use bot_api_rs::port::api::{self as bot, Answer, Caller, Refusal, Written};
use core_runtime::disconnect::HyperDisconnect;
use core_runtime::private::Outcome as Private;
use fastapi_compat::body::{Bootstrap, Payload, bounded_bootstrap};
use fastapi_compat::errors::{HttpException, exception_answer};
use fastapi_compat::json::{SYNC_LEVELS, json_response_within};
use fastapi_compat::query::{Bounds, Default as Absent, Field, Kind, Value, extract};
use fastapi_compat::serialize::{ResponseModel, endpoint_response};
use fastapi_compat::{BodyParam, Resolution, RouteClass, Router};
use notifications_rs::port::api::Record;
use py_value::{PyError, PyValue};
use request_models::ErrorDetail;
use request_models::bot_api::{BotProfile, BotSubscriptionCreate, BotSubscriptionUpdate};
use service_auth_rs::port::api::{RequireError, ServiceAuth};
use starlette_compat::RawHeaders;
use starlette_compat::headers::from_latin1;
use subscription_bootstrap_rs::port::api::{
    BOOTSTRAP_SCOPE, BootstrapError, BootstrapRequest, MAX_BOOTSTRAP_BYTES,
};

use super::front::CoreScope;
use super::integration_api::{
    Outcome, Params, Read, Who, body_input, compression, invalid, private, read, refusal, validated,
};
use super::residue::internal;
use super::state::Service;
use super::surrogate::Marks;
use crate::edge;

/// A route of the two routers, by its route in the original's table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BotApi {
    Changes,
    Bot,
    GetUser,
    PutUser,
    Subscriptions,
    Subscription,
    Create,
    Update,
    Delete,
    Buildings,
    BuildingState,
    Schedule,
    BootstrapStatus,
    BootstrapApply,
}

const V1: &str = "/api/integrations/v1";
/// The logger of app/bot_api.py.
const LOGGER: &str = "power.bot_api";

impl BotApi {
    /// The route of `fastapi_compat::table::ROUTES` by its endpoint and path template.
    pub fn of(name: &str, path: &str) -> Option<BotApi> {
        use BotApi as B;
        let rest = path.strip_prefix(V1)?;
        let users = "/telegram/users/{telegram_id}";
        let one = "/telegram/users/{telegram_id}/subscriptions/{subscription_id}";
        Some(match (name, rest) {
            ("changes", "/telegram/changes") => B::Changes,
            ("bot_metadata", "/telegram/bot") => B::Bot,
            ("get_user", r) if r == users => B::GetUser,
            ("upsert_user", r) if r == users => B::PutUser,
            ("subscriptions", "/telegram/users/{telegram_id}/subscriptions") => B::Subscriptions,
            ("create_subscription", "/telegram/users/{telegram_id}/subscriptions") => B::Create,
            ("subscription", r) if r == one => B::Subscription,
            ("update_subscription", r) if r == one => B::Update,
            ("delete_subscription", r) if r == one => B::Delete,
            ("buildings", "/catalog/buildings") => B::Buildings,
            ("building_state", "/catalog/building-state") => B::BuildingState,
            ("regional_schedule", "/sources/{source_id}/schedule") => B::Schedule,
            ("get_status", "/telegram/bootstrap") => B::BootstrapStatus,
            ("apply", "/telegram/bootstrap") => B::BootstrapApply,
            _ => return None,
        })
    }

    /// The body parameter (FastAPI reads the body of these routes only).
    fn body(self) -> BodyParam {
        use BotApi as B;
        match self {
            B::PutUser | B::Create | B::Update | B::BootstrapApply => BodyParam::Required,
            _ => BodyParam::None,
        }
    }

    /// The route class: `BoundedBootstrapRoute` for the bootstrap router, else `PrivateRoute`.
    fn class(self) -> RouteClass {
        match self {
            BotApi::BootstrapStatus | BotApi::BootstrapApply => RouteClass::BoundedBootstrap,
            _ => RouteClass::Private,
        }
    }

    /// The scope `identity` asks for (`POST /telegram/bootstrap`'s is asked by its route class).
    fn scope(self) -> &'static str {
        use BotApi as B;
        match self {
            B::Changes | B::Schedule | B::BuildingState => bot::STATES,
            B::Bot | B::GetUser | B::Subscriptions | B::Subscription => bot::READ,
            B::BootstrapStatus => bot::READ,
            B::PutUser | B::Create | B::Update | B::Delete => bot::WRITE,
            B::Buildings => bot::CATALOG,
            B::BootstrapApply => BOOTSTRAP_SCOPE,
        }
    }

    /// The path parameters, then the query parameters, of the endpoint.
    fn fields(self) -> (&'static [Field], &'static [Field]) {
        use BotApi as B;
        match self {
            B::Changes => (&[], &CHANGES),
            B::GetUser | B::PutUser | B::Create => (&[TELEGRAM_ID], &[]),
            B::Subscriptions => (&[TELEGRAM_ID], &[PAGE_LIMIT, OFFSET]),
            B::Subscription | B::Update | B::Delete => (&[TELEGRAM_ID, SUBSCRIPTION_ID], &[]),
            B::Buildings => (&[], &BUILDINGS),
            B::BuildingState => (&[], &BUILDING_STATE),
            B::Schedule => (&[SOURCE_ID], &[]),
            _ => (&[], &[]),
        }
    }

    /// The method of the route's table entry, for resolving its path parameters.
    fn method(self) -> &'static str {
        use BotApi as B;
        match self {
            B::PutUser => "PUT",
            B::Create | B::BootstrapApply => "POST",
            B::Update => "PATCH",
            B::Delete => "DELETE",
            _ => "GET",
        }
    }
}

/// `app.db.MAX_SQL_INT`.
const MAX_SQL_INT: i64 = i64::MAX;

const fn int(name: &'static str, bounds: Bounds, default: Absent) -> Field {
    Field {
        name,
        kind: Kind::Int(bounds),
        default,
    }
}

const fn bounds(gt: Option<i64>, ge: Option<i64>, lt: Option<i64>, le: Option<i64>) -> Bounds {
    Bounds { gt, ge, lt, le }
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

const TELEGRAM_ID: Field = int(
    "telegram_id",
    bounds(None, Some(1), Some(1 << 52), None),
    Absent::Required,
);
const SUBSCRIPTION_ID: Field = int(
    "subscription_id",
    bounds(None, Some(1), None, Some(MAX_SQL_INT)),
    Absent::Required,
);
const PAGE_LIMIT: Field = int(
    "limit",
    bounds(None, Some(1), None, Some(1000)),
    Absent::Int(100),
);
const OFFSET: Field = int(
    "offset",
    bounds(None, Some(0), None, Some(MAX_SQL_INT)),
    Absent::Int(0),
);
const SOURCE_ID: Field = text("source_id", Some(1), 64, Absent::Required);
const CHANGES: [Field; 4] = [
    int(
        "regional_after",
        bounds(None, Some(0), None, Some(MAX_SQL_INT)),
        Absent::None,
    ),
    int(
        "address_after",
        bounds(None, Some(0), None, Some(MAX_SQL_INT)),
        Absent::None,
    ),
    int(
        "epoch",
        bounds(Some(0), None, None, Some(MAX_SQL_INT)),
        Absent::None,
    ),
    int(
        "wait_seconds",
        bounds(None, Some(0), None, Some(25)),
        Absent::Int(20),
    ),
];
const BUILDINGS: [Field; 6] = [
    SOURCE_ID,
    text("settlement", None, 256, Absent::Str("")),
    text("street", None, 256, Absent::Str("")),
    text("q", None, 128, Absent::Str("")),
    int(
        "limit",
        bounds(None, Some(1), None, Some(100)),
        Absent::Int(100),
    ),
    OFFSET,
];

const BUILDING_STATE: [Field; 4] = [
    SOURCE_ID,
    text("settlement", None, 256, Absent::Str("")),
    text("street", None, 256, Absent::Str("")),
    text("building", Some(1), 64, Absent::Required),
];

/// The answer of an `HTTPException` of a route of `class`.
fn refused(class: RouteClass, refusal: Refusal) -> Outcome {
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
            match exception_answer(class, exception) {
                Ok(answer) => Outcome::Answer(answer),
                Err(e) => Outcome::Unhandled(e.exception_line()),
            }
        }
        Refusal::Unhandled(line) => Outcome::Unhandled(line),
    }
}

/// What the endpoint returned, as FastAPI writes it.
fn written(class: RouteClass, found: Written) -> Outcome {
    let response = match found {
        Written::Value(status, content) => endpoint_response(
            ResponseModel::None,
            class,
            status,
            &content,
            &RawHeaders::new(),
        ),
        Written::Json(content) => json_response_within(&content, 200, &[], SYNC_LEVELS),
        Written::Rendered(status, body) => {
            starlette_compat::response::response(status, body, &[], Some("application/json"))
                .map_err(fastapi_compat::errors::Unhandled::from)
        }
    };
    match response {
        Ok(response) => private(Private::Answer(response)),
        Err(e) => Outcome::Unhandled(e.exception_line()),
    }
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

/// What the routes reach of the core's state, shared with the blocking jobs.
#[derive(Clone)]
struct Ctx {
    service: Arc<Service>,
    auth: Arc<ServiceAuth>,
    shared: Arc<bot::Shared>,
    env: notifications_rs::port::api::Env,
    blocking: blocking_pool::BlockingPool,
}

impl Ctx {
    /// `def` work on the tracked blocking pool, as FastAPI runs it in its thread pool.
    async fn sync<T: Send + 'static>(
        &self,
        work: impl FnOnce(Ctx) -> Result<T, Refusal> + Send + 'static,
    ) -> Result<T, Refusal> {
        let ctx = self.clone();
        let ran = self.blocking.run(move || work(ctx)).await;
        ran.unwrap_or_else(|e| Err(Refusal::Unhandled(format!("RuntimeError: {e}"))))
    }

    /// `get_store`: the router's one bot store.
    fn store(&self) -> Result<Arc<bot::Store>, Refusal> {
        self.shared.get(&self.service.addresses, self.env.clone())
    }
}

/// The request's fields the routes read.
struct Asked {
    who: Who,
    token: String,
    interests: bool,
    disconnect: HyperDisconnect,
}

/// The answer of `route` to an admitted, routed request of core mode whose body
/// `front::route` has let through `BodyLimitMiddleware`.
pub async fn answer(route: BotApi, core: Arc<super::Core>, request: Request) -> Response {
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
        shared: Arc::clone(&state.module.bot_store),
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
    let authorization = field(b"authorization");
    let token = authorization
        .as_deref()
        .and_then(admin_auth_rs::port::api::bearer_token)
        .unwrap_or_default();
    let asked = Asked {
        who: Who {
            authorization,
            host: head.client.clone(),
        },
        token,
        interests: field(b"x-telegram-change-interests").as_deref() == Some("1"),
        disconnect: request
            .extensions()
            .get::<HyperDisconnect>()
            .cloned()
            .unwrap_or_default(),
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
    let outcome = endpoint(route, &ctx, asked, &head.headers, bytes, &params, &pairs).await;
    match outcome {
        Outcome::Answer(response) => match compression(response, &accept, &ctx.blocking).await {
            Ok(response) => edge::answer(request, response, route_path).await,
            Err(line) => internal(request, &route_path, &line),
        },
        Outcome::Unhandled(line) => internal(request, &route_path, &line),
        Outcome::NotPorted => crate::core::unproxied(request).await,
    }
}

/// A validated body of the route; `KeptBootstrap` when its value keeps a lone surrogate in an
/// external id (`ImportAddress.external_ids` take one; every other `str` of these models has a
/// length constraint or a pattern that refuses it, measured on the original).
enum Body {
    Profile(BotProfile),
    Create(BotSubscriptionCreate),
    Update(BotSubscriptionUpdate),
    Bootstrap(BootstrapRequest),
    KeptBootstrap(BootstrapRequest, Marks),
}

fn validate(route: BotApi, read: Read, errors: &mut Vec<ErrorDetail>) -> Option<Body> {
    let (value, marks) = match read {
        Read::Payload(payload) => (body_input(payload, errors)?, None),
        Read::Kept(value, marks) => (body_input(Payload::Json(value), errors)?, Some(marks)),
    };
    if route == BotApi::BootstrapApply {
        let body = match subscription_bootstrap_rs::port::api::validate_request(&value) {
            Ok(body) => body,
            Err(_) => {
                errors.push(refusal());
                return None;
            }
        };
        let Some(marks) = marks else {
            return Some(Body::Bootstrap(body));
        };
        let marked = |text: &str| marks.in_text(text);
        let addresses = body.owners.iter().flat_map(|o| o.addresses.iter());
        let constrained = addresses.clone().flat_map(|a| {
            [
                &a.source_id,
                &a.settlement,
                &a.street,
                &a.building,
                &a.label,
            ]
        });
        if marked(&body.bootstrap_id) || constrained.into_iter().any(|t| marked(t)) {
            errors.push(refusal());
            return None;
        }
        return Some(
            match addresses
                .flat_map(|a| a.external_ids.iter())
                .any(|t| marked(t))
            {
                true => Body::KeptBootstrap(body, marks),
                false => Body::Bootstrap(body),
            },
        );
    }
    // Every `str` the bot bodies take has a length constraint: a kept lone surrogate is
    // `string_unicode`.
    if marks.is_some() {
        errors.push(refusal());
        return None;
    }
    Some(match route {
        BotApi::PutUser => Body::Profile(validated(&value, errors)?),
        BotApi::Create => Body::Create(validated(&value, errors)?),
        _ => Body::Update(validated(&value, errors)?),
    })
}

/// The store a route's dependencies make.
enum Store {
    Bot(Arc<bot::Store>),
    Bootstrap(bot::Bootstrap),
}

/// Reading the body, the dependencies, validation, then the endpoint and its answer.
async fn endpoint(
    route: BotApi,
    ctx: &Ctx,
    asked: Asked,
    headers: &[(Vec<u8>, Vec<u8>)],
    bytes: Vec<u8>,
    path_params: &[(&'static str, String)],
    pairs: &[(String, String)],
) -> Outcome {
    let class = route.class();
    let scope = route.scope();
    let mut principal = None;
    // `BoundedBootstrapRoute`: a POST authenticates before its body is looked at.
    if route == BotApi::BootstrapApply {
        let who = asked.who.clone();
        let found = ctx.sync(move |c| Ok(require(&c.auth, &who, scope))).await;
        let found = found.unwrap_or_else(Err);
        match bounded_bootstrap("POST", bytes.len(), MAX_BOOTSTRAP_BYTES, || found) {
            Bootstrap::Refused(refusal) => return refused(class, refusal),
            Bootstrap::TooLarge => {
                return Outcome::Answer(fastapi_compat::body::bootstrap_too_large());
            }
            Bootstrap::Authenticated(found) => principal = Some(found),
            Bootstrap::Pass => {}
        }
    }
    // `request.json()` comes before the dependencies and the parameters.
    let body = match route.body() {
        BodyParam::None => None,
        _ => match read(headers, bytes) {
            Ok(read) => Some(read),
            Err(outcome) => return outcome,
        },
    };
    // `identity`: `auth.require(request, scope)` (a `def` dependency); the bootstrap POST's
    // `write_identity` gives the principal its route class found.
    if principal.is_none() {
        let who = asked.who.clone();
        match ctx.sync(move |c| require(&c.auth, &who, scope)).await {
            Ok(found) => principal = Some(found),
            Err(refusal) => return refused(class, refusal),
        }
    }
    // The store dependency.
    let store = match class {
        RouteClass::BoundedBootstrap => {
            let made = ctx
                .sync(|c| bot::bootstrap(&c.service.addresses, c.env.clone()))
                .await;
            made.map(Store::Bootstrap)
        }
        _ => ctx.sync(|c| c.store()).await.map(Store::Bot),
    };
    let store = match store {
        Ok(store) => store,
        Err(refusal) => return refused(class, refusal),
    };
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
    let principal = principal.unwrap_or_default();
    let caller = match Caller::of(&principal, &asked.token, asked.interests) {
        Ok(caller) => caller,
        Err(refusal) => return refused(class, refusal),
    };
    let found = match (route, store) {
        (BotApi::Changes, Store::Bot(store)) => {
            let query = bot::ChangesQuery {
                regional_after: params.int(0),
                address_after: params.int(1),
                epoch: params.int(2),
                wait_seconds: params.int(3).unwrap_or(20),
            };
            let pool = ctx.blocking.clone();
            bot::changes(&store, pool, &asked.disconnect, &caller, query).await
        }
        (BotApi::Buildings, Store::Bot(store)) => {
            let text = |i: usize| params.text(i).unwrap_or_default();
            let query = bot::BuildingsQuery {
                source_id: text(0),
                settlement: text(1),
                street: text(2),
                q: text(3),
                limit: params.int(4).unwrap_or(100),
                offset: params.int(5).unwrap_or(0),
            };
            let warn = |message: String| log_facade::warn!(target: LOGGER, "{message}");
            bot::buildings(&store, &ctx.blocking, &caller, &query, warn).await
        }
        (BotApi::BuildingState, Store::Bot(store)) => {
            let text = |i: usize| params.text(i).unwrap_or_default();
            let query = bot::BuildingStateQuery {
                source_id: text(0),
                settlement: text(1),
                street: text(2),
                building: text(3),
            };
            let warn = |message: String| log_facade::warn!(target: LOGGER, "{message}");
            let wait = std::time::Duration::from_secs_f64(bot::LIVE_BUILDINGS_WAIT);
            bot::building_state(&store, &ctx.blocking, &caller, &query, wait, warn).await
        }
        (BotApi::Create, Store::Bot(store)) => match body {
            Some(Body::Create(body)) => {
                let telegram_id = params.int(0).unwrap_or(0);
                let warn = |message: String| log_facade::warn!(target: LOGGER, "{message}");
                let wait = std::time::Duration::from_secs_f64(bot::LIVE_BUILDINGS_WAIT);
                bot::create_subscription(
                    &store,
                    &ctx.blocking,
                    &caller,
                    telegram_id,
                    &body,
                    wait,
                    warn,
                )
                .await
            }
            _ => Err(Refusal::Unhandled("TypeError: no body".into())),
        },
        (route, Store::Bot(store)) => {
            let work = move |_: Ctx| run(route, &store, &caller, &params, body);
            ctx.sync(work).await
        }
        (route, Store::Bootstrap(boot)) => {
            let work = move |_: Ctx| bootstrap(route, &boot, &caller, body);
            ctx.sync(work).await
        }
    };
    match found {
        Ok(found) => written(class, found),
        Err(refusal) => refused(class, refusal),
    }
}

/// A `def` endpoint of the bot router, after its dependencies and validation.
fn run(
    route: BotApi,
    store: &bot::Store,
    caller: &Caller,
    q: &Params,
    body: Option<Body>,
) -> Answer {
    use BotApi as B;
    let id = q.int(0).unwrap_or(0);
    let second = q.int(1).unwrap_or(0);
    match (route, body) {
        (B::Bot, _) => bot::bot_metadata(store, caller),
        (B::GetUser, _) => bot::get_user(store, caller, id),
        (B::PutUser, Some(Body::Profile(body))) => bot::upsert_user(store, caller, id, &body),
        (B::Subscriptions, _) => {
            let (limit, offset) = (q.int(1).unwrap_or(100), q.int(2).unwrap_or(0));
            bot::subscriptions(store, caller, id, limit, offset)
        }
        (B::Subscription, _) => bot::subscription(store, caller, id, second),
        (B::Update, Some(Body::Update(body))) => {
            bot::update_subscription(store, caller, id, second, &body)
        }
        (B::Delete, _) => bot::delete_subscription(store, caller, id, second),
        (B::Schedule, _) => {
            let source = q.text(0).unwrap_or_default();
            bot::regional_schedule(store, caller, &source)
        }
        _ => Err(Refusal::Unhandled("TypeError: no body".into())),
    }
}

/// A `def` endpoint of the bootstrap router, after its dependencies and validation.
fn bootstrap(route: BotApi, boot: &bot::Bootstrap, caller: &Caller, body: Option<Body>) -> Answer {
    match (route, body) {
        (BotApi::BootstrapStatus, _) => bot::bootstrap_status(boot, caller),
        (BotApi::BootstrapApply, Some(Body::Bootstrap(body))) => {
            bot::bootstrap_apply(boot, caller, &body)
        }
        (BotApi::BootstrapApply, Some(Body::KeptBootstrap(body, marks))) => {
            let raised = kept_bootstrap(&body, &marks);
            let line = raised.to_string();
            match BootstrapError::Py(raised).http() {
                Some((status, detail)) => Err(Refusal::Http {
                    status,
                    detail,
                    headers: Vec::new(),
                }),
                // INFALLIBLE: `errors()` answers every UnicodeEncodeError; kept for its 500 line.
                None => Err(Refusal::Unhandled(line)),
            }
        }
        _ => Err(Refusal::Unhandled("TypeError: no body".into())),
    }
}

/// `apply` of a body whose external ids keep a lone surrogate: the snapshot digest's
/// `json.dumps(normalized, sort_keys=True, ensure_ascii=False, separators=(",", ":"))` holds it,
/// and its `.encode("utf-8")` raises `UnicodeEncodeError` before anything is read or written;
/// `errors()` answers it as the import route does (the 422 `Некоректні параметри інтеграції`,
/// ADR-021: it was main.py's 500 before the fix in app/subscription_bootstrap.py).
fn kept_bootstrap(body: &BootstrapRequest, marks: &Marks) -> PyError {
    let normalized = subscription_bootstrap_rs::port::api::normalized(body);
    let text = db_rs::port::api::dumps(&normalized);
    let message = marks
        .encode_error(&text)
        .unwrap_or_else(|| "surrogates not allowed".to_string());
    PyError::new("UnicodeEncodeError", message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_routes_are_found_by_their_endpoint_and_path() {
        let mut found = 0;
        for route in fastapi_compat::table::ROUTES.iter() {
            let Some(api) = BotApi::of(route.name, route.path) else {
                continue;
            };
            assert_eq!(route.class, api.class(), "{route:?}");
            assert_eq!(route.body, api.body(), "{route:?}");
            assert_eq!(route.method, api.method(), "{route:?}");
            assert!(
                super::super::integration_api::IntegrationApi::of(route.name, route.path).is_none(),
                "{route:?}"
            );
            found += 1;
        }
        assert_eq!(found, 14);
        // Every route under /api/integrations/v1 is the bot's, the bootstrap's or slice R6's.
        let left = fastapi_compat::table::ROUTES
            .iter()
            .filter(|r| r.path.starts_with("/api/integrations/v1/"))
            .filter(|r| BotApi::of(r.name, r.path).is_none())
            .filter(|r| super::super::integration_api::IntegrationApi::of(r.name, r.path).is_none())
            .count();
        assert_eq!(left, 0);
    }

    /// A kept lone surrogate: the bot bodies refuse it; the bootstrap's external ids take it.
    #[test]
    fn kept_surrogates_follow_the_models() {
        let headers = [(b"content-type".to_vec(), b"application/json".to_vec())];
        let body = |route: BotApi, data: &[u8]| {
            let mut errors = Vec::new();
            let read = match read(&headers, data.to_vec()) {
                Ok(read) => read,
                Err(_) => return "answered",
            };
            match validate(route, read, &mut errors) {
                Some(Body::KeptBootstrap(..)) => "kept bootstrap",
                Some(_) => "valid",
                None => "invalid",
            }
        };
        use BotApi as B;
        assert_eq!(body(B::PutUser, br#"{"first_name": "\ud800"}"#), "invalid");
        assert_eq!(body(B::PutUser, br#"{"first_name": "x"}"#), "valid");
        assert_eq!(body(B::Update, br#"{"label": "a\ud800"}"#), "invalid");
        let create = br#"{"source_id": "dtek-kyiv", "street": "s", "building": "1\ud800"}"#;
        assert_eq!(body(B::Create, create), "invalid");
        let owner = |ids: &str| {
            format!(
                r#"{{"bootstrap_id": "00000000-0000-0000-0000-000000000001", "bot_id": 1, "owners": [{{"telegram_id": 5, "addresses": [{{"source_id": "dtek-kyiv", "street": "s", "building": "1", "external_ids": [{ids}]}}]}}]}}"#
            )
        };
        assert_eq!(
            body(B::BootstrapApply, owner(r#""e1""#).as_bytes()),
            "valid"
        );
        assert_eq!(
            body(B::BootstrapApply, owner(r#""e\ud800""#).as_bytes()),
            "kept bootstrap"
        );
        let label = owner(r#""e""#).replace(r#""building": "1""#, r#""building": "1\udc00""#);
        assert_eq!(body(B::BootstrapApply, label.as_bytes()), "invalid");
    }
}
