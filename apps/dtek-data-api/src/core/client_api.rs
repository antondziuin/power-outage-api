//! The Telegram client routes of app/client_api.py (`create_client_router`, mounted without the
//! admin gate under `/api/client`), the admin users routes (`create_client_admin_router`,
//! mounted with `dependencies=ADMIN` under `/api/admin/users`) and the client MQTT routes of
//! app/mqtt_api.py (`create_mqtt_router`, under `/api/client/mqtt`; routes plan slice R5), over
//! the core's client store, address service and MQTT service (no broker on the test site).
//!
//! What FastAPI and `PrivateRoute` do around each endpoint is done here, in FastAPI's order: the
//! body of `login`, `subscribe`, `update` and the admin `update` is read and parsed first (a body
//! `json.loads` cannot read is FastAPI's 400, sent without `PRIVATE_HEADERS`; its `json_invalid`
//! is `PrivateRoute`'s 422); then the dependencies, each once per request: `identity`
//! (`authenticate_client`: the 401 and the identity limiter's 429), `session_identity` (the 403)
//! and `source_id` (its own `source` parameter, then the 404 and the 422 of a disabled or
//! unsupported source); then the path and query parameters and the body model
//! (`TelegramLogin`, `ClientSubscriptionCreate`, `ClientSubscriptionUpdate`, `ClientUserUpdate`),
//! any error being `PrivateRoute`'s `422 {"detail": "Некоректні поля запиту"}`; then the endpoint,
//! client-api-rs's port. Its result is written as FastAPI writes a route without a response model
//! (`jsonable_encoder`) with `PRIVATE_HEADERS` (201 for `subscribe`, the MQTT `revoke`'s own 204),
//! an `HTTPException` with `PRIVATE_HEADERS` merged into its headers, and an exception it does not
//! catch is main.py's 500. The `def` routes and dependencies run on the tracked blocking pool, as
//! FastAPI runs them in its thread pool; `buildings` and `subscribe` ask the provider through the
//! address clients, which net-guard refuses under `POWER_OUTBOUND=loopback` (V1).
//!
//! The limiters are the state's ([`super::state::Module::client_limiters`]): the module's
//! `_identity_limiter` and the client and MQTT routers' own, made once at import as the
//! original makes them, on the monotonic clock.

use std::sync::Arc;

use axum::extract::Request;
use axum::response::Response;
use client_api_rs::port::api::{self as client, Caller, Limiters, Refusal};
use client_db_rs::port::api::{ClientStore, UserQuery};
use config_rs::port::api::Settings;
use core_runtime::private::{Outcome as Private, private_route};
use fastapi_compat::body::{ParseError, Payload, body_value, model_input, parse, undecodable};
use fastapi_compat::query::{Bounds, Default as Absent, Field, Kind, Value, extract};
use fastapi_compat::serialize::{ResponseModel, endpoint_response};
use fastapi_compat::{BodyParam, Resolution, RouteClass, Router};
use mqtt_push_rs::port::api::MqttService;
use py_value::{PyInt, PyValue};
use request_models::client_api::{
    ClientSubscriptionCreate, ClientSubscriptionUpdate, ClientUserUpdate, TelegramLogin,
};
use request_models::{ErrorDetail, Loc, Model};
use starlette_compat::RawHeaders;
use starlette_compat::headers::from_latin1;

use super::front::CoreScope;
use super::residue::internal;
use super::state::Service;
use super::surrogate::Reread;
use crate::edge::{self, Clock};

/// A route of the three routers, by its route in the original's table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientApi {
    Login,
    Me,
    Notifications,
    Ack,
    IssueToken,
    RevokeToken,
    Sources,
    Settlements,
    Streets,
    Buildings,
    Subscriptions,
    Subscribe,
    Subscription,
    Update,
    Delete,
    Users,
    UpdateUser,
    RevokeUser,
    MqttInfo,
    MqttCredentials,
    MqttRevoke,
}

const LINK: &str = "/api/client/subscriptions/{subscription_id}";

