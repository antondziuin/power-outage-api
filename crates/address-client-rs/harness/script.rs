//! The driver of the harness export `script`: a `DtekAddressClient` over the scripted fake,
//! step by step, as `_script` of record-env/address_client_twin.py runs the original.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, UNIX_EPOCH};

use config_rs::port::api::Settings;
use fetchers_rs::port::api::ProxyError;
use logs_rs::port::api::{ProviderRequest, RequestError};
use proxy_rs::port::api::{ProxyConfig, ProxyFields};
use py_value::PyValue;
use py_value::bridge::{from_bridge, to_bridge, truthy};
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, watch};

use super::fake::{Cfg, Counts, Fake, Proxy, Shared, lock};
use crate::port::api::{AddressEnv, DtekAddressClient, LookupResult, request_data_value};

type Client = Arc<DtekAddressClient<Fake>>;

fn malformed(what: &str) -> String {
    format!("TypeError: malformed {what}")
}

/// The twin's `BASE` settings with the spec's overrides (`dataclasses.replace`).
fn settings(overrides: &Value) -> Result<Settings, String> {
    let vars: BTreeMap<String, String> = BTreeMap::new();
    let defaults =
        Settings::from_vars(&vars, std::path::Path::new(".")).map_err(|_| malformed("settings"))?;
    let mut value = serde_json::to_value(&defaults).map_err(|_| malformed("settings"))?;
    let base = json!({"source_url": "https://www.dtek-kem.com.ua/ua/shutdowns",
        "proxy_enabled": false, "provider_proxy_required": false, "proxy_type": "http",
        "proxy_host": "127.0.0.1", "proxy_port": 9, "proxy_username": "", "proxy_password": "",
        "request_timeout": 30.0, "browser_timeout": 45.0, "proxy_read_timeout": 60.0,
        "browser_address_idle_seconds": 0.0, "browser_park_idle": false});
    let overrides = overrides.as_object().ok_or_else(|| malformed("settings"))?;
    for (k, v) in base.as_object().into_iter().flatten().chain(overrides) {
        if value.get(k).is_none() {
            return Err(malformed("settings"));
        }
        value[k] = v.clone();
    }
    serde_json::from_value(value).map_err(|_| malformed("settings"))
}

fn error_of(spec: &Value) -> Result<Option<ProxyError>, String> {
    match spec {
        Value::Null => Ok(None),
        Value::Object(e) => match (e.get("class"), e.get("message")) {
            (Some(Value::String(c)), Some(Value::String(m))) => Ok(Some(ProxyError::new(c, m))),
            _ => Err(malformed("error")),
        },
        _ => Err(malformed("error")),
    }
}

fn proxy_of(spec: &Value) -> Result<Proxy, String> {
    match spec {
        Value::Null => Ok(None),
        Value::Object(p) => {
            let server = p.get("server").and_then(Value::as_str);
            let server = server.ok_or_else(|| malformed("proxy"))?.to_string();
            let auth = match p.get("auth") {
                Some(Value::Array(a)) if a.len() == 2 => {
                    let part = |i: usize| a[i].as_str().unwrap_or_default().to_string();
                    Some((part(0), part(1)))
                }
                _ => None,
            };
            Ok(Some((server, auth)))
        }
        _ => Err(malformed("proxy")),
    }
}

fn py(value: &Value) -> Result<PyValue, String> {
    from_bridge(value).map_err(|_| malformed("value"))
}

fn pool_config(spec: &Value) -> Result<ProxyConfig, String> {
    let text = |k: &str| spec.get(k).and_then(Value::as_str).map(str::to_string);
    let fields = ProxyFields {
        host: Ok(text("host").unwrap_or_default()),
        port: spec.get("port").and_then(Value::as_i64),
        proxy_type: Ok(text("proxy_type").unwrap_or_else(|| "socks5h".into())),
        username: Some(text("username").unwrap_or_default()),
        password: Some(text("password").unwrap_or_default()),
        ..ProxyFields::default()
    };
    ProxyConfig::new(fields).map_err(|e| e.to_text())
}

fn record_json(r: &ProviderRequest) -> Value {
    let error = match &r.error {
        None => Value::Null,
        Some(RequestError::Text(text)) => json!(text),
        Some(RequestError::Exception {
            name,
            message,
            error_code,
        }) => json!({"name": name, "message": message, "error_code": error_code}),
    };
    json!({"source_id": r.source_id, "operation": r.operation, "transport": r.transport,
        "channel": r.channel, "status": r.status, "target": r.target, "attempt": r.attempt,
        "duration_ms": r.duration_ms, "proxy_protocol": r.proxy_protocol,
        "proxy_server": r.proxy_server, "reason": r.reason, "error": error,
        "error_code": r.error_code})
}

fn result_json(r: &LookupResult) -> Value {
    let at = r.fetched_at.duration_since(UNIX_EPOCH);
    let mut out = json!({"raw": to_bridge(&r.raw),
        "fetched_at": at.map_or(0.0, |d| d.as_secs_f64()), "utc": true,
        "request_data": request_data_value(&r.request_data), "context": to_bridge(&r.context)});
    if r.invalid_json {
        out["invalid_json"] = json!(true);
    }
    out
}

