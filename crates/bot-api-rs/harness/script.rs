//! The Rust twin of `record-env/bot_api_twin.py` (its docstring describes the case and the steps):
//! a [`SourceService`] on a fresh database with the case's provider clients, a [`ServiceAuth`]
//! and a [`ClientStore`] on the fixed clocks and tokens, and `identity` (`auth.require`), the
//! store dependency, the bodies' validation and the endpoints of [`super::api`] in FastAPI's order
//! in place of the routers'.

use super::api::{self, Answer, Caller, Refusal, Written};
use address_service_rs::port::api::{
    AddressClient, AddressService, BoxFuture, Error, Fetched, LookupOptions,
};
use blocking_pool::BlockingPool;
use client_db_rs::port::api::ClientStore;
use config_rs::port::api::Settings;
use db_rs::port::api::{Catalog, Database};
use group_lookup_rs::port::api::{LookupBody, LookupHttp, LookupRequest, LookupResponse};
use indexmap::IndexMap;
use notifications_rs::port::api::Record;
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyInt, PyValue};
use pydantic_compat::{ErrorDetail, Loc, Model};
use request_models::address_api::SubscriptionCreate;
use request_models::bot_api::{BotProfile, BotSubscriptionCreate, BotSubscriptionUpdate};
use request_models::service_auth::IntegrationCreate;
use serde_json::{Map, Value as Json, json};
use service_auth_rs::port::api::{Request, RequireError, ServiceAuth};
use service_rs::port::api::{Options, SourceService};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use telegram_changes_rs::port::api::Disconnect;

const START: &str = "2026-11-20T08:00:00Z";
const MONOTONIC: f64 = 1000.0;
/// The twins' feed epochs: `secrets.randbits(52)` is this times the call's number.
const EPOCH_STEP: u64 = 1_000_003;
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

fn integer(value: Option<&Json>) -> Result<i64, Malformed> {
    match value.map(py) {
        Some(PyValue::Int(PyInt::Small(n))) => Ok(n),
        _ => Err(Malformed),
    }
}

