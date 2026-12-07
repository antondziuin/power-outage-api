//! The Rust drivers of the harness exports (record-env/oe_outage_twin.py holds their Python
//! twins and documents the arguments). A malformed argument is `TypeError: malformed <what>` on
//! both sides.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use py_value::bridge::{from_bridge, to_bridge};
use py_value::{PyError, PyValue};
use serde_json::{Map, Value, json};

use crate::port::api::{
    self, FetchEnv, MAX_RESPONSE_BYTES, OeOutageAdapter, OeOutageFetcher, PROJECT_URL,
    REGION_IDS_BY_FILE, STATUSES, Settings, Snapshot,
};
use logs_rs::port::api::{ProviderRequest, RequestError};
use proxy_rs::port::api::{BoxFuture, ProxyError, Request, Response, Transport};

pub const GROUP_PATTERN: &str = r"GPV[1-9][0-9]*\.[1-9][0-9]*\Z";

fn malformed(what: &str) -> String {
    format!("TypeError: malformed {what}")
}

fn py_err(e: PyError) -> String {
    format!("{}: {}", e.class, e.message)
}

/// An aware `datetime.fromisoformat(text)`.
fn aware(value: &Value, what: &str) -> Result<py_datetime::Aware, String> {
    match value.as_str().and_then(py_datetime::fromisoformat) {
        Some((local, Some(offset))) => Ok(py_datetime::Aware { local, offset }),
        _ => Err(malformed(what)),
    }
}

/// A recorded argument that is a JSON value (`None`, `bool`, `int`, `float`, `str`, `list`,
/// `dict` with `str` keys).
fn json_like(value: &Value, what: &str) -> Result<PyValue, String> {
    from_bridge(value).map_err(|_| malformed(what))
}

fn object(pairs: Vec<(&str, Value)>) -> Value {
    Value::Object(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

pub fn constants() -> Value {
    let statuses: Map<String, Value> = STATUSES
        .iter()
        .map(|(k, v)| (k.to_string(), json!(v)))
        .collect();
    let regions: Map<String, Value> = REGION_IDS_BY_FILE
        .iter()
        .map(|(k, v)| (k.to_string(), json!(v)))
        .collect();
    let hours: Vec<String> = (1..=24).map(|h: i32| h.to_string()).collect();
    object(vec![
        ("PROJECT_URL", json!(PROJECT_URL)),
        ("MAX_RESPONSE_BYTES", json!(MAX_RESPONSE_BYTES)),
        (
            "MAX_PUBLICATION_AGE",
            json!(api::MAX_PUBLICATION_AGE_US as f64 / 1e6),
        ),
        (
            "FUTURE_TOLERANCE",
            json!(api::FUTURE_TOLERANCE_US as f64 / 1e6),
        ),
        ("HOURS", json!(hours)),
        ("STATUSES", Value::Object(statuses)),
        ("GROUP", json!(GROUP_PATTERN)),
        ("REGION_IDS_BY_FILE", Value::Object(regions)),
        ("provides_catalog", json!(OeOutageAdapter::PROVIDES_CATALOG)),
        ("fetcher_name", json!(OeOutageFetcher::NAME)),
    ])
}

/// A value as the original's checks see it: anything the bindings pass that is not JSON-like
/// (bytes, a tuple, a set) is neither a `str` nor an `int` there either.
fn loose(value: &Value) -> PyValue {
    from_bridge(value).unwrap_or(PyValue::List(Vec::new()))
}

pub fn timestamp_of(
    value: &Value,
    name: &Value,
    local: &Value,
    reference: &Value,
) -> Result<Value, String> {
    let name = name.as_str().ok_or_else(|| malformed("name"))?;
    let local = local.as_bool().ok_or_else(|| malformed("local"))?;
    let reference = match reference {
        Value::Null => None,
        other => Some(aware(other, "reference")?),
    };
    let result = api::timestamp(&loose(value), name, local, reference.as_ref()).map_err(py_err)?;
    Ok(json!(result.iso()))
}

pub fn day_of(value: &Value) -> Result<Value, String> {
    Ok(json!(api::day(&loose(value)).map_err(py_err)?.iso()))
}

pub fn parse_at(text: &Value, now: &Value, expected_region: &Value) -> Result<Value, String> {
    let now = aware(now, "now")?;
    let expected = match expected_region {
        Value::Null => None,
        Value::String(s) => Some(s.as_str()),
        _ => return Err(malformed("expected_region")),
    };
    let loaded = match text {
        Value::String(text) => api::loads(text),
        Value::Object(map) if map.len() == 1 && map.contains_key("$bytes") => {
            let bytes: Vec<u8> = map["$bytes"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|b| b.as_u64())
                        .map(|b| b as u8)
                        .collect()
                })
                .unwrap_or_default();
            py_codecs::json::loads_bytes(&bytes)
        }
        other => Err(PyError::new(
            "TypeError",
            format!(
                "the JSON object must be str, bytes or bytearray, not {}",
                py_args::type_name(other)
            ),
        )),
    };
    let snapshot = api::parse_loaded(loaded, &now, expected).map_err(py_err)?;
    Ok(snapshot_json(&snapshot, &now))
}

