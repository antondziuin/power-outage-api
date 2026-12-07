//! The Rust twin of `record-env/sweep_admin_twin.py` (its docstring describes the case and the
//! steps): a [`SourceService`] on a fresh database with the case's provider clients and the
//! fixed clocks, and the endpoints of [`super::api`] in place of the router's.

use super::api::{self, Refusal, models};
use address_service_rs::port::api::{AddressClient, Answer, BoxFuture, Error, LookupOptions};
use config_rs::port::api::Settings;
use db_rs::port::api::{Catalog, Database};
use group_lookup_rs::port::api::{LookupBody, LookupHttp, LookupRequest, LookupResponse};
use indexmap::IndexMap;
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyInt, PyValue};
use pydantic_compat::Model;
use request_models::admin_sweep_api::{
    GroupSweepSettingsUpdate, SweepSettingsUpdate, SweepStartRequest,
};
use serde_json::{Map, Value as Json, json};
use service_rs::port::api::{Options, SourceService};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

const START: &str = "2026-11-20T08:00:00Z";
const MONOTONIC: f64 = 1000.0;
const INVALID: &str = "Некоректні поля запиту";
const NO_PROVIDER: &str = "no provider in the harness";
const WRITTEN: [&str; 9] = [
    "overview", "status", "group", "catalog", "start", "pause", "resume", "stop", "update",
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

/// A provider client of the case: its catalogue never ends, or fails at once.
struct Client {
    using_proxy: bool,
    /// `None`: pending; else the `RuntimeError`'s message.
    error: Option<String>,
}

impl Client {
    fn of(spec: &Json) -> Result<Client, Malformed> {
        let map = spec.as_object().ok_or(Malformed)?;
        check(map.keys().all(|k| k == "using_proxy" || k == "catalog"))?;
        let using_proxy = match map.get("using_proxy") {
            None => false,
            Some(flag) => flag.as_bool().ok_or(Malformed)?,
        };
        let error = match map.get("catalog") {
            None => None,
            Some(Json::String(pending)) if pending == "pending" => None,
            Some(failure) => Some(text(failure.get("error"))?),
        };
        Ok(Client { using_proxy, error })
    }
}

impl AddressClient for Client {
    fn catalog(&self) -> BoxFuture<'_, Result<PyValue, Error>> {
        Box::pin(async move {
            match &self.error {
                None => std::future::pending().await,
                Some(message) => {
                    // The failure comes after the route has answered (the twin's 0.05 s).
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    Err(Error::new("RuntimeError", message.clone()))
                }
            }
        })
    }

    fn lookup<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: LookupOptions,
    ) -> BoxFuture<'a, Result<Answer, Error>> {
        Box::pin(async move { Err(Error::new("RuntimeError", NO_PROVIDER)) })
    }

    fn aclose(&self) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move { Ok(()) })
    }

    fn using_proxy(&self) -> bool {
        self.using_proxy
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
        let flag = || value.as_bool().ok_or(Malformed);
        let number = || match value {
            Json::Bool(_) => Err(Malformed),
            other => other.as_f64().ok_or(Malformed),
        };
        match key.as_str() {
            "street_sweep_enabled" => out.street_sweep_enabled = flag()?,
            "group_lookup_enabled" => out.group_lookup_enabled = flag()?,
            "regional_catalog_interval" => out.regional_catalog_interval = number()?,
            "address_min_delay" => out.address_min_delay = number()?,
            "street_sweep_min_delay" => out.street_sweep_min_delay = number()?,
            "street_sweep_default_delay" => out.street_sweep_default_delay = number()?,
            _ => return Err(Malformed),
        }
    }
    if let Some(file) = sources_file {
        out.sources_file = file.to_string_lossy().into_owned();
    }
    out.validated(root).map_err(|_| Malformed)
}

fn py(value: &Json) -> PyValue {
    from_bridge(value).unwrap_or(PyValue::Null)
}

/// A body validated by the route's model; a refusal is `PrivateRoute`'s 422.
fn model<M: Model>(body: &Json) -> Result<M, Refusal> {
    let value = from_bridge(body).map_err(|_| Refusal::Http(422, INVALID.into()))?;
    M::validate_body(&value, &[]).map_err(|_| Refusal::Http(422, INVALID.into()))
}

/// An optional body: `null` is no body.
fn optional<M: Model>(body: &Json) -> Result<Option<M>, Refusal> {
    match body {
        Json::Null => Ok(None),
        body => model(body).map(Some),
    }
}

