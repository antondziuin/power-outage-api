//! `client_script(spec)`: one provider client over scripted responses (the twin's
//! `httpx.MockTransport`), run as `regional_address_twin.client_script` runs the original.

use std::sync::{Arc, Mutex};

use config_rs::port::api::Settings;
use logs_rs::port::api::{ProviderRequest, RequestError};
use proxy_rs::port::api::{BoxFuture, ProxyError, Request, Response, Transport, from_latin1};
use py_value::PyValue;
use py_value::bridge::to_bridge;
use serde_json::{Value, json};

use super::{malformed, plain};
use crate::port::api::{self, Env, LookupOptions, Provider, RegionalAddressClient};

const SPEC_KEYS: [&str; 12] = [
    "client",
    "source_id",
    "settings",
    "transport",
    "routes",
    "refs",
    "refs_error",
    "now",
    "clock",
    "retry_pause",
    "max_response_bytes",
    "steps",
];
const HTTPX_ERRORS: [&str; 14] = [
    "ConnectError",
    "ConnectTimeout",
    "ReadError",
    "ReadTimeout",
    "WriteError",
    "WriteTimeout",
    "PoolTimeout",
    "RemoteProtocolError",
    "LocalProtocolError",
    "ProxyError",
    "UnsupportedProtocol",
    "DecodingError",
    "TooManyRedirects",
    "CloseError",
];
const REFS_ERRORS: [&str; 4] = ["KeyError", "ValueError", "RuntimeError", "OSError"];
const DEFAULT_NOW: i64 = 1_795_161_600;

fn is_int(v: Option<&PyValue>) -> bool {
    matches!(v, Some(PyValue::Int(_)))
}

fn is_number(v: Option<&PyValue>) -> bool {
    matches!(v, Some(PyValue::Int(_) | PyValue::Float(_)))
}

fn number(v: &PyValue) -> f64 {
    match v {
        PyValue::Int(i) => i.saturating_i64() as f64,
        PyValue::Float(x) => *x,
        _ => 0.0,
    }
}

fn is_str(v: Option<&PyValue>) -> bool {
    matches!(v, Some(PyValue::Str(_)))
}

fn str_list(v: &PyValue) -> bool {
    matches!(v, PyValue::List(items) if items.iter().all(|i| is_str(Some(i))))
}

/// `for x in value`: the items, or the `TypeError` of a value that is not iterable.
fn iterate(value: Option<&PyValue>) -> Result<Vec<PyValue>, String> {
    match value {
        None => Ok(Vec::new()),
        Some(v) => v
            .iter_items()
            .map_err(|e| format!("{}: {}", e.class, e.message)),
    }
}

type Dict = indexmap::IndexMap<String, PyValue>;

fn dict(v: &PyValue) -> Option<&Dict> {
    match v {
        PyValue::Dict(map) => Some(map),
        _ => None,
    }
}

fn keys_within(map: &Dict, allowed: &[&str]) -> bool {
    map.keys().all(|k| allowed.contains(&k.as_str()))
}

fn check_response(response: &PyValue) -> bool {
    let Some(r) = dict(response) else {
        return false;
    };
    if let Some(error) = r.get("error") {
        return r.len() == 1
            && matches!(error, PyValue::List(e) if e.len() == 2
                && matches!(&e[0], PyValue::Str(c) if HTTPX_ERRORS.contains(&c.as_str()))
                && is_str(Some(&e[1])));
    }
    if !keys_within(r, &["status", "headers", "body", "hex"])
        || (r.contains_key("body") && r.contains_key("hex"))
    {
        return false;
    }
    let status_ok = matches!(r.get("status"), Some(PyValue::Int(i)) if (100..=599).contains(&i.saturating_i64()));
    let headers_ok = match r.get("headers") {
        None => true,
        Some(PyValue::List(items)) => items.iter().all(
            |h| matches!(h, PyValue::List(p) if p.len() == 2 && p.iter().all(|x| is_str(Some(x)))),
        ),
        _ => false,
    };
    status_ok
        && headers_ok
        && r.get("body").is_none_or(|b| is_str(Some(b)))
        && r.get("hex").is_none_or(|b| is_str(Some(b)))
}

