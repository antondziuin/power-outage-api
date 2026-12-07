//! The Rust twin of `record-env/client_api_twin.py` (its docstring describes the case and the
//! steps): a [`SourceService`] on a fresh database with the case's provider clients, a
//! [`ClientStore`], an [`MqttService`] without a broker and the [`Limiters`] on the fixed clocks,
//! and the routes' dependencies and endpoints of [`super::api`] in FastAPI's order in place of the
//! routers'.

use super::api::{self, Caller, Limiters, Refusal};
use address_service_rs::port::api::{
    AddressClient, AddressService, Answer, BoxFuture, Error, Fetched, LookupOptions,
};
use client_db_rs::port::api::{ClientStore, Record, UserQuery};
use config_rs::port::api::Settings;
use db_rs::port::api::{Catalog, Database};
use group_lookup_rs::port::api::{LookupBody, LookupHttp, LookupRequest, LookupResponse};
use indexmap::IndexMap;
use mqtt_push_rs::port::api::{AddressSettings, Addresses, MqttService, MqttSettings};
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyInt, PyValue};
use pydantic_compat::{Loc, Model};
use request_models::client_api::{
    ClientSubscriptionCreate, ClientSubscriptionUpdate, ClientUserUpdate, TelegramLogin,
};
use serde_json::{Map, Value as Json, json};
use service_rs::port::api::{Options, SourceService};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

const START: &str = "2026-11-20T08:00:00Z";
const MONOTONIC: f64 = 1000.0;
const ERRORS: [&str; 4] = [
    "FetchError",
    "AddressUnavailable",
    "RuntimeError",
    "ValueError",
];

struct Malformed;

fn check(condition: bool) -> Result<(), Malformed> {
    condition.then_some(()).ok_or(Malformed)
}

fn text(value: Option<&Json>) -> Result<String, Malformed> {
    value
        .and_then(Json::as_str)
        .map(str::to_string)
        .ok_or(Malformed)
}

fn py(value: &Json) -> PyValue {
    from_bridge(value).unwrap_or(PyValue::Null)
}

/// An `int` of the case (`{"$int": ...}` past 2**53); a bool is not one.
fn big(value: Option<&Json>) -> Result<PyInt, Malformed> {
    match value.map(py).as_ref() {
        Some(PyValue::Int(n)) => Ok(n.clone()),
        _ => Err(Malformed),
    }
}

fn integer(value: Option<&Json>) -> Result<i64, Malformed> {
    match big(value)? {
        PyInt::Small(n) => Ok(n),
        PyInt::Big(_) => Err(Malformed),
    }
}

fn flag(value: Option<&Json>) -> Result<bool, Malformed> {
    value.and_then(Json::as_bool).ok_or(Malformed)
}

fn number(value: Option<&Json>) -> Result<f64, Malformed> {
    match value {
        Some(Json::Bool(_)) | None => Err(Malformed),
        Some(other) => other.as_f64().ok_or(Malformed),
    }
}

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The Kyiv group lookup is off in every case.
struct NoHttp;

struct NoBody;

impl LookupBody for NoBody {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, (String, String)> {
        Ok(None)
    }
}

impl LookupHttp for NoHttp {
    type Body = NoBody;

    async fn get(&self, _: LookupRequest) -> Result<LookupResponse<NoBody>, (String, String)> {
        Err(("ConnectError".into(), "no network in the harness".into()))
    }
}

/// A client's scripted catalogue, street answer and failure.
struct Spec {
    catalog: PyValue,
    raw: PyValue,
    context: PyValue,
    error: Option<(&'static str, String)>,
}

impl Spec {
    fn new() -> Spec {
        Spec {
            catalog: PyValue::Dict(IndexMap::new()),
            raw: PyValue::Null,
            context: PyValue::Dict(IndexMap::new()),
            error: None,
        }
    }