impl ClientApi {
    /// The route of `fastapi_compat::table::ROUTES` by its endpoint and path template.
    pub fn of(name: &str, path: &str) -> Option<ClientApi> {
        use ClientApi as C;
        Some(match (name, path) {
            ("login", "/api/client/auth/telegram") => C::Login,
            ("me", "/api/client/me") => C::Me,
            ("notifications", "/api/client/notifications") => C::Notifications,
            ("acknowledge_notification", "/api/client/notifications/{notification_id}/ack") => {
                C::Ack
            }
            ("token", "/api/client/token") => C::IssueToken,
            ("revoke", "/api/client/token") => C::RevokeToken,
            ("sources", "/api/client/sources") => C::Sources,
            ("settlements", "/api/client/address/settlements") => C::Settlements,
            ("streets", "/api/client/address/streets") => C::Streets,
            ("buildings", "/api/client/address/buildings") => C::Buildings,
            ("subscriptions", "/api/client/subscriptions") => C::Subscriptions,
            ("subscribe", "/api/client/subscriptions") => C::Subscribe,
            ("subscription", LINK) => C::Subscription,
            ("subscription", "/api/client/subscriptions/{subscription_id}/state") => {
                C::Subscription
            }
            ("update", LINK) => C::Update,
            ("delete", LINK) => C::Delete,
            ("users", "/api/admin/users") => C::Users,
            ("update", "/api/admin/users/{user_id}") => C::UpdateUser,
            ("revoke", "/api/admin/users/{user_id}/token") => C::RevokeUser,
            ("info", "/api/client/mqtt") => C::MqttInfo,
            ("credentials", "/api/client/mqtt/credentials") => C::MqttCredentials,
            ("revoke", "/api/client/mqtt/credentials") => C::MqttRevoke,
            _ => return None,
        })
    }

    /// The body parameter (FastAPI reads the body of these routes only).
    fn body(self) -> BodyParam {
        match self {
            ClientApi::Login | ClientApi::Subscribe | ClientApi::Update | ClientApi::UpdateUser => {
                BodyParam::Required
            }
            _ => BodyParam::None,
        }
    }

    /// The path parameters, then the query parameters, of the endpoint (`source` of
    /// `source_id` is the dependency's own).
    fn fields(self) -> (&'static [Field], &'static [Field]) {
        use ClientApi as C;
        match self {
            C::Notifications => (&[], &[UNREAD_ONLY, NOTICE_LIMIT, NOTICE_OFFSET]),
            C::Ack => (&[NOTIFICATION_ID], &[]),
            C::Streets => (&[], &[SETTLEMENT, Q, STREETS_LIMIT]),
            C::Buildings => (&[], &[SETTLEMENT, STREET]),
            C::Subscription | C::Update | C::Delete => (&[SUBSCRIPTION_ID], &[]),
            C::Users => (&[], &USERS),
            C::UpdateUser | C::RevokeUser => (&[USER_ID], &[]),
            _ => (&[], &[]),
        }
    }

    /// The routes whose `source_id` dependency comes after `identity`.
    fn has_source(self) -> bool {
        matches!(
            self,
            ClientApi::Settlements | ClientApi::Streets | ClientApi::Buildings
        )
    }

    /// The routes of `create_client_router` after the login (`identity` is their first
    /// dependency).
    fn identified(self) -> bool {
        !matches!(
            self,
            ClientApi::Login
                | ClientApi::Users
                | ClientApi::UpdateUser
                | ClientApi::RevokeUser
                | ClientApi::MqttInfo
                | ClientApi::MqttCredentials
                | ClientApi::MqttRevoke
        )
    }

    /// The method of the route's table entry, for resolving its path parameters.
    fn method(self) -> &'static str {
        use ClientApi as C;
        match self {
            C::Login | C::Ack | C::IssueToken | C::Subscribe | C::MqttCredentials => "POST",
            C::Update | C::UpdateUser => "PATCH",
            C::RevokeToken | C::Delete | C::RevokeUser | C::MqttRevoke => "DELETE",
            _ => "GET",
        }
    }
}

/// `app.db.MAX_SQL_INT`.
const MAX_SQL_INT: i64 = i64::MAX;

const fn bounded(name: &'static str, ge: i64, le: Option<i64>, default: Absent) -> Field {
    Field {
        name,
        kind: Kind::Int(Bounds {
            gt: None,
            ge: Some(ge),
            lt: None,
            le,
        }),
        default,
    }
}

const fn text(name: &'static str, max: usize) -> Field {
    Field {
        name,
        kind: Kind::Str {
            min: None,
            max: Some(max),
        },
        default: Absent::Str(""),
    }
}

