//! The harness export `script` (`src/port.rs`): the Rust twin of
//! `record-env/address_service_twin.py`, which documents the case, the steps and the encoding of
//! results. Test scaffolding, like `tests/`: it lives outside `src/` and is included with `#[path]`.

use super::api::{
    self, AddressClient, AddressService, Answer, BoxFuture, ClientFactory, Dict, Error, Fetched,
    LookupOptions, Parent, Parts, ProviderClient, ProviderClients, RefsFn, ServiceSweeps,
    StreetKey, SweepRequest,
};
use indexmap::IndexMap;
use logs_rs::port::api::ProviderRequest;
use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyInt, PyValue};
use serde_json::Value as Json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const LONG: usize = 300;
const START: &str = "2026-10-01T08:00:00Z";
const EPOCH_STEP: u128 = 0x9_E377_9B97_F4A7;

struct Malformed;

type Step = Result<PyValue, Error>;

fn check(condition: bool) -> Result<(), Malformed> {
    condition.then_some(()).ok_or(Malformed)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn fnv64(data: &[u8]) -> String {
    let mut value: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in data {
        value = (value ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
    }
    format!("{value:016x}")
}

fn int(i: i64) -> PyValue {
    PyValue::Int(PyInt::Small(i))
}

fn s(text: &str) -> PyValue {
    PyValue::Str(text.to_string())
}

fn dict<const N: usize>(items: [(&str, PyValue); N]) -> PyValue {
    PyValue::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

fn list(items: impl IntoIterator<Item = PyValue>) -> PyValue {
    PyValue::List(items.into_iter().collect())
}

/// `enc()` of the twin: long strings as `{"$len", "$fnv"}`.
fn enc(value: &PyValue) -> PyValue {
    match value {
        PyValue::Str(text) if text.chars().count() > LONG => dict([
            (
                "$len",
                int(i64::try_from(text.chars().count()).unwrap_or(i64::MAX)),
            ),
            ("$fnv", PyValue::Str(fnv64(text.as_bytes()))),
        ]),
        PyValue::List(items) => PyValue::List(items.iter().map(enc).collect()),
        PyValue::Dict(map) => PyValue::Dict(map.iter().map(|(k, v)| (k.clone(), enc(v))).collect()),
        other => other.clone(),
    }
}

fn json(value: &Json) -> Result<PyValue, Malformed> {
    from_bridge(value).map_err(|_| Malformed)
}

fn text(value: Option<&Json>) -> Result<String, Malformed> {
    value
        .and_then(Json::as_str)
        .map(str::to_string)
        .ok_or(Malformed)
}

/// The tests' FakeClock: the service's monotonic clock and its sleep.
#[derive(Default)]
struct Clock {
    value: f64,
    sleeps: Vec<f64>,
    active: i64,
    max_active: i64,
}

/// What the twins share: the clocks and the log records.
struct World {
    clock: Mutex<Clock>,
    wall: Mutex<jiff::Timestamp>,
    /// `[levelname, message]`, a sweep logger's records with the logger's name.
    log: Mutex<Vec<Json>>,
    /// The script's provider request log (the fake clients' lookups, the group lookup).
    provider_log: logs_rs::port::api::ProviderRequestLog,
}

impl World {
    fn monotonic(&self) -> f64 {
        lock(&self.clock).value
    }
    fn now(&self) -> jiff::Timestamp {
        *lock(&self.wall)
    }
}

/// An `asyncio.Event` of the fake clients' hold.
type Hold = tokio::sync::watch::Sender<bool>;

struct Spec {
    catalog: PyValue,
    raw: PyValue,
    context: PyValue,
    error: Option<(String, String)>,
    fetched_at: PyValue,
    invalid_json: bool,
    targeted: bool,
    using_proxy: bool,
    fresh: Option<PyValue>,
}

/// The tests' FakeClient.
struct FakeClient {
    world: Arc<World>,
    source: String,
    spec: Mutex<Spec>,
    hold: Mutex<Option<Arc<Hold>>>,
    calls: Mutex<Vec<IndexMap<String, PyValue>>>,
    catalog_calls: Mutex<i64>,
    closed: Mutex<i64>,
    active: Mutex<(i64, i64)>,
    fresh_catalog: Mutex<Option<PyValue>>,
}

fn error_class(name: &str) -> Result<&'static str, Malformed> {
    ["FetchError", "BrowserTimeout", "RuntimeError", "ValueError"]
        .into_iter()
        .find(|c| *c == name)
        .ok_or(Malformed)
}

impl FakeClient {
    fn new(world: Arc<World>, spec: &Json, source: &str) -> Result<FakeClient, Malformed> {
        let client = FakeClient {
            world,
            source: source.to_string(),
            spec: Mutex::new(Spec {
                catalog: PyValue::Dict(IndexMap::new()),
                raw: PyValue::Null,
                context: PyValue::Dict(IndexMap::new()),
                error: None,
                fetched_at: s("now"),
                invalid_json: false,
                targeted: false,
                using_proxy: false,
                fresh: None,
            }),
            hold: Mutex::new(None),
            calls: Mutex::new(Vec::new()),
            catalog_calls: Mutex::new(0),
            closed: Mutex::new(0),
            active: Mutex::new((0, 0)),
            fresh_catalog: Mutex::new(None),
        };
        client.update(spec)?;
        Ok(client)
    }

    fn update(&self, spec: &Json) -> Result<(), Malformed> {
        let Json::Object(map) = spec else {
            return Err(Malformed);
        };
        let mut current = lock(&self.spec);
        for (key, value) in map {
            match key.as_str() {
                "catalog" => current.catalog = json(value)?,
                "raw" => current.raw = json(value)?,
                "context" => current.context = json(value)?,
                "error" => {
                    current.error = match value {
                        Json::Null => None,
                        Json::Array(pair) if pair.len() == 2 => {
                            error_class(&text(pair.first())?)?;
                            Some((text(pair.first())?, text(pair.get(1))?))
                        }
                        _ => return Err(Malformed),
                    };
                }
                "fetched_at" => current.fetched_at = json(value)?,
                "invalid_json" => current.invalid_json = json(value)?.truthy(),
                "targeted" => current.targeted = json(value)?.truthy(),
                "using_proxy" => current.using_proxy = json(value)?.truthy(),
                "fresh_catalog" => {
                    current.fresh = Some(json(value)?).filter(|v| !matches!(v, PyValue::Null));
                }
                _ => return Err(Malformed),
            }
        }
        Ok(())
    }

    fn failure(&self) -> Option<Error> {
        let spec = lock(&self.spec);
        let (class, message) = spec.error.clone()?;
        Some(Error::new(
            error_class(&class).unwrap_or("RuntimeError"),
            message,
        ))
    }

    fn view(&self) -> PyValue {
        let calls: Vec<PyValue> = lock(&self.calls)
            .iter()
            .cloned()
            .map(PyValue::Dict)
            .collect();
        dict([
            ("calls", list(calls)),
            ("catalog_calls", int(*lock(&self.catalog_calls))),
            ("closed", int(*lock(&self.closed))),
            ("max_active", int(lock(&self.active).1)),
        ])
    }
}

/// The `finally` of `FakeClient.lookup`.
struct Finished<'a>(&'a FakeClient, usize);

impl Drop for Finished<'_> {
    fn drop(&mut self) {
        let value = self.0.world.monotonic();
        if let Some(call) = lock(&self.0.calls).get_mut(self.1) {
            call.insert("finished".into(), PyValue::Float(value));
        }
        lock(&self.0.world.clock).active -= 1;
        lock(&self.0.active).0 -= 1;
    }
}

impl AddressClient for FakeClient {
    fn catalog(&self) -> BoxFuture<'_, Result<PyValue, Error>> {
        Box::pin(async move {
            *lock(&self.catalog_calls) += 1;
            tokio::task::yield_now().await;
            if let Some(e) = self.failure() {
                return Err(e);
            }
            Ok(lock(&self.spec).catalog.clone())
        })
    }

    fn lookup<'a>(
        &'a self,
        settlement: &'a str,
        street: &'a str,
        options: LookupOptions,
    ) -> BoxFuture<'a, Result<Answer, Error>> {
        Box::pin(async move {
            let buildings = match &options.buildings {
                None => PyValue::Null,
                Some(b) => list(b.iter().map(|x| s(x))),
            };
            let call: IndexMap<String, PyValue> = [
                ("settlement", s(settlement)),
                ("street", s(street)),
                ("started", PyValue::Float(self.world.monotonic())),
                ("finished", PyValue::Null),
                ("allow_proxy", PyValue::Bool(options.allow_proxy)),
                ("buildings", buildings),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect();
            let index = {
                let mut calls = lock(&self.calls);
                calls.push(call);
                calls.len() - 1
            };
            let entry = ProviderRequest::new(&self.source, "address_lookup", "fake");
            self.world.provider_log.record(entry, None);
            {
                let mut clock = lock(&self.world.clock);
                clock.active += 1;
                clock.max_active = clock.max_active.max(clock.active);
                let mut active = lock(&self.active);
                active.0 += 1;
                active.1 = active.1.max(active.0);
            }
            let _finished = Finished(self, index);
            let hold = lock(&self.hold).clone();
            if let Some(hold) = hold {
                let mut wait = hold.subscribe();
                let _ = wait.wait_for(|set| *set).await;
            }
            tokio::task::yield_now().await;
            lock(&self.world.clock).value += 0.25;
            if let Some(e) = self.failure() {
                return Err(e);
            }
            let spec = lock(&self.spec);
            if let Some(fresh) = &spec.fresh {
                *lock(&self.fresh_catalog) = Some(fresh.clone());
            }
            let update = match spec.context.get("fact") {
                Some(PyValue::Dict(fact)) => fact.get("update").cloned().unwrap_or(s("")),
                _ => s(""),
            };
            let fetched_at = match &spec.fetched_at {
                PyValue::Str(t) if t == "now" => Some(Fetched::Time(self.world.now())),
                PyValue::Str(t) if !t.is_empty() => Some(Fetched::Text(t.clone())),
                _ => None,
            };
            let field = |name: &str, value: PyValue| dict([("name", s(name)), ("value", value)]);
            Ok(Answer {
                raw: spec.raw.clone(),
                context: spec.context.clone(),
                fetched_at,
                request_data: list([
                    field("city", s(settlement)),
                    field("street", s(street)),
                    field("updateFact", update),
                ]),
                invalid_json: spec.invalid_json,
            })
        })
    }

    fn take_fresh_catalog(&self) -> Option<PyValue> {
        let mut fresh = lock(&self.fresh_catalog);
        match fresh.take() {
            Some(found @ PyValue::Dict(_)) => Some(found),
            other => {
                *fresh = other;
                None
            }
        }
    }

    fn using_proxy(&self) -> bool {
        lock(&self.spec).using_proxy
    }

    fn targeted_lookup(&self) -> bool {
        lock(&self.spec).targeted
    }

    fn aclose(&self) -> BoxFuture<'_, Result<(), Error>> {
        Box::pin(async move {
            *lock(&self.closed) += 1;
            Ok(())
        })
    }
}