type Step = Result<PyValue, Refusal>;

struct Run {
    service: Arc<SourceService<NoHttp>>,
}

impl Run {
    async fn step(&self, op: &str, args: &[Json]) -> Result<Step, Malformed> {
        let svc = &*self.service;
        let sweeps = &*svc.sweeps;
        let arity = |count: usize| check(args.len() == count);
        let arg = |i: usize| text(args.get(i));
        Ok(match op {
            "overview" => {
                arity(0)?;
                api::overview(sweeps)
            }
            "status" => {
                arity(1)?;
                api::status(sweeps, &arg(0)?)
            }
            "group" => {
                arity(2)?;
                let source = arg(0)?;
                match model::<GroupSweepSettingsUpdate>(&args[1]) {
                    Ok(body) => api::configure_group_sweep(sweeps, &source, &body),
                    Err(e) => Err(e),
                }
            }
            "catalog" => {
                arity(1)?;
                api::refresh_catalog(sweeps, &arg(0)?).await
            }
            "start" => {
                arity(3)?;
                let (source, mode) = (arg(0)?, arg(1)?);
                match optional::<SweepStartRequest>(&args[2]) {
                    Ok(body) => api::start(sweeps, &source, &mode, body.as_ref()).await,
                    Err(e) => Err(e),
                }
            }
            "resume" => {
                arity(3)?;
                let (source, mode) = (arg(0)?, arg(1)?);
                match optional::<SweepSettingsUpdate>(&args[2]) {
                    Ok(body) => api::resume(sweeps, &source, &mode, body.as_ref()).await,
                    Err(e) => Err(e),
                }
            }
            "pause" | "stop" => {
                arity(2)?;
                let (source, mode) = (arg(0)?, arg(1)?);
                match op {
                    "pause" => api::pause(sweeps, &source, &mode).await,
                    _ => api::stop(sweeps, &source, &mode).await,
                }
            }
            "update" => {
                arity(3)?;
                let (source, mode) = (arg(0)?, arg(1)?);
                match model::<SweepSettingsUpdate>(&args[2]) {
                    Ok(body) => api::update(sweeps, &source, &mode, &body).await,
                    Err(e) => Err(e),
                }
            }
            "save_catalog" => {
                arity(2)?;
                let source = arg(0)?;
                let error = |e: py_value::PyError| {
                    Refusal::Unhandled(format!("{}: {}", e.class, e.message))
                };
                match svc.parent.databases.get(&source) {
                    None => Err(Refusal::Unhandled(format!("KeyError: '{source}'"))),
                    Some(db) => Catalog::normalize(&py(&args[1]))
                        .and_then(|catalog| db.save_catalog(&catalog, None))
                        .map(|revision| PyValue::Int(PyInt::Small(revision)))
                        .map_err(error),
                }
            }
            "sql" => {
                arity(1)?;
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
                ran.map_err(|_| Malformed)?;
                Ok(PyValue::Null)
            }
            "settle" => {
                arity(1)?;
                let source = arg(0)?;
                for _ in 0..500 {
                    let collection = svc.addresses.catalog_collection(&source);
                    let running = collection
                        .ok()
                        .flatten()
                        .and_then(|c| c.get("running").map(PyValue::truthy));
                    if running != Some(true) {
                        return Ok(Ok(PyValue::Null));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                Ok(PyValue::Str("timeout".into()))
            }
            "shutdown" => {
                arity(0)?;
                let stopped = svc.addresses.stop().await;
                stopped
                    .map(|()| PyValue::Null)
                    .map_err(|e| Refusal::Unhandled(format!("{}: {}", e.class, e.message)))
            }
            "rows" => {
                arity(0)?;
                rows(&svc.db).map_err(|e| Refusal::Unhandled(format!("{}: {}", e.class, e.message)))
            }
            _ => return Err(Malformed),
        })
    }
}

/// The rows of the sweeps' tables, as lists.
fn rows(db: &Database) -> Result<PyValue, py_value::PyError> {
    use rusqlite::types::ValueRef;
    let table_of = |conn: &rusqlite::Connection, sql: &str| -> Result<PyValue, rusqlite::Error> {
        let mut statement = conn.prepare(sql)?;
        let width = statement.column_count();
        let mut found = statement.query([])?;
        let mut out = Vec::new();
        while let Some(row) = found.next()? {
            let mut items = Vec::new();
            for i in 0..width {
                items.push(match row.get_ref(i)? {
                    ValueRef::Null => PyValue::Null,
                    ValueRef::Integer(n) => PyValue::Int(PyInt::Small(n)),
                    ValueRef::Real(x) => PyValue::Float(x),
                    ValueRef::Text(t) => PyValue::Str(String::from_utf8_lossy(t).into_owned()),
                    ValueRef::Blob(b) => PyValue::Str(format!("<blob {}>", b.len())),
                });
            }
            out.push(PyValue::List(items));
        }
        Ok(PyValue::List(out))
    };
    db.read(|conn| {
        let sqlite = |e: rusqlite::Error| py_value::PyError::new("DatabaseError", e.to_string());
        let mut out = IndexMap::new();
        for table in [
            "address_sweep_jobs",
            "address_sweep_health",
            "kyiv_group_sweep_settings",
            "kyiv_group_sweep_controls",
        ] {
            let exists: i64 = conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name=?",
                    [table],
                    |r| r.get(0),
                )
                .map_err(sqlite)?;
            let found = match exists {
                0 => PyValue::Null,
                _ => table_of(conn, &format!("SELECT * FROM {table} ORDER BY 1, 2"))
                    .map_err(sqlite)?,
            };
            out.insert(table.to_string(), found);
        }
        Ok(PyValue::Dict(out))
    })
}

/// The value as FastAPI writes it through the route's response model.
fn written(op: &str, value: &PyValue) -> Json {
    let kind = match op {
        "overview" => &models::OVERVIEW,
        _ => &models::SOURCE,
    };
    match fastapi_compat::serialize::serialize(kind, value) {
        Ok(body) => json!({"body": String::from_utf8_lossy(&body)}),
        Err(e) => json!({"body_error": e.class}),
    }
}

fn outcome(op: &str, step: Step) -> Json {
    match step {
        Ok(value) => {
            let mut out = json!({"ok": to_bridge(&value)});
            if WRITTEN.contains(&op)
                && let (Some(out), Json::Object(more)) = (out.as_object_mut(), written(op, &value))
            {
                out.extend(more);
            }
            out
        }
        Err(Refusal::Http(status, detail)) => json!({"http": [status, detail]}),
        Err(Refusal::Unhandled(line)) => json!({"error": line}),
    }
}

async fn run_case(case: &Json, folder: &Path) -> Result<Json, Malformed> {
    let steps = case
        .get("steps")
        .and_then(Json::as_array)
        .ok_or(Malformed)?;
    let now: jiff::Timestamp = START.parse().map_err(|_| Malformed)?;
    let clients = match case.get("clients") {
        None | Some(Json::Null) => Map::new(),
        Some(Json::Object(map)) => map.clone(),
        Some(_) => return Err(Malformed),
    };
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
    let clock: db_rs::port::api::Clock = Arc::new(move || now);
    let path = folder.join("dtek.db");
    let db = Database::open_with(&path, "dtek-kyiv", Arc::clone(&clock)).map_err(|_| Malformed)?;
    let root = std::path::PathBuf::from(config_rs::port::CASE_PROJECT_ROOT);
    let mut options = Options::new(NoHttp, root);
    for (source, spec) in &clients {
        let client: Arc<dyn AddressClient> = Arc::new(Client::of(spec)?);
        options.clients.insert(source.clone(), client);
    }
    options.now = Arc::clone(&clock);
    options.address_env.now = Arc::clone(&clock);
    options.address_env.clock = Arc::new(|| MONOTONIC);
    options.integration_env.clock = Arc::clone(&clock);
    options.street.now = Some(Arc::clone(&clock));
    options.street.utcnow = Some(Arc::clone(&clock));
    options.street.clock = Some(Arc::new(|| MONOTONIC));
    let naive = group_lookup_rs::port::api::naive(now);
    options.group.now = Arc::new(move || naive);
    let service = SourceService::new(Arc::new(db), settings, options).map_err(|_| Malformed)?;
    let run = Run {
        service: Arc::clone(&service),
    };
    let mut outcomes = Vec::new();
    for step in steps {
        let step = step.as_array().filter(|s| !s.is_empty()).ok_or(Malformed)?;
        let op = text(step.first())?;
        let done = run.step(&op, step.get(1..).unwrap_or_default()).await?;
        outcomes.push(outcome(&op, done));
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
    let name = format!("sweep-admin-twin-{}-{next}", std::process::id());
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
