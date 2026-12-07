//! The Rust twin of `record-env/proxy_admin_twin.py` (its docstring describes the case and the
//! steps): a [`SourceService`] on a fresh database, its proxy pool with the case's health check
//! and discovery text, a fresh provider request log, and the endpoints of [`super::api`] in
//! place of the router's.

use super::api::{self, Download, LogsQuery, Refusal};
use config_rs::port::api::Settings;
use db_rs::port::api::Database;
use group_lookup_rs::port::api::{LookupBody, LookupHttp, LookupRequest, LookupResponse};
use logs_rs::port::api::{MAX_PROVIDER_LOGS, ProviderRequest, ProviderRequestLog, RequestError};
use proxy_import_rs::port::api::ProxyImportError;
use proxy_pool_rs::port::api::{HealthCheck, PoolEnv, PoolOptions};
use proxy_rs::port::api::{ProxyConfig, ProxyError};
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyInt, PyValue};
use pydantic_compat::Model;
use request_models::proxy::{
    ProxyPoolCandidateRequest, ProxyPoolImportRequest, ProxyPoolUseRequest, ProxyUpdateRequest,
};
use serde_json::{Map, Value as Json, json};
use service_rs::port::api::{Error, Options, SourceService};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const START: &str = "2026-10-01T08:00:00Z";
const INVALID: &str = "Некоректні параметри проксі";
const NO_DOWNLOAD: &str = "Не вдалося завантажити список проксі";
const BASE: [(&str, Json); 5] = [
    ("poll_on_startup", Json::Bool(false)),
    ("regional_catalog_interval", Json::Null),
    ("street_sweep_enabled", Json::Bool(false)),
    ("group_lookup_enabled", Json::Bool(false)),
    ("proxy_enabled", Json::Bool(false)),
];

struct Malformed;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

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
        None | Some(Json::Null) => Ok(None),
        Some(value) => text(Some(value)).map(Some),
    }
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

/// `Settings(**BASE, **values)` with no configuration variable set.
fn settings(values: &Json, sources_file: Option<&Path>) -> Result<Settings, Malformed> {
    let vars: HashMap<String, String> = HashMap::new();
    let root = Path::new(config_rs::port::CASE_PROJECT_ROOT);
    let mut out = Settings::from_vars(&vars, root).map_err(|_| Malformed)?;
    let mut map: Map<String, Json> = BASE.map(|(k, v)| (k.to_string(), v)).into_iter().collect();
    map.extend(values.as_object().ok_or(Malformed)?.clone());
    for (key, value) in &map {
        let flag = || value.as_bool().ok_or(Malformed);
        let string = || text(Some(value));
        match key.as_str() {
            "poll_on_startup" => out.poll_on_startup = flag()?,
            "regional_catalog_interval" => out.regional_catalog_interval = 0.0,
            "street_sweep_enabled" => out.street_sweep_enabled = flag()?,
            "group_lookup_enabled" => out.group_lookup_enabled = flag()?,
            "proxy_enabled" => out.proxy_enabled = flag()?,
            "provider_proxy_required" => out.provider_proxy_required = flag()?,
            "default_source" => out.default_source = string()?,
            "fetcher" => out.fetcher = string()?,
            "proxy_host" => out.proxy_host = string()?,
            "proxy_port" => out.proxy_port = value.as_i64().ok_or(Malformed)?,
            "proxy_type" => out.proxy_type = string()?,
            "proxy_username" => out.proxy_username = string()?,
            "proxy_password" => out.proxy_password = string()?,
            _ => return Err(Malformed),
        }
    }
    if let Some(file) = sources_file {
        out.sources_file = file.to_string_lossy().into_owned();
    }
    out.validated(root).map_err(|_| Malformed)
}