/// The twin's `check_spec`, in its order.
fn check_spec(spec: &Value) -> Result<Dict, String> {
    let spec = match plain(spec).map(PyValue::into_dict) {
        Some(Ok(map)) if keys_within(&map, &SPEC_KEYS) => map,
        _ => return Err(malformed("spec")),
    };
    if !matches!(spec.get("client"), Some(PyValue::Str(c)) if Provider::of_region(c).is_some()) {
        return Err(malformed("client"));
    }
    let settings_ok = match spec.get("settings") {
        None => true,
        Some(PyValue::Dict(map)) => map.iter().all(|(k, v)| match k.as_str() {
            "user_agent" | "proxy_type" | "proxy_host" => is_str(Some(v)),
            "request_timeout" => matches!(v, PyValue::Int(_) | PyValue::Float(_)),
            "proxy_port" => matches!(v, PyValue::Int(_)),
            "provider_proxy_required" | "proxy_enabled" => matches!(v, PyValue::Bool(_)),
            _ => false,
        }),
        _ => false,
    };
    if !settings_ok {
        return Err(malformed("settings"));
    }
    if !spec.get("source_id").is_none_or(|v| is_str(Some(v)))
        || !spec
            .get("transport")
            .is_none_or(|v| matches!(v, PyValue::Bool(_)))
    {
        return Err(malformed("spec"));
    }
    for route in iterate(spec.get("routes"))? {
        let ok = dict(&route).is_some_and(|r| {
            keys_within(r, &["method", "url", "body", "responses"])
                && is_str(r.get("method"))
                && is_str(r.get("url"))
                && r.get("body").is_none_or(|b| is_str(Some(b)))
                && matches!(r.get("responses"), Some(PyValue::List(items)) if !items.is_empty() && items.iter().all(check_response))
        });
        if !ok {
            return Err(malformed("route"));
        }
    }
    for item in iterate(spec.get("refs"))? {
        let ok = matches!(&item, PyValue::List(i) if i.len() == 3 && is_str(Some(&i[0])) && is_str(Some(&i[1]))
            && (matches!(i[2], PyValue::Null) || str_list(&i[2])));
        if !ok {
            return Err(malformed("refs"));
        }
    }
    if let Some(error) = spec
        .get("refs_error")
        .filter(|e| !matches!(e, PyValue::Null))
    {
        let ok = matches!(error, PyValue::List(e) if e.len() == 2
            && matches!(&e[0], PyValue::Str(c) if REFS_ERRORS.contains(&c.as_str())) && is_str(Some(&e[1])));
        if !ok {
            return Err(malformed("refs_error"));
        }
    }
    if !spec.get("now").is_none_or(|v| is_int(Some(v)))
        || !spec.get("clock").is_none_or(|v| is_number(Some(v)))
    {
        return Err(malformed("clock"));
    }
    if !spec.get("retry_pause").is_none_or(|v| is_number(Some(v)))
        || !spec
            .get("max_response_bytes")
            .is_none_or(|v| is_int(Some(v)))
    {
        return Err(malformed("limits"));
    }
    let Some(PyValue::List(steps)) = spec.get("steps") else {
        return Err(malformed("steps"));
    };
    let transport = !matches!(spec.get("transport"), Some(PyValue::Bool(false)));
    for step in steps {
        let Some(step) = dict(step) else {
            return Err(malformed("step"));
        };
        let op = match step.get("op") {
            Some(PyValue::Str(op)) => op.as_str(),
            _ => return Err(malformed("step")),
        };
        let allowed: &[&str] = match op {
            "lookup" => &["op", "settlement", "street", "buildings", "allow_proxy"],
            "advance" => &["op", "seconds"],
            "catalog" | "fresh_catalog" | "using_proxy" | "requests" | "aclose" => &["op"],
            _ => return Err(malformed("step")),
        };
        if !keys_within(step, allowed) {
            return Err(malformed("step"));
        }
        if op == "lookup"
            && !(step.contains_key("settlement")
                && step.contains_key("street")
                && step
                    .get("allow_proxy")
                    .is_none_or(|v| matches!(v, PyValue::Bool(_)))
                && step
                    .get("buildings")
                    .is_none_or(|v| matches!(v, PyValue::List(_))))
        {
            return Err(malformed("lookup"));
        }
        if op == "advance" && !is_number(step.get("seconds")) {
            return Err(malformed("advance"));
        }
        if !transport && !matches!(op, "using_proxy" | "requests" | "aclose") {
            return Err(malformed("step"));
        }
    }
    Ok(spec)
}

