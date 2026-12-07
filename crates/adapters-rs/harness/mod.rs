//! The wrappers' bodies: `get_adapter` on any argument the bindings pass, and the harness export
//! `script` (its Python twin is record-env/adapters_twin.py, which documents the steps).

use std::collections::HashMap;
use std::sync::Arc;

use crate::port::api::{
    self, BrowserSide, Browsers, DtekAdapter, Factory, FetchEnv, FetchResult, Fetcher,
    MykolaivAdapter, OeOutageAdapter, ProviderAdapter, PyError, PyValue, Registry, Settings,
    Snapshot,
};
use fetchers_rs::port::api::BrowserEnv;
use proxy_rs::port::api::{BoxFuture, ProxyError};
use py_args::PyArg;
use py_value::bridge::{from_bridge, repr, to_bridge, truthy};
use serde_json::{Map, Value, json};

fn text(e: PyError) -> String {
    format!("{}: {}", e.class, e.message)
}

/// The type `hash(value)` refuses: a list, dict or set, also inside a tuple.
fn unhashable(value: &Value) -> Option<&'static str> {
    match PyArg::of(value) {
        PyArg::Seq("tuple", items) => items.iter().find_map(unhashable),
        PyArg::Seq(name @ ("list" | "set"), _) => Some(name),
        PyArg::Dict(_) | PyArg::Pairs(_) => Some("dict"),
        _ => None,
    }
}

/// The registry's `str` key for `name`, or the error `_ADAPTERS[name]` (`missing`) or
/// `name in _ADAPTERS` (`missing` is `None`) raises for any other value.
fn key(name: &Value, missing: Option<fn(&str) -> PyError>) -> Result<&str, String> {
    if let Some(kind) = unhashable(name) {
        return Err(format!("TypeError: unhashable type: '{kind}'"));
    }
    match (name, missing) {
        (Value::String(name), _) => Ok(name),
        (_, Some(missing)) => Err(text(missing(&repr(name)))),
        (_, None) => Err("TypeError: a name that is not str is not supported by the port".into()),
    }
}

fn object(adapter: &dyn ProviderAdapter) -> Value {
    let attrs = PyValue::Dict(adapter.attributes());
    json!({"$object": adapter.class(), "attrs": to_bridge(&attrs)})
}

fn get(registry: &Registry, name: &Value) -> Result<Box<dyn ProviderAdapter>, String> {
    let name = key(name, Some(api::not_registered))?;
    registry.get_adapter(name).map_err(text)
}

/// `get_adapter(name)` on the process-wide registry, as the recorder shows its result.
pub fn get_adapter(name: &Value) -> Result<Value, String> {
    let name = key(name, Some(api::not_registered))?;
    Ok(object(api::get_adapter(name).map_err(text)?.as_ref()))
}

/// The provider of tests/test_sources.py: a fetcher named `other`, and `scraper.parse` without
/// streets.
struct OtherAdapter;

struct OtherFetcher;

impl Fetcher for OtherFetcher {
    fn name(&self) -> String {
        "other".into()
    }

    fn fetch<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<FetchResult, ProxyError>> {
        Box::pin(async { Err(fetchers_rs::port::api::fetch_error("other")) })
    }

    fn aclose(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

impl ProviderAdapter for OtherAdapter {
    fn class(&self) -> &'static str {
        "OtherAdapter"
    }

    fn build_fetcher(
        &mut self,
        _: Arc<Settings>,
        _: &dyn BrowserSide,
    ) -> Result<Arc<dyn Fetcher>, PyError> {
        Ok(Arc::new(OtherFetcher))
    }

    fn parse_at(&self, fetched: &FetchResult, now: jiff::Timestamp) -> Result<Snapshot, PyError> {
        let mut snapshot = scraper_rs::port::api::parse(&fetched.html, Some(now), None)?;
        snapshot.streets.clear();
        Ok(snapshot)
    }
}

fn factory(name: &str) -> Option<Factory> {
    Some(match name {
        "DtekAdapter" => Arc::new(|| Box::new(DtekAdapter::default())),
        "MykolaivAdapter" => Arc::new(|| Box::new(MykolaivAdapter)),
        "OeOutageAdapter" => Arc::new(|| Box::new(OeOutageAdapter::new())),
        "OtherAdapter" => Arc::new(|| Box::new(OtherAdapter)),
        _ => return None,
    })
}

/// A Snapshot as the twin shows it: its fields in order, `fetched_at` in UTC as `isoformat()`.
fn snapshot(snap: &Snapshot) -> Value {
    let us = snap.fetched_at.as_microsecond();
    let local = py_datetime::Naive::from_unix_us(us).unwrap_or(py_datetime::Naive(0));
    let fetched_at = py_datetime::Aware { local, offset: 0 }.iso();
    let dict = |map: &indexmap::IndexMap<String, PyValue>| to_bridge(&PyValue::Dict(map.clone()));
    let mut out = Map::new();
    out.insert("fetched_at".into(), json!(fetched_at));
    out.insert("streets".into(), json!(snap.streets));
    out.insert("preset".into(), dict(&snap.preset));
    out.insert("fact".into(), dict(&snap.fact));
    out.insert("messages".into(), to_bridge(&snap.messages));
    out.insert("flags".into(), dict(&snap.flags));
    let rest = [
        ("current_week_day_index", &snap.current_week_day_index),
        ("source_update", &snap.source_update),
        ("address_catalog", &snap.address_catalog),
    ];
    for (name, value) in rest {
        out.insert(name.into(), to_bridge(value));
    }
    Value::Object(out)
}

struct Malformed;

fn check(condition: bool) -> Result<(), Malformed> {
    condition.then_some(()).ok_or(Malformed)
}

fn settings(value: &Value) -> Result<Settings, Malformed> {
    let map = value.as_object().ok_or(Malformed)?;
    let vars: std::collections::BTreeMap<String, String> = Default::default();
    let mut out = Settings::from_vars(&vars, std::path::Path::new(".")).map_err(|_| Malformed)?;
    for (name, value) in map {
        match (name.as_str(), value) {
            ("fetcher", Value::String(s)) => out.fetcher = s.clone(),
            ("source_url", Value::String(s)) => out.source_url = s.clone(),
            ("browser_park_idle", Value::Bool(b)) => out.browser_park_idle = *b,
            _ => return Err(Malformed),
        }
    }
    Ok(out)
}

struct Run {
    registry: Registry,
    adapters: HashMap<String, Box<dyn ProviderAdapter>>,
    now: jiff::Timestamp,
}

impl Run {
    fn register(&mut self, name: &Value, factory: Factory) -> Result<Value, String> {
        if !truthy(name) {
            return Err(text(api::name_taken(&repr(name))));
        }
        let name = key(name, None)?;
        self.registry
            .register_adapter(name, factory)
            .map_err(text)?;
        Ok(Value::Null)
    }