/// The snapshot's fields as `vars(snapshot)`, `fetched_at` as its `isoformat()`.
fn snapshot_json(snapshot: &Snapshot, now: &py_datetime::Aware) -> Value {
    let dict = |map: &indexmap::IndexMap<String, PyValue>| to_bridge(&PyValue::Dict(map.clone()));
    object(vec![
        ("fetched_at", json!(now.iso())),
        ("streets", json!(snapshot.streets)),
        ("preset", dict(&snapshot.preset)),
        ("fact", dict(&snapshot.fact)),
        ("messages", to_bridge(&snapshot.messages)),
        ("flags", dict(&snapshot.flags)),
        (
            "current_week_day_index",
            to_bridge(&snapshot.current_week_day_index),
        ),
        ("source_update", to_bridge(&snapshot.source_update)),
        ("address_catalog", to_bridge(&snapshot.address_catalog)),
    ])
}

pub fn validate(snapshot: &Value, previous: &Value) -> Result<Value, String> {
    let bad = || malformed("snapshot");
    let fields = snapshot
        .as_object()
        .filter(|m| m.len() == 2)
        .ok_or_else(bad)?;
    let (Some(update), Some(preset)) = (fields.get("source_update"), fields.get("preset")) else {
        return Err(bad());
    };
    let Ok(Ok(preset)) = from_bridge(preset).map(PyValue::into_dict) else {
        return Err(bad());
    };
    let snapshot = Snapshot {
        fetched_at: jiff::Timestamp::UNIX_EPOCH,
        streets: Vec::new(),
        preset,
        fact: indexmap::IndexMap::new(),
        messages: PyValue::List(Vec::new()),
        flags: indexmap::IndexMap::new(),
        current_week_day_index: PyValue::Null,
        source_update: json_like(update, "snapshot")?,
        address_catalog: PyValue::Null,
    };
    let previous = match previous {
        Value::Null => None,
        other => Some(json_like(other, "previous")?),
    };
    OeOutageAdapter::new()
        .validate_snapshot(&snapshot, previous.as_ref())
        .map_err(py_err)?;
    Ok(Value::Null)
}

pub fn region_of(source_url: &Value) -> Result<Value, String> {
    let url = source_url.as_str().ok_or_else(|| malformed("source_url"))?;
    Ok(json!(api::expected_region(url).map_err(py_err)?))
}

// ---------- fetch_script: OeOutageFetcher over a scripted transport ----------

const TRANSPORT_ERRORS: &str = "ConnectError ConnectTimeout ReadError ReadTimeout WriteError WriteTimeout \
     RemoteProtocolError LocalProtocolError ProxyError UnsupportedProtocol PoolTimeout DecodingError \
     TooManyRedirects RuntimeError";

enum Step {
    Raise(ProxyError),
    Respond(Box<Response>),
}

fn error_of(value: &Value) -> Option<ProxyError> {
    let pair = value.as_array().filter(|p| p.len() == 2)?;
    let (class, message) = (pair[0].as_str()?, pair[1].as_str()?);
    TRANSPORT_ERRORS
        .split_whitespace()
        .any(|c| c == class)
        .then(|| ProxyError::new(class, message))
}

fn body_of(parts: &Value) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    for part in parts.as_array()? {
        match part {
            Value::Array(pair) if pair.len() == 2 => {
                let count = usize::try_from(pair[1].as_u64()?).ok()?;
                if count > 2 * MAX_RESPONSE_BYTES {
                    return None;
                }
                body.extend(pair[0].as_str()?.as_bytes().repeat(count));
            }
            Value::Object(map) if map.len() == 1 => {
                for b in map.get("$bytes")?.as_array()? {
                    body.push(u8::try_from(b.as_u64()?).ok()?);
                }
            }
            _ => return None,
        }
    }
    Some(body)
}

fn step_of(value: &Value) -> Option<Step> {
    let map = value.as_object()?;
    if let Some(raise) = map.get("raise") {
        return (map.len() == 1).then_some(Step::Raise(error_of(raise)?));
    }
    let keys = ["status", "headers", "body", "body_error"];
    if map.len() != 4 || !keys.iter().all(|k| map.contains_key(*k)) {
        return None;
    }
    let status = u16::try_from(map["status"].as_u64()?)
        .ok()
        .filter(|s| (100..600).contains(s))?;
    let mut headers = Vec::new();
    for pair in map["headers"].as_array()? {
        let pair = pair.as_array().filter(|p| p.len() == 2)?;
        let (k, v) = (pair[0].as_str()?, pair[1].as_str()?);
        if !(k.is_ascii() && v.is_ascii()) || k.is_empty() {
            return None;
        }
        headers.push((k.to_string(), v.to_string()));
    }
    let mut response = Response::new(status, headers, body_of(&map["body"])?);
    response.body_error = match &map["body_error"] {
        Value::Null => None,
        other => Some(error_of(other)?),
    };
    Some(Step::Respond(Box::new(response)))
}

