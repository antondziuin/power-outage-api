//! The Rust twin of `record-env/integration_api_twin.py` (its docstring describes the case and
//! the steps): a [`SourceService`] on a fresh database with the case's provider clients, a
//! [`ServiceAuth`] and a [`ClientStore`] on the fixed clocks and tokens, and `identity`
//! (`auth.require`), the bodies' validation and the endpoints of [`super::api`] in FastAPI's
//! order in place of the routers'.

use super::api::{self, Refusal, Written};
use address_service_rs::port::api::{
    AddressClient, AddressService, Answer, BoxFuture, Error, Fetched, LookupOptions,
};
use client_db_rs::port::api::ClientStore;
use config_rs::port::api::Settings;
use db_rs::port::api::{Catalog, Database};
use group_lookup_rs::port::api::{LookupBody, LookupHttp, LookupRequest, LookupResponse};
use indexmap::IndexMap;
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyInt, PyValue};
use pydantic_compat::{ErrorDetail, Loc, Model};
use request_models::address_api::SubscriptionCreate;
use request_models::integration_api::{StateBatch, TelegramUserStatus, WatchBatch};
use request_models::service_auth::{IntegrationCreate, IntegrationUpdate};
use serde_json::{Map, Value as Json, json};
use service_auth_rs::port::api::{Request, RequireError, ServiceAuth};
use service_rs::port::api::{Options, SourceService};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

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