/// The scripted YASNO proxy (the twin's `Yasno`, the tests' companion fixture).
#[derive(Default)]
struct YasnoSpec {
    streets: IndexMap<String, Json>,
    houses: IndexMap<String, Vec<String>>,
    discovery: IndexMap<String, Vec<String>>,
    groups: IndexMap<String, String>,
    failed: Vec<String>,
    calls: Vec<PyValue>,
}

#[derive(Clone, Default)]
struct Yasno(Arc<Mutex<YasnoSpec>>);

fn strings_of(value: &Json) -> Result<Vec<String>, Malformed> {
    let items = value.as_array().ok_or(Malformed)?;
    items.iter().map(|x| text(Some(x))).collect()
}

fn map_of<T>(
    value: &Json,
    each: impl Fn(&Json) -> Result<T, Malformed>,
) -> Result<IndexMap<String, T>, Malformed> {
    let map = value.as_object().ok_or(Malformed)?;
    map.iter().map(|(k, v)| Ok((k.clone(), each(v)?))).collect()
}

impl Yasno {
    fn update(&self, spec: &Json) -> Result<(), Malformed> {
        let mut y = lock(&self.0);
        for (key, value) in spec.as_object().ok_or(Malformed)? {
            match key.as_str() {
                "streets" => y.streets = map_of(value, |v| Ok(v.clone()))?,
                "houses" => y.houses = map_of(value, strings_of)?,
                "discovery" => y.discovery = map_of(value, strings_of)?,
                "groups" => y.groups = map_of(value, |v| text(Some(v)))?,
                "failed" => y.failed = strings_of(value)?,
                _ => return Err(Malformed),
            }
        }
        Ok(())
    }

    fn answer(&self, url: &str) -> (i64, Json) {
        let parsed = proxy_rs::port::api::Url::parse(url).unwrap_or_default();
        let (path, params) = (
            parsed.path,
            query_pairs(parsed.query.as_deref().unwrap_or("")),
        );
        let mut y = lock(&self.0);
        let seen = params.iter().map(|(k, v)| (k.clone(), s(v))).collect();
        y.calls.push(list([s(&path), PyValue::Dict(seen)]));
        let param = |k: &str| params.get(k).cloned().unwrap_or_default();
        let index = |known: &[String], name: &str| {
            1000 + known
                .iter()
                .position(|n| n == name)
                .map_or(999, |i| i as i64)
        };
        match path.as_str() {
            "/api/streets" => {
                let name = param("q");
                let found = y
                    .streets
                    .get(&name)
                    .map(|id| serde_json::json!({"id": id, "name": name}));
                (200, Json::Array(found.into_iter().collect()))
            }
            "/api/houses" => {
                let id = param("streetId");
                let street = y.streets.iter().find(|(_, v)| match v {
                    Json::String(t) => *t == id,
                    other => other.to_string() == id,
                });
                let street = street.map(|(k, _)| k.clone()).unwrap_or_default();
                let known = y.houses.get(&street).cloned().unwrap_or_default();
                let query = param("q");
                let names = match query.is_empty() {
                    false => known.clone(),
                    true => y
                        .discovery
                        .get(&street)
                        .cloned()
                        .unwrap_or_else(|| known.clone()),
                };
                let found = names.iter().filter(|n| n.contains(query.as_str()));
                let found = found.map(|n| serde_json::json!({"id": index(&known, n), "name": n}));
                (200, Json::Array(found.collect()))
            }
            "/api/group" => {
                let (street, house) = (param("street"), param("house"));
                let key = format!("{street}|{house}");
                if y.failed.contains(&key) {
                    return (503, serde_json::json!({"error": "temporarily unavailable"}));
                }
                let group = y
                    .groups
                    .get(&key)
                    .cloned()
                    .unwrap_or_else(|| "GPV4.1".into());
                let group = group.strip_prefix("GPV").unwrap_or(&group).to_string();
                let (major, minor) = group.split_once('.').unwrap_or((&group, "0"));
                let known = y.houses.get(&street).cloned().unwrap_or_default();
                let street_id = y.streets.get(&street).cloned().unwrap_or(Json::from(0));
                let answer = serde_json::json!({
                    "ok": true, "street": street, "house": house, "streetId": street_id,
                    "houseId": index(&known, &house),
                    "group": major.parse::<i64>().unwrap_or(0),
                    "subgroup": minor.parse::<i64>().unwrap_or(0),
                });
                (200, answer)
            }
            _ => (404, serde_json::json!({"error": "not found"})),
        }
    }
}

/// `request.url.params` of a query httpx encoded (`+` is a space).
fn query_pairs(query: &str) -> IndexMap<String, String> {
    let decode = |t: &str| {
        let (b, mut out, mut i) = (t.as_bytes(), Vec::new(), 0);
        while i < b.len() {
            let hex = b
                .get(i + 1..i + 3)
                .and_then(|h| std::str::from_utf8(h).ok());
            match (b[i], hex.and_then(|h| u8::from_str_radix(h, 16).ok())) {
                (b'%', Some(byte)) => (out.push(byte), i += 3),
                (b'+', _) => (out.push(b' '), i += 1),
                (other, _) => (out.push(other), i += 1),
            };
        }
        String::from_utf8_lossy(&out).into_owned()
    };
    let pairs = query.split('&').filter(|p| !p.is_empty());
    pairs
        .map(|p| p.split_once('=').unwrap_or((p, "")))
        .map(|(k, v)| (decode(k), decode(v)))
        .collect()
}

/// A body handed over in one chunk.
struct OneChunk(Option<Vec<u8>>);

impl group_lookup_rs::port::api::LookupBody for OneChunk {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, (String, String)> {
        Ok(self.0.take())
    }
}

impl group_lookup_rs::port::api::LookupHttp for Yasno {
    type Body = OneChunk;

    async fn get(
        &self,
        request: group_lookup_rs::port::api::LookupRequest,
    ) -> Result<group_lookup_rs::port::api::LookupResponse<OneChunk>, (String, String)> {
        let (status, body) = self.answer(&request.url);
        let body = serde_json::to_vec(&body).unwrap_or_default();
        let length = body.len().to_string();
        let headers = [
            ("content-length", length.as_str()),
            ("content-type", "application/json"),
        ];
        Ok(group_lookup_rs::port::api::LookupResponse {
            status,
            reason: None,
            headers: py_httpx::Headers::from_pairs(&headers),
            body: OneChunk(Some(body)),
        })
    }
}

type Lookup = group_lookup_rs::port::api::KyivGroupLookup<Yasno>;
type Sweeps = ServiceSweeps<Lookup>;

/// The production factory, keeping what it built for `describe` (the twin reads the original's
/// `manager.clients`): the client, the `refs` callback it was given and whether the client took a
/// reference to the parent's browser pool.
struct Factory {
    inner: ProviderClients,
    built: Mutex<HashMap<String, (ProviderClient, RefsFn, bool)>>,
}

impl ClientFactory for Factory {
    fn create(
        &self,
        source: &sources_rs::port::api::Source,
        settings: &config_rs::port::api::Settings,
        refs: RefsFn,
    ) -> Result<Arc<dyn AddressClient>, Error> {
        let count = || self.inner.browsers.as_ref().map_or(0, Arc::strong_count);
        let before = count();
        let client = self.inner.build(source, settings, Arc::clone(&refs))?;
        let shared = count() == before + 1;
        let made: Arc<dyn AddressClient> = match &client {
            ProviderClient::Dtek(c) => Arc::clone(c) as Arc<dyn AddressClient>,
            ProviderClient::Regional(c) => Arc::clone(c) as Arc<dyn AddressClient>,
        };
        lock(&self.built).insert(source.id.clone(), (client, refs, shared));
        Ok(made)
    }
}

const SETTINGS_SEEN: [&str; 8] = [
    "source_url",
    "fetcher",
    "request_timeout",
    "user_agent",
    "provider_proxy_required",
    "proxy_enabled",
    "browser_address_idle_seconds",
    "browser_park_idle",
];

fn settings_seen(c: &config_rs::port::api::Settings) -> PyValue {
    let values = [
        s(&c.source_url),
        s(&c.fetcher),
        PyValue::Float(c.request_timeout),
        s(&c.user_agent),
        PyValue::Bool(c.provider_proxy_required),
        PyValue::Bool(c.proxy_enabled),
        PyValue::Float(c.browser_address_idle_seconds),
        PyValue::Bool(c.browser_park_idle),
    ];
    let mut out: Dict = SETTINGS_SEEN
        .iter()
        .map(|k| k.to_string())
        .zip(values)
        .collect();
    out.insert("poll_interval".into(), PyValue::Float(c.poll_interval));
    PyValue::Dict(out)
}

