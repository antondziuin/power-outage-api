//! The Rust twin of `record-env/address_api_twin.py` (its docstring describes the case and the
//! steps): a [`SourceService`] on a fresh database with the case's provider clients and the
//! fixed clocks, and the endpoints of [`super::api`] in place of the router's.

use super::api::{self, Refusal};
use address_service_rs::port::api::{
    AddressClient, AddressService, Answer, BoxFuture, Error, Fetched, LookupOptions,
};
use config_rs::port::api::Settings;
use db_rs::port::api::{Catalog, Database};
use group_lookup_rs::port::api::{LookupBody, LookupHttp, LookupRequest, LookupResponse};
use indexmap::IndexMap;
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyInt, PyValue};
use pydantic_compat::{Loc, Model};
use request_models::address_api::{SubscriptionCreate, SubscriptionUpdate};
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

fn optional_text(value: Option<&Json>) -> Result<Option<String>, Malformed> {
    match value {
        Some(Json::Null) => Ok(None),
        other => text(other).map(Some),
    }
}

/// An `int` of the case (`{"$int": ...}` past 2**53); a bool is not one.
fn integer(value: Option<&Json>) -> Result<i64, Malformed> {
    match value.map(py) {
        Some(PyValue::Int(PyInt::Small(n))) => Ok(n),
        _ => Err(Malformed),
    }
}

fn flag(value: Option<&Json>) -> Result<bool, Malformed> {
    value.and_then(Json::as_bool).ok_or(Malformed)
}

fn py(value: &Json) -> PyValue {
    from_bridge(value).unwrap_or(PyValue::Null)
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
    /// The twin's defaults: `{}`, `None`, `{}`, no failure.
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
        let number = || match value {
            Json::Bool(_) => Err(Malformed),
            other => other.as_f64().ok_or(Malformed),
        };
        match key.as_str() {
            "default_source" => out.default_source = text(Some(value))?,
            "address_subscriptions_only" => out.address_subscriptions_only = flag(Some(value))?,
            "group_lookup_enabled" => out.group_lookup_enabled = flag(Some(value))?,
            "integration_state_max_age_seconds" => {
                out.integration_state_max_age_seconds = number()?
            }
            "address_cache_ttl" => out.address_cache_ttl = number()?,
            _ => return Err(Malformed),
        }
    }
    if let Some(file) = sources_file {
        out.sources_file = file.to_string_lossy().into_owned();
    }
    out.validated(root).map_err(|_| Malformed)
}

/// What a step gives: the endpoint's answer (with the poll's status), the body's validation
/// errors, or a harness value.
enum Step {
    Answer(Result<PyValue, Refusal>, Option<u16>),
    Invalid(Vec<pydantic_compat::ErrorDetail>),
    Value(Result<PyValue, Refusal>),
}

/// A body validated by the route's model as FastAPI validates it (errors under `body`).
fn model<M: Model>(body: &Json) -> Result<M, Step> {
    let value = py(body);
    M::validate_body(&value, &[Loc::Key("body".into())]).map_err(Step::Invalid)
}

fn error_line(e: Error) -> Refusal {
    Refusal::Unhandled(format!("{}: {}", e.class, e.message))
}

struct Run {
    service: Arc<SourceService<NoHttp>>,
    clients: HashMap<String, Arc<Client>>,
    wall: Arc<Mutex<jiff::Timestamp>>,
}

impl Run {
    fn manager(&self) -> &AddressService {
        &self.service.addresses
    }

    /// An endpoint step: its source through the router's dependency first, then the endpoint.
    async fn endpoint(&self, op: &str, args: &[Json]) -> Result<Step, Malformed> {
        let m = self.manager();
        check(!args.is_empty())?;
        let source = match api::source_id(m, optional_text(args.first())?.as_deref()) {
            Ok(source) => source,
            Err(refusal) => return Ok(Step::Answer(Err(refusal), None)),
        };
        let source = source.as_str();
        let rest = &args[1..];
        let arity = |count: usize| check(rest.len() == count);
        let arg = |i: usize| rest.get(i);
        let answer = match op {
            "settlements" => {
                arity(0)?;
                api::settlements(m, source)
            }
            "streets" => {
                arity(3)?;
                let (settlement, q) = (text(arg(0))?, text(arg(1))?);
                api::streets(m, source, &settlement, &q, integer(arg(2))?)
            }
            "buildings" => {
                arity(3)?;
                let (settlement, street) = (text(arg(0))?, text(arg(1))?);
                api::buildings(m, source, &settlement, &street, flag(arg(2))?).await
            }
            "street_response" => {
                arity(2)?;
                api::street_response(m, source, &text(arg(0))?, &text(arg(1))?)
            }
            "subscriptions" => {
                arity(2)?;
                api::subscriptions(m, source, flag(arg(0))?, flag(arg(1))?)
            }
            "subscribe" => {
                arity(1)?;
                match model::<SubscriptionCreate>(&rest[0]) {
                    Ok(body) => api::subscribe(m, source, &body).await,
                    Err(step) => return Ok(step),
                }
            }
            "detail" | "state" | "raw" | "archive" => {
                arity(1)?;
                let id = integer(arg(0))?;
                match op {
                    "detail" => api::detail(m, source, id),
                    "state" => api::state(m, source, id),
                    "raw" => api::raw(m, source, id),
                    _ => api::archive(m, source, id),
                }
            }
            "update" => {
                arity(2)?;
                let id = integer(arg(0))?;
                match model::<SubscriptionUpdate>(&rest[1]) {
                    Ok(body) => api::update_subscription(m, source, id, &body),
                    Err(step) => return Ok(step),
                }
            }
            "poll" => {
                arity(2)?;
                let (id, background) = (integer(arg(0))?, flag(arg(1))?);
                return Ok(match api::poll(m, source, id, background).await {
                    Ok((status, value)) => Step::Answer(Ok(value), Some(status)),
                    Err(refusal) => Step::Answer(Err(refusal), None),
                });
            }
            "history" | "snapshots" => {
                arity(3)?;
                let (id, limit, offset) = (integer(arg(0))?, integer(arg(1))?, integer(arg(2))?);
                match op {
                    "history" => api::history(m, source, id, limit, offset),
                    _ => api::snapshots(m, source, id, limit, offset),
                }
            }
            _ => return Err(Malformed),
        };
        Ok(Step::Answer(answer, None))
    }