/// `ProxyConfig(**fields)`.
fn proxy_config(fields: &Json) -> Result<ProxyConfig, Malformed> {
    use proxy_rs::port::api::{ProxyFields, TimeoutArg};
    let map = fields.as_object().ok_or(Malformed)?;
    let mut f = ProxyFields::default();
    for (key, value) in map {
        match key.as_str() {
            "enabled" => f.enabled = Some(value.as_bool().ok_or(Malformed)?),
            "host" => f.host = Ok(text(Some(value))?),
            "port" => f.port = Some(value.as_i64().ok_or(Malformed)?),
            "proxy_type" => f.proxy_type = Ok(text(Some(value))?),
            "username" => f.username = Some(text(Some(value))?),
            "password" => f.password = Some(text(Some(value))?),
            "read_timeout" => f.read_timeout = TimeoutArg::Number(value.as_f64().ok_or(Malformed)?),
            _ => return Err(Malformed),
        }
    }
    ProxyConfig::new(f).map_err(|_| Malformed)
}

/// `provider_logs.record(**kwargs)`.
fn record(log: &ProviderRequestLog, kwargs: &Json) -> Result<(), Malformed> {
    let map = kwargs.as_object().ok_or(Malformed)?;
    let get = |key: &str| opt_text(map.get(key));
    let mut request = ProviderRequest::new(
        &text(map.get("source_id"))?,
        &text(map.get("operation"))?,
        &text(map.get("transport"))?,
    );
    for key in map.keys() {
        let known = "source_id operation transport channel status target attempt duration_ms \
                     proxy_protocol proxy_server reason error error_code timestamp";
        check(known.split_whitespace().any(|k| k == key))?;
    }
    if let Some(channel) = get("channel")? {
        request.channel = channel;
    }
    if let Some(status) = get("status")? {
        request.status = status;
    }
    request.target = get("target")?.unwrap_or_default();
    request.attempt = get("attempt")?;
    request.duration_ms = match map.get("duration_ms") {
        None | Some(Json::Null) => None,
        Some(n) => Some(n.as_f64().ok_or(Malformed)?),
    };
    request.proxy_protocol = get("proxy_protocol")?;
    request.proxy_server = get("proxy_server")?;
    request.reason = get("reason")?;
    request.error = get("error")?.map(RequestError::Text);
    request.error_code = get("error_code")?;
    request.timestamp = get("timestamp")?;
    log.record(request, None);
    Ok(())
}

/// The case's world: its health checks, discovery text, downloads and the captured log lines.
struct World {
    health: Map<String, Json>,
    discovery: Option<String>,
    downloads: Map<String, Json>,
    log: Mutex<Vec<(String, String)>>,
}

impl World {
    fn log(&self, level: &str, message: String) {
        if level != "DEBUG" {
            lock(&self.log).push((level.to_string(), message));
        }
    }

    /// The check of `host`: its fields, or the error a `{"raise": message}` raises.
    fn check(&self, host: &str) -> Result<Map<String, Json>, String> {
        let unreachable = json!({"ok": false, "error": "Недоступний"});
        let spec = self.health.get(host).unwrap_or(&unreachable);
        if let Some(message) = spec.get("raise") {
            return Err(message.as_str().unwrap_or_default().to_string());
        }
        let fields = ["ok", "protocol", "latency_ms", "external_ip", "error"];
        let field = |k: &str| spec.get(k).cloned().unwrap_or(Json::Null);
        Ok(fields.iter().map(|k| (k.to_string(), field(k))).collect())
    }
}

fn py(value: &Json) -> PyValue {
    from_bridge(value).unwrap_or(PyValue::Null)
}