/// `describe(manager, parent, source_id, settlement, street)` of the twin.
fn describe(env: &Env, source_id: &str, settlement: &str, street: &str) -> Step {
    env.service.client(source_id)?;
    let built = lock(&env.factory.built);
    let Some((client, refs, shared)) = built.get(source_id) else {
        return Err(Error::new("KeyError", py_text::repr(source_id)));
    };
    Ok(match client {
        ProviderClient::Dtek(c) => {
            let same = Arc::ptr_eq(&c.fetcher().settings.get(), &c.settings());
            dict([
                ("class", s("DtekAddressClient")),
                ("settings", settings_seen(&c.settings())),
                ("fetcher", s("BrowserFetcher")),
                ("fetcher_settings", PyValue::Bool(same)),
                ("shared_pool", PyValue::Bool(*shared)),
                ("using_proxy", PyValue::Bool(c.using_proxy())),
            ])
        }
        ProviderClient::Regional(c) => {
            use http_client_rs::port::api::ProviderHttpOptions as Options;
            let options = http_client_rs::port::api::provider_http_options(
                Some(&*c.settings.get()),
                None,
                true,
            )
            .map_err(|e| Error::new(api::class_name(&e.class), e.message))?;
            let http = match options {
                Options::Proxy { url, auth } => dict([
                    ("trust_env", PyValue::Bool(false)),
                    ("transport", PyValue::Bool(false)),
                    ("scheme", s(&url.scheme)),
                    ("host", s(&url.host)),
                    ("port", url.port.map_or(PyValue::Null, int)),
                    ("auth", PyValue::Bool(auth.is_some())),
                ]),
                Options::Direct { trust_env } => dict([
                    ("trust_env", PyValue::Bool(trust_env)),
                    ("transport", PyValue::Bool(false)),
                ]),
                Options::Transport { trust_env, .. } => dict([
                    ("trust_env", PyValue::Bool(trust_env)),
                    ("transport", PyValue::Bool(true)),
                ]),
            };
            let found = refs(settlement, street)?;
            dict([
                ("class", s(c.provider.class_name())),
                ("provider", s(c.provider.name())),
                ("base_url", s(c.provider.base_url())),
                ("source_id", s(&c.source_id)),
                (
                    "targeted_lookup",
                    PyValue::Bool(c.provider.targeted_lookup()),
                ),
                ("using_proxy", PyValue::Bool(c.using_proxy())),
                ("settings", settings_seen(&c.settings.get())),
                ("http", http),
                ("refs", opt_list(found)),
            ])
        }
    })
}

fn naive(at: jiff::Timestamp) -> py_datetime::Naive {
    py_datetime::Naive::from_unix_us(at.as_microsecond()).unwrap_or(py_datetime::Naive(0))
}

/// `Settings(**values)`: the defaults with the case's fields.
fn settings(
    values: &Json,
    base: Option<config_rs::port::api::Settings>,
) -> Result<config_rs::port::api::Settings, Malformed> {
    let mut out = match base {
        Some(base) => base,
        None => {
            let vars: HashMap<String, String> = HashMap::new();
            config_rs::port::api::Settings::from_vars(&vars, std::path::Path::new("."))
                .map_err(|_| Malformed)?
        }
    };
    let Json::Object(map) = values else {
        return Err(Malformed);
    };
    for (key, value) in map {
        let float = || value.as_f64().ok_or(Malformed);
        let flag = || value.as_bool().ok_or(Malformed);
        match key.as_str() {
            "poll_on_startup" => out.poll_on_startup = flag()?,
            "sources_file" => out.sources_file = text(Some(value))?,
            "default_source" => out.default_source = text(Some(value))?,
            "address_refresh_interval" => out.address_refresh_interval = float()?,
            "address_min_delay" => out.address_min_delay = float()?,
            "group_lookup_enabled" => out.group_lookup_enabled = flag()?,
            "address_poll_interval" => out.address_poll_interval = float()?,
            "address_cache_ttl" => out.address_cache_ttl = float()?,
            "address_subscriptions_only" => out.address_subscriptions_only = flag()?,
            "street_sweep_enabled" => out.street_sweep_enabled = flag()?,
            "regional_catalog_interval" => out.regional_catalog_interval = float()?,
            "poll_timeout" => out.poll_timeout = float()?,
            "retry_backoff_max" => out.retry_backoff_max = float()?,
            "integration_state_max_age_seconds" => out.integration_state_max_age_seconds = float()?,
            "integration_event_retention_days" => {
                out.integration_event_retention_days = value.as_i64().ok_or(Malformed)?;
            }
            "integration_journal_codec" => out.integration_journal_codec = text(Some(value))?,
            "schedule_fallback_max_age_seconds" => out.schedule_fallback_max_age_seconds = float()?,
            "poll_interval" => out.poll_interval = float()?,
            "street_sweep_min_delay" => out.street_sweep_min_delay = float()?,
            "street_sweep_default_delay" => out.street_sweep_default_delay = float()?,
            "street_sweep_startup_delay" => out.street_sweep_startup_delay = float()?,
            "request_timeout" => out.request_timeout = float()?,
            "user_agent" => out.user_agent = text(Some(value))?,
            "fetcher" => out.fetcher = text(Some(value))?,
            "browser_address_idle_seconds" => out.browser_address_idle_seconds = float()?,
            "browser_park_idle" => out.browser_park_idle = flag()?,
            "provider_proxy_required" => out.provider_proxy_required = flag()?,
            "proxy_enabled" => out.proxy_enabled = flag()?,
            "proxy_host" => out.proxy_host = text(Some(value))?,
            "proxy_port" => out.proxy_port = value.as_i64().ok_or(Malformed)?,
            "proxy_type" => out.proxy_type = text(Some(value))?,
            "proxy_username" => out.proxy_username = text(Some(value))?,
            "proxy_password" => out.proxy_password = text(Some(value))?,
            _ => return Err(Malformed),
        }
    }
    Ok(out)
}

fn source(values: &Json) -> Result<sources_rs::port::api::Source, Malformed> {
    let field = |name: &str| values.get(name);
    let interval = match field("poll_interval") {
        None | Some(Json::Null) => None,
        Some(Json::Number(n)) if n.is_i64() => Some(sources_rs::port::api::Interval::Int(
            PyInt::Small(n.as_i64().ok_or(Malformed)?),
        )),
        Some(Json::Number(n)) => Some(sources_rs::port::api::Interval::Float(
            n.as_f64().ok_or(Malformed)?,
        )),
        _ => return Err(Malformed),
    };
    Ok(sources_rs::port::api::Source {
        id: text(field("id"))?,
        name: text(field("name"))?,
        provider: text(field("provider"))?,
        region: text(field("region"))?,
        url: text(field("url"))?,
        adapter: text(field("adapter"))?,
        enabled: field("enabled").and_then(Json::as_bool).ok_or(Malformed)?,
        poll_interval: interval,
        fetcher: field("fetcher").and_then(Json::as_str).map(str::to_string),
    })
}

/// The test's `set_catalog`: `{"streets": [...], "address_catalog": catalog}`.
fn catalog_value(catalog: &Json) -> Result<PyValue, Malformed> {
    let Json::Object(map) = catalog else {
        return Err(Malformed);
    };
    let mut streets = Vec::new();
    for (city, names) in map {
        for name in names.as_array().ok_or(Malformed)? {
            let name = name.as_str().ok_or(Malformed)?;
            streets.push(match city.is_empty() {
                true => s(name),
                false => PyValue::Str(format!("{city}, {name}")),
            });
        }
    }
    Ok(dict([
        ("streets", PyValue::List(streets)),
        ("address_catalog", json(catalog)?),
    ]))
}

fn snapshot(
    at: jiff::Timestamp,
    data: &Json,
) -> Result<scraper_rs::port::api::Snapshot, Malformed> {
    let get = |name: &str| -> Result<PyValue, Malformed> {
        data.get(name).map_or(Ok(PyValue::Null), json)
    };
    let map = |value: PyValue| value.into_dict().map_err(|_| Malformed);
    let streets = get("streets")?
        .into_list()
        .map_err(|_| Malformed)?
        .into_iter()
        .map(|i| i.into_str().map_err(|_| Malformed))
        .collect::<Result<_, _>>()?;
    Ok(scraper_rs::port::api::Snapshot {
        fetched_at: at,
        streets,
        preset: map(get("preset")?)?,
        fact: map(get("fact")?)?,
        messages: get("messages")?,
        flags: map(get("flags")?)?,
        current_week_day_index: get("current_week_day_index")?,
        source_update: get("source_update")?,
        address_catalog: get("address_catalog")?,
    })
}

fn tuple_key(parts: &[&str]) -> String {
    parts.join("|")
}

fn arg<'a>(
    args: &'a [Json],
    kwargs: &'a serde_json::Map<String, Json>,
    i: usize,
    name: &str,
) -> Option<&'a Json> {
    args.get(i).or_else(|| kwargs.get(name))
}

fn str_arg(
    args: &[Json],
    kwargs: &serde_json::Map<String, Json>,
    i: usize,
    name: &str,
) -> Result<String, Malformed> {
    text(arg(args, kwargs, i, name))
}

fn int_arg(
    args: &[Json],
    kwargs: &serde_json::Map<String, Json>,
    i: usize,
    name: &str,
) -> Result<i64, Malformed> {
    arg(args, kwargs, i, name)
        .and_then(Json::as_i64)
        .ok_or(Malformed)
}

fn bool_arg(
    args: &[Json],
    kwargs: &serde_json::Map<String, Json>,
    i: usize,
    name: &str,
    default: bool,
) -> Result<bool, Malformed> {
    match arg(args, kwargs, i, name) {
        None => Ok(default),
        Some(value) => value.as_bool().ok_or(Malformed),
    }
}

fn dict_value(map: Dict) -> PyValue {
    PyValue::Dict(map)
}

fn opt_list(items: Option<Vec<String>>) -> PyValue {
    items.map_or(PyValue::Null, |v| list(v.into_iter().map(PyValue::Str)))
}

fn streets_value(streets: Option<IndexMap<String, Vec<String>>>) -> PyValue {
    match streets {
        None => PyValue::Null,
        Some(map) => PyValue::Dict(
            map.into_iter()
                .map(|(k, v)| (k, list(v.into_iter().map(PyValue::Str))))
                .collect(),
        ),
    }
}

fn sorted_strings<'a>(items: impl IntoIterator<Item = &'a String>) -> PyValue {
    let mut items: Vec<&String> = items.into_iter().collect();
    items.sort();
    list(items.into_iter().map(|x| s(x)))
}

#[derive(Clone)]
struct Env {
    service: Arc<AddressService>,
    world: Arc<World>,
    clients: IndexMap<String, Arc<FakeClient>>,
    users: Option<Arc<client_db_rs::port::api::ClientStore>>,
    plan: Option<IndexMap<String, api::PlanStreets>>,
    db: Arc<db_rs::port::api::Database>,
    sweeps: Arc<Sweeps>,
    yasno: Yasno,
    factory: Arc<Factory>,
}