const fn literal(
    name: &'static str,
    values: &'static [&'static str],
    default: &'static str,
) -> Field {
    Field {
        name,
        kind: Kind::Literal(values),
        default: Absent::Str(default),
    }
}

/// `source: str = Query(..., max_length=64)` of `source_id`.
const SOURCE: Field = Field {
    name: "source",
    kind: Kind::Str {
        min: None,
        max: Some(64),
    },
    default: Absent::Required,
};
const UNREAD_ONLY: Field = Field {
    name: "unread_only",
    kind: Kind::Bool,
    default: Absent::Bool(true),
};
const NOTICE_LIMIT: Field = bounded("limit", 1, Some(100), Absent::Int(50));
const NOTICE_OFFSET: Field = bounded("offset", 0, Some(MAX_SQL_INT), Absent::Int(0));
const NOTIFICATION_ID: Field = bounded("notification_id", 1, Some(MAX_SQL_INT), Absent::Required);
const SUBSCRIPTION_ID: Field = bounded("subscription_id", 1, Some(MAX_SQL_INT), Absent::Required);
const USER_ID: Field = bounded("user_id", 1, Some(MAX_SQL_INT), Absent::Required);
const SETTLEMENT: Field = text("settlement", 256);
const STREET: Field = text("street", 256);
const Q: Field = text("q", 256);
const STREETS_LIMIT: Field = bounded("limit", 1, Some(5000), Absent::Int(5000));
/// The query of the admin `users` route, in its order.
const USERS: [Field; 8] = [
    bounded("limit", 1, Some(500), Absent::Int(100)),
    bounded("offset", 0, Some(MAX_SQL_INT), Absent::Int(0)),
    text("q", 200),
    literal(
        "status",
        &["all", "active", "blocked", "telegram_blocked"],
        "all",
    ),
    literal("subscriptions", &["all", "with", "without"], "all"),
    literal("token", &["all", "with", "without"], "all"),
    literal(
        "sort",
        &[
            "created_at",
            "last_login_at",
            "name",
            "telegram_id",
            "address_count",
            "address_limit",
        ],
        "created_at",
    ),
    literal("direction", &["asc", "desc"], "desc"),
];

/// What the route gives back: Starlette's response, the exception line of main.py's 500, or a
/// request the core cannot answer as the original would.
enum Outcome {
    Answer(starlette_compat::Response),
    Unhandled(String),
    NotPorted,
}

/// A `PrivateRoute` outcome as its answer.
fn private(outcome: Private) -> Outcome {
    match private_route(outcome) {
        Ok(answer) => Outcome::Answer(answer),
        Err(e) => Outcome::Unhandled(e.exception_line()),
    }
}

fn invalid() -> Outcome {
    private(Private::RequestValidation)
}

fn refused(refusal: Refusal) -> Outcome {
    match refusal {
        Refusal::Http {
            status,
            detail,
            headers,
        } => private(Private::HttpException {
            status,
            detail,
            headers: (!headers.is_empty()).then_some(headers),
        }),
        Refusal::Unhandled(line) => Outcome::Unhandled(line),
    }
}

/// The endpoint's value as FastAPI writes a route without a response model.
fn written(status: u16, content: &PyValue) -> Outcome {
    let model = ResponseModel::None;
    match endpoint_response(
        model,
        RouteClass::Private,
        status,
        content,
        &RawHeaders::new(),
    ) {
        Ok(response) => private(Private::Answer(response)),
        Err(e) => Outcome::Unhandled(e.exception_line()),
    }
}