    fn update(&mut self, spec: &Json) -> Result<(), Malformed> {
        for (key, value) in spec.as_object().ok_or(Malformed)? {
            match key.as_str() {
                "catalog" => self.catalog = py(value),
                "raw" => self.raw = py(value),
                "context" => self.context = py(value),
                "error" => {
                    self.error = match value {
                        Json::Null => None,
                        Json::Array(pair) if pair.len() == 2 => {
                            let class = text(pair.first())?;
                            let class = ERRORS.iter().find(|c| **c == class).ok_or(Malformed)?;
                            Some((*class, text(pair.get(1))?))
                        }
                        _ => return Err(Malformed),
                    }
                }
                _ => return Err(Malformed),
            }
        }
        Ok(())
    }
}

/// A provider client of the case: a fixed catalogue and street answer, or a failure.
struct Client {
    spec: Mutex<Spec>,
    wall: Arc<Mutex<jiff::Timestamp>>,
}

impl Client {
    fn failure(&self) -> Option<Error> {
        let spec = locked(&self.spec);
        spec.error
            .as_ref()
            .map(|(class, message)| Error::new(class, message.clone()))
    }
}

fn s(text: &str) -> PyValue {
    PyValue::Str(text.to_string())
}

fn pair(name: &str, value: PyValue) -> PyValue {
    let entry: IndexMap<String, PyValue> = [("name".to_string(), s(name)), ("value".into(), value)]
        .into_iter()
        .collect();
    PyValue::Dict(entry)
}

impl AddressClient for Client {
    fn catalog(&self) -> BoxFuture<'_, Result<PyValue, Error>> {
        Box::pin(async move {
            tokio::task::yield_now().await;
            match self.failure() {
                Some(e) => Err(e),
                None => Ok(locked(&self.spec).catalog.clone()),
            }
        })
    }

    fn lookup<'a>(
        &'a self,
        settlement: &'a str,
        street: &'a str,
        _: LookupOptions,
    ) -> BoxFuture<'a, Result<Answer, Error>> {
        Box::pin(async move {
            tokio::task::yield_now().await;
            if let Some(e) = self.failure() {
                return Err(e);
            }
            let spec = locked(&self.spec);
            let update = match spec.context.get("fact") {
                Some(PyValue::Dict(fact)) => fact.get("update").cloned().unwrap_or(s("")),
                _ => s(""),
            };
            let request_data = PyValue::List(vec![
                pair("city", s(settlement)),
                pair("street", s(street)),
                pair("updateFact", update),
            ]);
            Ok(Answer {
                raw: spec.raw.clone(),
                context: spec.context.clone(),
                fetched_at: Some(Fetched::Time(*locked(&self.wall))),
                request_data,
                invalid_json: false,
            })
        })
    }

    fn aclose(&self) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { Ok(()) })
    }
}

/// `Settings(**BASE, **values)` with no configuration variable set.
fn settings(values: &Json, sources_file: Option<&Path>) -> Result<Settings, Malformed> {
    let vars: HashMap<String, String> = HashMap::new();
    let root = Path::new(config_rs::port::CASE_PROJECT_ROOT);
    let mut out = Settings::from_vars(&vars, root).map_err(|_| Malformed)?;
    out.poll_on_startup = false;
    out.regional_catalog_interval = 0.0;
    out.street_sweep_enabled = false;
    out.group_lookup_enabled = false;
    out.proxy_enabled = false;
    for (key, value) in values.as_object().ok_or(Malformed)? {
        let value = Some(value);
        match key.as_str() {
            "default_source" => out.default_source = text(value)?,
            "telegram_bot_token" => out.telegram_bot_token = text(value)?,
            "address_subscriptions_only" => out.address_subscriptions_only = flag(value)?,
            "integration_state_max_age_seconds" => {
                out.integration_state_max_age_seconds = number(value)?
            }
            "address_cache_ttl" => out.address_cache_ttl = number(value)?,
            _ => return Err(Malformed),
        }
    }
    if let Some(file) = sources_file {
        out.sources_file = file.to_string_lossy().into_owned();
    }
    out.validated(root).map_err(|_| Malformed)
}

/// `service.addresses` as `MQTTService` reads it.
struct AddressesView(Arc<AddressService>);

impl Addresses for AddressesView {
    fn source_enabled(&self, source_id: &str) -> Option<bool> {
        self.0.parent.source(source_id).ok().map(|s| s.enabled)
    }

    fn settings(&self) -> AddressSettings {
        let settings = self.0.settings();
        AddressSettings {
            maximum_age: PyValue::Float(settings.integration_state_max_age_seconds),
            reference: address_state_view_rs::port::api::ReferenceSettings::from(&*settings),
        }
    }
}