// ---------- the service's own state ----------

fn key_list(key: &StreetKey) -> PyValue {
    PyValue::List(vec![s(&key.0), s(&key.1), s(&key.2)])
}

fn sorted_by_text(mut items: Vec<PyValue>) -> PyValue {
    items.sort_by_key(PyValue::repr);
    PyValue::List(items)
}

/// The twin's `discovery` call (fix/live-building-state): the records handed to running
/// discoveries and the discovered streets with the record each keeps.
fn discovery_view(service: &AddressService) -> PyValue {
    let st = service.st();
    let records = st.discovery_records.keys().map(key_list).collect();
    let discovered = st.discovered.iter().map(|(key, (_, houses, record))| {
        let houses = houses.iter().map(|h| s(h)).collect();
        let record = record.clone().map_or(PyValue::Null, |r| dict_value(r.map));
        PyValue::List(vec![key_list(key), PyValue::List(houses), record])
    });
    dict([
        ("records", sorted_by_text(records)),
        ("discovered", sorted_by_text(discovered.collect())),
    ])
}

/// `state_view(manager)` of the twin: the private state the tests inspect (breaker, throttles,
/// queued and running checks, workers, discovery and catalogue status).
fn state_view(service: &AddressService) -> PyValue {
    let st = service.st();
    let mut paused: Vec<_> = st.paused.iter().collect();
    paused.sort_by(|a, b| a.0.cmp(b.0));
    let paused = paused.into_iter().map(|(k, (until, delay))| {
        (
            k.clone(),
            PyValue::List(vec![PyValue::Float(*until), PyValue::Float(*delay)]),
        )
    });
    let mut next: Vec<_> = st.next_request.iter().collect();
    next.sort_by(|a, b| a.0.cmp(b.0));
    let next = next
        .into_iter()
        .map(|(k, v)| (k.clone(), PyValue::Float(*v)));
    let pending = st.manual_pending.iter().map(|(key, ids)| {
        let mut ids: Vec<i64> = lock(ids).iter().collect();
        ids.sort_unstable();
        let ids = ids.into_iter().map(int).collect();
        PyValue::List(vec![key_list(key), PyValue::List(ids)])
    });
    let active = st.active_streets.keys().map(key_list);
    let mut workers: Vec<&String> = st
        .manual_workers
        .iter()
        .filter(|(_, t)| !t.done())
        .map(|(k, _)| k)
        .collect();
    workers.sort();
    let discovered = st.discovered.iter().map(|(key, (_, houses, _))| {
        let houses = houses.iter().map(|h| s(h)).collect();
        PyValue::List(vec![key_list(key), PyValue::List(houses)])
    });
    let checks = st.full_street_checks.keys().map(key_list);
    let mut status: Vec<_> = st.catalog_status.iter().collect();
    status.sort_by(|a, b| a.0.cmp(b.0));
    let status = status
        .into_iter()
        .map(|(k, v)| (k.clone(), PyValue::Dict(v.clone())));
    dict([
        ("paused", PyValue::Dict(paused.collect())),
        ("next_request", PyValue::Dict(next.collect())),
        ("manual_pending", sorted_by_text(pending.collect())),
        ("active_streets", sorted_by_text(active.collect())),
        ("backfill_pending", PyValue::Bool(st.backfill_pending)),
        ("stopping", PyValue::Bool(st.stopping)),
        (
            "workers",
            PyValue::List(workers.into_iter().map(|w| s(w)).collect()),
        ),
        ("task", PyValue::Bool(st.task.is_some())),
        ("discovered", sorted_by_text(discovered.collect())),
        ("full_street_checks", sorted_by_text(checks.collect())),
        (
            "reference_sources",
            PyValue::List(st.reference_sources.iter().map(|x| s(x)).collect()),
        ),
        ("catalog_status", PyValue::Dict(status.collect())),
    ])
}

impl Env {
    async fn call(
        &mut self,
        method: &str,
        args: &[Json],
        kwargs: &serde_json::Map<String, Json>,
    ) -> Result<Step, Malformed> {
        let service = Arc::clone(&self.service);
        let sa = |i: usize, name: &str| str_arg(args, kwargs, i, name);
        let ia = |i: usize, name: &str| int_arg(args, kwargs, i, name);
        Ok(match method {
            "state" => Ok(state_view(&service)),
            "discovery" => Ok(discovery_view(&service)),
            "discovered_building_state" => service
                .discovered_building_state(
                    &sa(0, "source_id")?,
                    &sa(1, "settlement")?,
                    &sa(2, "street")?,
                    &sa(3, "building")?,
                )
                .await
                .map(|found| found.map_or(PyValue::Null, dict_value)),
            "poll_once" => service.poll_once().await.map(dict_value),
            "refresh_subscription" => service
                .refresh_subscription(&sa(0, "source_id")?, ia(1, "subscription_id")?)
                .await
                .map(dict_value),
            "buildings" => {
                let refresh = bool_arg(args, kwargs, 3, "refresh", false)?;
                service
                    .buildings(
                        &sa(0, "source_id")?,
                        &sa(1, "settlement")?,
                        &sa(2, "street")?,
                        refresh,
                    )
                    .await
                    .map(dict_value)
            }
            "subscribe" => {
                let label = match arg(args, kwargs, 4, "label") {
                    None => String::new(),
                    Some(_) => sa(4, "label")?,
                };
                service
                    .subscribe(
                        &sa(0, "source_id")?,
                        &sa(1, "settlement")?,
                        &sa(2, "street")?,
                        &sa(3, "building")?,
                        &label,
                    )
                    .await
                    .map(dict_value)
            }
            "subscribe_client" => {
                let users = self.users.clone().ok_or(Malformed)?;
                let label = match arg(args, kwargs, 5, "label") {
                    None => String::new(),
                    Some(_) => sa(5, "label")?,
                };
                service
                    .subscribe_client(
                        &users,
                        ia(0, "user_id")?,
                        &sa(1, "source_id")?,
                        &sa(2, "settlement")?,
                        &sa(3, "street")?,
                        &sa(4, "building")?,
                        &label,
                    )
                    .await
                    .map(dict_value)
            }
            "detail" => service
                .detail(&sa(0, "source_id")?, ia(1, "subscription_id")?)
                .map(dict_value),
            "sweep_street" => {
                let allow_proxy = bool_arg(args, kwargs, 3, "allow_proxy", true)?;
                let reset = bool_arg(args, kwargs, 5, "reset_proxy_session", false)?;
                let eligible_value = match kwargs.get("eligible") {
                    None => None,
                    Some(v) => Some(v.as_bool().ok_or(Malformed)?),
                };
                let eligible = eligible_value.map(|v| move || Ok::<bool, Error>(v));
                let (source_id, settlement, street) =
                    (sa(0, "source_id")?, sa(1, "settlement")?, sa(2, "street")?);
                let request = SweepRequest {
                    source_id: &source_id,
                    settlement: &settlement,
                    street: &street,
                    allow_proxy,
                    eligible: eligible
                        .as_ref()
                        .map(|f| f as &(dyn Fn() -> Result<bool, Error> + Send + Sync)),
                    reset_proxy_session: reset,
                };
                service.sweep_street(request).await.map(dict_value)
            }
            "street_covered" => service
                .street_covered(
                    &sa(0, "source_id")?,
                    &sa(1, "settlement")?,
                    &sa(2, "street")?,
                )
                .map(PyValue::Bool),
            "provider_pause" => service.provider_pause(&sa(0, "source_id")?).map(dict_value),
            "_paused_for" => Ok(PyValue::Float(service.paused_for(&sa(0, "source_id")?))),
            "catalog" => service
                .catalog(&sa(0, "source_id")?)
                .map(|c| streets_value(Some(c))),
            "cached_catalog" => service
                .cached_catalog(&sa(0, "source_id")?)
                .map(streets_value),
            "catalog_snapshot" => service
                .catalog_snapshot(&sa(0, "source_id")?)
                .map(|(revision, c)| list([revision.map_or(PyValue::Null, int), streets_value(c)])),
            "catalog_membership" => {
                service
                    .catalog_membership(&sa(0, "source_id")?)
                    .map(|m| match m {
                        None => PyValue::Null,
                        Some(m) => {
                            let keys = m.keys.as_ref().map(|keys| {
                                let mut keys: Vec<&(String, String)> = keys.iter().collect();
                                keys.sort();
                                list(keys.into_iter().map(|(a, b)| list([s(a), s(b)])))
                            });
                            dict([
                                ("revision", int(m.revision)),
                                (
                                    "settlements",
                                    m.settlements.as_ref().map_or(PyValue::Null, sorted_strings),
                                ),
                                ("keys", keys.unwrap_or(PyValue::Null)),
                            ])
                        }
                    })
            }
            "catalog_presence" => service
                .catalog_presence(
                    &sa(0, "source_id")?,
                    &sa(1, "settlement")?,
                    &sa(2, "street")?,
                )
                .map(dict_value),
            "catalog_collection" => service
                .catalog_collection(&sa(0, "source_id")?)
                .map(|c| c.map_or(PyValue::Null, dict_value)),
            "queue_subscription_poll" => service
                .queue_subscription_poll(&sa(0, "source_id")?, ia(1, "subscription_id")?)
                .map(dict_value),
            "street_buildings" => service
                .street_buildings(
                    &sa(0, "source_id")?,
                    &sa(1, "settlement")?,
                    &sa(2, "street")?,
                )
                .await
                .map(|v| list(v.into_iter().map(PyValue::Str))),
            "_polling_plan" => match service.polling_plan() {
                Err(e) => Err(e),
                Ok(plan) => {
                    let value = plan_value(&plan);
                    self.plan = Some(plan);
                    Ok(value)
                }
            },
            "_poll_source" => {
                let source_id = sa(0, "source_id")?;
                let plan = match self.plan.clone() {
                    Some(plan) => Ok(plan),
                    None => service.polling_plan(),
                };
                match plan {
                    Err(e) => Err(e),
                    Ok(plan) => {
                        let streets = plan.get(&source_id).cloned().unwrap_or_default();
                        service
                            .poll_source_report(&source_id, &streets)
                            .await
                            .map(dict_value)
                    }
                }
            }
            "_lookup_locked" => {
                let (source_id, settlement, street) =
                    (sa(0, "source_id")?, sa(1, "settlement")?, sa(2, "street")?);
                let lookup = api::Lookup {
                    allow_proxy: bool_arg(args, kwargs, 99, "allow_proxy", true)?,
                    ..api::Lookup::new(bool_arg(args, kwargs, 99, "refresh", false)?)
                };
                match service.source_lock(&source_id) {
                    Err(e) => Err(e),
                    Ok(lock) => {
                        let _guard = lock.lock().await;
                        service
                            .lookup_locked(&source_id, &settlement, &street, lookup)
                            .await
                            .map(|r| r.map_or(PyValue::Null, |r| PyValue::Dict(r.map)))
                    }
                }
            }
            "maintain_feed_once" => {
                let initial = bool_arg(args, kwargs, 0, "initial", false)?;
                service
                    .maintain_feed_once(initial)
                    .await
                    .map(|()| PyValue::Null)
            }
            "start" => service.start().await.map(|()| PyValue::Null),
            "stop" => service.stop().await.map(|()| PyValue::Null),
            "address_refs" => service
                .address_refs(
                    &sa(0, "source_id")?,
                    &sa(1, "settlement")?,
                    &sa(2, "street")?,
                )
                .map(opt_list),
            "supported" => service.supported(&sa(0, "source_id")?).map(PyValue::Bool),
            "regional" => service.regional(&sa(0, "source_id")?).map(PyValue::Bool),
            "unsupported_reason" => service
                .unsupported_reason(&sa(0, "source_id")?)
                .map(|r| r.map_or(PyValue::Null, PyValue::Str)),
            "_street_due" => service
                .street_due(
                    &sa(0, "source_id")?,
                    &sa(1, "settlement")?,
                    &sa(2, "street")?,
                )
                .map(PyValue::Bool),
            "polling_health" => {
                let data_status = json(kwargs.get("data_status").ok_or(Malformed)?)?
                    .into_dict()
                    .map_err(|_| Malformed)?;
                let last_error = match kwargs.get("last_error") {
                    None | Some(Json::Null) => None,
                    Some(v) => Some(v.as_str().ok_or(Malformed)?.to_string()),
                };
                let health = api::Health {
                    last_error: last_error.as_deref(),
                    enabled: bool_arg(args, kwargs, 99, "enabled", true)?,
                    archived: bool_arg(args, kwargs, 99, "archived", false)?,
                    connection: None,
                };
                service
                    .polling_health(
                        &sa(0, "source_id")?,
                        &sa(1, "settlement")?,
                        &sa(2, "street")?,
                        &data_status,
                        &health,
                    )
                    .map(dict_value)
            }
            "request_catalog" => service
                .request_catalog(&sa(0, "source_id")?)
                .map(|()| PyValue::Null),
            "collect_catalog" => service.collect_catalog(&sa(0, "source_id")?).await.map(int),
            _ => return Err(Malformed),
        })
    }
}