/// The body read and parsed (`request.json()`, before the dependencies): its payload, `None`
/// for a body the model refuses whatever else it holds (below), or the answer that replaces
/// everything after (the 400, `json_invalid`'s 422, not ported).
///
/// A JSON body with a lone surrogate is read again as `json.loads` reads it
/// ([`super::surrogate`]): its `json_invalid` and its `RecursionError` 400 come where the
/// original's do, and a body whose every surrogate `json.loads` dropped (the value of a key
/// repeated later) is validated as any body. A body that parses keeping one is refused by
/// validation, after the dependencies (an anonymous request is `identity`'s 401 first): pydantic
/// refuses the surrogate wherever it is, measured on the original (slice R5). Every
/// `str` field of the four models has a length constraint (`max_length`, `min_length`), and
/// pydantic-core cannot count the characters of a `str` it cannot encode: `string_unicode`, also
/// for a `StrictStr` (which takes the surrogate when it has no constraint, as R4's models do); a
/// key that holds one is `string_unicode` at `["body"]`; the other fields are `StrictInt` and
/// `StrictBool`; the models forbid extra keys; a body that is not a dict is
/// `model_attributes_type`.
fn read(headers: &[(Vec<u8>, Vec<u8>)], bytes: Vec<u8>) -> Result<Option<Payload>, Outcome> {
    match parse(headers, bytes.clone()) {
        Ok(payload) => Ok(Some(payload)),
        Err(ParseError::Undecodable) => Err(Outcome::Answer(undecodable())),
        Err(ParseError::JsonInvalid { .. }) => Err(invalid()),
        Err(ParseError::LoneSurrogate) => match super::surrogate::reread(&bytes) {
            Reread::Value(value) => Ok(Some(Payload::Json(value))),
            Reread::Undecodable => Err(Outcome::Answer(undecodable())),
            Reread::Invalid(_) => Err(invalid()),
            Reread::Parses => Ok(None),
            Reread::NotPorted => Err(Outcome::NotPorted),
        },
    }
}

/// The error that stands for a body that keeps a lone surrogate ([`read`]): `PrivateRoute`'s
/// 422 shows none of them.
fn kept_surrogate() -> ErrorDetail {
    ErrorDetail {
        kind: "string_unicode",
        loc: vec![Loc::Key("body".into())],
        msg: "Input should be a valid string, unable to parse raw data as a unicode string".into(),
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

/// A validated body of the route.
enum Body {
    Login(TelegramLogin),
    Create(ClientSubscriptionCreate),
    Update(ClientSubscriptionUpdate),
    User(ClientUserUpdate),
}

/// What the routes reach of the core's state, shared with the blocking jobs.
#[derive(Clone)]
struct Ctx {
    store: Arc<ClientStore>,
    service: Arc<Service>,
    mqtt: Arc<MqttService>,
    limiters: Arc<Limiters>,
    settings: Arc<Settings>,
    clock: Clock,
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
}

/// The request's `Authorization` field (latin-1, the first one, as `request.headers.get` reads
/// it) and `client_key(request)`.
#[derive(Clone)]
struct Who {
    authorization: String,
    client: String,
}

impl Who {
    fn caller(&self) -> Caller<'_> {
        Caller {
            authorization: &self.authorization,
            client: &self.client,
        }
    }
}

/// The answer of `route` to an admitted, routed request of core mode whose body
/// `front::route` has let through `BodyLimitMiddleware`.
pub async fn answer(route: ClientApi, core: Arc<super::Core>, request: Request) -> Response {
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
        store: Arc::clone(&state.lifespan.client_store),
        service: Arc::clone(&state.module.service),
        mqtt: Arc::clone(&state.lifespan.mqtt),
        limiters: Arc::clone(&state.module.client_limiters),
        settings: Arc::clone(&state.module.settings),
        clock: core.clock(),
        blocking: core.blocking_pool(),
    };
    let authorization = head
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(b"authorization"))
        .map(|(_, value)| from_latin1(value))
        .unwrap_or_default();
    let who = Who {
        authorization,
        client: admin_auth_rs::port::api::client_key(head.client.as_deref()),
    };
    // FastAPI reads the body of a route with a body parameter only; the others answer with it
    // unread, as the residue routes do.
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
    let outcome = endpoint(route, ctx, who, &head.headers, bytes, &params, &pairs).await;
    match outcome {
        Outcome::Answer(response) => edge::answer(request, response, route_path).await,
        Outcome::Unhandled(line) => internal(request, &route_path, &line),
        Outcome::NotPorted => crate::core::unproxied(request).await,
    }
}