fn pool_options(
    world: &Arc<World>,
    log: &Arc<ProviderRequestLog>,
    now: jiff::Timestamp,
) -> PoolOptions {
    let w = Arc::clone(world);
    let health: proxy_pool_rs::port::api::HealthChecker = Arc::new(move |config: ProxyConfig| {
        let checked = w.check(&config.host);
        Box::pin(async move {
            let fields = checked.map_err(|m| ProxyError::new("RuntimeError", m))?;
            let get = |k: &str| fields.get(k).cloned().unwrap_or(Json::Null);
            Ok(HealthCheck {
                ok: get("ok").as_bool().unwrap_or(false),
                protocol: get("protocol").as_str().map(str::to_string),
                latency_ms: py(&get("latency_ms")),
                external_ip: py(&get("external_ip")),
                error: get("error").as_str().map(str::to_string),
            })
        })
    });
    let w = Arc::clone(world);
    let fetcher: proxy_pool_rs::port::api::HttpFetcher = Arc::new(move |_url: String| {
        let found = w.discovery.clone();
        Box::pin(async move {
            found.ok_or_else(|| ProxyError::new("RuntimeError", "немає мережі"))
        })
    });
    let (w, l) = (Arc::clone(world), Arc::clone(log));
    let env = PoolEnv {
        to_thread: Arc::new(|_, job| Box::pin(async move { job() })),
        utcnow: Arc::new(move || now),
        perf_counter: Arc::new(|| 1000.0),
        record: Arc::new(move |request| {
            l.record(request, None);
        }),
        log: Arc::new(move |level: &str, message| w.log(level, message)),
        ..PoolEnv::default()
    };
    PoolOptions {
        health_checker: Some(health),
        http_fetcher: Some(fetcher),
        env,
        ..PoolOptions::default()
    }
}

fn download(world: &Arc<World>) -> Download {
    let w = Arc::clone(world);
    Arc::new(move |url: String| {
        let item = w.downloads.get(&url).cloned();
        Box::pin(async move {
            // A `ProxyImportError` holds a static text; the harness leaks the case's few messages.
            let leak = |m: &str| -> &'static str { Box::leak(m.to_string().into_boxed_str()) };
            match item {
                None => Err(ProxyImportError(NO_DOWNLOAD)),
                Some(Json::String(text)) => Ok(text),
                Some(other) => {
                    let message = other
                        .get("error")
                        .and_then(Json::as_str)
                        .unwrap_or(NO_DOWNLOAD);
                    Err(ProxyImportError(leak(message)))
                }
            }
        })
    })
}

/// A body validated by the route's model; `None` is `_ProxyAdminRoute`'s 422.
fn model<M: Model>(body: &Json) -> Result<M, Refusal> {
    let value = from_bridge(body).map_err(|_| Refusal::Http(422, INVALID.into()))?;
    M::validate_body(&value, &[]).map_err(|_| Refusal::Http(422, INVALID.into()))
}

fn int(value: &Json) -> Result<PyInt, Malformed> {
    match &py(value) {
        PyValue::Int(n) => Ok(n.clone()),
        _ => Err(Malformed),
    }
}

struct Run {
    service: Arc<SourceService<NoHttp>>,
    log: Arc<ProviderRequestLog>,
    download: Download,
}

type Step = Result<PyValue, Refusal>;