fn plan_value(plan: &IndexMap<String, api::PlanStreets>) -> PyValue {
    PyValue::Dict(
        plan.iter()
            .map(|(source, streets)| {
                let streets = streets
                    .iter()
                    .map(|((a, b), subs)| {
                        (
                            tuple_key(&[a, b]),
                            list(subs.iter().cloned().map(PyValue::Dict)),
                        )
                    })
                    .collect();
                (source.clone(), PyValue::Dict(streets))
            })
            .collect(),
    )
}

fn outcome(step: Step) -> Json {
    match step {
        Ok(value) => serde_json::json!({"ok": to_bridge(&enc(&value))}),
        Err(e) => {
            let mut out = serde_json::json!({"error": format!("{}: {}", e.class, e.message)});
            if e.class == "TemporaryAddressUnavailable" {
                out["kind"] = Json::String(e.kind.unwrap_or("invalid_buildings").to_string());
            }
            out
        }
    }
}

fn level_name(level: log::Level) -> &'static str {
    match level {
        log::Level::Error => "ERROR",
        log::Level::Warn => "WARNING",
        log::Level::Info => "INFO",
        _ => "DEBUG",
    }
}

/// Runs a step that the twin's `step()` runs; a spawned task gets its own copy of the state.
type Spawned = tokio::task::JoinHandle<Result<Json, Malformed>>;

async fn run_call(env: Arc<tokio::sync::Mutex<Env>>, item: Vec<Json>) -> Result<Json, Malformed> {
    check(item.first().and_then(Json::as_str) == Some("call") && item.len() == 4)?;
    let method = text(item.get(1))?;
    let args = item
        .get(2)
        .and_then(Json::as_array)
        .cloned()
        .ok_or(Malformed)?;
    let kwargs = item
        .get(3)
        .and_then(Json::as_object)
        .cloned()
        .ok_or(Malformed)?;
    let mut local = env.lock().await.clone();
    let step = local.call(&method, &args, &kwargs).await?;
    if method == "_polling_plan" {
        env.lock().await.plan = local.plan;
    }
    Ok(outcome(step))
}

async fn run(case: &Json, folder: &std::path::Path) -> Result<Json, String> {
    let setup = setup(case, folder)
        .await
        .map_err(|_| "TypeError: malformed case".to_string())?;
    run_steps(case, setup).await
}

struct Setup {
    world: Arc<World>,
    service: Arc<AddressService>,
    db: Arc<db_rs::port::api::Database>,
    clients: IndexMap<String, Arc<FakeClient>>,
    sweeps: Arc<Sweeps>,
    yasno: Yasno,
    factory: Arc<Factory>,
}

async fn setup(case: &Json, folder: &std::path::Path) -> Result<Setup, Malformed> {
    let world = Arc::new(World {
        clock: Mutex::new(Clock {
            value: 1000.0,
            ..Clock::default()
        }),
        wall: Mutex::new(START.parse().map_err(|_| Malformed)?),
        log: Mutex::new(Vec::new()),
        provider_log: logs_rs::port::api::ProviderRequestLog::with_clock(
            None,
            Arc::new(|| jiff::civil::date(2026, 10, 1).at(8, 0, 0, 0)),
        )
        .map_err(|_| Malformed)?,
    });
    let settings = settings(case.get("settings").ok_or(Malformed)?, None)?;
    let mut sources = IndexMap::new();
    for item in case
        .get("sources")
        .and_then(Json::as_array)
        .ok_or(Malformed)?
    {
        let source = source(item)?;
        sources.insert(source.id.clone(), source);
    }
    let default = case
        .get("default_source")
        .and_then(Json::as_str)
        .unwrap_or("dtek-kyiv");
    let w = Arc::clone(&world);
    let wall: db_rs::port::api::Clock = Arc::new(move || w.now());
    let path = folder.join("dtek.db");
    let db = Arc::new(
        db_rs::port::api::Database::open_with(&path, "dtek-kyiv", Arc::clone(&wall))
            .map_err(|_| Malformed)?,
    );
    let parent = Arc::new(Parent::new(Arc::clone(&db), sources, default));
    let mut clients = IndexMap::new();
    let mut dyn_clients: IndexMap<String, Arc<dyn AddressClient>> = IndexMap::new();
    if let Some(Json::Object(specs)) = case.get("clients") {
        for (key, spec) in specs {
            let client = Arc::new(FakeClient::new(Arc::clone(&world), spec, key)?);
            dyn_clients.insert(key.clone(), Arc::clone(&client) as Arc<dyn AddressClient>);
            clients.insert(key.clone(), client);
        }
    }
    let (w1, w2, w3, w4) = (
        Arc::clone(&world),
        Arc::clone(&world),
        Arc::clone(&world),
        Arc::clone(&world),
    );
    let perf = std::time::Instant::now();
    let env = api::Env {
        clock: Arc::new(move || w1.monotonic()),
        sleep: Arc::new(move |seconds| {
            let w = Arc::clone(&w2);
            Box::pin(async move {
                {
                    let mut clock = lock(&w.clock);
                    clock.sleeps.push(seconds);
                    clock.value += seconds;
                }
                tokio::task::yield_now().await;
            })
        }),
        loop_sleep: Arc::new(api::real_sleep),
        now: Arc::clone(&wall),
        monotonic: Arc::new(move || w3.monotonic()),
        perf_counter: Arc::new(move || perf.elapsed().as_secs_f64()),
        log: Arc::new(move |level, text| {
            lock(&w4.log).push(serde_json::json!([level_name(level), text]))
        }),
        offload_store_work: false,
        spawn_blocking: Arc::new(|job| tokio::task::spawn_blocking(job)),
    };
    let tokens = Arc::new(Mutex::new(0u64));
    let epochs = Arc::new(Mutex::new(0u128));
    let w5 = Arc::clone(&world);
    let integration_env = integration_db_rs::port::api::Env {
        clock: Arc::new(move || w5.now()),
        token: Arc::new(move || {
            let mut n = lock(&tokens);
            *n += 1;
            format!("{:032x}", *n)
        }),
        random_bits: Arc::new(move || {
            let mut n = lock(&epochs);
            *n += 1;
            Ok(u64::try_from((*n * EPOCH_STEP) % (1u128 << 52)).unwrap_or(0))
        }),
        log: Arc::new(|_, _| {}),
    };
    let (w6, w7) = (Arc::clone(&world), Arc::clone(&world));
    let lookup_env = group_lookup_rs::port::api::Env {
        clock: Arc::new(move || naive(w6.now())),
        token: counter(),
        record: Arc::new(move |request| {
            w7.provider_log.record(request, None);
        }),
        limits: group_lookup_rs::port::api::Limits {
            request_interval: 0.0,
            ..group_lookup_rs::port::api::Limits::default()
        },
        ..group_lookup_rs::port::api::Env::default()
    };
    let lookup_settings = group_lookup_rs::port::api::LookupSettings {
        enabled: settings.group_lookup_enabled,
        cache_ttl_seconds: settings.group_lookup_cache_ttl_seconds as f64,
        retry_seconds: settings.group_lookup_retry_seconds as f64,
    };
    let yasno = Yasno::default();
    let lookup = group_lookup_rs::port::api::KyivGroupLookup::new(
        Arc::clone(&db),
        lookup_settings,
        yasno.clone(),
        lookup_env,
    )
    .map_err(|_| Malformed)?;
    let lookup = Arc::new(lookup);
    let pool = fetchers_rs::port::api::BrowserPool::new(Some(Arc::new(settings.clone())));
    let factory = Arc::new(Factory {
        inner: ProviderClients {
            browsers: Some(Arc::new(pool)),
            project_root: std::path::PathBuf::from(config_rs::port::CASE_PROJECT_ROOT),
            ..ProviderClients::default()
        },
        built: Mutex::new(HashMap::new()),
    });
    let parts = Parts {
        clients: dyn_clients,
        factory: Arc::clone(&factory) as Arc<dyn ClientFactory>,
        group_lookup: Arc::clone(&lookup) as Arc<dyn api::GroupResolver>,
        env,
        integration_env,
    };
    let service =
        AddressService::new(Arc::clone(&parent), settings.clone(), parts).map_err(|_| Malformed)?;
    let (w7, w8, w9) = (Arc::clone(&world), Arc::clone(&world), Arc::clone(&world));
    let wall_clock: db_rs::port::api::Clock = Arc::new(move || w7.now());
    let street = street_sweep_rs::port::api::Options {
        now: Some(Arc::clone(&wall_clock)),
        utcnow: Some(wall_clock),
        tokens: Some(counter()),
        log: Some(Arc::new(move |level, text| {
            let record = serde_json::json!([level.name(), text, "power.street_sweep"]);
            lock(&w8.log).push(record);
        })),
        ..street_sweep_rs::port::api::Options::default()
    };
    let w10 = Arc::clone(&world);
    let group = kyiv_group_sweep_rs::port::api::Options {
        now: Arc::new(move || naive(w10.now())),
        token: counter(),
        log: Arc::new(move |text| {
            let record = serde_json::json!(["ERROR", text, "dtek.kyiv_group_sweep"]);
            lock(&w9.log).push(record);
        }),
        ..kyiv_group_sweep_rs::port::api::Options::default()
    };
    let sweeps = service
        .attach_sweeps(lookup, street, group)
        .map_err(|_| Malformed)?;
    Ok(Setup {
        world,
        service,
        db,
        clients,
        sweeps,
        yasno,
        factory,
    })
}