/// Reading the body, the dependencies, validation, then the endpoint and its answer.
async fn endpoint(
    route: ClientApi,
    ctx: Ctx,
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
    let mut errors = Vec::new();
    // The dependencies: `identity` (directly, or first through `source_id` or
    // `session_identity`), `session_identity`, then `source_id`'s own parameter and call.
    let mut user = None;
    let mut source = None;
    if route.identified() {
        let w = who.clone();
        let session = matches!(route, ClientApi::IssueToken | ClientApi::RevokeToken);
        let found = ctx
            .sync(move |c| {
                let user = client::authenticate_client(&c.store, &c.limiters, w.caller(), false)?;
                if session {
                    client::session_identity(&c.store, w.caller())?;
                }
                Ok(user)
            })
            .await;
        match found {
            Ok(found) => user = Some(found),
            Err(refusal) => return refused(refusal),
        }
        if route.has_source() {
            let given = extract("query", pairs, &[SOURCE], &mut errors);
            if let Some(Some(Value::Str(name))) = given.into_iter().next() {
                let found = ctx
                    .sync(move |c| client::source_id(&c.service.addresses, &name))
                    .await;
                match found {
                    Ok(found) => source = Some(found),
                    Err(refusal) => return refused(refusal),
                }
            }
        }
    }
    let (path_fields, query_fields) = route.fields();
    let mut values = extract("path", path_params, path_fields, &mut errors);
    values.extend(extract("query", pairs, query_fields, &mut errors));
    let body = match body {
        None => None,
        Some(None) => {
            errors.push(kept_surrogate());
            None
        }
        Some(Some(payload)) => match route {
            ClientApi::Login => validated(payload, &mut errors).map(Body::Login),
            ClientApi::Subscribe => validated(payload, &mut errors).map(Body::Create),
            ClientApi::Update => validated(payload, &mut errors).map(Body::Update),
            _ => validated(payload, &mut errors).map(Body::User),
        },
    };
    if !errors.is_empty() {
        return invalid();
    }
    let params = Params::of(values);
    let id = |user: &Option<client_db_rs::port::api::Record>| match user {
        Some(user) => client::user_id(user),
        None => Err(Refusal::Unhandled("KeyError: 'id'".into())),
    };
    let uid = if route.identified() {
        match id(&user) {
            Ok(uid) => uid,
            Err(refusal) => return refused(refusal),
        }
    } else {
        0
    };
    let answer = run(route, &ctx, &who, user, uid, source, params, body).await;
    match answer {
        Ok(Done::Value(status, content)) => written(status, &content),
        Ok(Done::NoContent) => private(Private::Answer(starlette_compat::Response {
            status: 204,
            headers: RawHeaders::new(),
            body: Vec::new(),
        })),
        Err(refusal) => refused(refusal),
    }
}

/// The validated parameters of a request, in the endpoint's order.
struct Params {
    texts: Vec<String>,
    ints: Vec<PyInt>,
    flags: Vec<bool>,
}

impl Params {
    fn of(values: Vec<Option<Value>>) -> Params {
        let mut out = Params {
            texts: Vec::new(),
            ints: Vec::new(),
            flags: Vec::new(),
        };
        for value in values.into_iter().flatten() {
            match value {
                Value::Str(text) => out.texts.push(text),
                Value::Int(int) => out.ints.push(int),
                Value::Bool(flag) => out.flags.push(flag),
                Value::None => {}
            }
        }
        out
    }

    fn int(&self, i: usize) -> i64 {
        self.ints.get(i).map_or(0, PyInt::saturating_i64)
    }

    fn text(&self, i: usize) -> String {
        self.texts.get(i).cloned().unwrap_or_default()
    }
}

/// What an endpoint gives: its value with the route's status, or the MQTT `revoke`'s 204.
enum Done {
    Value(u16, PyValue),
    NoContent,
}

fn ok(value: PyValue) -> Done {
    Done::Value(200, value)
}