impl Run {
    async fn step(&self, op: &str, args: &[Json]) -> Result<Step, Malformed> {
        let svc = &*self.service;
        let one = || -> Result<&Json, Malformed> {
            check(args.len() == 1)?;
            args.first().ok_or(Malformed)
        };
        Ok(match op {
            "get_proxy" => api::get_proxy(svc),
            "update" => match model::<ProxyUpdateRequest>(one()?) {
                Ok(body) => api::update_proxy(svc, &body).await,
                Err(e) => Err(e),
            },
            "check" => match one()? {
                Json::Null => api::check_proxy(svc, None).await,
                body => match model::<ProxyUpdateRequest>(body) {
                    Ok(body) => api::check_proxy(svc, Some(&body)).await,
                    Err(e) => Err(e),
                },
            },
            "logs" => {
                let p = one()?.as_object().ok_or(Malformed)?;
                let names = "source sources scope channel status operation limit";
                check(p.keys().all(|k| names.split(' ').any(|n| n == k)))?;
                let query = LogsQuery {
                    source: opt_text(p.get("source"))?,
                    sources: opt_text(p.get("sources"))?,
                    scope: opt_text(p.get("scope"))?.unwrap_or_else(|| "all".into()),
                    channel: opt_text(p.get("channel"))?,
                    status: opt_text(p.get("status"))?,
                    operation: opt_text(p.get("operation"))?,
                    limit: p.get("limit").map_or(Ok(PyInt::Small(200)), int)?,
                };
                api::get_provider_logs(svc, &self.log, &query)
            }
            "clear" => {
                let p = one()?.as_object().ok_or(Malformed)?;
                check(
                    p.keys()
                        .all(|k| ["source", "sources", "scope"].contains(&k.as_str())),
                )?;
                let scope = opt_text(p.get("scope"))?.unwrap_or_else(|| "all".into());
                let (source, sources) = (opt_text(p.get("source"))?, opt_text(p.get("sources"))?);
                api::clear_provider_logs(&self.log, source.as_deref(), sources.as_deref(), &scope)
            }
            "pool" => api::get_proxy_pool(svc, &int(one()?)?),
            "import" => match model::<ProxyPoolImportRequest>(one()?) {
                Ok(body) => api::import_proxy_pool(svc, &body, &self.download).await,
                Err(e) => Err(e),
            },
            "use" => match model::<ProxyPoolUseRequest>(one()?) {
                Ok(body) => api::use_proxy_pool_candidate(svc, &body.address).await,
                Err(e) => Err(e),
            },
            "scan" => api::scan_proxy_pool(svc, &int(one()?)?).await,
            "add" => match model::<ProxyPoolCandidateRequest>(one()?) {
                Ok(body) => api::add_proxy_pool_candidate(svc, &body).await,
                Err(e) => Err(e),
            },
            "remove" => api::remove_proxy_pool_candidate(svc, &text(Some(one()?))?).await,
            "record" => {
                record(&self.log, one()?)?;
                Ok(PyValue::Null)
            }
            "wait_checked" => {
                let wanted: Vec<String> = (one()?.as_array().ok_or(Malformed)?.iter())
                    .map(|a| text(Some(a)))
                    .collect::<Result<_, _>>()?;
                let pool = &svc.proxy_pool;
                for _ in 0..500 {
                    let checked = wanted.iter().all(|a| {
                        let entry = pool.entry(a);
                        let at = entry.as_ref().and_then(|e| e.get("last_checked_at"));
                        at.is_some_and(|at| at.truthy())
                    });
                    if checked && pool.pending_checks().is_empty() {
                        return Ok(Ok(PyValue::Null));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                Ok(PyValue::Str("timeout".into()))
            }
            "rows" => {
                rows(&svc.db).map_err(|e| Refusal::Unhandled(format!("{}: {}", e.class, e.message)))
            }
            _ => return Err(Malformed),
        })
    }
}

/// `SELECT * FROM ua_proxy_pool ORDER BY address` and `FROM proxy_settings` as lists.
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
        let mut out = indexmap::IndexMap::new();
        for (name, sql) in [
            ("pool", "SELECT * FROM ua_proxy_pool ORDER BY address"),
            ("proxy_settings", "SELECT * FROM proxy_settings"),
        ] {
            let table = sql.split(' ').nth(3).unwrap_or_default();
            let exists: i64 = conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name=?",
                    [table],
                    |r| r.get(0),
                )
                .map_err(sqlite)?;
            let found = match exists {
                0 => PyValue::Null,
                _ => table_of(conn, sql).map_err(sqlite)?,
            };
            out.insert(name.to_string(), found);
        }
        Ok(PyValue::Dict(out))
    })
}

fn outcome(step: Step, log: Vec<(String, String)>) -> Json {
    let mut out = match step {
        Ok(value) => json!({"ok": to_bridge(&value)}),
        Err(Refusal::Http(status, detail)) => json!({"http": [status, detail]}),
        Err(Refusal::Unhandled(line)) => json!({"error": line}),
    };
    if !log.is_empty() {
        let mut log = log;
        log.sort();
        out["log"] = json!(
            log.into_iter()
                .map(|(l, m)| json!([l, m]))
                .collect::<Vec<_>>()
        );
    }
    out
}