/// What a step gives: the endpoint's answer, a `Response` the endpoint returns (its status),
/// the body's validation errors, or a harness value.
enum Step {
    Answer(Result<PyValue, Refusal>),
    Response(u16),
    Invalid(Vec<pydantic_compat::ErrorDetail>),
    Value(Result<PyValue, Refusal>),
}

/// A body validated by the route's model as FastAPI validates it (errors under `body`).
fn model<M: Model>(body: &Json) -> Result<M, Step> {
    let value = py(body);
    M::validate_body(&value, &[Loc::Key("body".into())]).map_err(Step::Invalid)
}

fn error_line(e: impl Into<Error>) -> Refusal {
    let e = e.into();
    Refusal::Unhandled(format!("{}: {}", e.class, e.message))
}

struct Run {
    service: Arc<SourceService<NoHttp>>,
    store: Arc<ClientStore>,
    mqtt: Arc<MqttService>,
    limiters: Limiters,
    clients: HashMap<String, Arc<Client>>,
    wall: Arc<Mutex<jiff::Timestamp>>,
    monotonic: Arc<Mutex<f64>>,
}

/// `?` for the route's answer: a refusal ends the step with it.
macro_rules! answer {
    ($found:expr) => {
        match $found {
            Ok(value) => value,
            Err(refusal) => return Ok(Step::Answer(Err(refusal))),
        }
    };
}

impl Run {
    fn manager(&self) -> &AddressService {
        &self.service.addresses
    }

    fn now(&self) -> f64 {
        locked(&self.wall).as_microsecond() as f64 / 1e6
    }

    /// The admin users router (its gate is the app's).
    fn admin(&self, op: &str, args: &[Json]) -> Result<Step, Malformed> {
        let store = &*self.store;
        Ok(Step::Answer(match op {
            "users" => {
                check(args.len() == 1)?;
                let q = args[0].as_object().ok_or(Malformed)?;
                let names = [
                    "limit",
                    "offset",
                    "q",
                    "status",
                    "subscriptions",
                    "token",
                    "sort",
                    "direction",
                ];
                check(q.len() == names.len() && names.iter().all(|n| q.contains_key(*n)))?;
                let field = |name: &str| text(q.get(name));
                let (search, status, links) =
                    (field("q")?, field("status")?, field("subscriptions")?);
                let (token, sort, direction) =
                    (field("token")?, field("sort")?, field("direction")?);
                let query = UserQuery {
                    limit: integer(q.get("limit"))?,
                    offset: 0,
                    q: &search,
                    status: &status,
                    subscriptions: &links,
                    token: &token,
                    sort: &sort,
                    direction: &direction,
                };
                api::users(store, &query, &big(q.get("offset"))?)
            }
            "update_user" => {
                check(args.len() == 2)?;
                let id = integer(args.first())?;
                match model::<ClientUserUpdate>(&args[1]) {
                    Ok(body) => api::update_user(store, id, &body),
                    Err(step) => return Ok(step),
                }
            }
            _ => {
                check(args.len() == 1)?;
                api::revoke_token(store, integer(args.first())?)
            }
        }))
    }