fn error_json(e: &ProxyError) -> Value {
    json!({"error": e.class, "message": e.message})
}

/// `_call(client, step)`: a catalog or lookup step.
async fn call(client: Client, step: Value) -> Value {
    let outcome = match step.get("op").and_then(Value::as_str) {
        Some("catalog") => client.catalog().await.map(|v| to_bridge(&v)),
        _ => {
            let arg = |k: &str| step.get(k).map_or(Ok(PyValue::Null), py);
            let (settlement, street, update) =
                match (arg("settlement"), arg("street"), arg("update_fact")) {
                    (Ok(a), Ok(b), Ok(c)) => (a, b, c),
                    _ => return error_json(&ProxyError::new("TypeError", "malformed value")),
                };
            let allow = step.get("allow_proxy").is_none_or(truthy);
            let found = client
                .lookup_values(&settlement, &street, &update, allow)
                .await;
            found.map(|r| result_json(&r))
        }
    };
    match outcome {
        Ok(value) => json!({ "result": value }),
        Err(e) => error_json(&e),
    }
}

fn apply(
    fake: &Fake,
    step: &Map<String, Value>,
    session: Option<&Arc<super::fake::FakePage>>,
) -> Result<(), String> {
    let shared = &fake.0;
    let mut cfg = lock(&shared.cfg);
    for (key, value) in step {
        match key.as_str() {
            "op" => {}
            "fetch_error" | "via_proxy_error" | "save_error" | "close_error" | "wait_error"
            | "context_error" | "state_error" | "lookup_error" => match error_of(value)? {
                Some(e) => {
                    cfg.errors.insert(key.clone(), e);
                }
                None => {
                    cfg.errors.remove(key);
                }
            },
            "fetch_errors" => {
                let items = value.as_array().ok_or_else(|| malformed("errors"))?;
                cfg.fetch_errors = items.iter().map(error_of).collect::<Result<_, _>>()?;
            }
            "lookup_hold" => cfg.hold = truthy(value).then(|| watch::channel(false).0),
            "page_closed" => {
                let page = session.ok_or_else(|| malformed("page"))?;
                page.closed.store(truthy(value), Ordering::SeqCst);
            }
            "context" => cfg.initial_context = py(value)?,
            "page_context" => {
                let page = session.ok_or_else(|| malformed("page"))?;
                *lock(&page.context) = py(value)?;
            }
            "packet" => cfg.packet = py(value)?,
            "packets" => {
                let items = value.as_array().ok_or_else(|| malformed("packets"))?;
                cfg.packets = items.iter().map(py).collect::<Result<_, _>>()?;
            }
            "fetch_proxy" => cfg.fetch_proxy = proxy_of(value)?,
            "via_proxy" => cfg.via_proxy = proxy_of(value)?,
            _ => return Err(malformed("set step")),
        }
    }
    Ok(())
}

async fn state(client: &Client, fake: &Fake) -> Value {
    let client_locked = client.is_locked();
    let fetcher_locked = fake.0.locked();
    let page = fake.0.session.lock().await.clone();
    let loaded = client.loaded().await;
    let current = matches!((&loaded.page, &page), (Some(a), Some(b)) if Arc::ptr_eq(a, b));
    let native = loaded
        .native_streets
        .as_ref()
        .map_or(Value::Null, to_bridge);
    let is_loaded = loaded.page.is_some();
    drop(loaded);
    let counts = lock(&fake.0.counts);
    let arguments: Vec<Value> = (counts.request_arguments.iter())
        .map(|a| from_bridge(a).map_or(Value::Null, |v| to_bridge(&v)))
        .collect();
    let page = page.map(|p| {
        if p.closed.load(Ordering::SeqCst) {
            "closed"
        } else {
            "open"
        }
    });
    json!({"loaded": is_loaded, "loaded_current": current, "native_streets": native,
        "page": page, "fetch_urls": counts.fetch_urls, "proxy_fallbacks": counts.proxy_fallbacks,
        "via_proxy_urls": counts.via_proxy_urls, "request_arguments": arguments,
        "save_count": counts.save_count, "close_count": counts.close_count,
        "close_lock_states": counts.close_lock_states, "park_count": counts.park_count,
        "active": counts.active, "max_active": counts.max_active,
        "using_proxy": client.using_proxy(), "client_locked": client_locked,
        "fetcher_locked": fetcher_locked})
}

/// A fake clock: each call returns the value, then advances it by `step`.
fn ticker(start: f64, step: f64) -> impl Fn() -> f64 + Send + Sync {
    let now = StdMutex::new(start);
    move || {
        let mut now = lock(&now);
        let value = *now;
        *now += step;
        value
    }
}