async fn run_case(case: &Json, folder: &Path) -> Result<Json, Malformed> {
    let steps = case
        .get("steps")
        .and_then(Json::as_array)
        .ok_or(Malformed)?;
    let now: jiff::Timestamp = START.parse().map_err(|_| Malformed)?;
    let empty = Map::new();
    let object = |key: &str| -> Result<Map<String, Json>, Malformed> {
        match case.get(key) {
            None | Some(Json::Null) => Ok(empty.clone()),
            Some(Json::Object(map)) => Ok(map.clone()),
            Some(_) => Err(Malformed),
        }
    };
    let world = Arc::new(World {
        health: object("health")?,
        discovery: opt_text(case.get("discovery"))?,
        downloads: object("downloads")?,
        log: Mutex::new(Vec::new()),
    });
    let civil = now.to_zoned(jiff::tz::TimeZone::UTC).datetime();
    let maxlen = i64::try_from(MAX_PROVIDER_LOGS).map_err(|_| Malformed)?;
    let log = ProviderRequestLog::with_clock(Some(maxlen), Arc::new(move || civil));
    let log = Arc::new(log.map_err(|_| Malformed)?);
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
    let db = Arc::new(db);
    if let Some(list) = case.get("stored_sql").filter(|v| !v.is_null()) {
        let sql: Vec<String> = (list.as_array().ok_or(Malformed)?.iter())
            .map(|s| text(Some(s)))
            .collect::<Result<_, _>>()?;
        let ran = db.transaction(|conn| {
            for statement in &sql {
                conn.execute(statement, [])
                    .map_err(db_rs::port::api::sqlite_error)?;
            }
            Ok(())
        });
        ran.map_err(|_| Malformed)?;
    }
    if let Some(fields) = case.get("stored_proxy").filter(|v| !v.is_null()) {
        let config = proxy_config(fields)?;
        proxy_rs::port::api::save_proxy_settings(&db, &config, now).map_err(|_| Malformed)?;
    }
    if let Some(records) = case.get("records").filter(|v| !v.is_null()) {
        for kwargs in records.as_array().ok_or(Malformed)? {
            record(&log, kwargs)?;
        }
    }
    let root = std::path::PathBuf::from(config_rs::port::CASE_PROJECT_ROOT);
    let mut options = Options::new(NoHttp, root);
    options.pool = pool_options(&world, &log, now);
    let w = Arc::clone(&world);
    options.health = Some(Arc::new(move |config: ProxyConfig| {
        let checked = w.check(&config.host);
        Box::pin(async move {
            let mut fields = checked.map_err(|m| Error::new("RuntimeError", m))?;
            let seen = json!([
                config.host,
                config.port,
                config.proxy_type,
                config.username,
                config.password
            ]);
            fields.insert("checked".into(), seen);
            Ok(py(&Json::Object(fields)))
        })
    }));
    options.now = clock;
    let w = Arc::clone(&world);
    options.log = Arc::new(move |level: &str, message| w.log(level, message));
    let service = SourceService::new(db, settings, options).map_err(|_| Malformed)?;
    let run = Run {
        service: Arc::clone(&service),
        log,
        download: download(&world),
    };
    let mut outcomes = Vec::new();
    for step in steps {
        let step = step.as_array().filter(|s| !s.is_empty()).ok_or(Malformed)?;
        let op = text(step.first())?;
        lock(&world.log).clear();
        let done = run.step(&op, step.get(1..).unwrap_or_default()).await?;
        let log = std::mem::take(&mut *lock(&world.log));
        outcomes.push(outcome(done, log));
    }
    service.proxy_pool.stop().await;
    service.close();
    Ok(json!({"steps": outcomes}))
}

/// `script(case)`: the outcomes of the case's steps, or `TypeError: malformed case`.
pub fn run(case: &Json) -> Result<Json, String> {
    let malformed = || "TypeError: malformed case".to_string();
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let name = format!("proxy-admin-twin-{}-{next}", std::process::id());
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