/// The endpoint itself, after the dependencies and validation.
#[expect(
    clippy::too_many_arguments,
    reason = "what FastAPI solved for the endpoint"
)]
async fn run(
    route: ClientApi,
    ctx: &Ctx,
    who: &Who,
    user: Option<client_db_rs::port::api::Record>,
    uid: i64,
    source: Option<String>,
    p: Params,
    body: Option<Body>,
) -> Result<Done, Refusal> {
    use ClientApi as C;
    let m = &ctx.service.addresses;
    let client = who.client.clone();
    let source = source.unwrap_or_default();
    match (route, body) {
        (C::Login, Some(Body::Login(body))) => {
            let now = ctx.clock.now();
            let found = ctx
                .sync(move |c| {
                    let token = c.settings.telegram_bot_token.clone();
                    client::login(&c.store, &c.limiters, &client, &body.init_data, &token, now)
                })
                .await;
            found.map(ok)
        }
        (C::Me, _) => Ok(ok(PyValue::Dict(user.unwrap_or_default()))),
        (C::Notifications, _) => {
            let (unread, limit, offset) = (p.flags.first() != Some(&false), p.int(0), p.int(1));
            let found = ctx
                .sync(move |c| client::notifications(&c.store, uid, unread, limit, offset))
                .await;
            found.map(ok)
        }
        (C::Ack, _) => {
            let id = p.int(0);
            ctx.sync(move |c| client::acknowledge(&c.store, uid, id))
                .await
                .map(ok)
        }
        (C::IssueToken, _) => ctx
            .sync(move |c| client::issue_token(&c.store, uid))
            .await
            .map(ok),
        (C::RevokeToken, _) => ctx
            .sync(move |c| client::revoke_token(&c.store, uid))
            .await
            .map(ok),
        (C::Sources, _) => ctx
            .sync(move |c| client::sources(&c.service.addresses))
            .await
            .map(ok),
        (C::Settlements, _) => {
            client::upstream_budget(&ctx.limiters, uid, &client)?;
            client::settlements(m, &source).map(ok)
        }
        (C::Streets, _) => {
            client::upstream_budget(&ctx.limiters, uid, &client)?;
            client::streets(m, &source, &p.text(0), &p.text(1), p.int(0)).map(ok)
        }
        (C::Buildings, _) => {
            client::upstream_budget(&ctx.limiters, uid, &client)?;
            client::buildings(m, &source, &p.text(0), &p.text(1))
                .await
                .map(ok)
        }
        (C::Subscriptions, _) => ctx
            .sync(move |c| client::subscriptions(&c.store, &c.service.addresses, uid))
            .await
            .map(ok),
        (C::Subscribe, Some(Body::Create(body))) => {
            client::upstream_budget(&ctx.limiters, uid, &client)?;
            let found = client::subscribe(&ctx.store, m, uid, &body).await;
            found.map(|value| Done::Value(201, value))
        }
        (C::Subscription, _) => {
            let id = p.int(0);
            ctx.sync(move |c| client::subscription(&c.store, &c.service.addresses, uid, id))
                .await
                .map(ok)
        }
        (C::Update, Some(Body::Update(body))) => {
            let id = p.int(0);
            ctx.sync(move |c| client::update(&c.store, &c.service.addresses, uid, id, &body))
                .await
                .map(ok)
        }
        (C::Delete, _) => {
            let id = p.int(0);
            ctx.sync(move |c| client::delete(&c.store, uid, id))
                .await
                .map(ok)
        }
        (C::Users, _) => {
            let offset = p.ints.get(1).cloned().unwrap_or(PyInt::Small(0));
            let limit = p.int(0);
            let t = |i: usize| p.text(i);
            let (q, status, links, token, sort, direction) = (t(0), t(1), t(2), t(3), t(4), t(5));
            ctx.sync(move |c| {
                let query = UserQuery {
                    limit,
                    offset: 0,
                    q: &q,
                    status: &status,
                    subscriptions: &links,
                    token: &token,
                    sort: &sort,
                    direction: &direction,
                };
                client::users(&c.store, &query, &offset)
            })
            .await
            .map(ok)
        }
        (C::UpdateUser, Some(Body::User(body))) => {
            let id = p.int(0);
            ctx.sync(move |c| client::update_user(&c.store, id, &body))
                .await
                .map(ok)
        }
        (C::RevokeUser, _) => {
            let id = p.int(0);
            ctx.sync(move |c| client::revoke_token(&c.store, id))
                .await
                .map(ok)
        }
        (C::MqttInfo | C::MqttCredentials | C::MqttRevoke, _) => {
            // `identity(request, session_only=...)` inside the endpoint.
            let w = who.clone();
            let session_only = route != C::MqttInfo;
            let found = ctx
                .sync(move |c| {
                    let user = client::authenticate_client(
                        &c.store,
                        &c.limiters,
                        w.caller(),
                        session_only,
                    )?;
                    client::user_id(&user)
                })
                .await;
            let id = found?;
            match route {
                C::MqttInfo => ctx
                    .sync(move |c| client::mqtt::info(&c.mqtt, id))
                    .await
                    .map(ok),
                C::MqttCredentials => client::mqtt::credentials(&ctx.mqtt, &ctx.limiters, id)
                    .await
                    .map(ok),
                _ => client::mqtt::revoke(&ctx.mqtt, &ctx.limiters, id)
                    .await
                    .map(|()| Done::NoContent),
            }
        }
        _ => Err(Refusal::Unhandled("TypeError: no body".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_routes_are_found_by_their_endpoint_and_path() {
        let table = fastapi_compat::table::ROUTES.iter().filter(|r| {
            r.path.starts_with("/api/client/") || r.path.starts_with("/api/admin/users")
        });
        let mut found = 0;
        for route in table {
            let api = ClientApi::of(route.name, route.path).expect("a client route");
            assert_eq!(route.class, RouteClass::Private, "{route:?}");
            assert_eq!(route.body, api.body(), "{route:?}");
            assert_eq!(route.method, api.method(), "{route:?}");
            found += 1;
        }
        assert_eq!(found, 22);
        assert_eq!(
            ClientApi::of("update", "/api/v1/subscriptions/{subscription_id}"),
            None
        );
        assert_eq!(ClientApi::of("revoke", "/api/client/mqtt"), None);
    }

    /// What `read` and validation make of `data` sent as `application/json` with model `M`:
    /// 400 or 422 (`PrivateRoute`'s), 0 for not ported, 200 for a body the model takes.
    fn status_of<M: Model>(data: &[u8]) -> u16 {
        let headers = [(b"content-type".to_vec(), b"application/json".to_vec())];
        let payload = match read(&headers, data.to_vec()) {
            Ok(Some(payload)) => payload,
            Ok(None) => return 422,
            Err(Outcome::Answer(answer)) => return answer.status,
            Err(Outcome::Unhandled(line)) => panic!("{line}"),
            Err(Outcome::NotPorted) => return 0,
        };
        let mut errors = Vec::new();
        match validated::<M>(payload, &mut errors) {
            Some(_) => 200,
            None => 422,
        }
    }

    /// A lone surrogate the value keeps is PrivateRoute's 422 on every body route, measured on
    /// the original (slice R5): a `str` field with a length constraint is `string_unicode`, a
    /// key is `string_unicode`, the other fields refuse a `str`. One `json.loads` drops (a key
    /// repeated later) is gone; a valid escaped pair is one character.
    #[test]
    fn bodies_get_the_private_answers() {
        let login = status_of::<TelegramLogin>;
        assert_eq!(login(br#"{"init_data": "x"}"#), 200);
        assert_eq!(login(br#"{"init_data": "\ud83d\ude00"}"#), 200);
        for refused in [
            &br#"{"init_data": ""}"#[..],
            br#"{"init_data": 5}"#,
            br#"{"init_data": "#,
            br#"{"init_data": "\ud800"}"#,
            br#"{"init_data": "a\ud800b"}"#,
            br#"{"\ud800": "a", "init_data": "x"}"#,
            br#"{"init_data": "x", "init_data": "\ud800"}"#,
            br#""\ud800""#,
            br#"{"init_data": "\ud800"} x"#,
        ] {
            assert_eq!(login(refused), 422, "{}", String::from_utf8_lossy(refused));
        }
        assert_eq!(login(br#"{"init_data": "\ud800", "init_data": "x"}"#), 200);
        assert_eq!(login(b"{\"init_data\": \"\xff\"}"), 400);
        assert_eq!(login(b"{\"init_data\": \"\xed\xa0\x80\"}"), 422);
        let create = status_of::<ClientSubscriptionCreate>;
        assert_eq!(
            create(br#"{"source": "s", "street": "\ud83d\ude00", "building": "1"}"#),
            200
        );
        for field in ["source", "settlement", "street", "building", "label"] {
            let body = format!(
                r#"{{"source": "s", "street": "a", "building": "1", "{field}": "\ud800"}}"#
            );
            assert_eq!(create(body.as_bytes()), 422, "{body}");
        }
        let update = status_of::<ClientSubscriptionUpdate>;
        assert_eq!(update(br#"{"label": "\ud800"}"#), 422);
        assert_eq!(update(br#"{"label": "\ud800", "label": "x"}"#), 200);
        let user = status_of::<ClientUserUpdate>;
        assert_eq!(user(br#"{"enabled": true}"#), 200);
        for refused in [
            &br#"{"enabled": "\ud800"}"#[..],
            br#"{"address_limit": ["\ud800"]}"#,
            br#"{"\ud800": true}"#,
            br#"{"enabled": null}"#,
            br#"{}"#,
        ] {
            assert_eq!(user(refused), 422, "{}", String::from_utf8_lossy(refused));
        }
    }
}
