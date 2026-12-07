//! The Rust twin of `record-env/service_twin.py` (its docstring describes the case and the
//! steps): a [`SourceService`] on a fresh database, with scripted fetchers wrapped around the
//! ones the adapters build, scripted address clients, a fallback fetch and a proxy health check
//! of the case, and the clocks of the twin.

use super::api::{Error, Given, Options, ProxyUpdate, SourceService};
use address_service_rs::port::api::{self as addr, AddressClient, Answer, LookupOptions};
use config_rs::port::api::Settings;
use db_rs::port::api::Database;
use fetchers_rs::port::api::BoxFuture;
use fetchers_rs::port::api::{FetchResult, Fetcher, ProxyError};
use group_lookup_rs::port::api::{LookupBody, LookupHttp, LookupRequest, LookupResponse};
use indexmap::IndexMap;
use poller_rs::port::api::PollEnv;
use py_value::bridge::to_bridge;
use py_value::{PyInt, PyValue};
use serde_json::{Value as Json, json};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const START: &str = "2026-10-01T08:00:00Z";
const SEEN: [&str; 9] = [
    "source_url",
    "fetcher",
    "proxy_enabled",
    "proxy_host",
    "proxy_port",
    "proxy_type",
    "proxy_username",
    "proxy_password",
    "provider_proxy_required",
];
const PROXY_FIELDS: [&str; 9] = [
    "enabled",
    "host",
    "port",
    "proxy_type",
    "username",
    "password",
    "connect_timeout",
    "read_timeout",
    "write_timeout",
];

struct Malformed;

type Step = Result<Json, Error>;

fn check(condition: bool) -> Result<(), Malformed> {
    condition.then_some(()).ok_or(Malformed)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn text(value: Option<&Json>) -> Result<String, Malformed> {
    value
        .and_then(Json::as_str)
        .map(str::to_string)
        .ok_or(Malformed)
}

fn error_class(name: &str) -> Result<&'static str, Malformed> {
    ["FetchError", "ParseError", "RuntimeError", "ValueError"]
        .into_iter()
        .find(|c| *c == name)
        .ok_or(Malformed)
}

/// `_error(spec)`: `[class, message]`.
fn scripted_error(spec: &Json) -> Result<Error, Malformed> {
    let pair = spec.as_array().filter(|p| p.len() == 2).ok_or(Malformed)?;
    let class = error_class(&text(pair.first())?)?;
    Ok(Error::new(class, text(pair.get(1))?))
}

/// `_seen(settings)`.
fn seen(s: &Settings) -> Json {
    let values = [
        json!(s.source_url),
        json!(s.fetcher),
        json!(s.proxy_enabled),
        json!(s.proxy_host),
        json!(s.proxy_port),
        json!(s.proxy_type),
        json!(s.proxy_username),
        json!(s.proxy_password),
        json!(s.provider_proxy_required),
    ];
    let mut out: serde_json::Map<String, Json> =
        SEEN.iter().map(|k| k.to_string()).zip(values).collect();
    out.insert("poll_interval".into(), json!(s.poll_interval));
    Json::Object(out)
}

/// What the twin's fakes and patches observe.
struct World {
    now: jiff::Timestamp,
    perf: Mutex<f64>,
    log: Mutex<Vec<(String, String, String)>>,
    pages: IndexMap<String, String>,
    items: Mutex<HashMap<String, (Vec<Json>, usize)>>,
    closed: Mutex<HashMap<String, i64>>,
    fallback: Vec<Json>,
    fallback_calls: Mutex<Vec<Json>>,
    health_calls: Mutex<Vec<Json>>,
    /// What `fetcher.settings = ...` gave each fake fetcher and client (`_seen`).
    retuned_fetchers: Mutex<IndexMap<String, Json>>,
    retuned_clients: Mutex<IndexMap<String, Json>>,
    client_closed: Mutex<IndexMap<String, i64>>,
}

impl World {
    fn log(&self, level: &str, message: String, logger: &str) {
        let record = (level.to_string(), message, logger.to_string());
        lock(&self.log).push(record);
    }
}

/// The poller's clocks of the twin: `utcnow` and `time.time` the script's instant,
/// `perf_counter` from 1000.0 by 0.125 a call; the loop's sleeps are real.
struct ScriptPoll(Arc<World>);