    /// A route of the client or MQTT router: its dependencies in FastAPI's order (identity once
    /// per request), then the body's validation, then the endpoint.
    async fn endpoint(&self, op: &str, args: &[Json]) -> Result<Step, Malformed> {
        let (store, m, limiters) = (&*self.store, self.manager(), &self.limiters);
        if op == "login" {
            check(args.len() == 2)?;
            let client = admin_auth_rs::port::api::client_key(Some(&text(args.first())?));
            let body = match model::<TelegramLogin>(&args[1]) {
                Ok(body) => body,
                Err(step) => return Ok(step),
            };
            let token = m.settings().telegram_bot_token.clone();
            let found = api::login(
                store,
                limiters,
                &client,
                &body.init_data,
                &token,
                self.now(),
            );
            return Ok(Step::Answer(found));
        }
        let caller = args.first().and_then(Json::as_array).ok_or(Malformed)?;
        check(caller.len() == 2)?;
        let authorization = text(caller.first())?;
        let client = admin_auth_rs::port::api::client_key(Some(&text(caller.get(1))?));
        let caller = Caller {
            authorization: &authorization,
            client: &client,
        };
        let rest = &args[1..];
        shape(op, rest)?;
        let arity = |count: usize| check(rest.len() == count);
        let arg = |i: usize| rest.get(i);
        if let Some(name) = op.strip_prefix("mqtt_") {
            arity(0)?;
            let session_only = name != "info";
            let user = answer!(api::authenticate_client(
                store,
                limiters,
                caller,
                session_only
            ));
            let id = answer!(api::user_id(&user));
            return Ok(match name {
                "info" => Step::Answer(api::mqtt::info(&self.mqtt, id)),
                "credentials" => {
                    Step::Answer(api::mqtt::credentials(&self.mqtt, limiters, id).await)
                }
                "revoke" => match api::mqtt::revoke(&self.mqtt, limiters, id).await {
                    Ok(()) => Step::Response(204),
                    Err(refusal) => Step::Answer(Err(refusal)),
                },
                _ => return Err(Malformed),
            });
        }
        // `identity`, the first dependency of every route (directly or through `source_id` and
        // `session_identity`).
        let user: Record = answer!(api::authenticate_client(store, limiters, caller, false));
        let id = answer!(api::user_id(&user));
        let found = match op {
            "me" => {
                arity(0)?;
                Ok(PyValue::Dict(user))
            }
            "sources" => {
                arity(0)?;
                api::sources(m)
            }
            "subscriptions" => {
                arity(0)?;
                api::subscriptions(store, m, id)
            }
            "token" | "revoke" => {
                arity(0)?;
                answer!(api::session_identity(store, caller));
                match op {
                    "token" => api::issue_token(store, id),
                    _ => api::revoke_token(store, id),
                }
            }
            "notifications" => {
                arity(3)?;
                let (unread, limit, offset) = (flag(arg(0))?, integer(arg(1))?, integer(arg(2))?);
                api::notifications(store, id, unread, limit, offset)
            }
            "ack" => {
                arity(1)?;
                api::acknowledge(store, id, integer(arg(0))?)
            }
            "settlements" | "streets" | "buildings" => {
                let source = answer!(api::source_id(m, &text(arg(0))?));
                match op {
                    "settlements" => {
                        arity(1)?;
                        answer!(api::upstream_budget(limiters, id, &client));
                        api::settlements(m, &source)
                    }
                    "streets" => {
                        arity(4)?;
                        let (settlement, q) = (text(arg(1))?, text(arg(2))?);
                        let limit = integer(arg(3))?;
                        answer!(api::upstream_budget(limiters, id, &client));
                        api::streets(m, &source, &settlement, &q, limit)
                    }
                    _ => {
                        arity(3)?;
                        let (settlement, street) = (text(arg(1))?, text(arg(2))?);
                        answer!(api::upstream_budget(limiters, id, &client));
                        api::buildings(m, &source, &settlement, &street).await
                    }
                }
            }
            "subscribe" => {
                arity(1)?;
                let body = match model::<ClientSubscriptionCreate>(&rest[0]) {
                    Ok(body) => body,
                    Err(step) => return Ok(step),
                };
                answer!(api::upstream_budget(limiters, id, &client));
                api::subscribe(store, m, id, &body).await
            }
            "subscription" => {
                arity(1)?;
                api::subscription(store, m, id, integer(arg(0))?)
            }
            "delete" => {
                arity(1)?;
                api::delete(store, id, integer(arg(0))?)
            }
            "update" => {
                arity(2)?;
                let link = integer(arg(0))?;
                match model::<ClientSubscriptionUpdate>(&rest[1]) {
                    Ok(body) => api::update(store, m, id, link, &body),
                    Err(step) => return Ok(step),
                }
            }
            _ => return Err(Malformed),
        };
        Ok(Step::Answer(found))
    }