fn opt_integer(value: Option<&Json>) -> Result<Option<i64>, Malformed> {
    match value {
        Some(Json::Null) => Ok(None),
        other => integer(other).map(Some),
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

/// The Kyiv group lookup never reaches a provider in a case.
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
    hang: bool,
}

impl Spec {
    fn new() -> Spec {
        Spec {
            catalog: PyValue::Dict(IndexMap::new()),
            raw: PyValue::Null,
            context: PyValue::Dict(IndexMap::new()),
            error: None,
            hang: false,
        }
    }

    fn update(&mut self, spec: &Json) -> Result<(), Malformed> {
        for (key, value) in spec.as_object().ok_or(Malformed)? {
            match key.as_str() {
                "catalog" => self.catalog = py(value),
                "raw" => self.raw = py(value),
                "context" => self.context = py(value),
                "hang" => self.hang = value.as_bool().ok_or(Malformed)?,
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
    ) -> BoxFuture<'a, Result<address_service_rs::port::api::Answer, Error>> {
        Box::pin(async move {
            tokio::task::yield_now().await;
            if locked(&self.spec).hang {
                std::future::pending::<()>().await;
            }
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
            Ok(address_service_rs::port::api::Answer {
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
            "integration_state_max_age_seconds" => {
                out.integration_state_max_age_seconds = number(value)?
            }
            "group_lookup_enabled" => out.group_lookup_enabled = flag(value)?,
            "address_subscriptions_only" => out.address_subscriptions_only = flag(value)?,
            "telegram_bot_token" => out.telegram_bot_token = text(value)?,
            "telegram_bot_username" => out.telegram_bot_username = text(value)?,
            _ => return Err(Malformed),
        }
    }
    if let Some(file) = sources_file {
        out.sources_file = file.to_string_lossy().into_owned();
    }
    out.validated(root).map_err(|_| Malformed)
}

/// What a step gives: the endpoint's answer, the body's validation errors, or a harness value.
enum Step {
    Answer(Answer),
    Invalid(Vec<ErrorDetail>),
    Value(Result<PyValue, String>),
}

/// A body validated by the route's model as FastAPI validates it (errors under `body`).
fn model<M: Model>(body: &Json) -> Result<M, Step> {
    M::validate_body(&py(body), &[Loc::Key("body".into())]).map_err(Step::Invalid)
}

fn error_line(e: impl Into<Error>) -> String {
    let e = e.into();
    format!("{}: {}", e.class, e.message)
}

/// `request.is_disconnected()` of the case's request.
struct Gone(bool);

impl Disconnect for Gone {
    fn is_disconnected(&self) -> impl Future<Output = bool> + Send {
        let gone = self.0;
        async move { gone }
    }
}

struct Run {
    service: Arc<SourceService<NoHttp>>,
    auth: ServiceAuth,
    store: ClientStore,
    env: notifications_rs::port::api::Env,
    shared: api::Shared,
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

/// A body of the step, or its validation errors as the step's outcome.
macro_rules! body {
    ($model:ty, $value:expr) => {
        match model::<$model>($value) {
            Ok(body) => body,
            Err(step) => return Ok(step),
        }
    };
}

/// The query names of a `building_state` step.
const STATE_QUERY: [&str; 4] = ["source_id", "settlement", "street", "building"];

/// The scope `identity` asks for on each route.
fn scope(op: &str) -> &'static str {
    match op {
        "bot" | "user" | "subs" | "sub" | "boot_status" => api::READ,
        "put_user" | "create" | "update" | "delete" => api::WRITE,
        "buildings" => api::CATALOG,
        "boot_apply" => subscription_bootstrap_rs::port::api::BOOTSTRAP_SCOPE,
        _ => api::STATES,
    }
}

fn require(auth: &ServiceAuth, request: &Request<'_>, scope: &str) -> Result<Record, Refusal> {
    auth.require(request, scope).map_err(|e| match e {
        RequireError::Http(e) => Refusal::Http {
            status: e.status,
            detail: PyValue::Str(e.detail),
            headers: e.headers,
        },
        RequireError::Py(e) => Refusal::Unhandled(format!("{}: {}", e.class, e.message)),
    })
}

/// A query object of the step with exactly these names.
fn query<'a>(value: Option<&'a Json>, names: &[&str]) -> Result<&'a Map<String, Json>, Malformed> {
    let map = value.and_then(Json::as_object).ok_or(Malformed)?;
    check(map.len() == names.len() && names.iter().all(|n| map.contains_key(*n)))?;
    Ok(map)
}

/// The twin's checks of a route step's arguments after the caller, made before any dependency.
fn shape(op: &str, rest: &[Json]) -> Result<(), Malformed> {
    let kinds: &[char] = match op {
        "bot" | "boot_status" => &[],
        "user" => &['i'],
        "put_user" | "create" => &['i', '_'],
        "subs" => &['i', 'i', 'i'],
        "sub" | "delete" => &['i', 'i'],
        "update" => &['i', 'i', '_'],
        "schedule" => &['t'],
        "buildings" | "changes" | "boot_apply" | "building_state" => &['_'],
        _ => return Err(Malformed),
    };
    check(rest.len() == kinds.len())?;
    for (i, kind) in kinds.iter().enumerate() {
        match kind {
            'i' => integer(rest.get(i)).map(|_| ())?,
            't' => text(rest.get(i)).map(|_| ())?,
            _ => {}
        }
    }
    match op {
        "buildings" => {
            let names = ["source_id", "settlement", "street", "q", "limit", "offset"];
            let q = query(rest.first(), &names)?;
            for name in &names[..4] {
                text(q.get(*name))?;
            }
            integer(q.get("limit"))?;
            integer(q.get("offset"))?;
        }
        "changes" => {
            let names = ["regional_after", "address_after", "epoch", "wait_seconds"];
            let q = query(rest.first(), &names)?;
            for name in &names[..3] {
                opt_integer(q.get(*name))?;
            }
            integer(q.get("wait_seconds"))?;
        }
        "building_state" => {
            let q = query(rest.first(), &STATE_QUERY)?;
            for name in STATE_QUERY {
                text(q.get(name))?;
            }
        }
        _ => {}
    }
    Ok(())
}

impl Run {
    fn manager(&self) -> &Arc<AddressService> {
        &self.service.addresses
    }

    /// A route of the two routers: `identity` (`auth.require`), the store dependency, then the
    /// body's validation, then the endpoint. The bootstrap POST authenticates first with its own
    /// scope, as its route class does.
    async fn endpoint(&self, op: &str, args: &[Json], wait: Duration) -> Result<Step, Malformed> {
        let caller = args.first().and_then(Json::as_array).ok_or(Malformed)?;
        check(caller.len() == 4)?;
        let authorization = text(caller.first())?;
        let host = text(caller.get(1))?;
        let interests = text(caller.get(2))?;
        let gone = flag(caller.get(3))?;
        let request = Request {
            authorization: (!authorization.is_empty()).then_some(authorization.as_str()),
            client_host: Some(&host),
        };
        let rest = &args[1..];
        shape(op, rest)?;
        let token = admin_auth_rs::port::api::bearer_token(&authorization).unwrap_or_default();
        let principal = answer!(require(&self.auth, &request, scope(op)));
        let who = answer!(Caller::of(&principal, &token, interests == "1"));
        let arg = |i: usize| rest.get(i);
        let m = self.manager();
        if op.starts_with("boot_") {
            let boot = answer!(api::bootstrap(m, self.env.clone()));
            if op == "boot_status" {
                return Ok(Step::Answer(api::bootstrap_status(&boot, &who)));
            }
            let body = match subscription_bootstrap_rs::port::api::validate_request(&py(&rest[0])) {
                Ok(body) => body,
                Err(e) => {
                    let errors = e.errors.into_iter().map(|mut detail| {
                        detail.loc.insert(0, Loc::Key("body".into()));
                        detail
                    });
                    return Ok(Step::Invalid(errors.collect()));
                }
            };
            return Ok(Step::Answer(api::bootstrap_apply(&boot, &who, &body)));
        }
        let store = answer!(self.shared.get(m, self.env.clone()));
        let found = match op {
            "bot" => api::bot_metadata(&store, &who),
            "user" => api::get_user(&store, &who, integer(arg(0))?),
            "put_user" => {
                let body = body!(BotProfile, &rest[1]);
                api::upsert_user(&store, &who, integer(arg(0))?, &body)
            }
            "subs" => {
                let (id, limit, offset) = (integer(arg(0))?, integer(arg(1))?, integer(arg(2))?);
                api::subscriptions(&store, &who, id, limit, offset)
            }
            "sub" => api::subscription(&store, &who, integer(arg(0))?, integer(arg(1))?),
            "create" => {
                let body = body!(BotSubscriptionCreate, &rest[1]);
                let pool = BlockingPool::plain();
                api::create_subscription(&store, &pool, &who, integer(arg(0))?, &body, wait, |_| {})
                    .await
            }
            "update" => {
                let body = body!(BotSubscriptionUpdate, &rest[2]);
                api::update_subscription(&store, &who, integer(arg(0))?, integer(arg(1))?, &body)
            }
            "delete" => api::delete_subscription(&store, &who, integer(arg(0))?, integer(arg(1))?),
            "schedule" => api::regional_schedule(&store, &who, &text(arg(0))?),
            "changes" => {
                let q = query(
                    arg(0),
                    &["regional_after", "address_after", "epoch", "wait_seconds"],
                )?;
                let q = api::ChangesQuery {
                    regional_after: opt_integer(q.get("regional_after"))?,
                    address_after: opt_integer(q.get("address_after"))?,
                    epoch: opt_integer(q.get("epoch"))?,
                    wait_seconds: integer(q.get("wait_seconds"))?,
                };
                api::changes(&store, BlockingPool::plain(), &Gone(gone), &who, q).await
            }
            _ => return Err(Malformed),
        };
        Ok(Step::Answer(found))
    }

    /// `GET /catalog/buildings`, with the warnings app.bot_api's logger writes.
    async fn buildings(&self, args: &[Json]) -> Result<(Step, Vec<String>), Malformed> {
        let warnings = Mutex::new(Vec::new());
        let caller = args.first().and_then(Json::as_array).ok_or(Malformed)?;
        check(caller.len() == 4)?;
        let (authorization, host) = (text(caller.first())?, text(caller.get(1))?);
        let (interests, _) = (text(caller.get(2))?, flag(caller.get(3))?);
        shape("buildings", &args[1..])?;
        let request = Request {
            authorization: (!authorization.is_empty()).then_some(authorization.as_str()),
            client_host: Some(&host),
        };
        let token = admin_auth_rs::port::api::bearer_token(&authorization).unwrap_or_default();
        let step = async {
            let principal = match require(&self.auth, &request, api::CATALOG) {
                Ok(found) => found,
                Err(refusal) => return Ok(Step::Answer(Err(refusal))),
            };
            let who = match Caller::of(&principal, &token, interests == "1") {
                Ok(who) => who,
                Err(refusal) => return Ok(Step::Answer(Err(refusal))),
            };
            let store = match self.shared.get(self.manager(), self.env.clone()) {
                Ok(store) => store,
                Err(refusal) => return Ok(Step::Answer(Err(refusal))),
            };
            let names = ["source_id", "settlement", "street", "q", "limit", "offset"];
            let q = query(args.get(1), &names)?;
            let q = api::BuildingsQuery {
                source_id: text(q.get("source_id"))?,
                settlement: text(q.get("settlement"))?,
                street: text(q.get("street"))?,
                q: text(q.get("q"))?,
                limit: integer(q.get("limit"))?,
                offset: integer(q.get("offset"))?,
            };
            let warn = |message: String| locked(&warnings).push(message);
            let pool = BlockingPool::plain();
            Ok(Step::Answer(
                api::buildings(&store, &pool, &who, &q, warn).await,
            ))
        };
        let step = step.await?;
        let warnings = std::mem::take(&mut *locked(&warnings));
        Ok((step, warnings))
    }

    /// `GET /catalog/building-state`, with the warnings app.bot_api's logger writes; the
    /// provider is waited for `wait` (the case's `live_wait`).
    async fn building_state(
        &self,
        args: &[Json],
        wait: Duration,
    ) -> Result<(Step, Vec<String>), Malformed> {
        let warnings = Mutex::new(Vec::new());
        let caller = args.first().and_then(Json::as_array).ok_or(Malformed)?;
        check(caller.len() == 4)?;
        let (authorization, host) = (text(caller.first())?, text(caller.get(1))?);
        let (interests, _) = (text(caller.get(2))?, flag(caller.get(3))?);
        shape("building_state", &args[1..])?;
        let request = Request {
            authorization: (!authorization.is_empty()).then_some(authorization.as_str()),
            client_host: Some(&host),
        };
        let token = admin_auth_rs::port::api::bearer_token(&authorization).unwrap_or_default();
        let step = async {
            let principal = match require(&self.auth, &request, api::STATES) {
                Ok(found) => found,
                Err(refusal) => return Ok(Step::Answer(Err(refusal))),
            };
            let who = match Caller::of(&principal, &token, interests == "1") {
                Ok(who) => who,
                Err(refusal) => return Ok(Step::Answer(Err(refusal))),
            };
            let store = match self.shared.get(self.manager(), self.env.clone()) {
                Ok(store) => store,
                Err(refusal) => return Ok(Step::Answer(Err(refusal))),
            };
            let q = query(args.get(1), &STATE_QUERY)?;
            let q = api::BuildingStateQuery {
                source_id: text(q.get("source_id"))?,
                settlement: text(q.get("settlement"))?,
                street: text(q.get("street"))?,
                building: text(q.get("building"))?,
            };
            let warn = |message: String| locked(&warnings).push(message);
            let pool = BlockingPool::plain();
            Ok(Step::Answer(
                api::building_state(&store, &pool, &who, &q, wait, warn).await,
            ))
        };
        let step = step.await?;
        let warnings = std::mem::take(&mut *locked(&warnings));
        Ok((step, warnings))
    }

    async fn step(&self, op: &str, args: &[Json], wait: Duration) -> Result<Step, Malformed> {
        const ROUTES: [&str; 12] = [
            "bot",
            "user",
            "put_user",
            "subs",
            "sub",
            "create",
            "update",
            "delete",
            "schedule",
            "changes",
            "boot_status",
            "boot_apply",
        ];
        if ROUTES.contains(&op) {
            return self.endpoint(op, args, wait).await;
        }
        let svc = &*self.service;
        let m = self.manager();
        let address = |found: Result<PyValue, address_api_rs::port::api::Refusal>| match found {
            Ok(value) => Step::Value(Ok(value)),
            Err(address_api_rs::port::api::Refusal::Http(status, detail)) => {
                Step::Answer(Err(Refusal::Http {
                    status,
                    detail: PyValue::Str(detail),
                    headers: Vec::new(),
                }))
            }
            Err(address_api_rs::port::api::Refusal::Unhandled(line)) => Step::Value(Err(line)),
        };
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
            "subscribe" => {
                check(args.len() == 2)?;
                let source = text(args.first())?;
                let body = body!(SubscriptionCreate, &args[1]);
                return Ok(address(
                    address_api_rs::port::api::subscribe(m, &source, &body).await,
                ));
            }
            "poll" => {
                check(args.len() == 2)?;
                let (source, id) = (text(args.first())?, integer(args.get(1))?);
                let found = address_api_rs::port::api::poll(m, &source, id, false).await;
                return Ok(address(found.map(|(_, value)| value)));
            }
            "login" => {
                check(args.len() == 1)?;
                let user = py(&args[0]).into_dict().map_err(|_| Malformed)?;
                self.store
                    .login(&user)
                    .map(|(_, user)| PyValue::Dict(user))
                    .map_err(error_line)
            }
            "integration" => {
                check(args.len() == 1)?;
                let body = body!(IntegrationCreate, &args[0]);
                use integration_api_rs::port::api::{Refusal as R6, Written as W6};
                return Ok(
                    match integration_api_rs::port::api::admin::create(&self.auth, m, &body) {
                        Ok(W6::Value(_, value)) => Step::Value(Ok(value)),
                        Ok(_) => Step::Value(Err("TypeError: not a value".into())),
                        Err(R6::Http {
                            status,
                            detail,
                            headers,
                        }) => Step::Answer(Err(Refusal::Http {
                            status,
                            detail,
                            headers,
                        })),
                        Err(R6::Unhandled(line)) => Step::Value(Err(line)),
                    },
                );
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
fn written(status: u16, value: &PyValue) -> Json {
    let found = fastapi_compat::serialize::endpoint_response(
        fastapi_compat::serialize::ResponseModel::None,
        fastapi_compat::RouteClass::Private,
        status,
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

/// `json.loads(json.dumps(value))`, as the Python twin keeps a value.
fn kept(value: &PyValue) -> Json {
    let text = fastapi_compat::json::dumps(
        value,
        &fastapi_compat::json::Dumps {
            ensure_ascii: false,
            allow_nan: true,
            item_separator: ",",
            key_separator: ":",
        },
        usize::MAX,
    );
    match text.map(|t| py_value::loads(&t)) {
        Ok(Ok(value)) => to_bridge(&value),
        _ => to_bridge(value),
    }
}

fn outcome(step: Step) -> Json {
    match step {
        Step::Answer(Ok(Written::Value(status, value))) => {
            let mut out = Map::new();
            out.insert("ok".into(), kept(&value));
            out.insert("status".into(), json!(status));
            if let Json::Object(body) = written(status, &value) {
                out.extend(body);
            }
            Json::Object(out)
        }
        Step::Answer(Ok(Written::Json(value))) => {
            match fastapi_compat::json::render_within(&value, fastapi_compat::json::SYNC_LEVELS) {
                Ok(body) => json!({"response": 200, "body": String::from_utf8_lossy(&body)}),
                Err(e) => json!({"error": format!("{}: {}", e.class(), e.message())}),
            }
        }
        Step::Answer(Ok(Written::Rendered(status, body))) => {
            json!({"response": status, "body": String::from_utf8_lossy(&body)})
        }
        Step::Answer(Err(Refusal::Http {
            status,
            detail,
            headers,
        })) => {
            let headers: Vec<Json> = headers.iter().map(|(k, v)| json!([k, v])).collect();
            json!({"http": [status, to_bridge(&detail), headers]})
        }
        Step::Answer(Err(Refusal::Unhandled(line))) | Step::Value(Err(line)) => {
            json!({"error": line})
        }
        Step::Invalid(errors) => {
            let errors: Vec<Json> = errors
                .iter()
                .map(|e| json!([e.kind, loc(&e.loc)]))
                .collect();
            json!({"invalid": errors})
        }
        Step::Value(Ok(value)) => json!({"ok": kept(&value)}),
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
    let known = ["settings", "catalog_file", "clients", "live_wait", "steps"];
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
    let epochs = Mutex::new(0u64);
    options.integration_env.random_bits = Arc::new(move || {
        let mut k = locked(&epochs);
        *k += 1;
        Ok((EPOCH_STEP * *k) % (1 << 52))
    });
    options.street.now = Some(Arc::clone(&clock));
    options.street.utcnow = Some(Arc::clone(&clock));
    options.street.clock = Some(Arc::new(|| MONOTONIC));
    let naive = group_lookup_rs::port::api::naive(start);
    options.group.now = Arc::new(move || naive);
    let service = SourceService::new(Arc::clone(&db), settings, options).map_err(|_| Malformed)?;
    let wall_seconds = {
        let wall = Arc::clone(&wall);
        Arc::new(move || locked(&wall).as_microsecond() as f64 / 1e6)
    };
    let env = notifications_rs::port::api::Env {
        clock: wall_seconds,
        utcnow: Arc::clone(&clock),
        tokens: tokens(),
    };
    let monotonic = Arc::new(Mutex::new(MONOTONIC));
    let reading = Arc::clone(&monotonic);
    let limiter: service_auth_rs::port::api::LimiterClock = Arc::new(move || *locked(&reading));
    let auth =
        ServiceAuth::with_env(Arc::clone(&db), env.clone(), limiter).map_err(|_| Malformed)?;
    let store = ClientStore::with_env(Arc::clone(&db), env.clone()).map_err(|_| Malformed)?;
    let run = Run {
        service: Arc::clone(&service),
        auth,
        store,
        env,
        shared: api::Shared::default(),
        clients,
        wall,
        monotonic,
    };
    let wait = match case.get("live_wait") {
        None => bot_store_rs::port::api::LIVE_BUILDINGS_WAIT,
        Some(Json::Number(n)) if n.is_f64() => n.as_f64().ok_or(Malformed)?,
        Some(_) => return Err(Malformed),
    };
    let wait = Duration::from_secs_f64(wait);
    let mut outcomes = Vec::new();
    for step in steps {
        let step = step.as_array().filter(|s| !s.is_empty()).ok_or(Malformed)?;
        let op = text(step.first())?;
        let args = step.get(1..).unwrap_or_default();
        if op == "buildings" || op == "building_state" {
            let (done, warnings) = match op.as_str() {
                "buildings" => run.buildings(args).await?,
                _ => run.building_state(args, wait).await?,
            };
            let mut done = outcome(done);
            if let Json::Object(map) = &mut done {
                map.insert("warnings".into(), json!(warnings));
            }
            outcomes.push(done);
            continue;
        }
        let done = run.step(&op, args, wait).await;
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
    let name = format!("bot-api-twin-{}-{next}", std::process::id());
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