/// `uuid4().hex` of a module: 1, 2, 3, ... as 32 hex digits.
fn counter() -> Arc<dyn Fn() -> String + Send + Sync> {
    let next = Mutex::new(0u64);
    Arc::new(move || {
        let mut n = lock(&next);
        *n += 1;
        format!("{:032x}", *n)
    })
}

async fn run_steps(case: &Json, setup: Setup) -> Result<Json, String> {
    let Setup {
        world,
        service,
        db,
        clients,
        sweeps,
        yasno,
        factory,
    } = setup;
    let env = Arc::new(tokio::sync::Mutex::new(Env {
        service: Arc::clone(&service),
        world: Arc::clone(&world),
        clients,
        users: None,
        plan: None,
        db: Arc::clone(&db),
        sweeps,
        yasno,
        factory,
    }));
    let mut tasks: HashMap<String, Spawned> = HashMap::new();
    let mut results = Vec::new();
    let steps = case
        .get("steps")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    let outcome_of = async |env: &Arc<tokio::sync::Mutex<Env>>,
                            tasks: &mut HashMap<String, Spawned>,
                            item: &[Json]|
           -> Result<Json, Malformed> {
        let op = text(item.first())?;
        let args = &item[1..];
        let simple = |value: Result<PyValue, Error>| Ok(outcome(value));
        let env_now = Arc::clone(env);
        match (op.as_str(), args.len()) {
            ("call", 3) => run_call(env_now, item.to_vec()).await,
            ("spawn", 2) => {
                let name = text(args.first())?;
                let call = args
                    .get(1)
                    .and_then(Json::as_array)
                    .cloned()
                    .ok_or(Malformed)?;
                // Unconstrained, as everywhere in the twin: tokio's cooperative budget would make a
                // ready await yield after about 128 steps, where an asyncio task runs on.
                let task = match call.first().and_then(Json::as_str) {
                    Some("call") => {
                        tokio::spawn(tokio::task::unconstrained(run_call(env_now, call)))
                    }
                    Some("sweep") => {
                        tokio::spawn(tokio::task::unconstrained(run_sweep(env_now, call)))
                    }
                    Some("drive") => {
                        tokio::spawn(tokio::task::unconstrained(run_drive(env_now, call)))
                    }
                    _ => return Err(Malformed),
                };
                tasks.insert(name, task);
                simple(Ok(PyValue::Null))
            }
            ("join", 1) => {
                let task = tasks.remove(&text(args.first())?).ok_or(Malformed)?;
                let result = match task.await {
                    Ok(result) => result?,
                    Err(_) => serde_json::json!({"error": "CancelledError: "}),
                };
                Ok(serde_json::json!({ "ok": result }))
            }
            ("cancel", 1) => {
                let task = tasks.remove(&text(args.first())?).ok_or(Malformed)?;
                task.abort();
                let result = match task.await {
                    Ok(result) => result?,
                    Err(_) => serde_json::json!({"error": "CancelledError: "}),
                };
                Ok(serde_json::json!({ "ok": result }))
            }
            ("settle", 1) => {
                let n = args[0].as_u64().ok_or(Malformed)?;
                for _ in 0..n {
                    tokio::task::yield_now().await;
                }
                simple(Ok(PyValue::Null))
            }
            ("await_calls", 2) => {
                let e = env_now.lock().await;
                let client = Arc::clone(e.clients.get(&text(args.first())?).ok_or(Malformed)?);
                drop(e);
                let n = args[1].as_u64().ok_or(Malformed)? as usize;
                for _ in 0..100_000 {
                    let have = lock(&client.calls).len();
                    if have >= n {
                        return simple(Ok(int(i64::try_from(have).unwrap_or(0))));
                    }
                    tokio::task::yield_now().await;
                }
                simple(Err(Error::new("TimeoutError", "the client was not called")))
            }
            ("client", 2) | ("hold", 1) | ("release", 1) | ("unhold", 1) | ("calls", 1) => {
                let e = env_now.lock().await;
                let client = Arc::clone(e.clients.get(&text(args.first())?).ok_or(Malformed)?);
                drop(e);
                match op.as_str() {
                    "client" => client.update(&args[1])?,
                    "hold" => {
                        *lock(&client.hold) = Some(Arc::new(tokio::sync::watch::channel(false).0))
                    }
                    "release" => {
                        let hold = lock(&client.hold).clone().ok_or(Malformed)?;
                        hold.send_replace(true);
                    }
                    "unhold" => *lock(&client.hold) = None,
                    _ => return simple(Ok(client.view())),
                }
                simple(Ok(PyValue::Null))
            }
            ("facts", 1) => {
                let e = env_now.lock().await;
                let client = Arc::clone(e.clients.get(&text(args.first())?).ok_or(Malformed)?);
                let delay = e.service.settings().address_min_delay;
                drop(e);
                let calls = lock(&client.calls).clone();
                let number = |c: &IndexMap<String, PyValue>, k: &str| match c.get(k) {
                    Some(PyValue::Float(x)) => Some(*x),
                    _ => None,
                };
                let throttled = calls.windows(2).all(|w| {
                    match (number(&w[0], "finished"), number(&w[1], "started")) {
                        (Some(finished), Some(started)) => started - finished >= delay,
                        _ => false,
                    }
                });
                let pairs = calls.iter().map(|c| {
                    let get = |k: &str| c.get(k).cloned().unwrap_or(PyValue::Null);
                    list([get("settlement"), get("street")])
                });
                let value = dict([
                    ("calls", list(pairs)),
                    ("max_active", int(lock(&client.active).1)),
                    ("throttled", PyValue::Bool(throttled)),
                ]);
                simple(Ok(value))
            }
            ("clock_facts", 0) => {
                let e = env_now.lock().await;
                let value = dict([("max_active", int(lock(&e.world.clock).max_active))]);
                simple(Ok(value))
            }
            ("join_brief", 1) => {
                let task = tasks.remove(&text(args.first())?).ok_or(Malformed)?;
                let result = match task.await {
                    Ok(result) => result?,
                    Err(_) => serde_json::json!({"error": "CancelledError: "}),
                };
                let brief = match result.get("error") {
                    Some(error) => serde_json::json!({ "error": error }),
                    None => serde_json::json!({ "ok": true }),
                };
                Ok(serde_json::json!({ "ok": brief }))
            }
            ("paused_near", 3) => {
                let e = env_now.lock().await;
                let value = e.service.paused_for(&text(args.first())?);
                let target = args[1].as_f64().ok_or(Malformed)?;
                let tolerance = args[2].as_f64().ok_or(Malformed)?;
                simple(Ok(PyValue::Bool((value - target).abs() <= tolerance)))
            }
            ("brief", 2) => {
                let e = env_now.lock().await;
                let id = args[1].as_i64().ok_or(Malformed)?;
                let brief = e.service.store(&text(args.first())?).and_then(|store| {
                    let current = store.subscription(id)?;
                    let snapshot = store.latest_address_snapshot(id)?;
                    let events = store.events(id, 100, 0)?;
                    let error = current.get("last_error").cloned().unwrap_or(PyValue::Null);
                    Ok(dict([
                        ("last_error", error),
                        ("snapshot", PyValue::Bool(snapshot.is_some())),
                        ("events", int(i64::try_from(events.len()).unwrap_or(0))),
                    ]))
                });
                simple(brief)
            }
            ("clock", 0) => {
                let e = env_now.lock().await;
                let clock = lock(&e.world.clock);
                let value = dict([
                    ("value", PyValue::Float(clock.value)),
                    (
                        "sleeps",
                        list(clock.sleeps.iter().map(|x| PyValue::Float(*x))),
                    ),
                    ("max_active", int(clock.max_active)),
                ]);
                simple(Ok(value))
            }
            ("advance", 1) => {
                let e = env_now.lock().await;
                lock(&e.world.clock).value += args[0].as_f64().ok_or(Malformed)?;
                simple(Ok(PyValue::Null))
            }
            ("wall", 1) => {
                let e = env_now.lock().await;
                let text = text(args.first())?;
                let at: jiff::Timestamp = text.parse().map_err(|_| Malformed)?;
                *lock(&e.world.wall) = at;
                simple(Ok(PyValue::Null))
            }
            ("settings", 1) => {
                let e = env_now.lock().await;
                let current = (*e.service.settings()).clone();
                e.service.set_settings(settings(&args[0], Some(current))?);
                simple(Ok(PyValue::Null))
            }
            ("source", 2) => {
                let e = env_now.lock().await;
                let id = text(args.first())?;
                let mut source = e.service.parent.source(&id).map_err(|_| Malformed)?;
                let changes = args[1].as_object().ok_or(Malformed)?;
                for (key, value) in changes {
                    check(key == "enabled")?;
                    source.enabled = value.as_bool().ok_or(Malformed)?;
                }
                e.service.parent.set_source(source);
                simple(Ok(PyValue::Null))
            }
            ("stopping", 1) => {
                let e = env_now.lock().await;
                e.service.set_stopping(args[0].as_bool().ok_or(Malformed)?);
                simple(Ok(PyValue::Null))
            }
            ("sub", 5) => {
                let e = env_now.lock().await;
                let store = e.service.store(&text(args.first())?);
                let enabled = args[4].as_bool().ok_or(Malformed)?;
                let (a, b, c) = (text(args.get(1))?, text(args.get(2))?, text(args.get(3))?);
                simple(
                    store
                        .and_then(|st| Ok(st.upsert_subscription(&a, &b, &c, "", enabled)?))
                        .map(PyValue::Dict),
                )
            }
            ("store", 3) => {
                let e = env_now.lock().await;
                let source_id = text(args.first())?;
                let method = text(args.get(1))?;
                let call_args = args[2].as_array().ok_or(Malformed)?.clone();
                simple(store_call(&e.service, &source_id, &method, &call_args)?)
            }
            ("catalog", 2) | ("catalog", 3) => {
                let e = env_now.lock().await;
                let mut value = catalog_value(&args[1])?;
                if let (Some(refs), PyValue::Dict(map)) = (args.get(2), &mut value) {
                    map.insert("address_refs".into(), json(refs)?);
                }
                let saved = e
                    .service
                    .parent
                    .database(&text(args.first())?)
                    .and_then(|db| {
                        let catalog = db_rs::port::api::Catalog::normalize(&value)?;
                        Ok(db.save_catalog(&catalog, None)?)
                    });
                simple(saved.map(int))
            }
            ("snapshot", 2) => {
                let e = env_now.lock().await;
                let snap = snapshot(e.world.now(), &args[1])?;
                let saved = e
                    .service
                    .parent
                    .database(&text(args.first())?)
                    .and_then(|db| Ok(db.save_snapshot(&snap, None, true)?.snapshot_id));
                simple(saved.map(int))
            }
            ("sql", 1) => {
                let e = env_now.lock().await;
                let statements = args[0].as_array().ok_or(Malformed)?;
                let mut prepared = Vec::new();
                for statement in statements {
                    let sql = text(statement.get(0))?;
                    check(
                        statement
                            .get(1)
                            .and_then(Json::as_array)
                            .is_some_and(Vec::is_empty),
                    )?;
                    prepared.push(sql);
                }
                let rows = e.db.transaction(|conn| {
                    let mut out = Vec::new();
                    for sql in &prepared {
                        let mut statement =
                            conn.prepare(sql).map_err(db_rs::port::api::sqlite_error)?;
                        let width = statement.column_count();
                        let mut rows = statement
                            .query([])
                            .map_err(db_rs::port::api::sqlite_error)?;
                        let mut found = Vec::new();
                        while let Some(row) = rows.next().map_err(db_rs::port::api::sqlite_error)? {
                            let mut cells = Vec::new();
                            for i in 0..width {
                                let cell = row
                                    .get::<_, rusqlite::types::Value>(i)
                                    .map_err(db_rs::port::api::sqlite_error)?;
                                cells.push(match cell {
                                    rusqlite::types::Value::Null => PyValue::Null,
                                    rusqlite::types::Value::Integer(i) => int(i),
                                    rusqlite::types::Value::Real(x) => PyValue::Float(x),
                                    rusqlite::types::Value::Text(t) => PyValue::Str(t),
                                    rusqlite::types::Value::Blob(b) => {
                                        PyValue::Str(format!("{b:?}"))
                                    }
                                });
                            }
                            found.push(PyValue::List(cells));
                        }
                        out.push(PyValue::List(found));
                    }
                    Ok(PyValue::List(out))
                });
                simple(rows.map_err(Error::from))
            }
            ("login", 1) => {
                let mut e = env_now.lock().await;
                if e.users.is_none() {
                    let (w1, w2) = (Arc::clone(&e.world), Arc::clone(&e.world));
                    let users_env = notifications_rs::port::api::Env {
                        clock: Arc::new(move || w1.now().as_microsecond() as f64 / 1e6),
                        utcnow: Arc::new(move || w2.now()),
                        tokens: Arc::new(|n| Ok("x".repeat(n))),
                    };
                    let users = client_db_rs::port::api::ClientStore::with_env(
                        Arc::clone(&e.db),
                        users_env,
                    )
                    .map_err(|_| Malformed)?;
                    e.users = Some(Arc::new(users));
                }
                let users = e.users.clone().ok_or(Malformed)?;
                let user = json(&args[0])?.into_dict().map_err(|_| Malformed)?;
                simple(
                    users
                        .login(&user)
                        .map(|(_, user)| PyValue::Dict(user))
                        .map_err(Error::from),
                )
            }
            ("client_sub", 2) => {
                let e = env_now.lock().await;
                let users = e.users.clone().ok_or(Malformed)?;
                let (a, b) = (
                    args[0].as_i64().ok_or(Malformed)?,
                    args[1].as_i64().ok_or(Malformed)?,
                );
                simple(
                    users
                        .subscription(a, b)
                        .map(PyValue::Dict)
                        .map_err(Error::from),
                )
            }
            ("user", 1) => {
                let e = env_now.lock().await;
                let users = e.users.clone().ok_or(Malformed)?;
                simple(
                    users
                        .user(args[0].as_i64().ok_or(Malformed)?)
                        .map(PyValue::Dict)
                        .map_err(Error::from),
                )
            }
            ("sweep", 3) | ("group", 3) => {
                let e = env_now.lock().await.clone();
                let method = text(args.first())?;
                let call_args = args[1].as_array().ok_or(Malformed)?;
                let kwargs = args[2].as_object().ok_or(Malformed)?;
                let step = match op.as_str() {
                    "sweep" => sweep_call(&e.sweeps, &method, call_args, kwargs).await?,
                    _ => group_call(&e.sweeps, &method, call_args, kwargs).await?,
                };
                simple(step)
            }
            ("drive", 3) => run_drive(env_now, item.to_vec()).await,
            ("collect", 1) => {
                let e = env_now.lock().await.clone();
                let n = args[0].as_u64().ok_or(Malformed)?;
                let mut decisions = Vec::new();
                for _ in 0..n {
                    let decision = match e.sweeps.group.step().await {
                        Ok(decision) => decision,
                        Err(error) => return simple(Err(Error::from(error))),
                    };
                    let seconds = decision.as_ref().and_then(|d| d.seconds.clone());
                    decisions.push(group_decision(decision));
                    let seconds = match &seconds {
                        Some(PyValue::Int(i)) => i.saturating_i64() as f64,
                        Some(PyValue::Float(x)) => *x,
                        _ => 0.0,
                    };
                    later(&e.world, seconds.max(1.0))?;
                }
                simple(Ok(PyValue::List(decisions)))
            }
            ("later", 1) => {
                let e = env_now.lock().await.clone();
                later(&e.world, args[0].as_f64().ok_or(Malformed)?)?;
                simple(Ok(PyValue::Null))
            }
            ("backfill_pending", 1) => {
                let e = env_now.lock().await.clone();
                e.service.st().backfill_pending = args[0].as_bool().ok_or(Malformed)?;
                simple(Ok(PyValue::Null))
            }
            ("yasno", 1) => {
                env_now.lock().await.yasno.update(&args[0])?;
                simple(Ok(PyValue::Null))
            }
            ("provider_log", 0) => {
                let e = env_now.lock().await.clone();
                let found = e.world.provider_log.query(&Default::default());
                let mut items = found.map_err(|_| Malformed)?.logs;
                items.reverse();
                let keys = ["source_id", "operation", "purpose"];
                let entries = items.iter().map(|item| {
                    list(
                        keys.iter()
                            .map(|k| item.get(*k).cloned().unwrap_or(PyValue::Null)),
                    )
                });
                simple(Ok(list(entries)))
            }
            ("yasno_calls", 0) => {
                let e = env_now.lock().await.clone();
                let calls = lock(&e.yasno.0).calls.clone();
                simple(Ok(PyValue::List(calls)))
            }
            ("describe", 3) => {
                let e = env_now.lock().await.clone();
                let (a, b, c) = (text(args.first())?, text(args.get(1))?, text(args.get(2))?);
                simple(describe(&e, &a, &b, &c))
            }
            _ => Err(Malformed),
        }
    };
    let mut failed = None;
    for (index, item) in steps.iter().enumerate() {
        let Some(item) = item
            .as_array()
            .filter(|i| i.first().is_some_and(Json::is_string))
        else {
            failed = Some(index);
            break;
        };
        lock(&world.log).clear();
        match outcome_of(&env, &mut tasks, item).await {
            Err(Malformed) => {
                failed = Some(index);
                break;
            }
            Ok(mut result) => {
                let records = std::mem::take(&mut *lock(&world.log));
                if !records.is_empty() {
                    result["log"] = Json::Array(records);
                }
                results.push(result);
            }
        }
    }
    for (_, task) in tasks.drain() {
        task.abort();
        let _ = task.await;
    }
    let _ = service.stop().await;
    db.close();
    match failed {
        Some(index) => Err(format!("TypeError: malformed step {index}")),
        None => Ok(Json::Array(results)),
    }
}