fn opt_text(value: Option<&Json>) -> Result<Option<String>, Malformed> {
    match value {
        Some(Json::Null) => Ok(None),
        other => text(other).map(Some),
    }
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
            "integration_state_max_age_seconds" => {
                out.integration_state_max_age_seconds = number(value)?
            }
            "integration_event_retention_days" => {
                out.integration_event_retention_days = integer(value)?
            }
            "integration_grouped_journal_sources" => {
                let items = value.and_then(Json::as_array).ok_or(Malformed)?;
                out.integration_grouped_journal_sources = items
                    .iter()
                    .map(|item| text(Some(item)))
                    .collect::<Result<_, _>>()?;
            }
            "integration_journal_codec" => out.integration_journal_codec = text(value)?,
            "address_cache_ttl" => out.address_cache_ttl = number(value)?,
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
    Answer(Result<Written, Refusal>),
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

struct Run {
    service: Arc<SourceService<NoHttp>>,
    auth: ServiceAuth,
    store: ClientStore,
    env: notifications_rs::port::api::Env,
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

/// The scope `identity` asks for on each integration route.
fn scope(op: &str) -> &'static str {
    match op {
        "sources" | "settlements" | "streets" | "addresses" => "catalog:read",
        "watches" | "register" | "delete_watch" => "watches:write",
        "changes" | "v2_changes" => "changes:read",
        "tg_status" => "users:telegram-status",
        "import" => "users:subscriptions-import",
        _ => "states:read",
    }
}

fn require(
    auth: &ServiceAuth,
    request: &Request<'_>,
    scope: &str,
) -> Result<notifications_rs::port::api::Record, Refusal> {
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

impl Run {
    fn manager(&self) -> &AddressService {
        &self.service.addresses
    }

    /// The admin integration router (its gate is the app's).
    fn admin(&self, op: &str, args: &[Json]) -> Result<Step, Malformed> {
        let (auth, m) = (&self.auth, self.manager());
        Ok(Step::Answer(match op {
            "admin_list" => {
                check(args.len() == 2)?;
                let (limit, offset) = (integer(args.first())?, integer(args.get(1))?);
                let (limit, offset) = (
                    PyValue::Int(PyInt::Small(limit)),
                    PyValue::Int(PyInt::Small(offset)),
                );
                api::admin::integrations(auth, &limit, &offset)
            }
            "admin_create" => {
                check(args.len() == 1)?;
                api::admin::create(auth, m, &body!(IntegrationCreate, &args[0]))
            }
            "admin_update" => {
                check(args.len() == 2)?;
                let id = text(args.first())?;
                api::admin::update(auth, m, &id, &body!(IntegrationUpdate, &args[1]))
            }
            "admin_rotate" => {
                check(args.len() == 1)?;
                api::admin::rotate(auth, &text(args.first())?)
            }
            _ => {
                check(args.len() == 1)?;
                api::admin::revoke(auth, &text(args.first())?)
            }
        }))
    }

    /// A route of the integration routers: `identity` (`auth.require`), then the body's
    /// validation, then the endpoint.
    fn endpoint(&self, op: &str, args: &[Json]) -> Result<Step, Malformed> {
        let caller = args.first().and_then(Json::as_array).ok_or(Malformed)?;
        check(caller.len() == 2)?;
        let authorization = text(caller.first())?;
        let host = text(caller.get(1))?;
        let request = Request {
            authorization: (!authorization.is_empty()).then_some(authorization.as_str()),
            client_host: Some(&host),
        };
        let rest = &args[1..];
        shape(op, rest)?;
        let names: &[&str] = match op {
            "addresses" => &[
                "source_id",
                "settlement",
                "street",
                "include_retained",
                "limit",
                "offset",
            ],
            "feed" => &["order", "after", "since", "after_id", "limit", "source_id"],
            "v2_changes" => &[
                "source_id",
                "group_after",
                "address_after",
                "epoch",
                "limit",
            ],
            _ => &[],
        };
        if !names.is_empty() {
            pre_check(op, query(rest.first(), names)?)?;
        }
        let token = admin_auth_rs::port::api::bearer_token(&authorization).unwrap_or_default();
        let principal = answer!(require(&self.auth, &request, scope(op)));
        let (p, m) = (&principal, self.manager());
        let arg = |i: usize| rest.get(i);
        let found = match op {
            "sources" => api::sources(p, m),
            "watches" => api::watches(p, m),
            "status" => api::status(p, m),
            "settlements" => {
                let (source, q) = (text(arg(0))?, text(arg(1))?);
                api::catalog_settlements(p, m, &source, &q, integer(arg(2))?, integer(arg(3))?)
            }
            "streets" => {
                let (source, settlement, q) = (text(arg(0))?, text(arg(1))?, text(arg(2))?);
                let query = api::StreetsQuery {
                    source_id: &source,
                    settlement: &settlement,
                    q: &q,
                    limit: integer(arg(3))?,
                    offset: integer(arg(4))?,
                };
                api::catalog_streets(p, m, &query)
            }
            "addresses" => {
                let names = [
                    "source_id",
                    "settlement",
                    "street",
                    "include_retained",
                    "limit",
                    "offset",
                ];
                let q = query(arg(0), &names)?;
                let (source, settlement, street) = (
                    opt_text(q.get("source_id"))?,
                    opt_text(q.get("settlement"))?,
                    opt_text(q.get("street"))?,
                );
                let query = api::AddressesQuery {
                    source_id: source.as_deref(),
                    settlement: settlement.as_deref(),
                    street: street.as_deref(),
                    include_retained: flag(q.get("include_retained"))?,
                    limit: integer(q.get("limit"))?,
                    offset: integer(q.get("offset"))?,
                };
                api::addresses(p, m, &query)
            }
            "states" => api::states(p, m, &body!(StateBatch, &rest[0]).address_ids),
            "register" => api::register_watches(p, m, &token, &body!(WatchBatch, &rest[0])),
            "feed" => {
                let names = ["order", "after", "since", "after_id", "limit", "source_id"];
                let q = query(arg(0), &names)?;
                let order = text(q.get("order"))?;
                check(order == "touch" || order == "address")?;
                let (after_id, source) =
                    (opt_text(q.get("after_id"))?, opt_text(q.get("source_id"))?);
                let query = api::FeedQuery {
                    order: &order,
                    after: opt_integer(q.get("after"))?,
                    since: opt_integer(q.get("since"))?,
                    after_id: after_id.as_deref(),
                    limit: integer(q.get("limit"))?,
                    source_id: source.as_deref(),
                };
                api::state_feed(p, m, &query)
            }
            "state" => api::state(p, m, &text(arg(0))?),
            "delete_watch" => api::delete_watch(p, m, &text(arg(0))?),
            "changes" => {
                let source = opt_text(arg(2))?;
                api::changes(p, m, integer(arg(0))?, integer(arg(1))?, source.as_deref())
            }
            "tg_status" => {
                let id = integer(arg(0))?;
                let body = body!(TelegramUserStatus, &rest[1]);
                api::telegram_user_status(p, m, self.env.clone(), &token, id, body.blocked)
            }
            "import" => {
                let id = integer(arg(0))?;
                let body = match subscription_import_rs::port::api::model::validate_import(&py(
                    &rest[1],
                )) {
                    Ok(body) => body,
                    Err(e) => {
                        let errors = e.errors.into_iter().map(|mut detail| {
                            detail.loc.insert(0, Loc::Key("body".into()));
                            detail
                        });
                        return Ok(Step::Invalid(errors.collect()));
                    }
                };
                api::import_subscriptions(p, m, self.env.clone(), &token, id, &body)
            }
            "v2_changes" => {
                let names = [
                    "source_id",
                    "group_after",
                    "address_after",
                    "epoch",
                    "limit",
                ];
                let q = query(arg(0), &names)?;
                let at = api::grouped::Cursor {
                    group_after: opt_integer(q.get("group_after"))?,
                    address_after: opt_integer(q.get("address_after"))?,
                    epoch: opt_integer(q.get("epoch"))?,
                };
                let source = text(q.get("source_id"))?;
                api::grouped::changes(p, m, &source, at, integer(q.get("limit"))?)
            }
            "v2_addresses" => {
                let (source, after) = (text(arg(0))?, opt_text(arg(1))?);
                api::grouped::addresses(p, m, &source, after.as_deref(), integer(arg(2))?)
            }
            _ => return Err(Malformed),
        };
        Ok(Step::Answer(found))
    }

    async fn step(&self, op: &str, args: &[Json]) -> Result<Step, Malformed> {
        const ROUTES: [&str; 16] = [
            "sources",
            "watches",
            "status",
            "settlements",
            "streets",
            "addresses",
            "states",
            "register",
            "feed",
            "state",
            "delete_watch",
            "changes",
            "tg_status",
            "import",
            "v2_changes",
            "v2_addresses",
        ];
        if ROUTES.contains(&op) {
            return self.endpoint(op, args);
        }
        if op.starts_with("admin_") {
            return self.admin(op, args);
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
            "client" => {
                check(args.len() == 2)?;
                let client = self.clients.get(&text(args.first())?).ok_or(Malformed)?;
                locked(&client.spec).update(&args[1])?;
                Ok(PyValue::Null)
            }
            "materialize" => {
                check(args.is_empty())?;
                let done = m.integration_store.set_references_materialized();
                done.map(|()| PyValue::Null).map_err(error_line)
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

/// The twin's checks of a query object's values, made before any dependency.
fn pre_check(op: &str, q: &Map<String, Json>) -> Result<(), Malformed> {
    let get = |name: &str| q.get(name);
    match op {
        "addresses" => {
            for name in ["source_id", "settlement", "street"] {
                opt_text(get(name))?;
            }
            flag(get("include_retained"))?;
            integer(get("limit"))?;
            integer(get("offset"))?;
        }
        "feed" => {
            let order = text(get("order"))?;
            check(order == "touch" || order == "address")?;
            opt_integer(get("after"))?;
            opt_integer(get("since"))?;
            opt_text(get("after_id"))?;
            integer(get("limit"))?;
            opt_text(get("source_id"))?;
        }
        _ => {
            text(get("source_id"))?;
            for name in ["group_after", "address_after", "epoch"] {
                opt_integer(get(name))?;
            }
            integer(get("limit"))?;
        }
    }
    Ok(())
}

/// The twin's checks of a route step's arguments after the caller, made before any dependency.
fn shape(op: &str, rest: &[Json]) -> Result<(), Malformed> {
    let arg = |i: usize| rest.get(i);
    let kinds: &[char] = match op {
        "sources" | "watches" | "status" => &[],
        "settlements" => &['t', 't', 'i', 'i'],
        "streets" => &['t', 't', 't', 'i', 'i'],
        "addresses" | "feed" | "v2_changes" | "states" | "register" => &['_'],
        "state" | "delete_watch" => &['t'],
        "changes" => &['i', 'i', 'o'],
        "tg_status" | "import" => &['i', '_'],
        "v2_addresses" => &['t', 'o', 'i'],
        _ => return Err(Malformed),
    };
    check(rest.len() == kinds.len())?;
    for (i, kind) in kinds.iter().enumerate() {
        match kind {
            'i' => integer(arg(i)).map(|_| ())?,
            't' => text(arg(i)).map(|_| ())?,
            'o' => opt_text(arg(i)).map(|_| ())?,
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

/// A watch row's random id is `<id>` (the original inserts a request's watches in set order).
fn masked(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    const KEY: &str = "\"id\":\"";
    while let Some(at) = rest.find(KEY) {
        let (head, tail) = rest.split_at(at + KEY.len());
        out.push_str(head);
        let hex = tail.len() > 32
            && tail.as_bytes()[32] == b'"'
            && tail[..32]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if hex {
            out.push_str("<id>");
            rest = &tail[32..];
        } else {
            rest = tail;
        }
    }
    out.push_str(rest);
    out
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
        Ok(response) => json!({"body": masked(&String::from_utf8_lossy(&response.body))}),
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

/// `json.loads(json.dumps(value))` with the watch ids masked, as the Python twin keeps a value.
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
    match text.map(|t| py_value::loads(&masked(&t))) {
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
                Ok(body) => {
                    json!({"response": 200, "body": masked(&String::from_utf8_lossy(&body))})
                }
                Err(e) => json!({"error": format!("{}: {}", e.class(), e.message())}),
            }
        }
        Step::Answer(Ok(Written::Raw(body))) => {
            json!({"response": 200, "body": masked(&String::from_utf8_lossy(&body))})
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
    let name = format!("integration-api-twin-{}-{next}", std::process::id());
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