async fn run(spec: &Value) -> Result<Value, String> {
    let spec = spec.as_object().ok_or_else(|| malformed("spec"))?;
    let settings = settings(spec.get("settings").unwrap_or(&json!({})))?;
    let context = py(spec.get("context").ok_or_else(|| malformed("spec"))?)?;
    let fetcher = spec.get("fetcher").cloned().unwrap_or(json!({}));
    let flag = |k: &str| fetcher.get(k).is_some_and(truthy);
    let configs: Vec<ProxyConfig> = (spec
        .get("pool")
        .and_then(Value::as_array)
        .into_iter()
        .flatten())
    .map(pool_config)
    .collect::<Result<_, _>>()?;
    let steps = spec
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| malformed("spec"))?;
    let shared = Arc::new(Shared {
        cfg: StdMutex::new(Cfg {
            packet: py(&json!({"raw": {"result": true, "data": {}}}))?,
            packets: VecDeque::new(),
            fetch_errors: VecDeque::new(),
            errors: HashMap::new(),
            hold: None,
            initial_context: context,
            fetch_proxy: None,
            via_proxy: Some(("http://127.0.0.1:9".into(), None)),
        }),
        counts: StdMutex::new(Counts::default()),
        entered: watch::channel(false).0,
        session: Mutex::new(None),
        proxy: StdMutex::new(None),
        via_proxy: flag("via_proxy"),
        park: flag("park"),
    });
    let records: Arc<StdMutex<Vec<Value>>> = Arc::default();
    let lines: Arc<StdMutex<Vec<Value>>> = Arc::default();
    let (r, l) = (records.clone(), lines.clone());
    let now = ticker(1795125600.0, 0.25);
    let fixed = spec.get("operation_timeout").and_then(Value::as_f64);
    let env = AddressEnv {
        perf_counter: Arc::new(ticker(1000.0, 0.125)),
        now: Arc::new(move || UNIX_EPOCH + Duration::from_secs_f64(now())),
        record: Arc::new(move |request: ProviderRequest| lock(&r).push(record_json(&request))),
        log: Arc::new(move |level: &str, message: String| lock(&l).push(json!([level, message]))),
        pool_configs: Some(Arc::new(move || {
            Ok(configs.iter().take(10).cloned().collect())
        })),
        operation_timeout: match fixed {
            Some(seconds) => Arc::new(move |_: &Settings| seconds),
            None => AddressEnv::default().operation_timeout,
        },
    };
    let client: Client = Arc::new(DtekAddressClient::new(
        Arc::new(settings),
        Fake(shared.clone()),
        env,
    ));
    let fake = Fake(shared.clone());
    let mut out = Vec::new();
    for step in steps {
        let map = step.as_object().ok_or_else(|| malformed("step"))?;
        let op = map
            .get("op")
            .and_then(Value::as_str)
            .ok_or_else(|| malformed("step"))?;
        let result = match op {
            "catalog" | "lookup" => call(client.clone(), step.clone()).await,
            "gather" => {
                let items = map
                    .get("steps")
                    .and_then(Value::as_array)
                    .ok_or_else(|| malformed("step"))?;
                let tasks: Vec<_> = (items.iter())
                    .map(|s| tokio::spawn(call(client.clone(), s.clone())))
                    .collect();
                let mut results = Vec::new();
                for task in tasks {
                    results.push(task.await.map_err(|_| malformed("gather"))?);
                }
                json!({ "results": results })
            }
            "cancel_lookup" => {
                shared.entered.send_replace(false);
                let mut entered = shared.entered.subscribe();
                let task = tokio::spawn(call(
                    client.clone(),
                    json!({"op": "lookup",
                    "settlement": map.get("settlement"), "street": map.get("street")}),
                ));
                let _ = entered.wait_for(|e| *e).await;
                task.abort();
                match task.await {
                    Err(e) if e.is_cancelled() => json!({"result": "cancelled"}),
                    _ => json!({"result": "finished"}),
                }
            }
            "set" => {
                let page = shared.session.lock().await.clone();
                apply(&fake, map, page.as_ref())?;
                json!({})
            }
            "release" => {
                if let Some(hold) = lock(&shared.cfg).hold.take() {
                    hold.send_replace(true);
                }
                json!({})
            }
            "sleep" => {
                let seconds = map.get("seconds").and_then(Value::as_f64).unwrap_or(0.0);
                tokio::time::sleep(Duration::try_from_secs_f64(seconds).unwrap_or_default()).await;
                json!({})
            }
            "aclose" => match client.aclose().await {
                Ok(()) => json!({ "result": null }),
                Err(e) => error_json(&e),
            },
            "state" => json!({ "state": state(&client, &fake).await }),
            _ => return Err(malformed("step")),
        };
        let mut entry = json!({ "op": op });
        for (k, v) in result.as_object().into_iter().flatten() {
            entry[k] = v.clone();
        }
        entry["records"] = Value::Array(std::mem::take(&mut *lock(&records)));
        entry["log"] = Value::Array(std::mem::take(&mut *lock(&lines)));
        out.push(entry);
    }
    Ok(Value::Array(out))
}

pub fn script(spec: &Value) -> Result<Value, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("RuntimeError: {e}"))?;
    let out = runtime.block_on(run(spec));
    runtime.shutdown_timeout(Duration::from_secs(1));
    out
}