impl PollEnv for ScriptPoll {
    fn perf_counter(&self) -> f64 {
        let mut perf = lock(&self.0.perf);
        let value = *perf;
        *perf += 0.125;
        value
    }
    fn time(&self) -> f64 {
        self.0.now.as_microsecond() as f64 / 1e6
    }
    fn utcnow(&self) -> jiff::Timestamp {
        self.0.now
    }
    fn random(&self) -> f64 {
        0.5
    }
    fn sleep(&self, seconds: f64) -> BoxFuture<'static, ()> {
        Box::pin(addr::real_sleep(seconds))
    }
    fn record(&self, _: logs_rs::port::api::ProviderRequest) {}
    fn log(&self, level: &'static str, message: String) {
        self.0.log(level, message, "dtek.poller");
    }
}

/// The twin's `FakeFetcher` in place of the fetcher an adapter built (kept, never used).
struct ScriptFetcher {
    world: Arc<World>,
    id: String,
    _built: Arc<dyn Fetcher>,
}

impl ScriptFetcher {
    fn next(&self) -> Result<FetchResult, ProxyError> {
        let item = {
            let mut items = lock(&self.world.items);
            let Some((list, calls)) = items.get_mut(&self.id) else {
                return Err(ProxyError::new("FetchError", "немає сторінки"));
            };
            *calls += 1;
            list[(*calls - 1).min(list.len() - 1)].clone()
        };
        if let Some(spec) = item.get("error") {
            let e = scripted_error(spec).unwrap_or_else(|_| Error::new("RuntimeError", ""));
            return Err(ProxyError::new(&e.class, e.message));
        }
        let page = item.get("page").and_then(Json::as_str).unwrap_or_default();
        let html = self.world.pages.get(page).cloned().unwrap_or_default();
        Ok(FetchResult::new(html))
    }
}

impl Fetcher for ScriptFetcher {
    fn name(&self) -> String {
        "fake".into()
    }
    fn fetch<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<FetchResult, ProxyError>> {
        Box::pin(async move { self.next() })
    }
    fn aclose(&self) -> BoxFuture<'_, ()> {
        *lock(&self.world.closed).entry(self.id.clone()).or_default() += 1;
        Box::pin(async {})
    }
    fn set_settings(&self, settings: Arc<Settings>) {
        let view = seen(&settings);
        lock(&self.world.retuned_fetchers).insert(self.id.clone(), view);
    }
}

/// `{name, settings, children}` of a fetcher the adapter built (`_tree` of the twin).
fn tree(fetcher: &dyn Fetcher) -> Json {
    let children: Vec<Json> = fetcher.children().iter().map(|c| tree(&**c)).collect();
    let settings = fetcher.settings().map(|s| seen(&s));
    json!({"name": fetcher.name(), "settings": settings, "children": children})
}

/// The twin's `FakeClient`.
struct ScriptClient {
    world: Arc<World>,
    id: String,
}

impl AddressClient for ScriptClient {
    fn catalog(&self) -> addr::BoxFuture<'_, Result<PyValue, addr::Error>> {
        Box::pin(async { Ok(PyValue::Dict(IndexMap::new())) })
    }
    fn lookup<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: LookupOptions,
    ) -> addr::BoxFuture<'a, Result<Answer, addr::Error>> {
        Box::pin(async { Err(addr::Error::new("FetchError", "немає відповіді")) })
    }
    fn aclose(&self) -> addr::BoxFuture<'_, Result<(), addr::Error>> {
        *lock(&self.world.client_closed)
            .entry(self.id.clone())
            .or_default() += 1;
        Box::pin(async { Ok(()) })
    }
    fn set_settings(&self, settings: Arc<Settings>) {
        let view = seen(&settings);
        lock(&self.world.retuned_clients).insert(self.id.clone(), view);
    }
}

/// The YASNO proxy is never asked: the group lookup is off or idle in every case.
#[derive(Clone)]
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