/// `bytes.fromhex(text)`.
fn from_hex(text: &str) -> Result<Vec<u8>, ProxyError> {
    let digits: Vec<char> = text.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let bad = || ProxyError::value("non-hexadecimal number found in fromhex() arg");
    digits
        .chunks(2)
        .map(|pair| match pair {
            [a, b] => Ok(u8::try_from(
                a.to_digit(16).ok_or_else(bad)? * 16 + b.to_digit(16).ok_or_else(bad)?,
            )
            .unwrap_or(0)),
            _ => Err(bad()),
        })
        .collect()
}

/// The twin's mock transport: routes by method, URL and body; every request recorded.
struct Scripted {
    routes: Vec<(String, String, String, Vec<PyValue>)>,
    cursors: Mutex<Vec<usize>>,
    seen: Arc<Mutex<Vec<Value>>>,
}

impl Transport for Scripted {
    fn handle(&self, request: Request) -> BoxFuture<'_, Result<Response, ProxyError>> {
        Box::pin(async move {
            let body = from_latin1(&request.body);
            let url = request.url.to_string();
            let t = request.timeout;
            self.seen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(json!({
                "method": request.method,
                "url": url,
                "headers": request.headers.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
                "body": body,
                "timeout": {"connect": t.connect, "read": t.read, "write": t.write, "pool": t.pool},
            }));
            let found = self
                .routes
                .iter()
                .position(|(m, u, b, _)| *m == request.method && *u == url && *b == body);
            let Some(index) = found else {
                return Ok(Response::new(404, Vec::new(), b"not found".to_vec()));
            };
            let at = {
                let mut cursors = self
                    .cursors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cursors[index] += 1;
                cursors[index] - 1
            };
            let responses = &self.routes[index].3;
            let response = &responses[at.min(responses.len() - 1)];
            let text = |v: Option<&PyValue>| match v {
                Some(PyValue::Str(s)) => s.clone(),
                _ => String::new(),
            };
            let r = dict(response).cloned().unwrap_or_default();
            if let Some(PyValue::List(error)) = r.get("error") {
                return Err(ProxyError::new(&text(error.first()), text(error.get(1))));
            }
            let content = match r.get("hex") {
                Some(hex) => from_hex(&text(Some(hex)))?,
                None => text(r.get("body")).into_bytes(),
            };
            let headers = match r.get("headers") {
                Some(PyValue::List(items)) => items
                    .iter()
                    .filter_map(|h| match h {
                        PyValue::List(p) => Some((text(p.first()), text(p.get(1)))),
                        _ => None,
                    })
                    .collect(),
                _ => Vec::new(),
            };
            let status = match r.get("status") {
                Some(PyValue::Int(i)) => u16::try_from(i.saturating_i64()).unwrap_or(200),
                _ => 200,
            };
            Ok(Response::new(status, headers, content))
        })
    }
}

fn request_error(error: Option<&RequestError>) -> Value {
    match error {
        None => Value::Null,
        Some(RequestError::Text(text)) => json!(text),
        Some(RequestError::Exception { name, message, .. }) => json!(format!("{name}: {message}")),
    }
}

/// `client_script(spec)`.
pub fn client_script(spec: &Value) -> Result<Value, String> {
    let spec = check_spec(spec)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|e| format!("RuntimeError: {e}"))?;
    runtime.block_on(tokio::task::unconstrained(run(spec)))
}