    fn step(&mut self, step: &Value) -> Result<Result<Value, String>, Malformed> {
        let step = step.as_array().filter(|s| !s.is_empty()).ok_or(Malformed)?;
        let (op, args) = (step[0].as_str().ok_or(Malformed)?, &step[1..]);
        match op {
            "register" => {
                check(args.len() == 2)?;
                let factory = factory(args[1].as_str().ok_or(Malformed)?).ok_or(Malformed)?;
                return Ok(self.register(&args[0], factory));
            }
            "names" => {
                check(args.is_empty())?;
                return Ok(Ok(json!(self.registry.0.keys().collect::<Vec<_>>())));
            }
            "get" => {
                check(args.len() == 2)?;
                let handle = args[0].as_str().ok_or(Malformed)?.to_string();
                return Ok(get(&self.registry, &args[1]).map(|adapter| {
                    let shown = json!({"class": adapter.class(), "attrs": object(adapter.as_ref())["attrs"]});
                    self.adapters.insert(handle, adapter);
                    shown
                }));
            }
            _ => {}
        }
        let handle = args.first().and_then(Value::as_str).ok_or(Malformed)?;
        let adapter = self.adapters.get_mut(handle).ok_or(Malformed)?;
        match op {
            "traits" => {
                check(args.len() == 1)?;
                let validates = adapter.validates_snapshots();
                Ok(Ok(
                    json!({"provides_catalog": adapter.provides_catalog(), "validates": validates}),
                ))
            }
            "build" => {
                check(args.len() == 2)?;
                let settings = Arc::new(settings(&args[1])?);
                let browsers = Browsers {
                    pool: None,
                    env: FetchEnv::default(),
                    browser_env: BrowserEnv::default(),
                };
                let built = adapter.build_fetcher(settings, &browsers).map_err(text);
                let attrs = object(adapter.as_ref())["attrs"].clone();
                Ok(built.map(|fetcher| json!({"name": fetcher.name(), "attrs": attrs})))
            }
            "parse" => {
                check(args.len() == 3)?;
                let html = args[1].as_str().ok_or(Malformed)?.to_string();
                let messages = from_bridge(&args[2]).map_err(|_| Malformed)?;
                let fetched = FetchResult { html, messages };
                Ok(adapter
                    .parse_at(&fetched, self.now)
                    .map(|s| snapshot(&s))
                    .map_err(text))
            }
            _ => Err(Malformed),
        }
    }
}

/// The clock: rust-anything's pinned clock while it records and diffs, else the system clock.
pub fn now() -> jiff::Timestamp {
    let ms = super::pinned::now_ms() as i64;
    jiff::Timestamp::from_millisecond(ms).unwrap_or(jiff::Timestamp::UNIX_EPOCH)
}

/// Runs `steps` as the Python twin does, on a registry of the built-in adapters, with the
/// parsers' clock at `now`.
pub fn script(steps: &Value, now: jiff::Timestamp) -> Result<Value, String> {
    let Value::Array(steps) = steps else {
        return Err("TypeError: steps must be a list".into());
    };
    let mut run = Run {
        registry: Registry::default(),
        adapters: HashMap::new(),
        now,
    };
    let mut results = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        match run.step(step) {
            Ok(Ok(value)) => results.push(json!({ "ok": value })),
            Ok(Err(error)) => results.push(json!({ "error": error })),
            Err(Malformed) => return Err(format!("TypeError: malformed step {index}")),
        }
    }
    Ok(Value::Array(results))
}