/// `Settings(**values)` with no configuration variable set.
fn settings(
    values: &Json,
    sources_file: Option<&Path>,
) -> Result<Result<Settings, Error>, Malformed> {
    let vars: HashMap<String, String> = HashMap::new();
    let root = Path::new(config_rs::port::CASE_PROJECT_ROOT);
    let mut out = match Settings::from_vars(&vars, root) {
        Ok(s) => s,
        Err(e) => return Ok(Err(e.into())),
    };
    let map = values.as_object().ok_or(Malformed)?;
    for (key, value) in map {
        let float = || value.as_f64().ok_or(Malformed);
        let flag = || value.as_bool().ok_or(Malformed);
        let string = || text(Some(value));
        match key.as_str() {
            "poll_on_startup" => out.poll_on_startup = flag()?,
            "default_source" => out.default_source = string()?,
            "source_url" => out.source_url = string()?,
            "fetcher" => out.fetcher = string()?,
            "schedule_fallback_enabled" => out.schedule_fallback_enabled = flag()?,
            "provider_proxy_required" => out.provider_proxy_required = flag()?,
            "proxy_enabled" => out.proxy_enabled = flag()?,
            "proxy_host" => out.proxy_host = string()?,
            "proxy_port" => out.proxy_port = value.as_i64().ok_or(Malformed)?,
            "proxy_type" => out.proxy_type = string()?,
            "proxy_username" => out.proxy_username = string()?,
            "proxy_password" => out.proxy_password = string()?,
            "regional_catalog_interval" => out.regional_catalog_interval = float()?,
            "street_sweep_enabled" => out.street_sweep_enabled = flag()?,
            "group_lookup_enabled" => out.group_lookup_enabled = flag()?,
            "group_lookup_retry_seconds" => {
                out.group_lookup_retry_seconds = value.as_i64().ok_or(Malformed)?
            }
            "address_poll_interval" => out.address_poll_interval = float()?,
            "poll_interval" => out.poll_interval = float()?,
            "integration_grouped_journal_sources" => {
                let items = value.as_array().ok_or(Malformed)?;
                let names = items.iter().map(|v| text(Some(v)));
                out.integration_grouped_journal_sources = names.collect::<Result<_, _>>()?;
            }
            _ => return Err(Malformed),
        }
    }
    if let Some(file) = sources_file {
        out.sources_file = file.to_string_lossy().into_owned();
    }
    Ok(out.validated(root).map_err(Error::from))
}