fn settings_of(overrides: Option<&PyValue>) -> Result<Settings, String> {
    let vars: std::collections::BTreeMap<String, String> = Default::default();
    let mut settings = Settings::from_vars(&vars, std::path::Path::new("."))
        .map_err(|e| format!("ValueError: {e}"))?;
    for (k, v) in overrides.and_then(dict).into_iter().flatten() {
        match (k.as_str(), v) {
            ("user_agent", PyValue::Str(s)) => settings.user_agent = s.clone(),
            ("proxy_type", PyValue::Str(s)) => settings.proxy_type = s.clone(),
            ("proxy_host", PyValue::Str(s)) => settings.proxy_host = s.clone(),
            ("request_timeout", v) => settings.request_timeout = number(v),
            ("proxy_port", PyValue::Int(i)) => settings.proxy_port = i.saturating_i64(),
            ("provider_proxy_required", PyValue::Bool(b)) => settings.provider_proxy_required = *b,
            ("proxy_enabled", PyValue::Bool(b)) => settings.proxy_enabled = *b,
            _ => {}
        }
    }
    settings
        .validated(std::path::Path::new("."))
        .map_err(|e| format!("ValueError: {e}"))
}

async fn run(spec: Dict) -> Result<Value, String> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::new(Mutex::new(Vec::new()));
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let clock = Arc::new(Mutex::new(spec.get("clock").map_or(1000.0, number)));
    let now = jiff::Timestamp::from_second(match spec.get("now") {
        Some(PyValue::Int(i)) => i.saturating_i64(),
        _ => DEFAULT_NOW,
    })
    .map_err(|e| format!("ValueError: {e}"))?;
    let int_pause = matches!(spec.get("retry_pause"), Some(PyValue::Int(_)));
    let mut env = Env {
        inline: true,
        perf_counter: Arc::new(|| 0.0),
        now: Arc::new(move || now),
        ..Env::default()
    };
    let sink = sleeps.clone();
    env.sleep = Arc::new(move |secs: f64| {
        sink.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(secs);
        Box::pin(async {})
    });
    let records = log.clone();
    env.record = Arc::new(move |r: ProviderRequest| {
        records.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(json!({
            "source_id": r.source_id, "operation": r.operation, "transport": r.transport, "channel": r.channel,
            "attempt": r.attempt, "status": r.status, "duration_ms": r.duration_ms, "target": r.target,
            "reason": r.reason, "error": request_error(r.error.as_ref()),
        }));
    });
    let ticks = clock.clone();
    env.monotonic = Arc::new(move || {
        *ticks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    });
    if let Some(pause) = spec.get("retry_pause") {
        env.retry_pause = number(pause);
    }
    if let Some(PyValue::Int(limit)) = spec.get("max_response_bytes") {
        env.max_response_bytes = usize::try_from(limit.saturating_i64()).unwrap_or(0);
    }
    let region = match spec.get("client") {
        Some(PyValue::Str(c)) => c.clone(),
        _ => String::new(),
    };
    let provider = Provider::of_region(&region).ok_or_else(|| malformed("client"))?;
    let settings = settings_of(spec.get("settings"))?;
    let routes: Vec<(String, String, String, Vec<PyValue>)> = iterate(spec.get("routes"))?
        .iter()
        .filter_map(dict)
        .map(|r| {
            let text = |k: &str| match r.get(k) {
                Some(PyValue::Str(s)) => s.clone(),
                _ => String::new(),
            };
            let responses = match r.get("responses") {
                Some(PyValue::List(items)) => items.clone(),
                _ => Vec::new(),
            };
            (text("method"), text("url"), text("body"), responses)
        })
        .collect();
    let transport: Option<Arc<dyn Transport>> =
        (!matches!(spec.get("transport"), Some(PyValue::Bool(false)))).then(|| {
            let n = routes.len();
            Arc::new(Scripted {
                routes,
                cursors: Mutex::new(vec![0; n]),
                seen: seen.clone(),
            }) as Arc<dyn Transport>
        });
    let refs_table: Vec<PyValue> = iterate(spec.get("refs"))?;
    let refs_error = match spec.get("refs_error") {
        Some(PyValue::List(e)) if e.len() == 2 => Some((e[0].py_str(), e[1].py_str())),
        _ => None,
    };
    let refs: api::RefsFn = Arc::new(move |settlement: &str, street: &str| {
        if let Some((class, message)) = &refs_error {
            let message = if class == "KeyError" {
                py_text::repr(message)
            } else {
                message.clone()
            };
            return Err(ProxyError::new(class, message));
        }
        for item in &refs_table {
            if let PyValue::List(i) = item
                && matches!((&i[0], &i[1]), (PyValue::Str(a), PyValue::Str(b)) if a == settlement && b == street)
            {
                return Ok(match &i[2] {
                    PyValue::List(refs) => Some(refs.iter().map(PyValue::py_str).collect()),
                    _ => None,
                });
            }
        }
        Ok(None)
    });
    let source_id = match spec.get("source_id") {
        Some(PyValue::Str(s)) => s.clone(),
        _ => region,
    };
    let client = RegionalAddressClient::new(
        provider,
        Arc::new(settings),
        &source_id,
        Some(refs),
        transport,
        env,
    );
    let mut results = Vec::new();
    if let Some(PyValue::List(steps)) = spec.get("steps") {
        for step in steps.iter().filter_map(dict) {
            results.push(step_of(&client, step, &clock).await);
        }
    }
    client.aclose().await;
    let lock = |m: &Arc<Mutex<Vec<Value>>>| {
        m.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    };
    let sleeps: Vec<Value> = sleeps
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .map(|&s| if int_pause { json!(s as i64) } else { json!(s) })
        .collect();
    Ok(json!({"steps": results, "requests": lock(&seen), "log": lock(&log), "sleeps": sleeps}))
}