struct Script {
    steps: Mutex<VecDeque<Step>>,
    requests: Arc<Mutex<Vec<Value>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Transport for Script {
    fn handle(&self, request: Request) -> BoxFuture<'_, Result<Response, ProxyError>> {
        let headers: Vec<Value> = request.headers.iter().map(|(k, v)| json!([k, v])).collect();
        lock(&self.requests).push(json!([request.method, request.url.to_string(), headers]));
        let step = lock(&self.steps).pop_front();
        Box::pin(async move {
            match step {
                Some(Step::Respond(response)) => Ok(*response),
                Some(Step::Raise(error)) => Err(error),
                None => Err(ProxyError::new("ConnectError", "no more responses")),
            }
        })
    }
}

fn record_json(request: &ProviderRequest) -> Value {
    let error = match &request.error {
        None => Value::Null,
        Some(RequestError::Exception {
            name,
            message,
            error_code,
        }) => {
            json!({"name": name, "message": message, "error_code": error_code})
        }
        Some(RequestError::Text(text)) => json!(text),
    };
    object(vec![
        ("source_id", json!(request.source_id)),
        ("operation", json!(request.operation)),
        ("transport", json!(request.transport)),
        ("channel", json!(request.channel)),
        ("status", json!(request.status)),
        ("target", json!(request.target)),
        ("attempt", json!(request.attempt)),
        ("duration_ms", json!(request.duration_ms)),
        ("proxy_protocol", json!(request.proxy_protocol)),
        ("proxy_server", json!(request.proxy_server)),
        ("reason", json!(request.reason)),
        ("error", error),
    ])
}

/// The hermetic default settings, as the twin's `SimpleNamespace` would give them.
fn settings(request_timeout: f64, user_agent: &str) -> Result<Settings, String> {
    let vars = std::collections::BTreeMap::<String, String>::new();
    let mut settings = Settings::from_vars(&vars, std::path::Path::new("."))
        .map_err(|e| format!("RuntimeError: {e:?}"))?;
    settings.request_timeout = request_timeout;
    settings.user_agent = user_agent.to_string();
    settings.provider_proxy_required = false;
    Ok(settings)
}

fn timeout_of(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::Object(_) => match from_bridge(value).ok()? {
            PyValue::Float(x) => Some(x),
            _ => None,
        },
        _ => None,
    }
    .filter(|t| !(t.is_finite() && *t > 0.0 && *t < 1.0))
}

pub fn fetch_script(spec: &Value) -> Result<Value, String> {
    let bad = || malformed("spec");
    let map = spec.as_object().filter(|m| m.len() == 4).ok_or_else(bad)?;
    let url = map.get("url").and_then(Value::as_str).ok_or_else(bad)?;
    let request_timeout = map
        .get("request_timeout")
        .and_then(timeout_of)
        .ok_or_else(bad)?;
    let user_agent = map
        .get("user_agent")
        .and_then(Value::as_str)
        .ok_or_else(bad)?;
    let steps = map
        .get("responses")
        .and_then(Value::as_array)
        .ok_or_else(bad)?;
    let steps: VecDeque<Step> = steps
        .iter()
        .map(step_of)
        .collect::<Option<_>>()
        .ok_or_else(bad)?;

    let requests: Arc<Mutex<Vec<Value>>> = Arc::default();
    let records: Arc<Mutex<Vec<Value>>> = Arc::default();
    let sleeps: Arc<Mutex<Vec<Value>>> = Arc::default();
    let clock = Arc::new(Mutex::new(1000.0_f64));
    let (r, s) = (records.clone(), sleeps.clone());
    let env = FetchEnv {
        sleep: Arc::new(move |delay: f64| {
            lock(&s).push(json!(delay));
            Box::pin(async {}) as BoxFuture<'static, ()>
        }),
        perf_counter: Arc::new(move || {
            let mut now = lock(&clock);
            let value = *now;
            *now += 0.125;
            value
        }),
        record: Arc::new(move |request: ProviderRequest| lock(&r).push(record_json(&request))),
        ..FetchEnv::default()
    };
    let transport = Arc::new(Script {
        steps: Mutex::new(steps),
        requests: requests.clone(),
    });
    let fetcher = OeOutageFetcher::with_env(
        Arc::new(settings(request_timeout, user_agent)?),
        Some(transport),
        env,
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|e| format!("RuntimeError: {e}"))?;
    let outcome = match runtime.block_on(fetcher.fetch(url)) {
        Ok(result) => json!({"html": result.html}),
        Err(e) => json!({"error": [e.class, e.message]}),
    };
    Ok(object(vec![
        ("outcome", outcome),
        ("records", json!(*lock(&records))),
        ("sleeps", json!(*lock(&sleeps))),
        ("requests", json!(*lock(&requests))),
    ]))
}