    async fn step(&self, op: &str, args: &[Json]) -> Result<Step, Malformed> {
        const ROUTES: [&str; 18] = [
            "login",
            "me",
            "sources",
            "subscriptions",
            "token",
            "revoke",
            "notifications",
            "ack",
            "settlements",
            "streets",
            "buildings",
            "subscribe",
            "subscription",
            "delete",
            "update",
            "mqtt_info",
            "mqtt_credentials",
            "mqtt_revoke",
        ];
        if ROUTES.contains(&op) {
            return self.endpoint(op, args).await;
        }
        if ["users", "update_user", "revoke_user"].contains(&op) {
            return self.admin(op, args);
        }
        let svc = &*self.service;
        Ok(Step::Value(match op {
            "sql" => {
                check(args.len() == 1)?;
                let sql: Vec<String> = (args[0].as_array().ok_or(Malformed)?.iter())
                    .map(|s| text(Some(s)))
                    .collect::<Result<_, _>>()?;
                let ran = svc.db.transaction(|conn| {
                    for statement in &sql {
                        conn.execute(statement, [])
                            .map_err(db_rs::port::api::sqlite_error)?;
                    }
                    Ok(())
                });
                ran.map(|()| PyValue::Null).map_err(error_line)
            }
            "credential" => {
                check(args.len() == 5)?;
                let (token, user, kind) = (
                    text(args.first())?,
                    integer(args.get(1))?,
                    text(args.get(2))?,
                );
                let created = number(args.get(3))?;
                let expires = match args.get(4) {
                    Some(Json::Null) => None,
                    other => Some(number(other)?),
                };
                let hash = client_db_rs::port::api::digest(&token);
                let sql = "INSERT INTO client_credentials VALUES (?,?,?,?,?)";
                let ran = svc.db.transaction(|conn| {
                    let params = rusqlite::params![hash, user, kind, created, expires];
                    conn.execute(sql, params)
                        .map_err(db_rs::port::api::sqlite_error)?;
                    Ok(())
                });
                ran.map(|()| PyValue::Null).map_err(error_line)
            }
            "catalog" => {
                check(args.len() == 2)?;
                let source = text(args.first())?;
                let value = catalog_value(&args[1])?;
                svc.parent
                    .database(&source)
                    .map_err(error_line)
                    .and_then(|db| {
                        Catalog::normalize(&value)
                            .and_then(|catalog| db.save_catalog(&catalog, None))
                            .map(|revision| PyValue::Int(PyInt::Small(revision)))
                            .map_err(error_line)
                    })
            }
            "client" => {
                check(args.len() == 2)?;
                let client = self.clients.get(&text(args.first())?).ok_or(Malformed)?;
                locked(&client.spec).update(&args[1])?;
                Ok(PyValue::Null)
            }
            "wall" => {
                check(args.len() == 1)?;
                let at: jiff::Timestamp = text(args.first())?.parse().map_err(|_| Malformed)?;
                *locked(&self.wall) = at;
                Ok(PyValue::Null)
            }
            "tick" => {
                check(args.len() == 1)?;
                *locked(&self.monotonic) += number(args.first())?;
                Ok(PyValue::Null)
            }
            _ => return Err(Malformed),
        }))
    }
}

/// The twin's checks of a route step's arguments, made before any dependency runs.
fn shape(op: &str, rest: &[Json]) -> Result<(), Malformed> {
    let arg = |i: usize| rest.get(i);
    let kinds: &[char] = match op {
        "me" | "sources" | "subscriptions" | "token" | "revoke" => &[],
        "mqtt_info" | "mqtt_credentials" | "mqtt_revoke" => &[],
        "notifications" => &['b', 'i', 'i'],
        "ack" | "subscription" | "delete" => &['i'],
        "settlements" => &['t'],
        "streets" => &['t', 't', 't', 'i'],
        "buildings" => &['t', 't', 't'],
        "subscribe" => &['_'],
        "update" => &['i', '_'],
        _ => return Err(Malformed),
    };
    check(rest.len() == kinds.len())?;
    for (i, kind) in kinds.iter().enumerate() {
        match kind {
            'b' => flag(arg(i)).map(|_| ())?,
            'i' => integer(arg(i)).map(|_| ())?,
            't' => text(arg(i)).map(|_| ())?,
            _ => {}
        }
    }
    Ok(())
}

/// `{"streets": [...], "address_catalog": catalog}` of the address-service twin.
fn catalog_value(catalog: &Json) -> Result<PyValue, Malformed> {
    let map = catalog.as_object().ok_or(Malformed)?;
    let mut streets = Vec::new();
    for (city, names) in map {
        for name in names.as_array().ok_or(Malformed)? {
            let name = text(Some(name))?;
            streets.push(s(&match city.is_empty() {
                true => name,
                false => format!("{city}, {name}"),
            }));
        }
    }
    let value: IndexMap<String, PyValue> = [
        ("streets".to_string(), PyValue::List(streets)),
        ("address_catalog".into(), py(catalog)),
    ]
    .into_iter()
    .collect();
    Ok(PyValue::Dict(value))
}