async fn step_of(client: &RegionalAddressClient, step: &Dict, clock: &Arc<Mutex<f64>>) -> Value {
    let ok = |v: Result<PyValue, ProxyError>| match v {
        Ok(v) => json!({"ok": to_bridge(&v)}),
        Err(e) => json!({"error": e.to_text()}),
    };
    match step.get("op") {
        Some(PyValue::Str(op)) if op == "catalog" => ok(client.catalog().await),
        Some(PyValue::Str(op)) if op == "lookup" => {
            let options = LookupOptions {
                allow_proxy: !matches!(step.get("allow_proxy"), Some(PyValue::Bool(false))),
                buildings: match step.get("buildings") {
                    Some(PyValue::List(items)) => Some(items.clone()),
                    _ => None,
                },
            };
            let (settlement, street) = (
                step.get("settlement").cloned().unwrap_or(PyValue::Null),
                step.get("street").cloned().unwrap_or(PyValue::Null),
            );
            match lookup_py(client, &settlement, &street, options).await {
                Ok(answer) => json!({"ok": {
                    "raw": to_bridge(&answer.raw),
                    "fetched_at": super::isoformat_utc(answer.fetched_at),
                    "request_data": to_bridge(&answer.request_data),
                    "context": to_bridge(&answer.context),
                }}),
                Err(e) => json!({"error": e.to_text()}),
            }
        }
        Some(PyValue::Str(op)) if op == "advance" => {
            *clock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) +=
                step.get("seconds").map_or(0.0, number);
            json!({"ok": null})
        }
        Some(PyValue::Str(op)) if op == "fresh_catalog" => match client.fresh_catalog() {
            Ok(v) => json!({"ok": v.as_ref().map(to_bridge)}),
            Err(e) => json!({"error": e.to_text()}),
        },
        Some(PyValue::Str(op)) if op == "using_proxy" => json!({"ok": client.using_proxy()}),
        Some(PyValue::Str(op)) if op == "requests" => json!({"ok": client.requests()}),
        _ => {
            client.aclose().await;
            json!({"ok": null})
        }
    }
}

/// `client.lookup(settlement, street, ...)` on Python values: the original's `ValueError` when
/// the address is not two `str`; `buildings` refused by the table clients' signature.
async fn lookup_py(
    client: &RegionalAddressClient,
    settlement: &PyValue,
    street: &PyValue,
    options: LookupOptions,
) -> Result<api::Lookup, ProxyError> {
    if client.provider.is_table() && options.buildings.is_some() {
        return Err(ProxyError::new(
            "TypeError",
            "TableAddressClient.lookup() got an unexpected keyword argument 'buildings'",
        ));
    }
    match (settlement, street) {
        (PyValue::Str(settlement), PyValue::Str(street)) => {
            client.lookup(settlement, street, options).await
        }
        _ => Err(ProxyError::new(
            "ValueError",
            "Населений пункт і вулиця мають бути рядками",
        )),
    }
}