/// `["sweep", method, args, kwargs]` as a task of its own.
async fn run_sweep(env: Arc<tokio::sync::Mutex<Env>>, item: Vec<Json>) -> Result<Json, Malformed> {
    check(item.len() == 4)?;
    let e = env.lock().await.clone();
    let args = item[2].as_array().ok_or(Malformed)?;
    let kwargs = item[3].as_object().ok_or(Malformed)?;
    Ok(outcome(
        sweep_call(&e.sweeps, &text(item.get(1))?, args, kwargs).await?,
    ))
}

/// `["drive", source, limit, actions]`: the tests' drive over `manager.sweep.step`.
async fn run_drive(env: Arc<tokio::sync::Mutex<Env>>, item: Vec<Json>) -> Result<Json, Malformed> {
    check(item.first().and_then(Json::as_str) == Some("drive") && item.len() == 4)?;
    let e = env.lock().await.clone();
    let source = text(item.get(1))?;
    let limit = item[2].as_u64().ok_or(Malformed)?;
    let actions = strings_of(&item[3])?;
    let mut decisions = Vec::new();
    for _ in 0..limit {
        let decision = match e.sweeps.street.step(&source).await {
            Ok(decision) => decision,
            Err(error) => return Ok(outcome(Err(Error::from(error)))),
        };
        let Some(decision) = decision else {
            decisions.push(PyValue::Null);
            break;
        };
        let value = decision.to_py();
        decisions.push(value.clone());
        let action = match &value {
            PyValue::Dict(d) => match d.get("action") {
                Some(PyValue::Str(a)) => Some(a.clone()),
                _ => None,
            },
            _ => None,
        };
        if action.is_some_and(|a| actions.contains(&a)) {
            break;
        }
        let seconds = decision.seconds();
        if seconds != 0.0 {
            lock(&e.world.clock).value += seconds;
            later(&e.world, seconds)?;
        }
    }
    Ok(outcome(Ok(PyValue::List(decisions))))
}