    async fn step(&self, op: &str, args: &[Json]) -> Result<Step, Malformed> {
        const ENDPOINTS: [&str; 14] = [
            "settlements",
            "streets",
            "buildings",
            "street_response",
            "subscriptions",
            "subscribe",
            "detail",
            "state",
            "raw",
            "archive",
            "update",
            "poll",
            "history",
            "snapshots",
        ];
        if ENDPOINTS.contains(&op) {
            return self.endpoint(op, args).await;
        }
        let svc = &*self.service;
        let m = self.manager();
        Ok(Step::Value(match op {
            "source_id" => {
                check(args.len() == 1)?;
                api::source_id(m, optional_text(args.first())?.as_deref()).map(PyValue::Str)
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
                            .map_err(|e| error_line(e.into()))
                    })
            }
            "client" => {
                check(args.len() == 2)?;
                let client = self.clients.get(&text(args.first())?).ok_or(Malformed)?;
                locked(&client.spec).update(&args[1])?;
                Ok(PyValue::Null)
            }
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
                ran.map(|()| PyValue::Null)
                    .map_err(|e| error_line(e.into()))
            }
            "settle" => {
                check(args.len() == 2)?;
                let (source, id) = (text(args.first())?, integer(args.get(1))?);
                for _ in 0..500 {
                    let detail = match m.detail(&source, id) {
                        Ok(detail) => detail,
                        Err(e) => return Ok(Step::Value(Err(error_line(e)))),
                    };
                    if detail.get("poll_status") == Some(&s("idle")) {
                        return Ok(Step::Value(Ok(PyValue::Null)));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                Ok(s("timeout"))
            }
            "wall" => {
                check(args.len() == 1)?;
                let at: jiff::Timestamp = text(args.first())?.parse().map_err(|_| Malformed)?;
                *locked(&self.wall) = at;
                Ok(PyValue::Null)
            }
            "shutdown" => {
                check(args.is_empty())?;
                m.stop().await.map(|()| PyValue::Null).map_err(error_line)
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

/// The value as FastAPI writes a route's `dict[str, Any]` result.
fn written(value: &PyValue) -> Json {
    match fastapi_compat::serialize::serialize(&fastapi_compat::serialize::DICT_ANY, value) {
        Ok(body) => json!({"body": String::from_utf8_lossy(&body)}),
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
        Refusal::Http(status, detail) => json!({"http": [status, detail]}),
        Refusal::Unhandled(line) => json!({"error": line}),
    };
    match step {
        Step::Answer(Ok(value), status) => {
            let mut out = Map::new();
            out.insert("ok".into(), to_bridge(&value));
            if let Json::Object(body) = written(&value) {
                out.extend(body);
            }
            if let Some(status) = status {
                out.insert("status".into(), json!(status));
            }
            Json::Object(out)
        }
        Step::Answer(Err(refusal), _) | Step::Value(Err(refusal)) => refused(refusal),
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
    let db = Database::open_with(&path, "dtek-kyiv", Arc::clone(&clock)).map_err(|_| Malformed)?;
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
    options.street.now = Some(Arc::clone(&clock));
    options.street.utcnow = Some(Arc::clone(&clock));
    options.street.clock = Some(Arc::new(|| MONOTONIC));
    let naive = group_lookup_rs::port::api::naive(start);
    options.group.now = Arc::new(move || naive);
    let service = SourceService::new(Arc::new(db), settings, options).map_err(|_| Malformed)?;
    let run = Run {
        service: Arc::clone(&service),
        clients,
        wall,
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
    let name = format!("address-api-twin-{}-{next}", std::process::id());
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