/// The value as FastAPI writes a route without a response model.
fn written(value: &PyValue) -> Json {
    let found = fastapi_compat::serialize::endpoint_response(
        fastapi_compat::serialize::ResponseModel::None,
        fastapi_compat::RouteClass::Private,
        200,
        value,
        &starlette_compat::RawHeaders::new(),
    );
    match found {
        Ok(response) => json!({"body": String::from_utf8_lossy(&response.body)}),
        Err(e) => json!({"body_error": e.class}),
    }
}

fn loc(loc: &[Loc]) -> Json {
    Json::Array(
        loc.iter()
            .map(|part| match part {
                Loc::Key(key) => json!(key),
                Loc::Index(i) => json!(i),
            })
            .collect(),
    )
}

fn outcome(step: Step) -> Json {
    let refused = |refusal: Refusal| match refusal {
        Refusal::Http {
            status,
            detail,
            headers,
        } => {
            let headers: Vec<Json> = headers.iter().map(|(k, v)| json!([k, v])).collect();
            json!({"http": [status, detail, headers]})
        }
        Refusal::Unhandled(line) => json!({"error": line}),
    };
    match step {
        Step::Answer(Ok(value)) => {
            let mut out = Map::new();
            out.insert("ok".into(), to_bridge(&value));
            if let Json::Object(body) = written(&value) {
                out.extend(body);
            }
            Json::Object(out)
        }
        Step::Response(status) => json!({"response": status}),
        Step::Answer(Err(refusal)) | Step::Value(Err(refusal)) => refused(refusal),
        Step::Invalid(errors) => {
            let errors: Vec<Json> = errors
                .iter()
                .map(|e| json!([e.kind, loc(&e.loc)]))
                .collect();
            json!({"invalid": errors})
        }
        Step::Value(Ok(value)) => json!({"ok": to_bridge(&value)}),
    }
}

/// `secrets.token_urlsafe(n)` of the twin: `tok<k>x<n>` padded with `_` to `ceil(4n/3)`.
fn tokens() -> notifications_rs::port::api::Tokens {
    let counter = Arc::new(Mutex::new(0usize));
    Arc::new(move |n: usize| -> Result<String, PyError> {
        let mut k = locked(&counter);
        let token = format!("tok{}x{n}", *k);
        *k += 1;
        let width = (4 * n).div_ceil(3);
        Ok(format!("{token:_<width$}"))
    })
}