/// The wall clock moves on `seconds` (`timedelta(seconds=seconds)`).
fn later(world: &World, seconds: f64) -> Result<(), Malformed> {
    let us = integration_db_rs::port::api::timedelta_us(seconds).map_err(|_| Malformed)?;
    let moved = lock(&world.wall).as_microsecond() + us;
    *lock(&world.wall) = jiff::Timestamp::from_microsecond(moved).map_err(|_| Malformed)?;
    Ok(())
}

/// A keyword argument (`Null`: not given).
fn kw(kwargs: &serde_json::Map<String, Json>, name: &str) -> Result<PyValue, Malformed> {
    kwargs.get(name).map_or(Ok(PyValue::Null), json)
}

/// The keyword arguments of the sweep's operator calls; any other is a malformed step.
fn patch(
    kwargs: &serde_json::Map<String, Json>,
    extra: &[&str],
) -> Result<street_sweep_rs::port::api::Patch, Malformed> {
    let known = ["delay_seconds", "period_seconds", "use_proxy"];
    check(
        kwargs
            .keys()
            .all(|k| known.contains(&k.as_str()) || extra.contains(&k.as_str())),
    )?;
    Ok(street_sweep_rs::port::api::Patch {
        delay_seconds: kw(kwargs, "delay_seconds")?,
        period_seconds: kw(kwargs, "period_seconds")?,
        use_proxy: kw(kwargs, "use_proxy")?,
    })
}

/// A method of `manager.sweep` (the twin's `SWEEP`).
async fn sweep_call(
    sweeps: &Sweeps,
    method: &str,
    args: &[Json],
    kwargs: &serde_json::Map<String, Json>,
) -> Result<Step, Malformed> {
    let street = &sweeps.street;
    let sa = |i: usize, name: &str| str_arg(args, kwargs, i, name);
    let null = |()| PyValue::Null;
    let found = match method {
        "start" => {
            let patch = patch(kwargs, &["restart", "source_id", "mode"])?;
            let restart = match kwargs.get("restart") {
                None => PyValue::Bool(false),
                Some(value) => json(value)?,
            };
            street
                .start(&sa(0, "source_id")?, &sa(1, "mode")?, &patch, &restart)
                .await
        }
        "resume" => {
            let patch = patch(kwargs, &["source_id", "mode"])?;
            street
                .resume(&sa(0, "source_id")?, &sa(1, "mode")?, &patch)
                .await
        }
        "update" => {
            let patch = patch(kwargs, &["source_id", "mode"])?;
            street
                .update_settings(&sa(0, "source_id")?, &sa(1, "mode")?, &patch)
                .await
        }
        "pause" => street.pause(&sa(0, "source_id")?, &sa(1, "mode")?).await,
        "stop" => street.stop(&sa(0, "source_id")?, &sa(1, "mode")?).await,
        "refresh_catalog" => street.refresh_catalog(&sa(0, "source_id")?).await,
        "overview" => street.overview(),
        "source_status" => street.source_status(&sa(0, "source_id")?),
        "limits" => Ok(street.limits()),
        "step" => street
            .step(&sa(0, "source_id")?)
            .await
            .map(|d| d.map_or(PyValue::Null, |d| d.to_py())),
        "proxy_task" => street
            .proxy_task()
            .map(|t| t.map_or(PyValue::Null, |t| t.to_py())),
        "launch" => street.launch().await.map(null),
        "shutdown" => {
            street.shutdown().await;
            Ok(PyValue::Null)
        }
        _ => return Err(Malformed),
    };
    Ok(found.map_err(Error::from))
}

/// A decision of the Kyiv group sweep as the original's dict.
fn group_decision(decision: Option<kyiv_group_sweep_rs::port::api::Decision>) -> PyValue {
    let Some(decision) = decision else {
        return PyValue::Null;
    };
    let mut out = Dict::new();
    out.insert("action".into(), s(decision.action));
    if let Some(seconds) = decision.seconds {
        out.insert("seconds".into(), seconds);
    }
    PyValue::Dict(out)
}

/// A method of `manager.group_sweep` (the twin's `GROUP`).
async fn group_call(
    sweeps: &Sweeps,
    method: &str,
    args: &[Json],
    kwargs: &serde_json::Map<String, Json>,
) -> Result<Step, Malformed> {
    let group = &sweeps.group;
    let null = |()| PyValue::Null;
    let found = match method {
        "settings" => group.settings().map(|c| c.to_py()),
        "configure" => {
            check(args.is_empty())?;
            check(
                kwargs
                    .keys()
                    .all(|k| k == "enabled" || k == "delay_seconds"),
            )?;
            let (enabled, delay) = (kw(kwargs, "enabled")?, kw(kwargs, "delay_seconds")?);
            group.configure(&enabled, &delay).map(null)
        }
        "status" => group.status(),
        "coverage" => group.coverage().map(PyValue::Dict),
        "step" => group.step().await.map(group_decision),
        "wake" => group.wake().map(null),
        "launch" => group.launch().await.map(null),
        "shutdown" => {
            group.shutdown().await;
            Ok(PyValue::Null)
        }
        "controls_mode" => group
            .controls_mode(&str_arg(args, kwargs, 0, "mode")?)
            .map(PyValue::Bool),
        _ => return Err(Malformed),
    };
    Ok(found.map_err(Error::from))
}

/// A method of the source's address store (the twin's `STORE`).
fn store_call(
    service: &AddressService,
    source_id: &str,
    method: &str,
    args: &[Json],
) -> Result<Step, Malformed> {
    let store = match service.store(source_id) {
        Ok(store) => store,
        Err(e) => return Ok(Err(e)),
    };
    let str_at = |i: usize| text(args.get(i));
    let int_at = |i: usize| args.get(i).and_then(Json::as_i64).ok_or(Malformed);
    let result: Result<PyValue, PyError> = match method {
        "subscription" => store.subscription(int_at(0)?).map(PyValue::Dict),
        "subscriptions" => store
            .subscriptions(args.first().and_then(Json::as_bool).unwrap_or(false))
            .map(|v| list(v.into_iter().map(PyValue::Dict))),
        "events" => store
            .events(int_at(0)?, 100, 0)
            .map(|v| list(v.into_iter().map(PyValue::Dict))),
        "address_snapshots" => store
            .address_snapshots(int_at(0)?, 50, 0)
            .map(|v| list(v.into_iter().map(PyValue::Dict))),
        "latest_street_response" => store
            .latest_street_response(&str_at(0)?, &str_at(1)?)
            .map(|r| r.map_or(PyValue::Null, PyValue::Dict)),
        "street_checked_at" => store
            .street_checked_at(&str_at(0)?, &str_at(1)?)
            .map(|r| r.unwrap_or(PyValue::Null)),
        "street_attempted_at" => store
            .street_attempted_at(&str_at(0)?, &str_at(1)?)
            .map(|r| r.unwrap_or(PyValue::Null)),
        "latest_address_snapshot" => store
            .latest_address_snapshot(int_at(0)?)
            .map(|r| r.map_or(PyValue::Null, PyValue::Dict)),
        "building_responses" => store
            .building_responses(&str_at(0)?, &str_at(1)?)
            .map(|m| PyValue::Dict(m.into_iter().map(|(k, v)| (k, PyValue::Dict(v))).collect())),
        "cached_building_keys" => store
            .cached_building_keys(&str_at(0)?, &str_at(1)?)
            .map(|v| list(v.into_iter().map(PyValue::Str))),
        "update_subscription" => {
            let changes = json(args.get(1).ok_or(Malformed)?)?
                .into_dict()
                .map_err(|_| Malformed)?;
            store
                .update_subscription(int_at(0)?, &changes)
                .map(PyValue::Dict)
        }
        "record_street_attempt" => {
            let error = args.get(2).and_then(Json::as_str);
            store
                .record_street_attempt(&str_at(0)?, &str_at(1)?, error, None)
                .map(|()| PyValue::Null)
        }
        _ => return Err(Malformed),
    };
    Ok(result.map_err(Error::from))
}

pub fn script(case: &Json) -> Result<Json, String> {
    if !case.is_object() {
        return Err("TypeError: case must be a dict".into());
    }
    let folder = std::env::temp_dir().join(format!(
        "address-service-twin-{}-{}",
        std::process::id(),
        jiff::Timestamp::now().as_nanosecond()
    ));
    std::fs::create_dir_all(&folder).map_err(|e| format!("OSError: {e}"))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|e| format!("RuntimeError: {e}"))?;
    // Only real awaits yield, as in asyncio: without this, tokio's cooperative budget lets the
    // spawned workers run between steps that never wait (after about 128 budgeted awaits).
    let result = runtime.block_on(tokio::task::unconstrained(run(case, &folder)));
    drop(runtime);
    let _ = std::fs::remove_dir_all(&folder);
    result
}