/// `ProxyConfig(**fields)`.
fn proxy_config(fields: &Json) -> Result<proxy_rs::port::api::ProxyConfig, Malformed> {
    use proxy_rs::port::api::{ProxyConfig, ProxyFields, TimeoutArg};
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

/// `updates` / `overrides` of the admin routes (`null`: a field given as `None`).
fn update(value: &Json) -> Result<ProxyUpdate, Malformed> {
    fn given<T>(value: &Json, f: impl Fn(&Json) -> Option<T>) -> Result<Given<T>, Malformed> {
        match value {
            Json::Null => Ok(Given::Null),
            other => f(other).map(Given::Value).ok_or(Malformed),
        }
    }
    let map = value.as_object().ok_or(Malformed)?;
    let mut u = ProxyUpdate::default();
    for (key, value) in map {
        let string = || given(value, |v| v.as_str().map(str::to_string));
        let float = || given(value, Json::as_f64);
        match key.as_str() {
            "enabled" => u.enabled = given(value, Json::as_bool)?,
            "host" => u.host = string()?,
            "port" => u.port = given(value, Json::as_i64)?,
            "proxy_type" => u.proxy_type = string()?,
            "username" => u.username = string()?,
            "password" => u.password = string()?,
            "connect_timeout" => u.connect_timeout = float()?,
            "read_timeout" => u.read_timeout = float()?,
            "write_timeout" => u.write_timeout = float()?,
            _ => return Err(Malformed),
        }
    }
    Ok(u)
}

fn py(value: &PyValue) -> Json {
    to_bridge(value)
}

fn outcome(step: Step, log: Vec<(String, String, String)>) -> Json {
    let mut out = match step {
        Ok(value) => json!({ "ok": value }),
        Err(e) => json!({ "error": e.to_string() }),
    };
    if !log.is_empty() {
        let mut log = log;
        log.sort();
        let records: Vec<Json> = log.into_iter().map(|(a, b, c)| json!([a, b, c])).collect();
        out["log"] = Json::Array(records);
    }
    out
}

type Service = SourceService<NoHttp>;

struct Env {
    world: Arc<World>,
    service: Arc<Service>,
    db: Arc<Database>,
    built: IndexMap<String, String>,
    shared: i64,
    clients: Vec<String>,
    /// The pollers that keep the fetcher the adapter built, and the production clients built.
    keep: Vec<String>,
    real_clients: Vec<String>,
    users: Option<client_db_rs::port::api::ClientStore>,
}

fn catalog_value(catalog: &Json) -> Result<PyValue, Malformed> {
    let map = catalog.as_object().ok_or(Malformed)?;
    let mut streets = Vec::new();
    for (city, names) in map {
        for name in names.as_array().ok_or(Malformed)? {
            let name = name.as_str().ok_or(Malformed)?;
            streets.push(PyValue::Str(match city.is_empty() {
                true => name.to_string(),
                false => format!("{city}, {name}"),
            }));
        }
    }
    let catalog = py_value::bridge::from_bridge(catalog).map_err(|_| Malformed)?;
    let fields = [
        ("streets".to_string(), PyValue::List(streets)),
        ("address_catalog".to_string(), catalog),
    ];
    Ok(PyValue::Dict(fields.into_iter().collect()))
}

/// The `proxy_settings` rows as `list(row)`, or `None` without the table.
fn stored(db: &Database) -> Result<Json, Error> {
    let rows = db.read(|conn| {
        let sql = "SELECT count(*) FROM sqlite_master WHERE name='proxy_settings'";
        let exists: i64 = conn
            .query_row(sql, [], |r| r.get(0))
            .map_err(db_rs::port::api::sqlite_error)?;
        if exists == 0 {
            return Ok(Json::Null);
        }
        let mut stmt = conn
            .prepare("SELECT * FROM proxy_settings")
            .map_err(db_rs::port::api::sqlite_error)?;
        let width = stmt.column_count();
        let mut rows = stmt.query([]).map_err(db_rs::port::api::sqlite_error)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(db_rs::port::api::sqlite_error)? {
            let mut cells = Vec::new();
            for i in 0..width {
                use rusqlite::types::ValueRef;
                cells.push(
                    match row.get_ref(i).map_err(db_rs::port::api::sqlite_error)? {
                        ValueRef::Null => Json::Null,
                        ValueRef::Integer(n) => json!(n),
                        ValueRef::Real(x) => json!(x),
                        ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                        ValueRef::Blob(b) => json!(b),
                    },
                );
            }
            out.push(Json::Array(cells));
        }
        Ok(Json::Array(out))
    })?;
    Ok(rows)
}

impl Env {
    async fn step(&mut self, op: &str, args: &[Json]) -> Result<Step, Malformed> {
        let service = Arc::clone(&self.service);
        let world = Arc::clone(&self.world);
        Ok(match op {
            "describe" => {
                let parent = &service.parent;
                let mut supported = serde_json::Map::new();
                for id in parent.sources().keys() {
                    match service.addresses.supported(id) {
                        Ok(b) => supported.insert(id.clone(), json!(b)),
                        Err(e) => return Ok(Err(e.into())),
                    };
                }
                let pollers: Vec<Json> = service
                    .pollers
                    .iter()
                    .map(|(id, p)| json!([id, p.phase(), self.built[id], p.has_fallback()]))
                    .collect();
                let poller_settings: serde_json::Map<String, Json> = service
                    .pollers
                    .iter()
                    .map(|(id, p)| (id.clone(), seen(&p.settings())))
                    .collect();
                let databases: serde_json::Map<String, Json> = parent
                    .databases
                    .iter()
                    .map(|(id, db)| (id.clone(), json!(db.source_id)))
                    .collect();
                Ok(json!({
                    "sources": parent.sources().keys().collect::<Vec<_>>(),
                    "default_source": service.default_source(),
                    "pollers": pollers,
                    "poller_settings": poller_settings,
                    "settings": seen(&service.settings()),
                    "supported": supported,
                    "databases": databases,
                    "shared_browser_fetchers": self.shared,
                }))
            }
            "status" => service.proxy_status().map(|v| py(&v)),
            "update" => {
                check(args.len() == 1)?;
                let updates = update(&args[0])?;
                service.update_proxy(updates).await.map(|v| py(&v))
            }
            "check" => {
                check(args.len() == 1)?;
                let overrides = match &args[0] {
                    Json::Null => None,
                    other => Some(update(other)?),
                };
                service.check_proxy(overrides).await.map(|v| py(&v))
            }
            "view" => {
                let rows = match stored(&self.db) {
                    Ok(rows) => rows,
                    Err(e) => return Ok(Err(e)),
                };
                let pollers: serde_json::Map<String, Json> = service
                    .pollers
                    .iter()
                    .map(|(id, p)| (id.clone(), seen(&p.settings())))
                    .collect();
                let fetchers: serde_json::Map<String, Json> =
                    lock(&world.retuned_fetchers).clone().into_iter().collect();
                let retuned = lock(&world.retuned_clients).clone();
                let clients: serde_json::Map<String, Json> = self
                    .clients
                    .iter()
                    .filter_map(|id| Some((id.clone(), retuned.get(id)?.clone())))
                    .collect();
                let group = service.group_lookup.settings();
                let last = service.last_proxy_check().as_ref().map_or(Json::Null, py);
                let mut out = json!({
                    "settings": seen(&service.settings()),
                    "addresses": seen(&service.addresses.settings()),
                    "group_lookup": [group.enabled, group.cache_ttl_seconds, group.retry_seconds],
                    "pollers": pollers,
                    "fetchers": fetchers,
                    "clients": clients,
                    "last_proxy_check": last,
                    "health_calls": lock(&world.health_calls).clone(),
                    "stored": rows,
                });
                if !self.keep.is_empty() {
                    let mut real = serde_json::Map::new();
                    for id in &self.keep {
                        let poller = service.pollers.get(id).ok_or(Malformed)?;
                        real.insert(id.clone(), tree(&**poller.fetcher()));
                    }
                    out["real_fetchers"] = Json::Object(real);
                }
                if !self.real_clients.is_empty() {
                    let mut real = serde_json::Map::new();
                    for id in &self.real_clients {
                        let client = service.addresses.client_of(id).ok_or(Malformed)?;
                        let [own, fetcher] = client.settings();
                        let view = |s: Option<Arc<Settings>>| s.map_or(Json::Null, |s| seen(&s));
                        real.insert(id.clone(), json!([view(own), view(fetcher)]));
                    }
                    out["real_clients"] = Json::Object(real);
                }
                Ok(out)
            }
            "poll" => {
                check(args.len() == 1)?;
                let poller = service.pollers.get(&text(args.first())?).ok_or(Malformed)?;
                match poller.poll_once().await {
                    Ok(result) => {
                        let saved = &result.saved;
                        let mut out = json!({
                            "source_id": saved.source_id,
                            "snapshot_id": saved.snapshot_id,
                            "changed": saved.changed,
                        });
                        if let Some(fallback) = result.using_fallback {
                            out["using_fallback"] = json!(fallback);
                        }
                        Ok(out)
                    }
                    Err(e) => Err(e.into()),
                }
            }
            "fetcher" => {
                check(args.len() == 2)?;
                let items = args[1]
                    .as_array()
                    .filter(|i| !i.is_empty())
                    .ok_or(Malformed)?;
                let id = text(args.first())?;
                let mut all = lock(&world.items);
                all.entry(id).or_insert_with(|| (Vec::new(), 0)).0 = items.clone();
                Ok(Json::Null)
            }
            "fallback_calls" => Ok(Json::Array(lock(&world.fallback_calls).clone())),
            "sync" => {
                let id = args.first().and_then(Json::as_str).unwrap_or_default();
                service.sync_catalog_notifications(id).map(|n| json!(n))
            }
            "catalog" => {
                check(args.len() == 2)?;
                let value = catalog_value(&args[1])?;
                let saved = service.database(&text(args.first())?).and_then(|db| {
                    let catalog = db_rs::port::api::Catalog::normalize(&value)?;
                    Ok(db.save_catalog(&catalog, None)?)
                });
                saved.map(|id| json!(id))
            }
            "login" => {
                if self.users.is_none() {
                    let at = world.now;
                    let env = notifications_rs::port::api::Env {
                        clock: Arc::new(move || at.as_microsecond() as f64 / 1e6),
                        utcnow: Arc::new(move || at),
                        tokens: Arc::new(|n| Ok("x".repeat(n))),
                    };
                    let store =
                        client_db_rs::port::api::ClientStore::with_env(Arc::clone(&self.db), env);
                    self.users = Some(store.map_err(|_| Malformed)?);
                }
                let users = self.users.as_ref().ok_or(Malformed)?;
                let id = args.first().and_then(Json::as_i64).ok_or(Malformed)?;
                let user = IndexMap::from([("id".to_string(), PyValue::Int(PyInt::Small(id)))]);
                match users.login(&user) {
                    Ok((_, user)) => Ok(user.get("id").map_or(Json::Null, py)),
                    Err(e) => Err(e.into()),
                }
            }
            "link" => {
                check(args.len() == 5)?;
                let users = self.users.as_ref().ok_or(Malformed)?;
                let user = args[0].as_i64().ok_or(Malformed)?;
                let t: Vec<String> = args[1..]
                    .iter()
                    .map(|v| text(Some(v)))
                    .collect::<Result<_, _>>()?;
                match users.link_address(user, &t[0], &t[1], &t[2], &t[3], "") {
                    Ok(link) => Ok(link.get("id").map_or(Json::Null, py)),
                    Err(e) => Err(e.into()),
                }
            }
            "count" => {
                let table = text(args.first())?;
                check(
                    !table.is_empty()
                        && table.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                )?;
                let sql = format!("SELECT count(*) FROM {table}");
                let counted = service.db.read(|conn| {
                    let n: i64 = conn
                        .query_row(&sql, [], |r| r.get(0))
                        .map_err(db_rs::port::api::sqlite_error)?;
                    Ok(n)
                });
                counted.map(|n| json!(n)).map_err(Error::from)
            }
            "start" => service.start().await.map(|()| Json::Null),
            "stop" => service.stop().await.map(|()| Json::Null),
            "close" => {
                service.close();
                Ok(Json::Null)
            }
            "running" => {
                let pollers: serde_json::Map<String, Json> = service
                    .pollers
                    .iter()
                    .map(|(id, p)| (id.clone(), json!(p.running())))
                    .collect();
                Ok(json!({"pollers": pollers, "pool": service.proxy_pool.running()}))
            }
            "closes" => {
                let closed = lock(&world.closed).clone();
                let fetchers: serde_json::Map<String, Json> = (service.pollers.keys())
                    .filter(|id| !self.keep.contains(id))
                    .map(|id| (id.clone(), json!(closed.get(id).copied().unwrap_or(0))))
                    .collect();
                let closed = lock(&world.client_closed).clone();
                let clients: serde_json::Map<String, Json> = self
                    .clients
                    .iter()
                    .map(|id| (id.clone(), json!(closed.get(id).copied().unwrap_or(0))))
                    .collect();
                Ok(json!({"fetchers": fetchers, "clients": clients}))
            }
            "source" | "database" => {
                check(args.len() <= 1)?;
                let id = args.first().and_then(Json::as_str).unwrap_or_default();
                if op == "source" {
                    service.source(id).map(|s| json!(s.id))
                } else {
                    service.database(id).map(|db| json!(db.source_id))
                }
            }
            "settle" => {
                let n = args.first().and_then(Json::as_u64).unwrap_or(1);
                for _ in 0..n {
                    tokio::task::yield_now().await;
                }
                Ok(Json::Null)
            }
            _ => return Err(Malformed),
        })
    }
}

async fn run(case: &Json, folder: &Path) -> Result<Json, Malformed> {
    let steps = case
        .get("steps")
        .and_then(Json::as_array)
        .ok_or(Malformed)?;
    let now: jiff::Timestamp = START.parse().map_err(|_| Malformed)?;
    let mut pages = IndexMap::new();
    if let Some(map) = case.get("pages").and_then(Json::as_object) {
        for (name, html) in map {
            pages.insert(name.clone(), text(Some(html))?);
        }
    }
    let mut items = HashMap::new();
    if let Some(map) = case.get("fetchers").and_then(Json::as_object) {
        for (id, list) in map {
            let list = list.as_array().filter(|l| !l.is_empty()).ok_or(Malformed)?;
            items.insert(id.clone(), (list.clone(), 0));
        }
    }
    let fallback = match case.get("fallback").and_then(Json::as_array) {
        Some(list) if !list.is_empty() => list.clone(),
        _ => vec![json!({"error": ["FetchError", "резерв недоступний"]})],
    };
    let world = Arc::new(World {
        now,
        perf: Mutex::new(1000.0),
        log: Mutex::new(Vec::new()),
        pages,
        items: Mutex::new(items),
        closed: Mutex::new(HashMap::new()),
        fallback,
        fallback_calls: Mutex::new(Vec::new()),
        health_calls: Mutex::new(Vec::new()),
        retuned_fetchers: Mutex::new(IndexMap::new()),
        retuned_clients: Mutex::new(IndexMap::new()),
        client_closed: Mutex::new(IndexMap::new()),
    });
    let sources_file = match case.get("catalog_file") {
        None | Some(Json::Null) => None,
        Some(list) => {
            let path = folder.join("sources.json");
            let body = serde_json::to_string(list).map_err(|_| Malformed)?;
            std::fs::write(&path, body).map_err(|_| Malformed)?;
            Some(path)
        }
    };
    let empty = json!({});
    let settings = settings(
        case.get("settings").unwrap_or(&empty),
        sources_file.as_deref(),
    )?;
    let clock: db_rs::port::api::Clock = Arc::new(move || now);
    let path = folder.join("dtek.db");
    let db = Database::open_with(&path, "dtek-kyiv", Arc::clone(&clock)).map_err(|_| Malformed)?;
    let db = Arc::new(db);
    let statements = match case.get("stored_sql") {
        None | Some(Json::Null) => Vec::new(),
        Some(list) => list.as_array().ok_or(Malformed)?.clone(),
    };
    if !statements.is_empty() {
        let sql: Vec<String> = statements
            .iter()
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
    let settings = match settings {
        Ok(s) => s,
        Err(e) => return Ok(json!({"init": {"error": e.to_string()}, "steps": []})),
    };
    let ids = |key: &str| -> Result<Vec<String>, Malformed> {
        match case.get(key).and_then(Json::as_array) {
            Some(list) => list.iter().map(|v| text(Some(v))).collect(),
            None => Ok(Vec::new()),
        }
    };
    let (clients, keep) = (ids("clients")?, ids("keep_fetchers")?);
    let real_clients = ids("real_clients")?;
    let root = std::path::PathBuf::from(config_rs::port::CASE_PROJECT_ROOT);
    let mut options = Options::new(NoHttp, root);
    for id in &clients {
        let client = ScriptClient {
            world: Arc::clone(&world),
            id: id.clone(),
        };
        options.clients.insert(id.clone(), Arc::new(client));
    }
    options.poll_env = Some(Arc::new(ScriptPoll(Arc::clone(&world))));
    let built = Arc::new(Mutex::new(IndexMap::new()));
    let (w, b) = (Arc::clone(&world), Arc::clone(&built));
    let kept = keep.clone();
    options.wrap_fetcher = Some(Arc::new(move |id: &str, real: Arc<dyn Fetcher>| {
        lock(&b).insert(id.to_string(), real.name());
        if kept.iter().any(|k| k == id) {
            return real;
        }
        let fake = ScriptFetcher {
            world: Arc::clone(&w),
            id: id.to_string(),
            _built: real,
        };
        Arc::new(fake) as Arc<dyn Fetcher>
    }));
    let w = Arc::clone(&world);
    options.pool.env.log = Arc::new(move |level: &str, message: String| {
        w.log(level, message, "dtek.proxy_pool");
    });
    let w = Arc::clone(&world);
    options.log = Arc::new(move |level: &str, message: String| {
        w.log(level, message, "dtek.proxy");
    });
    options.now = clock;
    let at = now;
    options.notifications = notifications_rs::port::api::Env {
        clock: Arc::new(move || at.as_microsecond() as f64 / 1e6),
        utcnow: Arc::new(move || at),
        tokens: Arc::new(|n| Ok("x".repeat(n))),
    };
    let w = Arc::clone(&world);
    options.fallback = Some(Arc::new(
        move |id: String, settings: Arc<Settings>, previous| {
            let w = Arc::clone(&w);
            Box::pin(async move {
                let n = {
                    let mut calls = lock(&w.fallback_calls);
                    let call = json!([
                        id,
                        settings.source_url,
                        settings.proxy_host,
                        previous.is_none()
                    ]);
                    calls.push(call);
                    calls.len()
                };
                let item = &w.fallback[(n - 1).min(w.fallback.len() - 1)];
                if let Some(spec) = item.get("error") {
                    return Err(
                        scripted_error(spec).unwrap_or_else(|_| Error::new("RuntimeError", ""))
                    );
                }
                let page = item.get("page").and_then(Json::as_str).unwrap_or_default();
                let html = w.pages.get(page).cloned().unwrap_or_default();
                Ok(scraper_rs::port::api::parse(&html, Some(w.now), None)?)
            })
        },
    ));
    let extra = case.get("health").cloned().unwrap_or_else(|| json!({}));
    let extra = py_value::bridge::from_bridge(&extra)
        .ok()
        .and_then(|v| v.into_dict().ok())
        .ok_or(Malformed)?;
    let w = Arc::clone(&world);
    options.health = Some(Arc::new(move |config: proxy_rs::port::api::ProxyConfig| {
        let c = &config;
        let call = json!([
            c.enabled,
            c.host,
            c.port,
            c.proxy_type,
            c.username,
            c.password,
            c.connect_timeout,
            c.read_timeout,
            c.write_timeout
        ]);
        debug_assert_eq!(PROXY_FIELDS.len(), 9);
        lock(&w.health_calls).push(call);
        let mut out = IndexMap::from([("ok".to_string(), PyValue::Bool(true))]);
        out.extend(extra.clone());
        let s = |t: &str| PyValue::Str(t.to_string());
        out.insert("host".into(), s(&config.host));
        out.insert("port".into(), PyValue::Int(PyInt::Small(config.port)));
        out.insert("proxy_type".into(), s(&config.proxy_type));
        out.insert("username".into(), s(&config.username));
        Box::pin(async move { Ok(PyValue::Dict(out)) })
    }));
    let service = match SourceService::new(Arc::clone(&db), settings, options) {
        Ok(service) => service,
        Err(e) => {
            let log = std::mem::take(&mut *lock(&world.log));
            let init = outcome(Err(e), log);
            return Ok(json!({"init": init, "steps": []}));
        }
    };
    let browsers = Arc::strong_count(&service.browsers);
    // The service's own handle and the production client factory's.
    let shared = i64::try_from(browsers).unwrap_or(0) - 2;
    let built = lock(&built).clone();
    for id in &real_clients {
        if service.addresses.client(id).is_err() {
            return Err(Malformed);
        }
    }
    let mut env = Env {
        world: Arc::clone(&world),
        service: Arc::clone(&service),
        db: Arc::clone(&db),
        built,
        shared,
        clients,
        keep,
        real_clients,
        users: None,
    };
    let init = outcome(Ok(Json::Null), std::mem::take(&mut *lock(&world.log)));
    let mut out = Vec::new();
    let mut result = Ok(());
    for step in steps {
        let Some(items) = step.as_array().filter(|s| !s.is_empty()) else {
            result = Err(Malformed);
            break;
        };
        let op = text(items.first())?;
        let value = match env.step(&op, &items[1..]).await {
            Ok(value) => value,
            Err(e) => {
                result = Err(e);
                break;
            }
        };
        let log = std::mem::take(&mut *lock(&world.log));
        out.push(outcome(value, log));
    }
    let _ = service.stop().await;
    result?;
    Ok(json!({"init": init, "steps": out}))
}

pub fn script(case: &Json) -> Result<Json, String> {
    let malformed = || "TypeError: malformed case".to_string();
    if !case.is_object() {
        return Err(malformed());
    }
    let folder = std::env::temp_dir().join(format!(
        "service-twin-{}-{}",
        std::process::id(),
        jiff::Timestamp::now().as_nanosecond()
    ));
    std::fs::create_dir_all(&folder).map_err(|e| format!("OSError: {e}"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|e| format!("RuntimeError: {e}"))?;
    let result = runtime.block_on(tokio::task::unconstrained(run(case, &folder)));
    drop(runtime);
    let _ = std::fs::remove_dir_all(&folder);
    result.map_err(|_| malformed())
}