async fn run_case(case: &Json, folder: &Path) -> Result<Json, Malformed> {
    let map = case.as_object().ok_or(Malformed)?;
    let known = ["settings", "catalog_file", "clients", "steps"];
    check(map.keys().all(|k| known.contains(&k.as_str())))?;
    let steps = case
        .get("steps")
        .and_then(Json::as_array)
        .ok_or(Malformed)?;
    let start: jiff::Timestamp = START.parse().map_err(|_| Malformed)?;
    let wall = Arc::new(Mutex::new(start));
    let mut clients = HashMap::new();
    match case.get("clients") {
        None | Some(Json::Null) => {}
        Some(Json::Object(specs)) => {
            for (source, spec) in specs {
                let mut current = Spec::new();
                current.update(spec)?;
                let client = Client {
                    spec: Mutex::new(current),
                    wall: Arc::clone(&wall),
                };
                clients.insert(source.clone(), Arc::new(client));
            }
        }
        Some(_) => return Err(Malformed),
    }
    let sources_file = match case.get("catalog_file") {
        None | Some(Json::Null) => None,
        Some(list) => {
            let path = folder.join("sources.json");
            let body = serde_json::to_string(list).map_err(|_| Malformed)?;
            std::fs::write(&path, body).map_err(|_| Malformed)?;
            Some(path)
        }
    };
    let settings = settings(
        &case.get("settings").cloned().unwrap_or(json!({})),
        sources_file.as_deref(),
    )?;
    let shared = Arc::clone(&wall);
    let clock: db_rs::port::api::Clock = Arc::new(move || *locked(&shared));
    let path = folder.join("dtek.db");
    let db = Arc::new(
        Database::open_with(&path, "dtek-kyiv", Arc::clone(&clock)).map_err(|_| Malformed)?,
    );
    let root = std::path::PathBuf::from(config_rs::port::CASE_PROJECT_ROOT);
    let mut options = Options::new(NoHttp, root);
    for (source, client) in &clients {
        let client: Arc<dyn AddressClient> = Arc::clone(client) as Arc<dyn AddressClient>;
        options.clients.insert(source.clone(), client);
    }
    options.now = Arc::clone(&clock);
    options.address_env.now = Arc::clone(&clock);
    options.address_env.clock = Arc::new(|| MONOTONIC);
    options.address_env.sleep = Arc::new(|_| Box::pin(tokio::task::yield_now()));
    options.integration_env.clock = Arc::clone(&clock);
    let uuids = Mutex::new(0u128);
    options.integration_env.token = Arc::new(move || {
        let mut k = locked(&uuids);
        *k += 1;
        format!("{:032x}", *k - 1)
    });
    options.street.now = Some(Arc::clone(&clock));
    options.street.utcnow = Some(Arc::clone(&clock));
    options.street.clock = Some(Arc::new(|| MONOTONIC));
    let naive = group_lookup_rs::port::api::naive(start);
    options.group.now = Arc::new(move || naive);
    let mqtt_settings = MqttSettings {
        host: settings.mqtt_host.clone(),
        port: settings.mqtt_port,
        username: settings.mqtt_username.clone(),
        password: settings.mqtt_password.clone(),
        ca_file: settings.mqtt_ca_file.clone(),
        topic_prefix: settings.mqtt_topic_prefix.clone(),
        scan_interval: settings.mqtt_scan_interval,
    };
    let service = SourceService::new(Arc::clone(&db), settings, options).map_err(|_| Malformed)?;
    let wall_seconds = {
        let wall = Arc::clone(&wall);
        Arc::new(move || locked(&wall).as_microsecond() as f64 / 1e6)
    };
    let env = notifications_rs::port::api::Env {
        clock: wall_seconds.clone(),
        utcnow: Arc::clone(&clock),
        tokens: tokens(),
    };
    let store = Arc::new(ClientStore::with_env(Arc::clone(&db), env).map_err(|_| Malformed)?);
    let mut mqtt_env = mqtt_push_rs::port::api::Env::system();
    mqtt_env.clock = wall_seconds;
    mqtt_env.now = Arc::clone(&clock);
    let addresses: Arc<dyn Addresses> = Arc::new(AddressesView(Arc::clone(&service.addresses)));
    let mqtt = MqttService::new(
        Arc::clone(&store),
        Some(addresses),
        mqtt_settings,
        None,
        mqtt_env,
    )
    .map_err(|_| Malformed)?;
    let monotonic = Arc::new(Mutex::new(MONOTONIC));
    let reading = Arc::clone(&monotonic);
    let run = Run {
        service: Arc::clone(&service),
        store,
        mqtt: Arc::new(mqtt),
        limiters: Limiters::new(Arc::new(move || *locked(&reading))),
        clients,
        wall,
        monotonic,
    };
    let mut outcomes = Vec::new();
    for step in steps {
        let step = step.as_array().filter(|s| !s.is_empty()).ok_or(Malformed)?;
        let op = text(step.first())?;
        let done = run.step(&op, step.get(1..).unwrap_or_default()).await;
        outcomes.push(outcome(done?));
    }
    let _ = service.addresses.stop().await;
    service.proxy_pool.stop().await;
    service.close();
    Ok(json!({"steps": outcomes}))
}

/// `script(case)`: the outcomes of the case's steps, or `TypeError: malformed case`.
pub fn run(case: &Json) -> Result<Json, String> {
    let malformed = || "TypeError: malformed case".to_string();
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let name = format!("client-api-twin-{}-{next}", std::process::id());
    let folder = std::env::temp_dir().join(name);
    std::fs::create_dir_all(&folder).map_err(|e| format!("OSError: {e}"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("RuntimeError: {e}"))?;
    let result = runtime.block_on(run_case(case, &folder));
    drop(runtime);
    let _ = std::fs::remove_dir_all(&folder);
    result.map_err(|_| malformed())
}
